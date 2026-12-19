//! `nexa-agent`: shares this computer's screen with the viewers it lets in (macOS and
//! Windows; what differs between them is in `os` and `real`).

#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
fn main() {
    eprintln!("nexa-agent runs on macOS, Windows, and Linux only");
    std::process::exit(2);
}

#[cfg(target_os = "macos")]
mod mac_view;
#[cfg(target_os = "macos")]
#[path = "os_mac.rs"]
mod os;
#[cfg(windows)]
#[path = "os_windows.rs"]
mod os;
#[cfg(target_os = "linux")]
#[path = "os_linux.rs"]
mod os;
#[cfg(target_os = "macos")]
mod real;
#[cfg(windows)]
#[path = "real_windows.rs"]
mod real;
#[cfg(target_os = "linux")]
#[path = "real_linux.rs"]
mod real;
#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
mod terminal;
#[cfg(windows)]
mod win_view;

#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
fn main() {
    // The fixed password is set and cleared by these, which the app runs; they do not
    // start a host.
    match std::env::args().nth(1).as_deref() {
        Some("set-password") => return finish(set_password()),
        Some("clear-password") => return finish(clear_password()),
        Some("reset-device-id") => return finish(reset_device_id()),
        #[cfg(target_os = "linux")]
        Some("doctor") => return finish(run_linux_doctor()),
        #[cfg(windows)]
        Some("run-in-session") => return finish(run_in_session()),
        // Run by the agent itself: TIS wants a main thread, and the agent's is taken.
        // Prints the input source selected afterwards. (`select-input-source <id>` is
        // what 0.1.41 and 0.1.42 ran.)
        #[cfg(target_os = "macos")]
        Some(cmd @ ("input-source" | "select-input-source")) => {
            use nexa_input::{
                SwitchAction,
                platform::macos::{select_input_source, switch_input_source},
            };
            let arg = std::env::args().nth(2).unwrap_or_default();
            let done = match (cmd, arg.as_str()) {
                ("input-source", "next") => switch_input_source(SwitchAction::Next),
                ("input-source", "ascii") => switch_input_source(SwitchAction::Ascii),
                ("input-source", "japanese") => switch_input_source(SwitchAction::Japanese),
                (_, id) => select_input_source(id).map(|()| id.to_owned()),
            };
            return finish(done.map(|now| println!("{now}")));
        }
        _ => {}
    }
    if let Err(message) = run() {
        eprintln!("nexa-agent: {message}");
        std::process::exit(1);
    }
}

/// `nexa-agent run-in-session [--session <id>] [--console | --log <file>] -- <agent arguments>`:
/// starts this program as SYSTEM in a user's session (the console's by default), to try the
/// host on the secure desktop before the service exists (docs/WINDOWS_SERVICE.md §3, §7).
/// Must itself run as SYSTEM, e.g. from a scheduled task with `/ru SYSTEM`.
#[cfg(windows)]
fn run_in_session() -> Result<(), String> {
    use nexa_user::launch::{Output, active_console_session, launch_in_session, open_append};
    if !nexa_user::is_system() {
        return Err("run-in-session must run as SYSTEM (a scheduled task with /ru SYSTEM)".into());
    }
    let mut args = std::env::args().skip(2);
    let (mut session, mut log, mut console) = (None, None, false);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--" => break,
            "--console" => console = true,
            "--session" | "--log" => {
                let value = args.next().ok_or(format!("{a} needs a value"))?;
                if a == "--session" {
                    session = Some(value.parse::<u32>().map_err(|e| format!("--session: {e}"))?);
                } else {
                    log = Some(std::path::PathBuf::from(value));
                }
            }
            other => return Err(format!("unknown option {other}; the agent's own go after --")),
        }
    }
    let rest: Vec<String> = args.collect();
    let session = session
        .or_else(active_console_session)
        .ok_or("no session is attached to the console")?;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let log = match (&log, console) {
        (Some(path), false) => Some(open_append(path).map_err(|e| format!("the log: {e}"))?),
        (None, _) => None,
        (Some(_), true) => return Err("--console or --log, not both".into()),
    };
    let output = log.as_ref().map_or(Output::Console, Output::To);
    let child = launch_in_session(session, &exe, &rest, &[], output)
        .map_err(|e| format!("starting it in session {session}: {e}"))?;
    println!(
        "started {} as SYSTEM in session {session}: pid {}",
        exe.display(),
        child.pid
    );
    Ok(())
}

#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
fn finish(r: Result<(), String>) {
    if let Err(message) = r {
        eprintln!("nexa-agent: {message}");
        std::process::exit(1);
    }
}

/// Where the fixed password's Argon2id verifier is kept: never the password itself.
#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
fn password_store(data_dir: &std::path::Path) -> Box<dyn nexa_auth::KeyStore> {
    os::password_store(data_dir)
}

#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
fn parse_optional_data_dir(subcmd: &str) -> Result<std::path::PathBuf, String> {
    let args: Vec<String> = std::env::args().skip(2).collect();
    match args.as_slice() {
        [] => default_data_dir(),
        [flag, dir] if flag == "--data-dir" => Ok(std::path::PathBuf::from(dir)),
        _ => Err(format!("usage: nexa-agent {subcmd} [--data-dir <dir>]")),
    }
}

/// The password must be one a person can type, and must not look like a one-time code:
/// what someone types is a code if it can be one.
#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
fn check_password(p: &str) -> Result<(), String> {
    let n = p.chars().count();
    if n < 8 {
        return Err("the password must be at least 8 characters".into());
    }
    if n > 128 {
        return Err("the password must be at most 128 characters".into());
    }
    if p.chars().any(char::is_control) {
        return Err("the password cannot contain control characters".into());
    }
    if nexa_auth::normalize_code(p).is_ok() {
        return Err("the password looks like a one-time code; choose another".into());
    }
    Ok(())
}

/// `nexa-agent set-password [--data-dir <dir>]`: reads one line from standard input.
#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
fn set_password() -> Result<(), String> {
    let data_dir = parse_optional_data_dir("set-password")?;
    let mut line = zeroize::Zeroizing::new(String::new());
    std::io::stdin()
        .read_line(&mut line)
        .map_err(|e| format!("reading the password: {e}"))?;
    let password = line.trim_end_matches(['\r', '\n']);
    check_password(password)?;
    #[cfg(target_os = "linux")]
    os::ensure_private_dir(&data_dir)?;
    #[cfg(not(target_os = "linux"))]
    nexa_user::as_user(|| std::fs::create_dir_all(&data_dir))
        .map_err(|e| format!("data directory: {e}"))?;
    let stored = nexa_auth::HostPassword::create(password).map_err(|e| e.to_string())?;
    password_store(&data_dir)
        .store(&stored.to_bytes())
        .map_err(|e| format!("keychain: {e}"))?;
    #[cfg(not(target_os = "macos"))]
    eprintln!(
        "nexa-agent: fixed password saved to {}",
        data_dir.join("host-password").display()
    );
    Ok(())
}

#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
fn clear_password() -> Result<(), String> {
    let data_dir = parse_optional_data_dir("clear-password")?;
    password_store(&data_dir)
        .delete()
        .map_err(|e| format!("keychain: {e}"))?;
    #[cfg(not(target_os = "macos"))]
    eprintln!(
        "nexa-agent: fixed password cleared from {}",
        data_dir.join("host-password").display()
    );
    Ok(())
}

/// Mixed into the device ID the signaling server derives from this Mac's key: a new
/// seed is a new ID. Kept beside the pairings; without it the ID is the key's own.
#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
const ID_SEED_FILE: &str = "device-id-seed";

#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
fn default_data_dir() -> Result<std::path::PathBuf, String> {
    os::default_data_dir()
}

/// `reset-device-id [--data-dir <dir>]`: the next start registers under a new device ID,
/// and the old one stops working.
#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
fn reset_device_id() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(2).collect();
    let dir = match args.as_slice() {
        [] => default_data_dir()?,
        [flag, dir] if flag == "--data-dir" => std::path::PathBuf::from(dir),
        _ => return Err("usage: nexa-agent reset-device-id [--data-dir <dir>]".into()),
    };
    std::fs::create_dir_all(&dir).map_err(|e| format!("data directory: {e}"))?;
    // 16 random bytes: the start of a fresh key's public half (the OS's random source).
    let fresh = nexa_auth::DeviceIdentity::generate().public_key();
    let hex: String = fresh.to_hex().chars().take(32).collect();
    std::fs::write(dir.join(ID_SEED_FILE), hex + "\n")
        .map_err(|e| format!("saving the new device ID: {e}"))
}

#[cfg(target_os = "linux")]
fn run_linux_doctor() -> Result<(), String> {
    let mut args = std::env::args().skip(2);
    let mut data_dir = None;
    let mut unattended = false;
    let mut virtual_monitor = false;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--data-dir" => {
                let v = args.next().ok_or("--data-dir needs a value")?;
                data_dir = Some(std::path::PathBuf::from(v));
            }
            "--unattended" => unattended = true,
            "--virtual-monitor" => virtual_monitor = true,
            "-h" | "--help" => {
                println!(
                    "usage: nexa-agent doctor [--data-dir <dir>] [--unattended] [--virtual-monitor]"
                );
                return Ok(());
            }
            other => {
                return Err(format!(
                    "unknown option {other}\nusage: nexa-agent doctor [--data-dir <dir>] [--unattended] [--virtual-monitor]"
                ));
            }
        }
    }
    let dir = match data_dir {
        Some(d) => d,
        None => default_data_dir()?,
    };
    os::run_doctor(&dir, unattended, virtual_monitor)
}

/// The seed saved by `reset-device-id`, or none.
#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
fn load_id_seed(dir: &std::path::Path) -> Vec<u8> {
    let Ok(text) = std::fs::read_to_string(dir.join(ID_SEED_FILE)) else {
        return Vec::new();
    };
    let text = text.trim();
    if text.len() != 32 {
        return Vec::new();
    }
    (0..16)
        .map(|i| u8::from_str_radix(&text[i * 2..i * 2 + 2], 16))
        .collect::<Result<Vec<_>, _>>()
        .unwrap_or_default()
}

/// The fixed password, if one was set.
#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
fn load_password(
    data_dir: &std::path::Path,
) -> Result<Option<std::sync::Arc<nexa_auth::HostPassword>>, String> {
    let Some(bytes) = password_store(data_dir)
        .load()
        .map_err(|e| format!("keychain: {e}"))?
    else {
        return Ok(None);
    };
    nexa_auth::HostPassword::from_bytes(&bytes)
        .map(|p| Some(std::sync::Arc::new(p)))
        .map_err(|e| format!("stored password: {e}"))
}

/// The page's certificate: the person's own in the data directory, else one this Mac
/// makes for its addresses, its Tailscale name and its `.local` name.
#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
fn web_certificate(data_dir: &std::path::Path) -> std::io::Result<nexa_web::WebTls> {
    let mut names = nexa_web::certificate_names();
    names.extend(os::local_names());
    nexa_web::WebTls::load_or_create(data_dir, &names)
}

/// Where the agent finds the access password of a signaling server that asks for one.
const SIGNAL_SECRET_ENV: &str = "NEXA_SIGNAL_SECRET";

#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
const USAGE: &str = "usage: nexa-agent --listen <ip:port> [--name <device name>] [--data-dir <dir>] [--consent terminal|ui|unattended]\n\
                 [--signal <wss://server[:port]>] [--signal-ca <pem>] [--paired-only] [--relay-only]\n\
                 [--downloads <dir>] [--no-lan-discovery] [--web <ip:port>] [--web-udp-range <start>-<end>]\n\
                 [--allow-agents] [--virtual-monitor] [--allow-public-bind]\n\
                 [--sw-max-resolution <WxH[@FPS]|720p|1080p|1440p|4k>]\n\
                 [--allow-display-resize virtual|all|never] [--resizable-display <name>] [--allow-dpi-sync]\n\
  --listen    UDP address to listen on; use a LAN or Tailscale address, or 127.0.0.1\n\
  --name      name shown to viewers (default: this host's name)\n\
  --data-dir  where pairings.json, host-password and agent.sock live\n\
  --consent   who allows connections: the controlling terminal (default), the NexaDesk\n\
              app over <data-dir>/agent.sock (ui), or unattended (headless; requires a\n\
              fixed password, disables one-time codes, unverified device-ID prompts, and\n\
              automatic shell access).\n\
  --signal    also be reachable by device ID through this nexa-signal server; the ID is shown\n\
              once registered. Pairing and consent work exactly as for --listen.\n\
  --signal-ca extra CA certificate(s) for the server (default: <data-dir>/signal-ca.pem if present)\n\
              A server that asks for an access password gets it from the environment\n\
              variable NEXA_SIGNAL_SECRET.\n\
  --paired-only  only devices already paired may make this host reveal its addresses via signaling\n\
  --relay-only   never offer a direct address to connecting devices; always use the relay.\n\
                 Also turns off the LAN announcement.\n\
  --no-lan-discovery  do not announce this host to viewers on the local network (mDNS)\n\
  --web       also let web browsers connect: serve the page and WebRTC on this TCP address\n\
              (e.g. 100.64.0.4:47801); the same consent policy applies. Off by default.\n\
  --web-udp-range  inclusive UDP port range for direct WebRTC ICE-lite sockets (e.g. 47802-47809)\n\
  --downloads where received files are saved (default: ~/Downloads/NexaDesk)\n\
  --allow-agents  let AI agents (nexa-mcp) ask to connect; each is still put to the person\n\
              and shown as an AI. Off by default; the app sets it from its own setting.\n\
  --virtual-monitor  (Linux) create a Mutter RecordVirtual monitor instead of capturing an existing monitor\n\
  --allow-public-bind  permit --consent unattended to bind a wildcard (0.0.0.0/[::]) or public IP\n\
  --sw-max-resolution  override the probed software-encoder ceiling (e.g. 1440p, 2560x1440@30, 4k;\n\
                       also configurable via NEXA_SW_MAX_RES)\n\
  --allow-display-resize  policy for Follow window OS resolution matching: virtual (default),\n\
                          all, or never\n\
  --resizable-display  extra display name explicitly allowed for Follow window (repeatable)\n\
  --allow-dpi-sync     target physical viewer pixels on HiDPI displays instead of logical 1:1\n\
                       (on Linux Mutter applies temporary OS scale; Windows keeps current OS DPI)\n\
\n\
       nexa-agent set-password [--data-dir <dir>]    read a fixed password from stdin and keep it\n\
       nexa-agent clear-password [--data-dir <dir>]  forget the fixed password\n\
       nexa-agent reset-device-id [--data-dir <dir>] rotate the signaling device ID\n\
       nexa-agent doctor [--data-dir <dir>] [--unattended] [--virtual-monitor]  (Linux) diagnose desktop/GPU/audio readiness";

#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
#[derive(Clone, Copy, PartialEq, Eq)]
enum ConsentMode {
    Terminal,
    Ui,
    Unattended,
}

#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
struct Args {
    listen: std::net::SocketAddr,
    name: String,
    data_dir: std::path::PathBuf,
    consent: ConsentMode,
    signal: Option<String>,
    signal_ca: Option<std::path::PathBuf>,
    paired_only: bool,
    relay_only: bool,
    lan_discovery: bool,
    downloads: std::path::PathBuf,
    web: Option<std::net::SocketAddr>,
    web_udp_range: Option<(u16, u16)>,
    allow_agents: bool,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    virtual_monitor: bool,
    allow_public_bind: bool,
    sw_max_resolution: Option<String>,
    display_resize_policy: nexa_agent::DisplayResizePolicy,
    resizable_displays: Vec<String>,
    allow_dpi_sync: bool,
}

#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
fn parse_args() -> Result<Args, String> {
    let mut listen = None;
    let mut name = None;
    let mut data_dir = None;
    let mut consent = ConsentMode::Terminal;
    let mut signal = None;
    let mut signal_ca = None;
    let mut paired_only = false;
    let mut relay_only = false;
    let mut lan_discovery = true;
    let mut web = None;
    let mut web_udp_range = None;
    let mut allow_agents = false;
    let mut virtual_monitor = false;
    let mut allow_public_bind = false;
    let mut sw_max_resolution = None;
    let mut display_resize_policy = nexa_agent::DisplayResizePolicy::Virtual;
    let mut resizable_displays = Vec::new();
    let mut allow_dpi_sync = false;
    let mut downloads = None;
    let mut args = std::env::args().skip(1);
    while let Some(flag) = args.next() {
        let mut value = || {
            args.next()
                .ok_or_else(|| format!("{flag} needs a value\n{USAGE}"))
        };
        match flag.as_str() {
            "--listen" => {
                let raw = value()?;
                listen = Some(
                    raw.parse()
                        .map_err(|_| format!("bad address: {raw}\n{USAGE}"))?,
                );
            }
            "--name" => name = Some(value()?),
            "--data-dir" => data_dir = Some(std::path::PathBuf::from(value()?)),
            "--consent" => {
                consent = match value()?.as_str() {
                    "terminal" => ConsentMode::Terminal,
                    "ui" => ConsentMode::Ui,
                    "unattended" => ConsentMode::Unattended,
                    other => return Err(format!("unknown consent mode: {other}\n{USAGE}")),
                }
            }
            "--signal" => signal = Some(value()?).filter(|s| !s.trim().is_empty()),
            "--signal-ca" => signal_ca = Some(std::path::PathBuf::from(value()?)),
            "--paired-only" => paired_only = true,
            "--allow-agents" => allow_agents = true,
            "--virtual-monitor" => virtual_monitor = true,
            "--allow-public-bind" => allow_public_bind = true,
            "--sw-max-resolution" => {
                let raw = value()?;
                nexa_media::sw_probe::parse_sw_res_override(&raw)
                    .map_err(|e| format!("--sw-max-resolution: {e}\n{USAGE}"))?;
                sw_max_resolution = Some(raw);
            }
            "--allow-display-resize" => {
                let raw = value()?;
                display_resize_policy = nexa_agent::DisplayResizePolicy::parse(&raw)
                    .map_err(|e| format!("{e}\n{USAGE}"))?;
            }
            "--resizable-display" => resizable_displays.push(value()?),
            "--allow-dpi-sync" => allow_dpi_sync = true,
            "--relay-only" => relay_only = true,
            "--no-lan-discovery" => lan_discovery = false,
            "--web" => {
                web = Some(
                    value()?
                        .parse()
                        .map_err(|_| format!("--web needs an ip:port\n{USAGE}"))?,
                )
            }
            "--web-udp-range" => {
                let raw = value()?;
                let (a, b) = raw
                    .split_once('-')
                    .ok_or_else(|| format!("--web-udp-range: expected <start>-<end>\n{USAGE}"))?;
                let start: u16 = a
                    .parse()
                    .map_err(|e| format!("--web-udp-range start: {e}\n{USAGE}"))?;
                let end: u16 = b
                    .parse()
                    .map_err(|e| format!("--web-udp-range end: {e}\n{USAGE}"))?;
                if start == 0 || start > end {
                    return Err(format!("--web-udp-range: invalid range {start}-{end}\n{USAGE}"));
                }
                web_udp_range = Some((start, end));
            }
            "--downloads" => downloads = Some(std::path::PathBuf::from(value()?)),
            "-h" | "--help" => return Err(USAGE.to_owned()),
            other => return Err(format!("unknown argument: {other}\n{USAGE}")),
        }
    }
    let listen = listen.ok_or_else(|| format!("--listen is required\n{USAGE}"))?;
    let name = name.unwrap_or_else(os::computer_name);
    let data_dir = match data_dir {
        Some(d) => d,
        None => default_data_dir()?,
    };
    let downloads = match downloads {
        Some(d) => d,
        None => os::default_downloads()?,
    };
    Ok(Args {
        listen,
        name,
        data_dir,
        consent,
        signal,
        signal_ca,
        paired_only,
        relay_only,
        lan_discovery: lan_discovery && !relay_only,
        downloads,
        // A browser connects directly to an address of this host: not with --relay-only.
        web: web.filter(|_| !relay_only),
        web_udp_range,
        allow_agents,
        virtual_monitor,
        allow_public_bind,
        sw_max_resolution,
        display_resize_policy,
        resizable_displays,
        allow_dpi_sync,
    })
}

/// True when `ip` is a wildcard (`0.0.0.0` / `::`) or publicly routable address
/// (not loopback, not RFC 1918 private, not RFC 6598 Tailscale/CGNAT `100.64.0.0/10`,
/// not IPv6 ULA `fc00::/7`, and not link-local).
#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
fn is_wildcard_or_public_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            if v4.is_unspecified() {
                return true;
            }
            let oct = v4.octets();
            let is_cgnat = oct[0] == 100 && (oct[1] & 0b1100_0000) == 64;
            !(v4.is_loopback() || v4.is_private() || v4.is_link_local() || is_cgnat)
        }
        std::net::IpAddr::V6(v6) => {
            if v6.is_unspecified() {
                return true;
            }
            let seg0 = v6.segments()[0];
            let is_ula = (seg0 & 0xfe00) == 0xfc00;
            let is_ll = (seg0 & 0xffc0) == 0xfe80;
            !(v6.is_loopback() || is_ula || is_ll)
        }
    }
}

#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
fn check_bind_exposure(
    flag: &str,
    addr: std::net::SocketAddr,
    consent: ConsentMode,
    allow_public_bind: bool,
) -> Result<(), String> {
    if !is_wildcard_or_public_ip(addr.ip()) {
        return Ok(());
    }
    if consent == ConsentMode::Unattended && !allow_public_bind {
        return Err(format!(
            "{flag} {addr} binds a wildcard or public IP under --consent unattended; \
             bind a Tailscale/Stormbird overlay IP (e.g. 100.64.x.x) or LAN IP, or pass \
             --allow-public-bind to override"
        ));
    }
    eprintln!(
        "nexa-agent: warning: {flag} {addr} exposes direct connections on a wildcard or public IP \
         (note: --paired-only only restricts signaling, not direct binds)"
    );
    Ok(())
}

/// Headless unattended consent UI (`--consent unattended`): only accepts fixed password,
/// refuses one-time codes and unverified device-ID requests, and logs session lifecycle.
#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
struct UnattendedUi;

#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
impl nexa_session::handshake::Consent for UnattendedUi {
    fn can_present(&self) -> bool {
        true
    }

    fn ask(
        &self,
        request: &nexa_session::handshake::ConsentRequest,
        _timeout: std::time::Duration,
    ) -> nexa_session::handshake::ConsentAnswer {
        use nexa_session::handshake::{AuthKind, ConsentAnswer};
        if request.auth != AuthKind::Password {
            eprintln!(
                "nexa-agent: unattended mode refused non-password request from {} ({:?})",
                request.device_name, request.auth
            );
            return ConsentAnswer::deny();
        }
        let mut perms = request.prompt.perms.clone();
        perms.view = true;
        perms.input = true;
        perms.clipboard = true;
        perms.audio = true;
        // Never silently grant shell access in unattended mode unless requested explicitly.
        perms.terminal = false;
        ConsentAnswer {
            allow: true,
            perms,
            save: false,
            skip_next_time: false,
        }
    }
}

#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
impl nexa_agent::AgentUi for UnattendedUi {
    fn event(&self, event: nexa_agent::AgentEvent) {
        use nexa_agent::AgentEvent;
        match event {
            AgentEvent::Listening(addr) => eprintln!("nexa-agent: listening on {addr} (unattended)"),
            AgentEvent::SessionStarted(info) => eprintln!(
                "nexa-agent: session {} started: {} ({})",
                info.id, info.device_name, info.remote
            ),
            AgentEvent::SessionEnded {
                id,
                device_name,
                reason,
            } => eprintln!("nexa-agent: session {id} ended ({device_name}): {reason}"),
            AgentEvent::ConnectionFailed { remote, reason } => {
                eprintln!("nexa-agent: connection failed from {remote}: {reason}")
            }
            AgentEvent::Warning(w) => eprintln!("nexa-agent: warning: {w}"),
            _ => {}
        }
    }
}

#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
fn run() -> Result<(), String> {
    os::prepare();
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
    };

    use nexa_agent::{AgentConfig, AgentUi, ipc::IpcConfig, start, start_with_ui};
    use nexa_auth::{DeviceIdentity, PairingStore};
    use nexa_session::handshake::Timeouts;
    use terminal::{Command, TerminalUi};

    let args = parse_args()?;
    if let Some(ref raw) = args.sw_max_resolution {
        nexa_media::sw_probe::set_cli_override(raw)
            .map_err(|e| format!("--sw-max-resolution: {e}"))?;
    }
    #[cfg(target_os = "linux")]
    os::set_runtime_context(
        args.virtual_monitor,
        args.consent == ConsentMode::Unattended,
        args.data_dir.clone(),
    );
    os::check_permissions()?;

    check_bind_exposure("--listen", args.listen, args.consent, args.allow_public_bind)?;
    if let Some(web_addr) = args.web {
        check_bind_exposure("--web", web_addr, args.consent, args.allow_public_bind)?;
    }

    // On a Windows host running as SYSTEM the data folder is the session user's: made,
    // read and written as that user (`nexa_user`). On Linux enforce 0700 so secrets stay private.
    #[cfg(target_os = "linux")]
    os::ensure_private_dir(&args.data_dir)?;
    #[cfg(not(target_os = "linux"))]
    nexa_user::as_user(|| std::fs::create_dir_all(&args.data_dir))
        .map_err(|e| format!("data directory: {e}"))?;
    let identity = DeviceIdentity::load_or_create(&*os::device_key_store(&args.data_dir))
        .map_err(|e| format!("device key: {e}"))?;
    let store = PairingStore::open(
        args.data_dir.join("pairings.json"),
        identity.store_mac_key(),
    )
    .map_err(|e| format!("pairing store (fix or remove it to continue): {e}"))?;
    let caps = os::caps();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("net")
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;

    let quit = Arc::new(AtomicBool::new(false));
    let commands: Arc<Mutex<Option<Arc<nexa_agent::Agent>>>> = Arc::default();
    let ui: Arc<TerminalUi> = Arc::new({
        let (commands, quit) = (commands.clone(), quit.clone());
        TerminalUi::open(move |command| {
            let agent = commands.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let Some(agent) = agent else { return };
            match command {
                Command::Disconnect => agent.disconnect(),
                Command::RotateCode => agent.rotate_code(),
                Command::Quit => {
                    agent.shutdown();
                    quit.store(true, Relaxed);
                }
            }
        })
    });
    let signal = match &args.signal {
        None => None,
        Some(url) => {
            nexa_session::rendezvous::signal::parse_url(url).map_err(|e| e.to_string())?;
            // The server's access password, when it asks for one: in the environment,
            // never on the command line where other processes could read it.
            let secret = std::env::var(SIGNAL_SECRET_ENV).unwrap_or_default();
            let mut server = nexa_session::rendezvous::signal::SignalConfig::new(url.clone())
                .with_access_secret(&secret);
            let ca = args
                .signal_ca
                .clone()
                .or_else(|| Some(args.data_dir.join("signal-ca.pem")).filter(|p| p.exists()));
            if let Some(ca) = ca {
                server = server.with_ca_file(&ca)?;
            }
            server.id_seed = load_id_seed(&args.data_dir);
            Some(nexa_agent::SignalSetup {
                server,
                // Session sockets stay on the interface --listen names; all
                // interfaces means dual-stack (IPv4 only where there is no IPv6).
                bind_ip: if args.listen.ip().is_unspecified() {
                    std::net::Ipv6Addr::UNSPECIFIED.into()
                } else {
                    args.listen.ip()
                },
                interfaces: None,
                paired_only: args.paired_only,
                relay_only: args.relay_only,
                system_services: true,
            })
        }
    };
    // Browser access is served over HTTPS only. Without a certificate it stays off,
    // rather than falling back to plain HTTP.
    let (web, web_tls) = match args.web {
        Some(addr) => match nexa_user::as_user(|| web_certificate(&args.data_dir)) {
            Ok(tls) => {
                eprintln!(
                    "nexa-agent: browsers: https://<this host>:{} — certificate SHA-256 {}{}",
                    addr.port(),
                    tls.fingerprint_text(),
                    if tls.custom {
                        " (yours)"
                    } else {
                        " (self-signed)"
                    }
                );
                (Some(addr), Some(tls))
            }
            Err(e) => {
                eprintln!("nexa-agent: browser access is off: certificate: {e}");
                (None, None)
            }
        },
        None => (None, None),
    };
    let password = load_password(&args.data_dir)?;
    if args.consent == ConsentMode::Unattended && password.is_none() {
        return Err(format!(
            "--consent unattended requires a fixed password; run \
             'nexa-agent set-password --data-dir {}' first",
            args.data_dir.display()
        ));
    }
    let config = AgentConfig {
        listen: args.listen,
        device_name: args.name,
        os: os::OS,
        caps,
        timeouts: Timeouts::default(),
        signal,
        files: nexa_agent::FileSettings {
            downloads: args.downloads.clone(),
            limits: Default::default(),
        },
        lan_discovery: args.lan_discovery,
        web,
        web_tls,
        password,
        code_asks: args.consent == ConsentMode::Unattended,
        allow_terminal: args.consent != ConsentMode::Unattended,
        display_resize: nexa_agent::DisplayResizeConfig {
            policy: args.display_resize_policy,
            extra_resizable: args.resizable_displays,
            allow_dpi_sync: args.allow_dpi_sync,
            restore_dir: Some(args.data_dir.clone()),
        },
    };
    let platform = os::platform()?;
    // Held until exit: dropping it removes the socket.
    let mut _ipc = None;
    let agent = match args.consent {
        ConsentMode::Unattended => Arc::new(
            runtime
                .block_on(start(
                    config,
                    identity,
                    store,
                    platform,
                    Arc::new(UnattendedUi) as Arc<dyn AgentUi>,
                ))
                .map_err(|e| e.to_string())?,
        ),
        ConsentMode::Terminal => {
            if !ui.has_terminal() {
                eprintln!("nexa-agent: no controlling terminal; every connection will be refused");
            }
            Arc::new(
                runtime
                    .block_on(start(
                        config,
                        identity,
                        store,
                        platform,
                        ui.clone() as Arc<dyn AgentUi>,
                    ))
                    .map_err(|e| e.to_string())?,
            )
        }
        ConsentMode::Ui => {
            let fallback = ui.has_terminal().then(|| ui.clone() as Arc<dyn AgentUi>);
            let on_shutdown: Arc<dyn Fn() + Send + Sync> = {
                let (commands, quit) = (commands.clone(), quit.clone());
                Arc::new(move || {
                    let agent = commands.lock().unwrap_or_else(|e| e.into_inner()).clone();
                    if let Some(agent) = agent {
                        agent.shutdown();
                    }
                    quit.store(true, Relaxed);
                })
            };
            let host = runtime
                .block_on(start_with_ui(
                    config,
                    identity,
                    store,
                    platform,
                    fallback,
                    IpcConfig::in_dir(&args.data_dir),
                    on_shutdown,
                ))
                .map_err(|e| e.to_string())?;
            let agent = host.agent.clone();
            _ipc = Some(host);
            agent
        }
    };
    agent.set_allow_agents(args.allow_agents);
    if args.consent == ConsentMode::Unattended {
        agent.set_allow_browser_terminal(false);
    }
    agent.set_web_udp_range(args.web_udp_range);
    *commands.lock().unwrap_or_else(|e| e.into_inner()) = Some(agent.clone());

    {
        let (agent, quit) = (agent.clone(), quit.clone());
        runtime.spawn(async move {
            os::stop_signal().await;
            agent.shutdown();
            quit.store(true, Relaxed);
        });
    }

    os::main_loop(&agent, &quit);
    runtime.block_on(agent.wait());
    drop(_ipc);
    Ok(())
}

#[cfg(all(test, any(target_os = "macos", windows, target_os = "linux")))]
mod security_tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

    #[test]
    fn bind_exposure_classifies_overlay_private_and_public_ips() {
        assert!(!is_wildcard_or_public_ip(IpAddr::V4(Ipv4Addr::LOCALHOST)));
        assert!(!is_wildcard_or_public_ip(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20))));
        assert!(!is_wildcard_or_public_ip(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5))));
        assert!(!is_wildcard_or_public_ip(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 4))));
        assert!(!is_wildcard_or_public_ip(IpAddr::V6(Ipv6Addr::LOCALHOST)));
        assert!(!is_wildcard_or_public_ip(
            "fd7a:115c:a1e0::4".parse::<IpAddr>().unwrap()
        ));

        assert!(is_wildcard_or_public_ip(IpAddr::V4(Ipv4Addr::UNSPECIFIED)));
        assert!(is_wildcard_or_public_ip(IpAddr::V6(Ipv6Addr::UNSPECIFIED)));
        assert!(is_wildcard_or_public_ip(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))));
        assert!(is_wildcard_or_public_ip(
            "2001:4860:4860::8888".parse::<IpAddr>().unwrap()
        ));
    }

    #[test]
    fn unattended_refuses_wildcard_and_public_binds_without_override() {
        let wild: SocketAddr = "0.0.0.0:47800".parse().unwrap();
        let pub_ip: SocketAddr = "1.1.1.1:47800".parse().unwrap();
        let tailscale: SocketAddr = "100.64.0.4:47800".parse().unwrap();

        assert!(check_bind_exposure("--listen", wild, ConsentMode::Unattended, false).is_err());
        assert!(check_bind_exposure("--web", pub_ip, ConsentMode::Unattended, false).is_err());
        assert!(check_bind_exposure("--listen", wild, ConsentMode::Unattended, true).is_ok());
        assert!(check_bind_exposure("--listen", tailscale, ConsentMode::Unattended, false).is_ok());
        assert!(check_bind_exposure("--listen", wild, ConsentMode::Terminal, false).is_ok());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_private_dir_enforces_0700_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("nexadesk-cfg");
        os::ensure_private_dir(&target).unwrap();
        let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
    }
}
