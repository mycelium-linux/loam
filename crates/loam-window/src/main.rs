//! Native window host for a Spore web surface.
//!
//! The window owns the webview. The Spore owns the HTML. The URL is the only
//! boundary between them; no component handle, filesystem path or credential
//! crosses it.

use std::{
    fs,
    path::PathBuf,
    process::ExitCode,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use tao::{
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoop},
    window::WindowBuilder,
};
use wry::WebViewBuilder;

#[derive(Debug)]
struct Args {
    url: String,
    title: String,
    size: (u32, u32),
    devtools: bool,
    headless: bool,
    probe: Option<PathBuf>,
    timeout_ms: u64,
}

fn usage() -> &'static str {
    "usage: loam-window --url URL [--title TITLE] [--size WxH] [--devtools] [--headless] [--probe PATH] [--timeout-ms N]"
}

fn parse_args() -> Result<Args> {
    let mut url = None;
    let mut title = "Loam".to_string();
    let mut size = (1000, 700);
    let mut devtools = false;
    let mut headless = false;
    let mut probe = None;
    let mut timeout_ms = 20_000;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--url" => url = Some(args.next().context("--url needs URL")?),
            "--title" => title = args.next().context("--title needs TITLE")?,
            "--size" => {
                let value = args.next().context("--size needs WxH")?;
                let (width, height) = value.split_once('x').context("--size needs WxH")?;
                size = (
                    width.parse().context("--size width")?,
                    height.parse().context("--size height")?,
                );
            }
            "--devtools" => devtools = true,
            "--headless" => headless = true,
            "--probe" => probe = Some(PathBuf::from(args.next().context("--probe needs PATH")?)),
            "--timeout-ms" => {
                timeout_ms = args
                    .next()
                    .context("--timeout-ms needs milliseconds")?
                    .parse()
                    .context("--timeout-ms milliseconds")?;
            }
            "-h" | "--help" => {
                println!("{}", usage());
                std::process::exit(0);
            }
            other => bail!("unknown option {other}"),
        }
    }
    Ok(Args {
        url: url.context("--url is required")?,
        title,
        size,
        devtools,
        headless,
        probe,
        timeout_ms,
    })
}

/// Runs inside the page. It reports once the canonical shell has either marked
/// itself ready or produced a canvas, so the host records a real load rather
/// than a navigation that merely started.
const PROBE_SCRIPT: &str = r#"
(() => {
  const send = () => {
    const status = document.getElementById('boot-status');
    window.ipc.postMessage(JSON.stringify({
      title: document.title,
      href: location.href,
      ready_state: document.readyState,
      boot_state: status ? status.dataset.state || null : null,
      boot_text: status ? status.innerText : null,
      canvas: !!document.querySelector('canvas'),
      mycelium_text: (document.body && document.body.innerText || '').includes('MYCELIUM'),
      body_text: (document.body && document.body.innerText || '').slice(0, 800)
    }));
  };
  const deadline = Date.now() + 10000;
  const tick = () => {
    const status = document.getElementById('boot-status');
    const ready = (status && status.dataset.state === 'ready') ||
      !!document.querySelector('canvas') || Date.now() >= deadline;
    if (ready) send(); else setTimeout(tick, 200);
  };
  if (document.readyState === 'complete') setTimeout(tick, 200);
  else addEventListener('load', () => setTimeout(tick, 200), { once: true });
})();
"#;

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or_default()
}

fn write_probe(path: &PathBuf, value: serde_json::Value) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, serde_json::to_vec_pretty(&value)?)?;
    Ok(())
}

fn run(args: Args) -> Result<()> {
    let event_loop = EventLoop::new();
    let window = WindowBuilder::new()
        .with_title(args.title.clone())
        .with_inner_size(tao::dpi::LogicalSize::new(args.size.0, args.size.1))
        .with_visible(!args.headless)
        .build(&event_loop)
        .context("create native window")?;
    let mut builder = WebViewBuilder::new().with_url(args.url.clone());
    if args.devtools {
        builder = builder.with_devtools(true);
    }
    builder = builder.with_navigation_handler(|url| {
        // A launcher asks its host window to go away after it has handed the
        // app to a new window. No other scheme is intercepted.
        if url == "loam://close" || url == "mycelium://close" {
            std::process::exit(0);
        }
        true
    });
    if let Some(probe) = args.probe.clone() {
        let probe_for_timeout = probe.clone();
        let url = args.url.clone();
        let title = args.title.clone();
        let size = args.size;
        let headless = args.headless;
        if args.timeout_ms > 0 {
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(args.timeout_ms));
                let receipt = serde_json::json!({
                    "schema_version": 1,
                    "kind": "wry-page-probe",
                    "engine": "wry",
                    "result": "timeout",
                    "headless": headless,
                    "url": url,
                    "title": title,
                    "size": [size.0, size.1],
                    "received_at_ms": now_ms(),
                });
                let _ = write_probe(&probe_for_timeout, receipt);
                std::process::exit(3);
            });
        }
        let url = args.url.clone();
        let title = args.title.clone();
        let size = args.size;
        let headless = args.headless;
        builder = builder
            .with_initialization_script(PROBE_SCRIPT)
            .with_ipc_handler(move |request| {
                let page = serde_json::from_str::<serde_json::Value>(request.body())
                    .unwrap_or_else(|_| serde_json::json!({ "raw": request.body() }));
                let receipt = serde_json::json!({
                    "schema_version": 1,
                    "kind": "wry-page-probe",
                    "engine": "wry",
                    "result": "loaded",
                    "headless": headless,
                    "url": url,
                    "title": title,
                    "size": [size.0, size.1],
                    "received_at_ms": now_ms(),
                    "page": page,
                });
                if let Err(error) = write_probe(&probe, receipt) {
                    eprintln!("loam-window: write probe: {error:#}");
                    std::process::exit(2);
                }
                std::process::exit(0);
            });
    }
    let webview = builder.build(&window).context("create webview")?;
    let _ = &webview;
    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        if let Event::WindowEvent {
            event: WindowEvent::CloseRequested,
            ..
        } = event
        {
            *control_flow = ControlFlow::Exit;
        }
    });
}

fn main() -> ExitCode {
    match parse_args().and_then(run) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("loam-window: {error:#}");
            ExitCode::FAILURE
        }
    }
}
