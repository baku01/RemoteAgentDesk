//! Asking the home router to forward a port to us: UPnP IGD, then PCP / NAT-PMP. When it
//! works, our socket becomes reachable from the internet as if the router were not there.
//! Behind a carrier NAT (CGNAT) the router's "public" address is itself private, so the
//! mapping only removes the inner NAT; the caller still has to punch through the outer one.

use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::num::NonZeroU16;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{anyhow, ensure, Context as _, Result};
use crab_nat::{PortMapping, PortMappingType};

/// Requested lifetime. PCP and NAT-PMP can grant a different one.
pub const LEASE: Duration = Duration::from_secs(3600);
// UPnP display label only. We renew by port and let unused leases expire.
const DESCRIPTION: &str = "RemoteAgentDesk";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    Upnp,
    Pcp,
    NatPmp,
}

impl Protocol {
    pub fn label(self) -> &'static str {
        match self {
            Protocol::Upnp => "UPnP",
            Protocol::Pcp => "PCP",
            Protocol::NatPmp => "NAT-PMP",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mapping {
    pub protocol: Protocol,
    /// The router's outside address for our port. Private (CGNAT) when there is a carrier NAT.
    pub external: SocketAddr,
}

/// The router and our address on its network.
fn gateway_and_local_ip() -> Result<(Ipv4Addr, Ipv4Addr)> {
    let gateway = netdev::get_default_gateway().map_err(|e| anyhow!("{e}"))?;
    let gateway_ip = *gateway.ipv4.first().context("the default gateway has no IPv4 address")?;
    let iface = netdev::get_default_interface().map_err(|e| anyhow!("{e}"))?;
    let local_ip = iface
        .ipv4
        .first()
        .map(|net| net.addr())
        .context("the default interface has no IPv4 address")?;
    Ok((gateway_ip, local_ip))
}

/// Tries to forward UDP `port` (on all protocols) to this machine for `LEASE`.
pub async fn map(port: u16) -> Result<Mapping> {
    Ok(Lease::acquire(port).await?.mapping)
}

#[derive(Clone, Copy)]
pub(super) struct Lifetime {
    granted: Duration,
    expires: Instant,
    requested: SystemTime,
}

impl Lifetime {
    // Some monotonic clocks stop during sleep. Use the earlier of the two deadlines.
    fn remaining(self, now: Instant, wall: SystemTime) -> Duration {
        let elapsed = wall.duration_since(self.requested).unwrap_or_default();
        let monotonic = self.expires.saturating_duration_since(now);
        monotonic.min(self.granted.saturating_sub(elapsed))
    }

    fn delay(self, renew: bool, now: Instant, wall: SystemTime) -> Duration {
        let margin = if renew { self.granted / 2 } else { Duration::ZERO };
        self.remaining(now, wall).saturating_sub(margin)
    }

    pub(super) async fn wait(self, renew: bool) {
        loop {
            let delay = self.delay(renew, Instant::now(), SystemTime::now());
            if delay.is_zero() {
                return;
            }
            tokio::time::sleep(delay.min(super::NETWORK_POLL)).await;
        }
    }
}

pub(super) struct Lease {
    pub mapping: Mapping,
    pub lifetime: Lifetime,
    route: (Ipv4Addr, Ipv4Addr),
    session: Option<PortMapping>,
}

impl Lease {
    pub async fn acquire(port: u16) -> Result<Self> {
        let route = gateway_and_local_ip()?;
        let requested = SystemTime::now();
        let expires = Instant::now() + LEASE;
        match map_upnp(route.0, route.1, port).await {
            Ok(mapping) => Ok(Self {
                mapping,
                lifetime: Lifetime {
                    granted: LEASE,
                    expires,
                    requested,
                },
                route,
                session: None,
            }),
            Err(upnp) => {
                let requested = SystemTime::now();
                let session = map_pcp_or_natpmp(route.0, route.1, port)
                    .await
                    .map_err(|other| anyhow!("UPnP: {upnp:#}; PCP/NAT-PMP: {other:#}"))?;
                Self::from_session(route, session, requested)
            }
        }
    }

    pub fn on_current_route(&self) -> bool {
        gateway_and_local_ip().is_ok_and(|route| self.route == route)
    }

    pub async fn renew(&self, port: u16) -> Result<Self> {
        let Some(mut session) = self.session.clone() else {
            return Self::acquire(port).await;
        };
        let requested = SystemTime::now();
        session.renew().await.map_err(|e| anyhow!("{e}"))?;
        Self::from_session(self.route, session, requested)
    }

    fn from_session(route: (Ipv4Addr, Ipv4Addr), session: PortMapping, requested: SystemTime) -> Result<Self> {
        let lifetime = Lifetime {
            granted: Duration::from_secs(session.lifetime().into()),
            expires: session.expiration(),
            requested,
        };
        let remaining = lifetime.remaining(Instant::now(), SystemTime::now());
        ensure!(!remaining.is_zero(), "expired lease");
        // NAT-PMP reports only the port. The caller pairs it with the address STUN saw.
        let (protocol, ip) = match session.mapping_type() {
            PortMappingType::Pcp { external_ip, .. } => (Protocol::Pcp, external_ip),
            PortMappingType::NatPmp => (Protocol::NatPmp, IpAddr::V4(Ipv4Addr::UNSPECIFIED)),
        };
        Ok(Self {
            mapping: Mapping {
                protocol,
                external: SocketAddr::new(ip, session.external_port().get()),
            },
            lifetime,
            route,
            session: Some(session),
        })
    }
}

async fn map_upnp(gateway_ip: Ipv4Addr, local_ip: Ipv4Addr, port: u16) -> Result<Mapping> {
    use igd_next::{aio::tokio::search_gateway, PortMappingProtocol, SearchOptions};
    let mut options = SearchOptions::default();
    options.timeout = Some(Duration::from_secs(3));
    options.single_search_timeout = Some(Duration::from_secs(1));
    options.allowed_gateway_ips = vec![IpAddr::V4(gateway_ip)];
    let gateway = search_gateway(options).await?;
    let local = SocketAddr::V4(SocketAddrV4::new(local_ip, port));
    let lease = LEASE.as_secs() as u32;
    // Same port outside when free, otherwise whatever the router picks.
    let external_port = match gateway.add_port(PortMappingProtocol::UDP, port, local, lease, DESCRIPTION).await {
        Ok(()) => port,
        Err(_) => gateway.add_any_port(PortMappingProtocol::UDP, local, lease, DESCRIPTION).await?,
    };
    let external_ip = gateway.get_external_ip().await?;
    Ok(Mapping {
        protocol: Protocol::Upnp,
        external: SocketAddr::new(external_ip, external_port),
    })
}

async fn map_pcp_or_natpmp(gateway_ip: Ipv4Addr, local_ip: Ipv4Addr, port: u16) -> Result<PortMapping> {
    use crab_nat::{InternetProtocol, PortMappingOptions, TimeoutConfig};
    let internal = NonZeroU16::new(port).context("port 0 cannot be mapped")?;
    let options = PortMappingOptions {
        external_port: Some(internal),
        lifetime_seconds: Some(LEASE.as_secs() as u32),
        timeout_config: Some(TimeoutConfig {
            initial_timeout: Duration::from_millis(250),
            max_retries: 2,
            max_retry_timeout: Some(Duration::from_secs(1)),
        }),
    };
    PortMapping::new(gateway_ip.into(), IpAddr::V4(local_ip), InternetProtocol::Udp, internal, options)
        .await
        .map_err(|e| anyhow!("{e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renewal_and_expiration_follow_the_grant_even_across_sleep() {
        let now = Instant::now();
        let requested = SystemTime::now();
        for seconds in [600, 3600] {
            let granted = Duration::from_secs(seconds);
            let lease = Lifetime {
                granted,
                expires: now + granted,
                requested,
            };
            assert_eq!(lease.delay(true, now, requested), granted / 2);
            // A failed renewal leaves only the second half of the original grant.
            assert_eq!(lease.delay(false, now + granted / 2, requested), granted / 2);
            assert!(lease.delay(false, now + granted, requested).is_zero());
            let resumed = requested + granted + Duration::from_secs(1);
            assert!(lease.delay(false, now, resumed).is_zero());
        }
    }
}
