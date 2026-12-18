//! Acquisition Spore sidecar and durable queue daemon.
//!
//! Provider mode reads one newline-delimited JSON request from stdin and writes
//! one response to stdout, matching the Mycelium MCP provider contract. Mutating
//! actions are sent to a single state-root daemon over a Unix socket so the
//! durable queue, bounded worker pool, and pause/resume/cancel controls survive
//! short-lived MCP invocations. The daemon is an explicit operator action: a
//! magnet URI is never fetched merely because it appeared in text; it is queued
//! only by an explicit `add` call with an explicit profile and durability.

use std::{
    fs::{self, OpenOptions},
    io::{BufRead, BufReader, Read, Write},
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use base64::Engine as _;
use fungos_content::ContentId;
use fungos_torrent::{
    AcquisitionManager, AcquisitionOptions, AcquisitionStatus, DurabilityClass, Error,
    ManagerConfig, ProtectedTransport, TransportProfile, VfsRegistrar,
};
use serde_json::{Value, json};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const DEFAULT_IDLE_SECS: u64 = 120;
const MAX_TORRENT_BYTES: u64 = 8 * 1024 * 1024;

struct RuntimePaths {
    state_root: PathBuf,
    staging_root: PathBuf,
    queue_root: PathBuf,
    vfs_root: PathBuf,
    socket_path: PathBuf,
    max_active: usize,
    idle_timeout: Duration,
    connect_timeout: Duration,
    io_timeout: Duration,
}

impl RuntimePaths {
    fn from_env() -> Result<Self, String> {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or_else(|| "HOME is not set".to_owned())?;
        let state_root = std::env::var_os("ACQUISITION_STATE_ROOT")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local/share/fungos/acquisition"));
        let staging_root = state_root.join("staging");
        let queue_root = state_root.join("queue");
        let vfs_root = std::env::var_os("ACQUISITION_VFS_ROOT")
            .map(PathBuf::from)
            .unwrap_or_else(|| state_root.join("vfs"));
        let max_active = env_parse("ACQUISITION_MAX_ACTIVE", 2usize)?.clamp(1, 16);
        let idle_timeout = Duration::from_secs(env_parse(
            "ACQUISITION_DAEMON_IDLE_SECS",
            DEFAULT_IDLE_SECS,
        )?);
        let connect_timeout =
            Duration::from_millis(env_parse("ACQUISITION_CONNECT_TIMEOUT_MS", 5000u64)?);
        let io_timeout = Duration::from_millis(env_parse("ACQUISITION_IO_TIMEOUT_MS", 10000u64)?);
        Ok(Self {
            socket_path: state_root.join("daemon.sock"),
            state_root,
            staging_root,
            queue_root,
            vfs_root,
            max_active,
            idle_timeout,
            connect_timeout,
            io_timeout,
        })
    }

    fn manager(&self) -> Result<AcquisitionManager, String> {
        fs::create_dir_all(&self.staging_root).map_err(|error| error.to_string())?;
        fs::create_dir_all(&self.queue_root).map_err(|error| error.to_string())?;
        fs::create_dir_all(&self.vfs_root).map_err(|error| error.to_string())?;
        let registrar = VfsRegistrar::open(&self.vfs_root)
            .map_err(|error| format!("open acquisition VFS: {error}"))?;
        let mut config = ManagerConfig::new(&self.staging_root).with_queue_root(&self.queue_root);
        config.max_active = self.max_active;
        config.registrar = Arc::new(registrar);
        config.connect_timeout = self.connect_timeout;
        config.io_timeout = self.io_timeout;
        Ok(AcquisitionManager::new(config))
    }
}

fn env_parse<T>(name: &str, default: T) -> Result<T, String>
where
    T: std::str::FromStr,
    T::Err: std::fmt::Display,
{
    match std::env::var(name) {
        Ok(value) if !value.trim().is_empty() => value
            .parse::<T>()
            .map_err(|error| format!("{name}: {error}")),
        _ => Ok(default),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args
        .first()
        .is_some_and(|arg| arg == "--version" || arg == "-V")
    {
        println!("soil-acquisition {VERSION}");
        return;
    }
    if args.first().is_some_and(|arg| arg == "--daemon") {
        if let Err(error) = run_daemon() {
            eprintln!("soil-acquisition daemon: {error}");
            std::process::exit(1);
        }
        return;
    }
    if let Err(error) = run_provider() {
        let response = json!({"ok": false, "error": "io", "message": error});
        println!("{response}");
        std::process::exit(1);
    }
}

fn run_provider() -> Result<(), String> {
    let mut raw = String::new();
    std::io::stdin()
        .read_to_string(&mut raw)
        .map_err(|error| format!("read request: {error}"))?;
    let request_line = raw
        .lines()
        .find(|line| !line.trim().is_empty())
        .ok_or_else(|| "empty provider request".to_owned())?;
    let request: Value = serde_json::from_str(request_line)
        .map_err(|error| format!("invalid request JSON: {error}"))?;
    let method = request
        .get("method")
        .and_then(Value::as_str)
        .ok_or_else(|| "request is missing method".to_owned())?;
    let payload = request
        .get("payload")
        .or_else(|| request.get("params"))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let paths = RuntimePaths::from_env()?;
    let response = match dispatch(&paths, method, payload) {
        Ok(payload) => json!({"ok": true, "payload": payload}),
        Err(error) => json!({"ok": false, "error": "denied", "message": error}),
    };
    println!("{response}");
    Ok(())
}

fn dispatch(paths: &RuntimePaths, method: &str, payload: Value) -> Result<Value, String> {
    match method {
        "identity" => Ok(json!({
            "provider": "acquisition",
            "version": VERSION,
            "spore": "dev.fungos.acquisition",
            "state_root": paths.state_root,
            "vfs_root": paths.vfs_root,
            "max_active": paths.max_active,
            "explicit_action_required": true,
            "automatic_text_recognition": false,
        })),
        "capabilities" => Ok(operations_catalog()),
        "status" => {
            let id = required_str(&payload, "id")?;
            let manager = paths.manager()?;
            to_value(manager.status(id).map_err(display_error)?)
        }
        "list" => {
            let manager = paths.manager()?;
            let mut jobs = manager.list().map_err(display_error)?;
            jobs.sort_by(|a, b| b.updated_at_ms.cmp(&a.updated_at_ms).then(a.id.cmp(&b.id)));
            let limit = payload
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(50)
                .clamp(1, 200) as usize;
            let total = jobs.len();
            jobs.truncate(limit);
            Ok(json!({"jobs": jobs, "total": total, "limit": limit}))
        }
        "add" | "add_torrent" | "pause" | "resume" | "cancel" | "start_pending" => {
            request_daemon(paths, method, payload)
        }
        other => Err(format!("unknown method: {other}")),
    }
}

fn operations_catalog() -> Value {
    json!({
        "provider": "acquisition",
        "protocol": "mycelium.mcp.provider.v1",
        "operations": [
            {"id": "identity", "effect": "read"},
            {"id": "capabilities", "effect": "read"},
            {"id": "add", "effect": "write", "requires": ["magnet_uri", "profile", "durability"]},
            {"id": "add_torrent", "effect": "write", "requires": ["profile", "durability", "torrent_vfs_path|torrent_base64"]},
            {"id": "status", "effect": "read"},
            {"id": "list", "effect": "read"},
            {"id": "pause", "effect": "write"},
            {"id": "resume", "effect": "write"},
            {"id": "cancel", "effect": "write"},
            {"id": "start_pending", "effect": "write"}
        ],
        "rules": [
            "explicit action only; text recognition, drag/drop and paste never fetch",
            "torrent input is bounded base64 bytes or a VFS-staged path, never an arbitrary host path",
            "profile and durability are required on add; profile=vpn requires explicit vpn_profile, configured host provider, and qualified isolated namespace",
            "dedupe by infohash across the persistent queue",
            "max_active is enforced by one state-root daemon",
            "verified VFS registration precedes Complete"
        ]
    })
}

fn to_value<T: serde::Serialize>(value: T) -> Result<Value, String> {
    serde_json::to_value(value).map_err(|error| error.to_string())
}

fn display_error(error: Error) -> String {
    error.to_string()
}

fn required_str<'a>(payload: &'a Value, key: &str) -> Result<&'a str, String> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| format!("{key} is required"))
}

fn parse_profile(payload: &Value) -> Result<TransportProfile, String> {
    let profile = payload
        .get("profile")
        .and_then(Value::as_str)
        .ok_or_else(|| "profile is required (direct, protected, or vpn)".to_owned())?;
    match profile {
        "direct" => Ok(TransportProfile::Direct),
        "vpn" => {
            let profile_id = payload
                .get("vpn_profile")
                .or_else(|| payload.get("vpnProfile"))
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
                .ok_or_else(|| "vpn_profile is required for profile=vpn".to_owned())?;
            let protected = fungos_torrent::vpn::resolve_runtime_profile(profile_id)
                .map_err(|error| format!("VPN profile refused: {error}"))?;
            Ok(TransportProfile::Protected(protected))
        }
        "protected" => {
            let raw = payload
                .get("protected_transport")
                .or_else(|| payload.get("protectedTransport"))
                .ok_or_else(|| {
                    "protected_transport is required for profile=protected".to_owned()
                })?;
            let interface = raw
                .get("interface")
                .or_else(|| raw.get("network_interface"))
                .or_else(|| raw.get("network-interface"))
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
                .ok_or_else(|| "protected_transport.interface is required".to_owned())?;
            let bind_address = raw
                .get("bind_address")
                .or_else(|| raw.get("bind-address"))
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
                .ok_or_else(|| "protected_transport.bind_address is required".to_owned())?;
            let bind_address = bind_address.parse().map_err(|_| {
                format!("protected_transport.bind_address is invalid: {bind_address}")
            })?;
            let label = raw
                .get("label")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
                .unwrap_or("protected");
            Ok(TransportProfile::Protected(ProtectedTransport {
                interface: interface.to_owned(),
                bind_address,
                label: label.to_owned(),
            }))
        }
        other => Err(format!(
            "unknown profile {other:?}; expected direct, protected, or vpn"
        )),
    }
}

fn parse_durability(payload: &Value) -> Result<DurabilityClass, String> {
    let raw = payload
        .get("durability")
        .and_then(Value::as_str)
        .ok_or_else(|| "durability is required (d0, d1, d2, d3, or d4)".to_owned())?;
    match raw.to_ascii_lowercase().as_str() {
        "d0" => Ok(DurabilityClass::D0),
        "d1" => Ok(DurabilityClass::D1),
        "d2" => Ok(DurabilityClass::D2),
        "d3" => Ok(DurabilityClass::D3),
        "d4" => Ok(DurabilityClass::D4),
        other => Err(format!("unknown durability {other:?}; expected d0..d4")),
    }
}

fn default_output_path(name: Option<&str>, info_hash: &str) -> String {
    let cleaned: String = name
        .unwrap_or_default()
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_') {
                character
            } else {
                '_'
            }
        })
        .collect();
    let cleaned = cleaned.trim_matches('.').trim_matches('_');
    if cleaned.is_empty() {
        format!("library/{info_hash}")
    } else {
        format!("library/{cleaned}")
    }
}

fn magnet_default_output_path(magnet_uri: &str) -> String {
    let magnet = fungos_torrent::parse_magnet(magnet_uri).ok();
    let name = magnet
        .as_ref()
        .and_then(|magnet| magnet.display_name.as_deref());
    let id = magnet
        .as_ref()
        .map(|magnet| magnet.info_hash_hex())
        .unwrap_or_else(|| "magnet".to_owned());
    default_output_path(name, &id)
}

fn build_options(payload: &Value, default_path: &str) -> Result<AcquisitionOptions, String> {
    let output_path = payload
        .get("output_path")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| default_path.to_owned());
    let mut options = AcquisitionOptions::new(output_path);
    options.media_type = payload
        .get("media_type")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("application/octet-stream")
        .to_owned();
    if let Some(license) = payload.get("license").and_then(Value::as_str) {
        options.license = Some(license.to_owned());
    }
    options.durability = parse_durability(payload)?;
    options.transport = Some(parse_profile(payload)?);
    if let Some(expected) = payload.get("expected_content_id").and_then(Value::as_str) {
        options.expected_content_id = Some(
            ContentId::parse(expected).map_err(|error| format!("expected_content_id: {error}"))?,
        );
    }
    if let Some(peers) = payload.get("peers").and_then(Value::as_array) {
        for peer in peers {
            let text = peer
                .as_str()
                .ok_or_else(|| "peers entries must be host:port strings".to_owned())?;
            options.peers.push(
                text.parse()
                    .map_err(|_| format!("invalid peer address {text:?}"))?,
            );
        }
    }
    if let Some(trackers) = payload.get("trackers").and_then(Value::as_array) {
        for tracker in trackers {
            let text = tracker
                .as_str()
                .ok_or_else(|| "trackers entries must be strings".to_owned())?;
            options.trackers.push(text.to_owned());
        }
    }
    if let Some(max_peers) = payload.get("max_peers").and_then(Value::as_u64) {
        options.max_peers = (max_peers as usize).clamp(1, 64);
    }
    if let Some(sources) = payload.get("independent_sources").and_then(Value::as_u64) {
        options.independent_sources = sources.min(u32::MAX as u64) as u32;
    }
    if let Some(seeders) = payload.get("seeders").and_then(Value::as_u64) {
        options.seeders = Some(seeders.min(u32::MAX as u64) as u32);
    }
    if let Some(health) = payload.get("source_health").and_then(Value::as_str) {
        options.source_health = health.to_owned();
    }
    Ok(options)
}

fn handle_add(manager: &AcquisitionManager, payload: &Value) -> Result<Value, String> {
    let magnet_uri = required_str(payload, "magnet_uri")?;
    if !magnet_uri.starts_with("magnet:?") {
        return Err("magnet_uri must start with magnet:?".to_owned());
    }
    let options = build_options(payload, &magnet_default_output_path(magnet_uri))?;
    let info_hash = fungos_torrent::parse_magnet(magnet_uri)
        .map_err(display_error)?
        .info_hash_hex();
    let (id, deduped) = match manager.add_magnet(magnet_uri, options) {
        Ok(id) => (id, false),
        Err(Error::AlreadyExists(id)) => (id, true),
        Err(error) => return Err(display_error(error)),
    };
    if !deduped {
        manager.start_pending().map_err(display_error)?;
    }
    let status = manager.status(&id).map_err(display_error)?;
    Ok(json!({
        "job_id": id,
        "info_hash": info_hash,
        "deduped": deduped,
        "status": status,
    }))
}

fn read_torrent_source(paths: &RuntimePaths, payload: &Value) -> Result<Vec<u8>, String> {
    let base64_value = payload
        .get("torrent_base64")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty());
    let vfs_ref = payload
        .get("torrent_vfs_path")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty());
    match (base64_value, vfs_ref) {
        (Some(_), Some(_)) => {
            Err("provide exactly one of torrent_base64 or torrent_vfs_path".to_owned())
        }
        (None, None) => Err("torrent_base64 or torrent_vfs_path is required".to_owned()),
        (Some(encoded), None) => {
            // Accept a browser data-URL prefix without treating it as bytes.
            let encoded = encoded
                .split_once(',')
                .filter(|(prefix, _)| prefix.starts_with("data:"))
                .map(|(_, rest)| rest)
                .unwrap_or(encoded);
            if encoded.len() as u64 > MAX_TORRENT_BYTES * 2 {
                return Err(format!(
                    "torrent_base64 exceeds {MAX_TORRENT_BYTES} byte decoded cap"
                ));
            }
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(encoded.trim())
                .map_err(|_| "torrent_base64 is not valid base64".to_owned())?;
            if bytes.len() as u64 > MAX_TORRENT_BYTES {
                return Err(format!("torrent bytes exceed {MAX_TORRENT_BYTES} byte cap"));
            }
            Ok(bytes)
        }
        (None, Some(relative)) => {
            let relative = relative.trim();
            if relative.is_empty()
                || relative.starts_with('/')
                || relative.contains('\\')
                || relative.contains('\0')
                || relative
                    .split('/')
                    .any(|part| part.is_empty() || part == "." || part == "..")
            {
                return Err("torrent_vfs_path must be a safe VFS-relative path".to_owned());
            }
            fs::create_dir_all(&paths.vfs_root).map_err(|error| error.to_string())?;
            let root = fs::canonicalize(&paths.vfs_root).map_err(|error| error.to_string())?;
            let candidate = paths.vfs_root.join(relative);
            if !candidate.exists() {
                return Err(format!(
                    "torrent_vfs_path does not exist in the acquisition VFS: {relative}"
                ));
            }
            let canonical = fs::canonicalize(&candidate).map_err(|error| error.to_string())?;
            if !canonical.starts_with(&root) {
                return Err("torrent_vfs_path escapes the acquisition VFS root".to_owned());
            }
            let length = fs::metadata(&canonical)
                .map_err(|error| error.to_string())?
                .len();
            if length > MAX_TORRENT_BYTES {
                return Err(format!("torrent file exceeds {MAX_TORRENT_BYTES} byte cap"));
            }
            fs::read(&canonical).map_err(|error| error.to_string())
        }
    }
}

fn handle_add_torrent(
    manager: &AcquisitionManager,
    paths: &RuntimePaths,
    payload: &Value,
) -> Result<Value, String> {
    let bytes = read_torrent_source(paths, payload)?;
    let meta = fungos_torrent::parse_torrent(&bytes).map_err(display_error)?;
    let info_hash: String = meta
        .info_hash
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let default_path = default_output_path(Some(&meta.name), &info_hash);
    let options = build_options(payload, &default_path)?;
    let (id, deduped) = match manager.add_torrent(&bytes, options) {
        Ok(id) => (id, false),
        Err(Error::AlreadyExists(id)) => (id, true),
        Err(error) => return Err(display_error(error)),
    };
    if !deduped {
        manager.start_pending().map_err(display_error)?;
    }
    let status = manager.status(&id).map_err(display_error)?;
    Ok(json!({
        "job_id": id,
        "info_hash": info_hash,
        "deduped": deduped,
        "status": status,
    }))
}

fn handle_control(
    manager: &AcquisitionManager,
    method: &str,
    payload: &Value,
) -> Result<Value, String> {
    if method == "start_pending" {
        let started = manager.start_pending().map_err(display_error)?;
        return Ok(json!({"started": started, "jobs": manager.list().map_err(display_error)?}));
    }
    let id = required_str(payload, "id")?;
    match method {
        "pause" => manager.pause(id).map_err(display_error)?,
        "resume" => manager.resume(id).map_err(display_error)?,
        "cancel" => manager.cancel(id).map_err(display_error)?,
        _ => return Err(format!("unknown control method: {method}")),
    }
    if method == "resume" {
        let _ = manager.start_pending();
    }
    let status = manager.status(id).map_err(display_error)?;
    Ok(json!({"job_id": id, "status": status}))
}

fn request_daemon(paths: &RuntimePaths, method: &str, payload: Value) -> Result<Value, String> {
    fs::create_dir_all(&paths.state_root).map_err(|error| error.to_string())?;
    let request = json!({"method": method, "payload": payload});
    if let Some(response) = try_send(&paths.socket_path, &request)? {
        return Ok(response);
    }
    spawn_daemon(paths, &request)
}

fn try_send(socket_path: &Path, request: &Value) -> Result<Option<Value>, String> {
    let mut stream = match UnixStream::connect(socket_path) {
        Ok(stream) => stream,
        Err(_) => return Ok(None),
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let line = serde_json::to_string(request).map_err(|error| error.to_string())?;
    stream
        .write_all(format!("{line}\n").as_bytes())
        .map_err(|error| format!("daemon write: {error}"))?;
    let mut reader = BufReader::new(stream);
    let mut response = String::new();
    reader
        .read_line(&mut response)
        .map_err(|error| format!("daemon read: {error}"))?;
    if response.trim().is_empty() {
        return Err("daemon closed without a response".to_owned());
    }
    let value: Value =
        serde_json::from_str(&response).map_err(|error| format!("daemon response: {error}"))?;
    if value.get("ok").and_then(Value::as_bool) == Some(true) {
        Ok(Some(value.get("payload").cloned().unwrap_or(Value::Null)))
    } else {
        Err(value
            .get("message")
            .and_then(Value::as_str)
            .or_else(|| value.get("error").and_then(Value::as_str))
            .unwrap_or("daemon refused the request")
            .to_owned())
    }
}

fn spawn_daemon(paths: &RuntimePaths, request: &Value) -> Result<Value, String> {
    if paths.socket_path.exists() {
        let _ = fs::remove_file(&paths.socket_path);
    }
    let executable = std::env::current_exe().map_err(|error| format!("current_exe: {error}"))?;
    let log_path = paths.state_root.join("daemon.log");
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map_err(|error| format!("open daemon log: {error}"))?;
    let log_err = log
        .try_clone()
        .map_err(|error| format!("clone daemon log: {error}"))?;
    Command::new(executable)
        .arg("--daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log_err))
        .spawn()
        .map_err(|error| format!("spawn acquisition daemon: {error}"))?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(response) = try_send(&paths.socket_path, request)? {
            return Ok(response);
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "acquisition daemon did not become ready at {}",
                paths.socket_path.display()
            ));
        }
        thread::sleep(Duration::from_millis(25));
    }
}

fn run_daemon() -> Result<(), String> {
    let paths = RuntimePaths::from_env()?;
    fs::create_dir_all(&paths.state_root).map_err(|error| error.to_string())?;
    if let Ok(stream) = UnixStream::connect(&paths.socket_path) {
        drop(stream);
        return Ok(());
    }
    let _ = fs::remove_file(&paths.socket_path);
    let listener = UnixListener::bind(&paths.socket_path)
        .map_err(|error| format!("bind {}: {error}", paths.socket_path.display()))?;
    listener
        .set_nonblocking(true)
        .map_err(|error| error.to_string())?;
    let manager = paths.manager()?;
    let mut draining = false;
    let mut last_activity = Instant::now();
    let result = loop {
        match listener.accept() {
            Ok((stream, _)) => {
                last_activity = Instant::now();
                if let Err(error) = serve_request(&manager, &paths, stream, &mut draining) {
                    eprintln!("soil-acquisition request: {error}");
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(error) => break Err(format!("accept: {error}")),
        }
        if draining && let Err(error) = manager.start_pending() {
            eprintln!("soil-acquisition start_pending: {error}");
        }
        let statuses = manager.list().unwrap_or_default();
        let active = statuses.iter().any(|status| {
            matches!(
                status.phase,
                fungos_torrent::AcquisitionPhase::Queued
                    | fungos_torrent::AcquisitionPhase::FetchingMetadata
                    | fungos_torrent::AcquisitionPhase::Downloading
                    | fungos_torrent::AcquisitionPhase::Verifying
            )
        });
        if draining && !active {
            draining = false;
        }
        if !active && last_activity.elapsed() >= paths.idle_timeout {
            break Ok(());
        }
        thread::sleep(Duration::from_millis(25));
    };
    let _ = fs::remove_file(&paths.socket_path);
    result
}

fn serve_request(
    manager: &AcquisitionManager,
    paths: &RuntimePaths,
    mut stream: UnixStream,
    draining: &mut bool,
) -> Result<(), String> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let mut raw = String::new();
    let mut reader = BufReader::new(stream.try_clone().map_err(|error| error.to_string())?);
    reader
        .read_line(&mut raw)
        .map_err(|error| format!("read request: {error}"))?;
    let response = match serde_json::from_str::<Value>(raw.trim()) {
        Ok(request) => {
            let method = request.get("method").and_then(Value::as_str).unwrap_or("");
            let payload = request.get("payload").cloned().unwrap_or_else(|| json!({}));
            let result = match method {
                "add" => {
                    let result = handle_add(manager, &payload);
                    if result.is_ok() {
                        *draining = true;
                    }
                    result
                }
                "add_torrent" => {
                    let result = handle_add_torrent(manager, paths, &payload);
                    if result.is_ok() {
                        *draining = true;
                    }
                    result
                }
                "pause" | "resume" | "cancel" | "start_pending" => {
                    let result = handle_control(manager, method, &payload);
                    if result.is_ok() && matches!(method, "resume" | "start_pending") {
                        *draining = true;
                    }
                    result
                }
                other => Err(format!("unknown daemon method: {other}")),
            };
            match result {
                Ok(payload) => json!({"ok": true, "payload": payload}),
                Err(message) => json!({"ok": false, "error": "denied", "message": message}),
            }
        }
        Err(error) => json!({"ok": false, "error": "invalid", "message": error.to_string()}),
    };
    let line = serde_json::to_string(&response).map_err(|error| error.to_string())?;
    stream
        .write_all(format!("{line}\n").as_bytes())
        .map_err(|error| format!("write response: {error}"))?;
    Ok(())
}

// Keep AcquisitionStatus referenced so serde stays in the binary dependency
// graph even when the compiler can infer JSON via ToValue; this is also a
// compile-time check that status remains serializable for MCP payloads.
#[allow(dead_code)]
fn _status_is_serializable(status: &AcquisitionStatus) -> Result<String, serde_json::Error> {
    serde_json::to_string(status)
}
