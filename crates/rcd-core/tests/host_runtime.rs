//! Session lifecycle over local QUIC, with a child process that never needs a terminal or a window.

use std::path::Path;
use std::time::Duration;

use rcd_core::access::Access;
use rcd_core::controller::{self, SessionEvent};
use rcd_core::host::{self, ActivityState, HostConfig, HostEvent};
use rcd_core::identity::Identity;
use rcd_core::net::{DhtMode, NetConfig, Node};
use rcd_core::protocol::Op;
use rcd_core::tools;

#[test]
fn marker_child() {
    if std::env::var_os("RCD_MARKER_CHILD").is_none() {
        return;
    }
    std::fs::write("started", std::process::id().to_string()).unwrap();
    for _ in 0..1000 {
        if Path::new("release").exists() {
            std::fs::write("late", "child survived").unwrap();
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn marker_command(background: bool) -> String {
    let exe = std::env::current_exe().unwrap();
    let exe = exe.display().to_string();
    if cfg!(windows) {
        let exe = exe.replace('\'', "''");
        let prefix = "$env:RCD_MARKER_CHILD = '1'";
        if background {
            format!("{prefix}; Start-Process -NoNewWindow -FilePath '{exe}' -ArgumentList '--exact marker_child'")
        } else {
            format!("{prefix}; & '{exe}' --exact marker_child; Write-Output done")
        }
    } else {
        let exe = exe.replace('\'', "'\\''");
        let end = if background { "&" } else { "; echo done" };
        format!("RCD_MARKER_CHILD=1 '{exe}' --exact marker_child {end}")
    }
}

async fn wait_for(path: &Path) {
    tokio::time::timeout(Duration::from_secs(15), async {
        while !path.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("never saw {}", path.display()));
}

async fn check_stopped(root: &Path) {
    assert!(root.join("started").exists());
    std::fs::write(root.join("release"), "").unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!root.join("late").exists());
}

#[tokio::test]
async fn timeout_stops_children_but_normal_exit_leaves_them_alive() {
    let dir = tempfile::tempdir().unwrap();
    let result = tools::bash(&marker_command(false), dir.path(), Some(5000), Access::FullAccess).await;
    assert!(!result.ok && result.output.contains("timed out"), "{result:?}");
    assert!(!result.output.contains("was killed"));
    check_stopped(dir.path()).await;

    let dir = tempfile::tempdir().unwrap();
    let result = tools::bash(&marker_command(true), dir.path(), Some(10_000), Access::FullAccess).await;
    assert!(result.ok, "{result:?}");
    wait_for(&dir.path().join("started")).await;
    std::fs::write(dir.path().join("release"), "").unwrap();
    wait_for(&dir.path().join("late")).await;
}

async fn session_lifecycle(end_at_host: bool) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
    let port = socket.local_addr().unwrap().port();
    drop(socket);
    let node = |host| {
        Node::start(
            Identity::generate(),
            NetConfig {
                host,
                discovery_port: Some(port),
                port: 0,
                stun_servers: Vec::new(),
                dht: DhtMode::Off,
                port_mapping: false,
                log: None,
            },
        )
        .unwrap()
    };
    let server = node(true);
    let client = node(false);
    let id = server.identity().id.clone();
    let config = HostConfig {
        name: "host".into(),
        root: root.to_path_buf(),
    };
    let (handle, mut events) = host::start(config, server);
    let approve = async {
        loop {
            if let HostEvent::Incoming(request) = events.recv().await.unwrap() {
                request.accept(true);
                break;
            }
        }
    };
    let (connected, ()) = tokio::join!(controller::connect(&client, &id, |_| {}), approve);
    let (session, info, mut updates) = connected.unwrap();
    assert!(info.screen);
    assert!(session.screen_allowed());
    let clone = session.clone();
    handle.stop_screen();
    assert_eq!(updates.recv().await, Some(SessionEvent::ScreenRevoked));
    assert!(!clone.screen_allowed());
    let read = |if_version| Op::ReadRaw {
        path: "preview.txt".into(),
        if_version,
    };
    let file = root.join("preview.txt");
    std::fs::write(&file, "first\nold").unwrap();
    let first = session.call_with_version(read(None)).await.unwrap();
    assert!(first.outcome.ok);
    assert_eq!(first.outcome.output, "first\nold");
    assert_eq!(first.unchanged, Some(false));
    let version = first.version.unwrap();
    let same = session.call_with_version(read(Some(version.clone()))).await.unwrap();
    assert!(same.outcome.ok && same.outcome.output.is_empty());
    assert_eq!(same.unchanged, Some(true));
    assert_eq!(same.version.as_ref(), Some(&version));
    std::fs::write(&file, "first\nnew").unwrap();
    let changed = session.call_with_version(read(Some(version.clone()))).await.unwrap();
    assert_ne!(changed.version.as_ref(), Some(&version));
    assert_eq!(changed.unchanged, Some(false));
    assert_eq!(changed.outcome.output, "first\nnew");
    std::fs::write(&file, "").unwrap();
    let empty = session.call_with_version(read(changed.version)).await.unwrap();
    assert!(empty.outcome.ok && empty.outcome.output.is_empty());
    assert_eq!(empty.unchanged, Some(false));
    assert!(empty.version.is_some());

    let list = || Op::List { path: ".".into() };
    assert!(session.call(list()).await.unwrap().ok);
    session.set_access(Access::FullAccess);
    let command = || Op::Bash {
        command: marker_command(false),
        timeout_ms: None,
    };

    if !end_at_host {
        let mut call = Box::pin(session.call(command()));
        let started = root.join("started");
        tokio::select! {
            result = &mut call => panic!("early completion: {result:?}"),
            _ = wait_for(&started) => {}
        }
        drop(call);
        loop {
            if let HostEvent::Activity(activity) = events.recv().await.unwrap() {
                if activity.state == ActivityState::Failed {
                    break;
                }
            }
        }
        assert!(clone.call(list()).await.unwrap().ok);
        check_stopped(root).await;
        std::fs::remove_file(root.join("started")).unwrap();
        std::fs::remove_file(root.join("release")).unwrap();
    }

    let mut call = Box::pin(session.call(command()));
    let started = root.join("started");
    tokio::select! {
        result = &mut call => panic!("early completion: {result:?}"),
        _ = wait_for(&started) => {}
    }
    if end_at_host {
        handle.end_session();
    } else {
        clone.close();
    }
    assert!(call.await.is_err());
    assert!(session.call(list()).await.is_err());
    assert!(clone.open_stream().await.is_err());
    while !matches!(events.recv().await.unwrap(), HostEvent::SessionEnded { .. }) {}
    check_stopped(root).await;
}

#[tokio::test]
async fn revocation_cancellation_and_close_with_live_clones() {
    let config = tempfile::tempdir().unwrap();
    std::env::set_var("RCD_CONFIG_DIR", config.path());
    for end_at_host in [true, false] {
        tokio::time::timeout(Duration::from_secs(60), session_lifecycle(end_at_host))
            .await
            .unwrap();
    }
}
