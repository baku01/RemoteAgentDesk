//! What the operating system has to allow for the app to work, asked for at startup.
//!
//! - macOS: the Local Network permission (LAN discovery, direct LAN sessions) and access to
//!   Desktop, Documents and Downloads, which Claude works in on the host. macOS only shows its
//!   prompts when the app first uses these, so `request_at_startup` uses each once. An app run
//!   straight from Downloads is "translocated" (a read-only copy at a random path), which
//!   breaks the permissions and the updater.
//!   Screen control also needs Accessibility (read windows, mouse and keyboard) and Screen
//!   Recording; those are only checked here, and asked for from the card's button. A
//!   connection can be accepted without them: everything but the screen works.
//! - Windows: an inbound firewall rule, so LAN discovery and direct connections reach the app.
//!   Windows asks on its own the first time the app listens. The rule can also be added with an
//!   administrator (UAC) prompt; if dismissing the first question left rules that block all UDP
//!   to this program, the same prompt removes those. A block from a policy, or limited to some
//!   addresses, services, interfaces or ports, is only reported.

/// Something the user has to allow, and how.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issue {
    pub title: String,
    pub detail: String,
    pub action: Option<Action>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Opens a page of the system settings.
    OpenSettings(&'static str),
    /// Adds the Windows firewall rule (asks for administrator rights).
    AllowFirewall,
    /// The same, then removes the local rules that block all UDP to this program.
    UnblockFirewall,
    /// macOS: shows the Accessibility and Screen Recording prompts, which also list the app in
    /// those settings pages.
    AllowScreenControl,
}

impl Action {
    pub fn label(self) -> &'static str {
        match self {
            Action::OpenSettings(_) => "Abrir Ajustes",
            Action::AllowFirewall => "Permitir no firewall",
            Action::UnblockFirewall => "Remover bloqueio e permitir",
            Action::AllowScreenControl => "Permitir",
        }
    }
}

#[cfg(target_os = "macos")]
const LOCAL_NETWORK_SETTINGS: &str = "x-apple.systempreferences:com.apple.preference.security?Privacy_LocalNetwork";
#[cfg(target_os = "macos")]
const FILES_SETTINGS: &str = "x-apple.systempreferences:com.apple.preference.security?Privacy_FilesAndFolders";

/// Uses each protected resource once, so the system asks now rather than in the middle of a
/// session, and returns what is still missing. Blocking (prompts wait for the user): call it
/// off the UI thread.
pub fn request_at_startup() -> Vec<Issue> {
    #[cfg(target_os = "macos")]
    {
        macos::request()
    }
    #[cfg(windows)]
    {
        windows::check()
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        Vec::new()
    }
}

/// Carries out an issue's action.
pub fn run(action: Action) -> std::io::Result<()> {
    match action {
        Action::OpenSettings(url) => open_url(url),
        Action::AllowScreenControl => {
            #[cfg(target_os = "macos")]
            {
                macos::request_screen_control()
            }
            #[cfg(not(target_os = "macos"))]
            {
                Ok(())
            }
        }
        Action::AllowFirewall | Action::UnblockFirewall => {
            #[cfg(windows)]
            {
                windows::allow_firewall(action == Action::UnblockFirewall)
            }
            #[cfg(not(windows))]
            {
                Ok(())
            }
        }
    }
}

/// Whether the app may read other apps' windows and send mouse and keyboard input. Only
/// macOS asks; elsewhere this is always allowed.
pub fn accessibility_allowed() -> bool {
    #[cfg(target_os = "macos")]
    {
        macos::accessibility_allowed()
    }
    #[cfg(not(target_os = "macos"))]
    {
        true
    }
}

/// Whether screenshots show the other apps' windows (macOS Screen Recording). Always true elsewhere.
pub fn screen_recording_allowed() -> bool {
    #[cfg(target_os = "macos")]
    {
        macos::screen_recording_allowed()
    }
    #[cfg(not(target_os = "macos"))]
    {
        true
    }
}

fn open_url(url: &str) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    let mut command = std::process::Command::new("open");
    #[cfg(windows)]
    let mut command = {
        let mut c = std::process::Command::new("explorer");
        std::os::windows::process::CommandExt::creation_flags(&mut c, 0x0800_0000); // CREATE_NO_WINDOW
        c
    };
    #[cfg(not(any(target_os = "macos", windows)))]
    let mut command = std::process::Command::new("xdg-open");
    command.arg(url).spawn().map(|_| ())
}

#[cfg(any(windows, test))]
/// From best to worst: the worst network and port decide.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Firewall {
    Allowed,
    Missing,
    Unknown,
    /// Only by local rules for this program, which we can remove.
    BlockedLocally,
    Blocked,
}

#[cfg(any(windows, test))]
fn field<'a>(line: &'a str, prefix: &str) -> Option<&'a str> {
    line.split('|').find_map(|f| f.strip_prefix(prefix))
}

#[cfg(any(windows, test))]
fn covers_port(ports: &str, port: u16) -> Option<bool> {
    let mut result = Some(false);
    for item in ports.split(',').map(str::trim) {
        if item == "Any" || item == "*" {
            return Some(true);
        }
        let (low, high) = item.split_once('-').unwrap_or((item, item));
        match (low.parse::<u16>(), high.parse::<u16>()) {
            (Ok(a), Ok(b)) if (a..=b).contains(&port) => return Some(true),
            (Ok(_), Ok(_)) => {}
            _ => result = None,
        }
    }
    result
}

/// The ActiveStore query emits one network per interface and registry-style fields for rules.
/// A restricted address or interface type cannot prove that arbitrary peers can reach us.
#[cfg(any(windows, test))]
fn inbound_on(snapshot: &str, network: &str, exe: &str, port: u16) -> Firewall {
    let Some(profile) = field(network, "Network=") else {
        return Firewall::Unknown;
    };
    let mut allowed = match field(network, "Mode=") {
        Some("Off") => return Firewall::Allowed,
        Some("BlockAll") => return Firewall::Blocked,
        Some("Allow") => true,
        Some("Block") => false,
        _ => return Firewall::Unknown,
    };
    let mut scoped_allow = false;
    let mut scoped_block = false;
    let mut local_block = false;
    let plain = |s: &str| -> String { s.chars().map(|c| if c.is_ascii() { c.to_ascii_lowercase() } else { '?' }).collect() };
    let exe = plain(exe);
    for rule in snapshot.lines() {
        let ours = field(rule, "App=").is_some_and(|app| app == "Any" || plain(app) == exe);
        let udp = matches!(field(rule, "Protocol="), None | Some("17" | "UDP" | "Any"));
        if !ours || !udp || field(rule, "Dir=") != Some("In") || field(rule, "Active=") != Some("TRUE") {
            continue;
        }
        if field(rule, "Index=").is_some_and(|index| Some(index) != field(network, "Index=")) {
            continue;
        }
        let profiles = field(rule, "Profile=").unwrap_or("Any");
        if !profiles.split(',').map(str::trim).any(|p| p == "Any" || p == profile) {
            continue;
        }
        let applies = covers_port(field(rule, "LPort=").unwrap_or("Any"), port);
        if applies == Some(false) {
            continue;
        }
        let scoped = applies.is_none() || field(rule, "Scoped=") == Some("True");
        match field(rule, "Action=") {
            Some("Allow") if scoped => scoped_allow = true,
            Some("Allow") => allowed = true,
            Some("Block") if scoped => scoped_block = true,
            Some("Block") if field(rule, "Own=") == Some("True") => local_block = true,
            Some("Block") => return Firewall::Blocked,
            _ => return Firewall::Unknown,
        }
    }
    if local_block {
        return Firewall::BlockedLocally;
    }
    match (allowed, scoped_allow, scoped_block) {
        (true, _, true) | (false, true, _) => Firewall::Unknown,
        (true, _, _) => Firewall::Allowed,
        _ if field(network, "Local=") == Some("False") => Firewall::Blocked,
        _ => Firewall::Missing,
    }
}

#[cfg(any(windows, test))]
fn firewall_state(snapshot: &str, exe: &str, ports: &[u16]) -> Firewall {
    snapshot
        .lines()
        .filter(|line| line.starts_with("Network="))
        .flat_map(|network| ports.iter().map(move |&port| inbound_on(snapshot, network, exe, port)))
        .max()
        .unwrap_or(Firewall::Unknown)
}

/// How the elevated script (`UNBLOCK`) ends when no rule is its to remove.
#[cfg(any(windows, test))]
const NOTHING_TO_UNBLOCK: i32 = 3;

#[cfg(any(windows, test))]
fn firewall_result(code: Option<i32>) -> std::io::Result<()> {
    match code {
        Some(0) => Ok(()),
        Some(1223) => Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "O pedido de permissão de administrador foi cancelado.",
        )),
        Some(NOTHING_TO_UNBLOCK) => Err(std::io::Error::other(
            "Nenhuma regra que bloqueia este aplicativo pôde ser removida, e nada foi alterado. \
             Verifique as regras de entrada no Firewall do Windows.",
        )),
        Some(-1) | None => Err(std::io::Error::other("Falha ao iniciar a configuração como administrador.")),
        Some(n) => Err(std::io::Error::other(format!("Falha ao aplicar a regra de firewall (código {n})."))),
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::*;

    pub fn request() -> Vec<Issue> {
        let mut issues = Vec::new();
        if let Some(issue) = translocated() {
            issues.push(issue);
        }
        if local_network_denied() {
            issues.push(Issue {
                title: "Rede local bloqueada pelo macOS".into(),
                detail: "Sem ela, computadores na mesma rede não se encontram. Ative o RemoteAgentDesk em \
                         Privacidade e Segurança → Rede Local."
                    .into(),
                action: Some(Action::OpenSettings(LOCAL_NETWORK_SETTINGS)),
            });
        }
        let denied: Vec<&str> = folders()
            .into_iter()
            .filter(|(_, path)| {
                // Reading the folder is what makes macOS ask; denied stays an error afterwards.
                std::fs::read_dir(path).is_err_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied)
            })
            .map(|(name, _)| name)
            .collect();
        if !denied.is_empty() {
            issues.push(Issue {
                title: format!("Sem acesso a: {}", denied.join(", ")),
                detail: "O Claude não vai conseguir ler nem editar arquivos nessas pastas quando alguém acessar \
                         este computador. Ative o RemoteAgentDesk em Privacidade e Segurança → Arquivos e Pastas."
                    .into(),
                action: Some(Action::OpenSettings(FILES_SETTINGS)),
            });
        }
        let missing: Vec<&str> = [
            (!accessibility_allowed()).then_some("Acessibilidade"),
            (!screen_recording_allowed()).then_some("Gravação de Tela"),
        ]
        .into_iter()
        .flatten()
        .collect();
        if !missing.is_empty() {
            issues.push(Issue {
                title: format!("Controle da tela: falta {}", missing.join(" e ")),
                detail: "Você pode aceitar conexões assim mesmo, mas o macOS só deixa ver a tela e usar o mouse e o teclado \
                         deste Mac com essa permissão. Se já aparece ativado em Privacidade e Segurança, é de uma versão \
                         anterior do app: clique em Permitir, ative de novo e reabra o app."
                    .into(),
                action: Some(Action::AllowScreenControl),
            });
        }
        issues
    }

    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        fn AXIsProcessTrusted() -> bool;
        fn AXIsProcessTrustedWithOptions(options: core_foundation::dictionary::CFDictionaryRef) -> bool;
        static kAXTrustedCheckOptionPrompt: core_foundation::string::CFStringRef;
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGPreflightScreenCaptureAccess() -> bool;
        fn CGRequestScreenCaptureAccess() -> bool;
    }

    pub fn accessibility_allowed() -> bool {
        unsafe { AXIsProcessTrusted() }
    }

    pub fn screen_recording_allowed() -> bool {
        unsafe { CGPreflightScreenCaptureAccess() }
    }

    /// Match the original CFBundleIdentifier so tccutil addresses existing permissions.
    const BUNDLE_ID: &str = "dev.remoteclaudedesk.app";

    /// macOS shows each prompt (and lists the app in Settings) only when asked this way.
    ///
    /// A permission given to a build with another signature (every ad-hoc build is one) still
    /// shows as on in Settings but no longer applies, and macOS neither asks again nor lets the
    /// app in. So a missing permission is first reset: the stale entry goes away and the
    /// prompt lists this build.
    pub fn request_screen_control() -> std::io::Result<()> {
        use core_foundation::base::TCFType as _;
        use core_foundation::boolean::CFBoolean;
        use core_foundation::dictionary::CFDictionary;
        use core_foundation::string::CFString;

        if !accessibility_allowed() {
            reset("Accessibility");
            let key = unsafe { CFString::wrap_under_get_rule(kAXTrustedCheckOptionPrompt) };
            let options = CFDictionary::from_CFType_pairs(&[(key, CFBoolean::true_value())]);
            unsafe { AXIsProcessTrustedWithOptions(options.as_concrete_TypeRef()) };
        }
        if !screen_recording_allowed() {
            reset("ScreenCapture");
            unsafe { CGRequestScreenCaptureAccess() };
        }
        Ok(())
    }

    /// Forgets this app's answer for one privacy `service`. Best effort: without an entry,
    /// or if `tccutil` fails, the prompt below still runs.
    fn reset(service: &str) {
        let _ = std::process::Command::new("tccutil").args(["reset", service, BUNDLE_ID]).output();
    }

    fn folders() -> Vec<(&'static str, std::path::PathBuf)> {
        let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from) else {
            return Vec::new();
        };
        vec![
            ("Mesa", home.join("Desktop")),
            ("Documentos", home.join("Documents")),
            ("Transferências", home.join("Downloads")),
        ]
    }

    /// One datagram to the router: the first time, this is what shows macOS's Local Network
    /// prompt; once denied, it fails with "no route to host" (os error 65).
    fn local_network_denied() -> bool {
        let Ok(gateway) = netdev::get_default_gateway() else { return false };
        let Some(ip) = gateway.ipv4.first() else { return false };
        let Ok(socket) = std::net::UdpSocket::bind((std::net::Ipv4Addr::UNSPECIFIED, 0)) else {
            return false;
        };
        // Port 9 is "discard": nothing answers, nothing breaks.
        socket.send_to(b"rcd", (*ip, 9)).is_err_and(|e| e.raw_os_error() == Some(65))
    }

    fn translocated() -> Option<Issue> {
        let exe = std::env::current_exe().ok()?;
        exe.to_string_lossy().contains("/AppTranslocation/").then(|| Issue {
            title: "O app está rodando direto da pasta Transferências".into(),
            detail: "Assim o macOS o executa numa cópia temporária, que perde as permissões e não se atualiza. \
                     Arraste o RemoteAgentDesk para a pasta Aplicativos e abra de lá."
                .into(),
            action: None,
        })
    }
}

#[cfg(windows)]
pub(crate) fn host_ports(session: u16, discovery: Option<u16>) {
    let mut ports = windows::PORTS.lock().unwrap();
    *ports = std::iter::once(session).chain(discovery).collect();
}

#[cfg(windows)]
mod windows {
    use std::ffi::{OsStr, OsString};
    use std::os::windows::process::CommandExt as _;
    use std::process::Command;

    use super::*;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    pub(super) static PORTS: std::sync::Mutex<Vec<u16>> = std::sync::Mutex::new(Vec::new());

    // Use ActiveStore so that group policy and local rules are evaluated together. Only
    // ASCII fields cross the console; PowerShell compares the Unicode paths and aliases. A rule may
    // name the program with variables (%ProgramFiles%). `Own` is what `UNBLOCK` removes, unless `Scoped`:
    // a block of some local ports is not, but still counts as a block if it covers ours.
    const QUERY: &str = r"
$ErrorActionPreference = 'Stop'
$networks = @(Get-NetConnectionProfile)
$profiles = Get-NetFirewallProfile -PolicyStore ActiveStore
$noLocalRules = @()
foreach ($net in $networks) {
    $name = [string]$net.NetworkCategory
    if ($name -eq 'DomainAuthenticated') { $name = 'Domain' }
    $profile = $profiles | Where-Object Name -eq $name
    if (!$profile) { exit 1 }
    $mode = 'Block'
    if ($profile.Enabled -eq 'False' -or $profile.DisabledInterfaceAliases -contains $net.InterfaceAlias) { $mode = 'Off' }
    elseif ($profile.AllowInboundRules -eq 'False') { $mode = 'BlockAll' }
    elseif ($profile.DefaultInboundAction -eq 'Allow') { $mode = 'Allow' }
    if ($profile.AllowLocalFirewallRules -eq 'False') { $noLocalRules += $net.InterfaceIndex }
    'Network={0}|Index={1}|Mode={2}|Local={3}' -f $name, $net.InterfaceIndex, $mode, $profile.AllowLocalFirewallRules
}
$rules = Get-NetFirewallApplicationFilter -PolicyStore ActiveStore |
    Where-Object { !$_.Package -or $_.Package -eq 'Any' } |
    Where-Object { [Environment]::ExpandEnvironmentVariables([string]$_.Program) -in 'Any',$env:RCD_FIREWALL_EXE } |
    Get-NetFirewallRule -PolicyStore ActiveStore |
    Where-Object { $_.Enabled -eq 'True' -and $_.Direction -eq 'Inbound' }
foreach ($rule in $rules) {
    $ports = $rule | Get-NetFirewallPortFilter
    if (!$ports) { exit 1 }
    if ($ports.Protocol -notin 'Any','UDP','17') { continue }
    $service = $rule | Get-NetFirewallServiceFilter
    if (!$service) { exit 1 }
    if ($service.Service -ne 'Any') { continue }
    $app = $rule | Get-NetFirewallApplicationFilter
    if (!$app) { exit 1 }
    $program = [Environment]::ExpandEnvironmentVariables([string]$app.Program)
    $address = $rule | Get-NetFirewallAddressFilter
    $aliases = ($rule | Get-NetFirewallInterfaceFilter).InterfaceAlias
    $type = ($rule | Get-NetFirewallInterfaceTypeFilter).InterfaceType
    if (!$address -or $null -eq $aliases -or $null -eq $type) { exit 1 }
    $scoped = (($address.LocalAddress -join ',') -ne 'Any' -or ($address.RemoteAddress -join ',') -ne 'Any' -or
               ($ports.RemotePort -join ',') -ne 'Any' -or ($type -join ',') -ne 'Any')
    $own = $rule.PolicyStoreSourceType -eq 'Local' -and $program -eq $env:RCD_FIREWALL_EXE -and
           $aliases -contains 'Any' -and ($ports.LocalPort -join ',') -eq 'Any'
    foreach ($net in $networks) {
        if ($aliases -notcontains 'Any' -and $aliases -notcontains $net.InterfaceAlias) { continue }
        if ($noLocalRules -contains $net.InterfaceIndex -and $rule.PolicyStoreSourceType -eq 'Local') { continue }
        $line = 'App=Current|Dir=In|Active=TRUE|Action={0}|Profile={1}|Index={2}|LPort={3}|Scoped={4}|Own={5}'
        $line -f $rule.Action, $rule.Profile, $net.InterfaceIndex, ($ports.LocalPort -join ','), $scoped, $own
    }
}
";

    fn powershell(script: &str) -> std::io::Result<Command> {
        let mut command = Command::new("powershell");
        command
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .env("RCD_FIREWALL_EXE", std::env::current_exe()?)
            .creation_flags(CREATE_NO_WINDOW);
        Ok(command)
    }

    pub fn check() -> Vec<Issue> {
        let ports = PORTS.lock().unwrap().clone();
        let state = powershell(QUERY)
            .and_then(|mut command| command.output())
            .ok()
            .filter(|out| out.status.success())
            .map(|out| firewall_state(&String::from_utf8_lossy(&out.stdout), "Current", &ports))
            .unwrap_or(Firewall::Unknown);
        let issue = match state {
            Firewall::Allowed => return Vec::new(),
            Firewall::Missing => Issue {
                title: "O firewall do Windows pode bloquear conexões".into(),
                detail: "Falta permissão para receber UDP em pelo menos uma rede em uso. Ao confirmar como administrador, \
                         você permitirá a entrada de UDP para este aplicativo em todas as redes, inclusive públicas."
                    .into(),
                action: Some(Action::AllowFirewall),
            },
            Firewall::BlockedLocally => Issue {
                title: "Uma regra do firewall do Windows bloqueia este aplicativo".into(),
                detail: "O Windows cria essa regra quando o aviso dele é cancelado. Ao confirmar como administrador, você \
                         permitirá a entrada de UDP para este aplicativo em todas as redes, inclusive públicas, e removerá \
                         as regras locais que bloqueiam toda a entrada de UDP deste aplicativo. Bloqueios restritos (por \
                         endereço, serviço, interface ou porta) e as outras regras não mudam."
                    .into(),
                action: Some(Action::UnblockFirewall),
            },
            Firewall::Blocked => Issue {
                title: "O firewall do Windows restringe a entrada de UDP".into(),
                detail: "Verifique as regras de bloqueio do RemoteAgentDesk e a política da rede em uso. \
                         Uma nova permissão não substitui um bloqueio explícito."
                    .into(),
                action: None,
            },
            Firewall::Unknown => Issue {
                title: "Não foi possível confirmar a permissão no firewall do Windows".into(),
                detail: "Verifique as regras de entrada UDP para o RemoteAgentDesk nas redes em uso e tente de novo.".into(),
                action: None,
            },
        };
        vec![issue]
    }

    // Starting directly preserves the Win32 cancellation code even when PowerShell wraps
    // the exception. No command interpreter expands the executable path.
    const ELEVATE: &str = r"
$ErrorActionPreference = 'Stop'
try {
    $start = [System.Diagnostics.ProcessStartInfo]::new()
    $start.FileName = Join-Path $env:SystemRoot $env:RCD_ELEVATE_PROGRAM
    $start.UseShellExecute = $true
    $start.WindowStyle = 'Hidden'
    $start.Arguments = $env:RCD_ELEVATE_ARGUMENTS
    $start.Verb = 'RunAs'
    $process = [System.Diagnostics.Process]::Start($start)
    if (!$process) { exit -1 }
    $process.WaitForExit()
    exit $process.ExitCode
} catch {
    $cause = $_.Exception
    while ($cause) {
        if ($cause.NativeErrorCode -eq 1223 -or $cause.HResult -eq -2147023673) { exit 1223 }
        $cause = $cause.InnerException
    }
    exit -1
}
";

    // Runs elevated, after `$exe = '...';`. It removes only what blocks all UDP now, as `QUERY`
    // sees it, and allows first, so a failure up to there changes nothing; a block limited to some
    // addresses, service, interface or ports stays. Rules go one by one: the cmdlets take an
    // empty selection for every rule there is. The first thing it does, without any cmdlet, is to
    // leave only the system's modules to load. No double quotes, since this is one argument.
    const UNBLOCK: &str = r"
$ErrorActionPreference = 'Stop';
try {
    $env:PSModulePath = $PSHOME + '\Modules';
    $blocks = @();
    foreach ($filter in @(Get-NetFirewallApplicationFilter -PolicyStore PersistentStore)) {
        if ([Environment]::ExpandEnvironmentVariables([string]$filter.Program) -ne $exe) { continue };
        if ($filter.Package -and $filter.Package -ne 'Any') { continue };
        $rule = $filter | Get-NetFirewallRule -PolicyStore PersistentStore;
        if ($rule.Enabled -ne 'True' -or $rule.Direction -ne 'Inbound' -or $rule.Action -ne 'Block') { continue };
        $ports = $rule | Get-NetFirewallPortFilter;
        if (!$ports.Protocol) { exit 1 };
        if ($ports.Protocol -notin 'Any', 'UDP', '17') { continue };
        $service = $rule | Get-NetFirewallServiceFilter;
        $address = $rule | Get-NetFirewallAddressFilter;
        $alias = $rule | Get-NetFirewallInterfaceFilter;
        $type = $rule | Get-NetFirewallInterfaceTypeFilter;
        $all = $true;
        foreach ($limit in $service.Service, $address.LocalAddress, $address.RemoteAddress, $ports.LocalPort,
                 $ports.RemotePort, $alias.InterfaceAlias, $type.InterfaceType) {
            $limit = $limit -join ',';
            if (!$limit) { exit 1 };
            if ($limit -ne 'Any') { $all = $false };
        };
        if ($all) { $blocks += $rule };
    };
    if (!$blocks) { exit 3 };
    $allow = @{ DisplayName = 'RemoteAgentDesk'; Direction = 'Inbound'; Action = 'Allow'; Protocol = 'UDP' };
    $null = New-NetFirewallRule @allow -Profile Any -Program $exe -ErrorAction Stop;
    foreach ($rule in $blocks) { Remove-NetFirewallRule -InputObject $rule -ErrorAction Stop };
    exit 0;
} catch { exit 1 }
";

    fn elevated(script: &str, program: &str, arguments: &OsStr) -> std::io::Result<Option<i32>> {
        let mut command = powershell(script)?;
        command.env("RCD_ELEVATE_PROGRAM", program).env("RCD_ELEVATE_ARGUMENTS", arguments);
        Ok(command.status()?.code())
    }

    fn unblock_script(exe: &str) -> String {
        let mut quoted = String::new();
        for c in exe.chars() {
            // PowerShell also ends a string at a typographic quote. Doubled, each is itself.
            if matches!(c, '\'' | '\u{2018}'..='\u{201b}') {
                quoted.push(c);
            }
            quoted.push(c);
        }
        let lines: Vec<&str> = UNBLOCK.trim().lines().map(str::trim).collect();
        format!("$exe = '{quoted}'; {}", lines.join(" "))
    }

    pub fn allow_firewall(unblock: bool) -> std::io::Result<()> {
        let exe = std::env::current_exe()?;
        let code = if unblock {
            let script = unblock_script(&exe.to_string_lossy());
            let arguments = format!("-NoProfile -NonInteractive -Command \"{script}\"");
            elevated(ELEVATE, r"System32\WindowsPowerShell\v1.0\powershell.exe", arguments.as_ref())
        } else {
            let mut arguments = OsString::from(
                "advfirewall firewall add rule name=RemoteAgentDesk dir=in action=allow enable=yes profile=any protocol=UDP program=\"",
            );
            arguments.push(&exe);
            arguments.push("\"");
            elevated(ELEVATE, r"System32\netsh.exe", &arguments)
        };
        firewall_result(code?)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn powershell_propagates_the_child_exit_code_without_elevation() {
            let script = ELEVATE.replace("$start.Verb = 'RunAs'", "");
            assert!(!script.contains("RunAs"));
            let code = elevated(&script, r"System32\cmd.exe", "/d /c exit 7".as_ref());
            assert_eq!(code.unwrap(), Some(7));
        }

        const EXE: &str = r"C:\João’s 'app'\RemoteAgentDesk.exe";

        // Stand-ins for the firewall cmdlets, which PowerShell finds first. A rule and its filters
        // are one object, so each filter only passes it on.
        const CMDLETS: &str = r"
function rule($Program, $Name, $Changes = @{}) {
    $rule = @{
        Program = $Program; Package = $null; Name = $Name; Enabled = 'True'; Direction = 'Inbound'; Action = 'Block'
        Profile = 'Any'; PolicyStoreSourceType = 'Local'; Protocol = 'UDP'; LocalPort = 'Any'; RemotePort = 'Any'
        LocalAddress = 'Any'; RemoteAddress = 'Any'; Service = 'Any'; InterfaceAlias = 'Any'; InterfaceType = 'Any'
    }
    foreach ($key in $Changes.Keys) { $rule[$key] = $Changes[$key] }
    [pscustomobject]$rule
}
function rules {
    $app = $env:RCD_FIREWALL_EXE
    if ($env:RCD_TEST_CASE -ne 'limited') {
        rule $app udp
        rule $app.ToUpper() number @{ Protocol = '17' }
        rule $app any @{ Protocol = 'Any' }
        rule '%RCD_TEST_DIR%\RemoteAgentDesk.exe' variable
    }
    rule $app service @{ Service = 'Dnscache' }
    rule $app local @{ LocalAddress = '10.0.0.1' }
    rule $app remote @{ RemoteAddress = '10.0.5.0/24', '10.0.6.0/24' }
    rule $app port @{ RemotePort = '53' }
    rule $app listen @{ LocalPort = '47800', '5000' }
    rule $app alias @{ InterfaceAlias = 'Ethernet' }
    rule $app type @{ InterfaceType = 'Wireless' }
    rule $app package @{ Package = 'S-1-15-2-1' }
    rule $app tcp @{ Protocol = 'TCP' }
    rule $app disabled @{ Enabled = 'False' }
    rule $app out @{ Direction = 'Outbound' }
    rule $app allowed @{ Action = 'Allow' }
    rule C:\other.exe other
    rule Any everyone
    if ($env:RCD_TEST_CASE -eq 'protocol') { rule $app unreadable @{ Protocol = $null } }
    if ($env:RCD_TEST_CASE -eq 'scope') { rule $app unreadable @{ RemoteAddress = $null } }
}
function Get-NetFirewallApplicationFilter { process { if ($_) { $_ } else { rules } } }
function Get-NetFirewallRule { process { $_ } }
function Get-NetFirewallPortFilter { process { $_ } }
function Get-NetFirewallServiceFilter { process { $_ } }
function Get-NetFirewallAddressFilter { process { $_ } }
function Get-NetFirewallInterfaceFilter { process { $_ } }
function Get-NetFirewallInterfaceTypeFilter { process { $_ } }
function Get-NetConnectionProfile {
    [pscustomobject]@{ NetworkCategory = 'Private'; InterfaceAlias = 'Ethernet'; InterfaceIndex = 1 }
}
function Get-NetFirewallProfile {
    [pscustomobject]@{ Name = 'Private'; Enabled = 'True'; DefaultInboundAction = 'Block' }
}
function New-NetFirewallRule($Program, $Action) {
    if ($env:RCD_TEST_CASE -eq 'new') { throw 'refused' }
    [Console]::WriteLine('new ' + ($Program -eq $env:RCD_FIREWALL_EXE) + ' ' + $Action)
}
function Remove-NetFirewallRule($InputObject) { [Console]::WriteLine('remove ' + $InputObject.Name) }
";

        fn with_stand_ins(script: &str, case: &str) -> (Option<i32>, String) {
            let script = format!("{CMDLETS}{script}");
            assert!(!script.contains('"'));
            let mut command = powershell(&script).unwrap();
            command.env("RCD_FIREWALL_EXE", EXE).env("RCD_TEST_CASE", case);
            let out = command.env("RCD_TEST_DIR", r"C:\João’s 'app'").output().unwrap();
            (out.status.code(), String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n"))
        }

        #[test]
        fn unblocking_allows_first_and_removes_only_what_blocks_all_udp_to_this_program() {
            let done = "new True Allow\nremove udp\nremove number\nremove any\nremove variable\n";
            let cases = [
                ("", 0, done),
                ("new", 1, ""),
                ("protocol", 1, ""),
                ("scope", 1, ""),
                ("limited", NOTHING_TO_UNBLOCK, ""),
            ];
            for (case, code, expected) in cases {
                let result = with_stand_ins(&unblock_script(EXE), case);
                assert_eq!(result, (Some(code), expected.into()), "{case}");
            }
            // Until this assignment, a cmdlet could load a module from the user's folder.
            let start = r"$exe = 'x'; $ErrorActionPreference = 'Stop'; try { $env:PSModulePath = $PSHOME + '\Modules';";
            assert!(unblock_script("x").starts_with(start));
            // ShellExecute may cut longer arguments.
            assert!(unblock_script(&"x".repeat(260)).len() < 2000);
        }

        /// The button shows up only for blocks that `UNBLOCK` removes.
        #[test]
        fn the_query_calls_its_own_exactly_what_unblocking_removes() {
            for (case, expected) in [("", 4), ("limited", 0)] {
                let (code, snapshot) = with_stand_ins(QUERY, case);
                assert_eq!(code, Some(0), "{snapshot}");
                let ours = |line: &&str| line.contains("Action=Block|") && line.ends_with("Scoped=False|Own=True");
                assert_eq!(snapshot.lines().filter(ours).count(), expected, "{snapshot}");
                // Not ours to remove, a block of some local ports still blocks the app on them.
                let listen = |line: &&str| line.starts_with("Network=") || line.contains("|LPort=47800,5000|");
                let lines = snapshot.lines().filter(listen).collect::<Vec<_>>().join("\n");
                assert_eq!(firewall_state(&lines, "Current", &[47800]), Firewall::Blocked, "{lines}");
                assert_eq!(firewall_state(&lines, "Current", &[47801]), Firewall::Missing, "{lines}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn firewall_allows(rules: &str, exe: &str) -> bool {
        let snapshot = format!("Network=Private|Mode=Block\n{rules}");
        firewall_state(&snapshot, exe, &[47800, 47801]) == Firewall::Allowed
    }

    #[test]
    fn both_udp_ports_must_be_allowed_on_each_active_interface() {
        let private = "Network=Private|Index=1|Mode=Block\n";
        let public = "Network=Public|Index=2|Mode=Block\n";
        let allow = "App=Current|Dir=In|Active=TRUE|Action=Allow|Profile=Private|LPort=51000\n";
        let discovery = allow.replace("51000", "47801");
        let all = allow.replace("Private", "Any").replace("51000", "47801,50000-52000");
        let blocked = all.replace("Any", "Public").replace("Allow", "Block");
        let state = |snapshot: String| firewall_state(&snapshot, "Current", &[51000, 47801]);
        assert_eq!(state(format!("{private}{allow}")), Firewall::Missing);
        assert_eq!(state(format!("{private}{discovery}")), Firewall::Missing);
        assert_eq!(state(format!("{private}{allow}{discovery}{blocked}")), Firewall::Allowed);
        assert_eq!(state(format!("{public}{allow}{discovery}")), Firewall::Missing);
        assert_eq!(state(format!("{private}{public}{all}")), Firewall::Allowed);
        assert_eq!(state(format!("{private}{public}{all}{blocked}")), Firewall::Blocked);
        // Ours to remove, unless something else blocks too.
        let own = format!("Own=True|{blocked}");
        assert_eq!(state(format!("{private}{public}{all}{own}")), Firewall::BlockedLocally);
        assert_eq!(state(format!("{private}{public}{own}")), Firewall::BlockedLocally);
        assert_eq!(state(format!("{private}{public}{all}{own}{blocked}")), Firewall::Blocked);
        assert_eq!(state(format!("{private}{all}{own}")), Firewall::Allowed);
        assert_eq!(
            state(format!("{private}Network=Public|Mode=BlockAll\n{all}{own}")),
            Firewall::Blocked
        );
        assert_eq!(state(format!("{private}{public}Index=1|{all}")), Firewall::Missing);
        assert_eq!(state(format!("{private}Scoped=True|{all}")), Firewall::Unknown);
        assert_eq!(state(String::new()), Firewall::Unknown);
        assert_eq!(state("Network=Domain|Mode=Allow".into()), Firewall::Allowed);
        assert_eq!(state("Network=Private|Mode=Block|Local=False".into()), Firewall::Blocked);
        assert_eq!(state(format!("Network=Public|Mode=BlockAll\n{all}")), Firewall::Blocked);
    }

    #[test]
    fn firewall_action_distinguishes_elevation_and_application_errors() {
        assert!(firewall_result(Some(0)).is_ok());
        let cancelled = firewall_result(Some(1223)).unwrap_err();
        assert_eq!(cancelled.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(cancelled.to_string().contains("cancelado"));
        assert!(firewall_result(Some(7)).unwrap_err().to_string().contains("código 7"));
        let nothing = firewall_result(Some(NOTHING_TO_UNBLOCK)).unwrap_err();
        assert!(nothing.to_string().contains("nada foi alterado"));
        assert!(firewall_result(Some(-1)).is_err());
        assert!(firewall_result(None).is_err());
    }

    #[test]
    fn firewall_rules_from_the_registry() {
        let exe = r"C:\Apps\RemoteAgentDesk.exe";
        let rule = |action: &str, protocol: &str, app: &str| {
            format!("    {{1}}    REG_SZ    v2.31|Action={action}|Active=TRUE|Dir=In|{protocol}App={app}|Name=RemoteAgentDesk|\r\n")
        };
        let allow = rule("Allow", "Protocol=17|", r"c:\apps\remoteagentdesk.exe");
        assert!(firewall_allows(&allow, exe));
        // In-place updates keep the old path. A new installation has its own rules.
        let old_rule = r"v2.31|Action=Allow|Active=TRUE|Dir=In|App=C:\Apps\RemoteClaudeDesk.exe|Name=RemoteClaudeDesk|";
        assert!(firewall_allows(old_rule, r"C:\Apps\RemoteClaudeDesk.exe"));
        assert!(!firewall_allows(old_rule, exe));
        assert!(firewall_allows(&rule("Allow", "", exe), exe), "no protocol means any");
        assert!(!firewall_allows(&rule("Allow", "Protocol=6|", exe), exe), "TCP only");
        assert!(!firewall_allows(&rule("Allow", "Protocol=17|", r"C:\other.exe"), exe));
        assert!(!firewall_allows("", exe));
        // What Windows leaves behind when its prompt is cancelled.
        let block = rule("Block", "Protocol=17|", exe);
        assert!(!firewall_allows(&block, exe));
        assert!(!firewall_allows(&format!("{allow}{block}"), exe), "blocking wins");
        assert!(firewall_allows(
            &allow.replace("apps", "jo\u{fffd}o"),
            r"C:\João\RemoteAgentDesk.exe"
        ));
    }
}
