//! Local IPC and CLI front doors for the Bluetooth controller host.
//!
//! `serve` is the Canvas/session-control socket. `ipc` is the Loam plugin
//! sidecar shape (`method` + `payload`, one JSON object per line). Both use the
//! same `ControllerService`, policy, handles, and BlueZ backend.

use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    os::unix::{fs::PermissionsExt, net::UnixListener, net::UnixStream},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use soil_bluetooth_host::{BluezBackend, ControllerService, Policy, wire_request};

fn usage() -> &'static str {
    r#"usage: loam-bluetooth-host serve --policy FILE [--socket PATH]
       loam-bluetooth-host ipc --policy FILE
       loam-bluetooth-host request --socket PATH METHOD [PAYLOAD_JSON]
       loam-bluetooth-host probe --policy FILE [--scan-ms N]

Methods: adapter.status, devices.known, devices.scan, devices.pair,
         devices.connect, links.disconnect, links.status, links.battery, max_links

The policy names the authorized Desktop ids. Pairing/connecting is refused for
any Desktop not listed. Discovery is bounded to 30 s and no device is trusted
or auto-connected."#
}

fn main() {
    if let Err(error) = run() {
        eprintln!("loam-bluetooth-host: {error:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(command) = args.first().map(String::as_str) else {
        println!("{}", usage());
        return Ok(());
    };
    if matches!(command, "help" | "--help" | "-h") {
        println!("{}", usage());
        return Ok(());
    }
    match command {
        "serve" => serve(&args[1..]),
        "ipc" => ipc(&args[1..]),
        "request" => request(&args[1..]),
        "probe" => probe(&args[1..]),
        other => bail!("unknown command {other:?}\n{}", usage()),
    }
}

fn take_option(args: &[String], name: &str) -> Result<Option<String>> {
    let mut i = 0;
    while i < args.len() {
        if args[i] == name {
            return Ok(Some(
                args.get(i + 1)
                    .with_context(|| format!("{name} requires a value"))?
                    .clone(),
            ));
        }
        i += 1;
    }
    Ok(None)
}

fn policy_path(args: &[String]) -> Result<PathBuf> {
    let path = take_option(args, "--policy")?
        .context("--policy FILE is required; the Desktop ACL is not implicit")?;
    Ok(PathBuf::from(path))
}

fn default_socket() -> PathBuf {
    if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(runtime).join("loam/bluetooth.sock");
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    home.join(".local/share/loam/bluetooth.sock")
}

fn serve(args: &[String]) -> Result<()> {
    let policy = Policy::load(policy_path(args)?)?;
    let socket = take_option(args, "--socket")?
        .map(PathBuf::from)
        .unwrap_or_else(default_socket);
    let mut service = ControllerService::new(BluezBackend::new()?, policy);
    let listener = bind_socket(&socket)?;
    eprintln!("loam-bluetooth-host: serving {}", socket.display());
    loop {
        let (stream, _) = listener.accept().context("accept Bluetooth client")?;
        if let Err(error) = handle_client(stream, &mut service) {
            eprintln!("loam-bluetooth-host: client: {error:#}");
        }
    }
}

fn ipc(args: &[String]) -> Result<()> {
    let policy = Policy::load(policy_path(args)?)?;
    let mut service = ControllerService::new(BluezBackend::new()?, policy);
    let stdin = std::io::stdin();
    let mut input = BufReader::new(stdin.lock());
    let mut stdout = std::io::stdout().lock();
    loop {
        let mut line = Vec::new();
        let read = input
            .by_ref()
            .take(4 * 1024 * 1024 + 1)
            .read_until(b'\n', &mut line)
            .context("read IPC request")?;
        if read == 0 {
            return Ok(());
        }
        if line.len() > 4 * 1024 * 1024 {
            let reply = br#"{"ok":false,"payload":null,"error":"invalid","message":"request exceeds 4 MiB"}"#;
            stdout.write_all(reply)?;
            stdout.write_all(b"\n")?;
            stdout.flush()?;
            continue;
        }
        while matches!(line.last(), Some(b'\n' | b'\r')) {
            line.pop();
        }
        if line.is_empty() {
            continue;
        }
        let reply = wire_request(&mut service, &line);
        stdout.write_all(&reply)?;
        stdout.write_all(b"\n")?;
        stdout.flush()?;
    }
}

fn request(args: &[String]) -> Result<()> {
    let mut socket = default_socket();
    let mut positional = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--socket" {
            socket = PathBuf::from(
                args.get(i + 1)
                    .with_context(|| "--socket requires a value")?,
            );
            i += 2;
        } else {
            positional.push(args[i].clone());
            i += 1;
        }
    }
    let method = positional.first().context("request METHOD")?.clone();
    let payload = positional
        .get(1)
        .map(|value| serde_json::from_str::<Value>(value))
        .transpose()
        .context("PAYLOAD_JSON")?
        .unwrap_or(Value::Null);
    let mut stream =
        UnixStream::connect(&socket).with_context(|| format!("connect {}", socket.display()))?;
    let line = serde_json::to_vec(&json!({"method": method, "payload": payload}))?;
    stream.write_all(&line)?;
    stream.write_all(b"\n")?;
    stream.flush()?;
    let mut response = String::new();
    BufReader::new(stream).read_line(&mut response)?;
    if response.trim().is_empty() {
        bail!("server closed without a response");
    }
    let value: Value = serde_json::from_str(&response)?;
    println!("{}", serde_json::to_string_pretty(&value)?);
    if value.get("ok").and_then(Value::as_bool) != Some(true) {
        std::process::exit(1);
    }
    Ok(())
}

fn probe(args: &[String]) -> Result<()> {
    let policy = Policy::load(policy_path(args)?)?;
    let mut service = ControllerService::new(BluezBackend::new()?, policy);
    let adapter = service.adapter()?;
    let desktop = take_option(args, "--desktop")?;
    let known = match desktop.as_deref() {
        Some(desktop) => service.known(desktop)?,
        None => Vec::new(),
    };
    let scanned = match take_option(args, "--scan-ms")? {
        Some(ms) => {
            let desktop = desktop.as_deref().context("--scan-ms requires --desktop")?;
            service.scan(desktop, ms.parse().context("--scan-ms N")?)?
        }
        None => Vec::new(),
    };
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "adapter": adapter,
            "known": known,
            "scanned": scanned,
        }))?
    );
    Ok(())
}

fn bind_socket(path: &Path) -> Result<UnixListener> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    if path.exists() {
        match UnixStream::connect(path) {
            Ok(_) => bail!("socket {} is already in use", path.display()),
            Err(_) => fs::remove_file(path)
                .with_context(|| format!("remove stale socket {}", path.display()))?,
        }
    }
    let listener = UnixListener::bind(path).with_context(|| format!("bind {}", path.display()))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .with_context(|| format!("chmod {}", path.display()))?;
    Ok(listener)
}

fn handle_client<B: soil_bluetooth_host::Backend>(
    stream: UnixStream,
    service: &mut ControllerService<B>,
) -> Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = Vec::new();
    reader
        .by_ref()
        .take(4 * 1024 * 1024 + 1)
        .read_until(b'\n', &mut line)
        .context("read client request")?;
    if line.is_empty() {
        return Ok(());
    }
    if line.len() > 4 * 1024 * 1024 {
        let mut stream = stream;
        stream.write_all(
            br#"{"ok":false,"payload":null,"error":"invalid","message":"request exceeds 4 MiB"}"#,
        )?;
        stream.write_all(b"\n")?;
        return Ok(());
    }
    while matches!(line.last(), Some(b'\n' | b'\r')) {
        line.pop();
    }
    let reply = wire_request(service, &line);
    let mut stream = stream;
    stream.write_all(&reply)?;
    stream.write_all(b"\n")?;
    stream.flush()?;
    Ok(())
}
