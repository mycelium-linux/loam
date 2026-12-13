//! Native sidecar behind the `soil:live-media` plugin adapter.
//!
//! stdin/stdout are the `loam:plugin/ipc` surface. An optional TCP listener is
//! the anycast control surface. The sidecar owns media children, lease renewal,
//! epoch fencing and health withdrawal; the adapter owns none of that.

use std::{
    io::{BufRead, Write},
    net::TcpListener,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

use loam_live_media::{
    LiveMedia, ManagerConfig,
    control::{handle_line, serve},
};

fn main() {
    if let Err(error) = run() {
        eprintln!("loam-live-media: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let mut config_path: Option<PathBuf> = None;
    let mut control_listen_override: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--config" => {
                config_path = Some(PathBuf::from(args.get(i + 1).ok_or("--config PATH")?));
                i += 2;
            }
            "--control-listen" => {
                control_listen_override =
                    Some(args.get(i + 1).ok_or("--control-listen HOST:PORT")?.clone());
                i += 2;
            }
            "--help" | "-h" => {
                println!(
                    "usage: loam-live-media [--config CONFIG.json] [--control-listen HOST:PORT]\n\
                     config defaults to $LOAM_LIVE_MEDIA_CONFIG or ./live-media.json"
                );
                return Ok(());
            }
            other => return Err(format!("unknown argument {other}").into()),
        }
    }
    let path = config_path
        .or_else(|| std::env::var_os("LOAM_LIVE_MEDIA_CONFIG").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("live-media.json"));
    let mut config: ManagerConfig = serde_json::from_slice(&std::fs::read(&path)?)?;
    if let Some(listen) = control_listen_override {
        config.control_listen = Some(listen);
    }
    let manager = Arc::new(Mutex::new(LiveMedia::new(config.clone())?));
    if let Some(listen) = &config.control_listen {
        let listener = TcpListener::bind(listen)?;
        let manager = manager.clone();
        thread::Builder::new()
            .name("live-media-control".into())
            .spawn(move || serve(listener, manager))?;
    }
    let stop = Arc::new(AtomicBool::new(false));
    let supervisor_stop = stop.clone();
    let supervisor_manager = manager.clone();
    thread::Builder::new()
        .name("live-media-health".into())
        .spawn(move || {
            while !supervisor_stop.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(500));
                if let Ok(mut manager) = supervisor_manager.lock() {
                    let _ = manager.poll_health();
                }
            }
        })?;

    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let reply = handle_line(&manager, line.as_bytes());
        writeln!(stdout, "{reply}")?;
        stdout.flush()?;
        if reply["payload"]["state"] == "stopped" {
            break;
        }
    }
    stop.store(true, Ordering::Release);
    if let Ok(mut manager) = manager.lock() {
        let _ = manager.shutdown();
    }
    Ok(())
}
