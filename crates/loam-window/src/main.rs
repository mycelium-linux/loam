//! Native window host for a Spore web surface.
//!
//! The window owns the webview. The Spore owns the HTML. The URL is the only
//! boundary between them; no component handle, filesystem path or credential
//! crosses it.
//!
//! The host adds one small, shared UI layer before the page runs: semantic
//! `--soil-*` tokens, a `data-soil-host` marker, and `window.soilHost` for the
//! one host interaction a web surface needs (closing its own window). Pages
//! remain the owner of their layout and colour. `--probe` evaluates a fixed
//! read-only script after the page loads so a headless test can prove the real
//! Wry host rendered real content.

use std::{path::PathBuf, process::ExitCode, time::Duration};

use anyhow::{Context, Result, bail};
use tao::{
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoop, EventLoopBuilder},
    window::WindowBuilder,
};
use wry::{PageLoadEvent, WebViewBuilder};

#[derive(Debug)]
struct Args {
    url: String,
    title: String,
    size: (u32, u32),
    devtools: bool,
    probe: bool,
    probe_out: Option<PathBuf>,
}

fn usage() -> &'static str {
    "usage: loam-window --url URL [--title TITLE] [--size WxH] [--devtools] [--probe] [--probe-out FILE]"
}

fn parse_args() -> Result<Args> {
    let mut url = None;
    let mut title = "Loam".to_string();
    let mut size = (1000, 700);
    let mut devtools = false;
    let mut probe = false;
    let mut probe_out = None;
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
            "--probe" => probe = true,
            "--probe-out" => {
                probe = true;
                probe_out = Some(PathBuf::from(
                    args.next().context("--probe-out needs FILE")?,
                ));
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
        probe,
        probe_out,
    })
}

#[derive(Debug, Clone, Copy)]
enum UserEvent {
    Probe,
    ProbeTimeout,
}

fn platform() -> &'static str {
    if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        "linux"
    }
}

const HOST_BOOTSTRAP: &str = r#"
(() => {
  const root = document.documentElement;
  if (!root) return;
  const platform = "__SOIL_PLATFORM__";
  const tokens = {
    "--soil-space-1": "4px",
    "--soil-space-2": "8px",
    "--soil-space-3": "12px",
    "--soil-space-4": "16px",
    "--soil-radius-sm": "7px",
    "--soil-radius-md": "9px",
    "--soil-radius-lg": "12px",
    "--soil-control-height": "36px",
    "--soil-focus-width": "2px",
    "--soil-focus-offset": "2px",
    "--soil-focus-color": "currentColor",
    "--soil-tap-highlight": "transparent"
  };
  root.dataset.soilHost = "wry";
  root.dataset.soilPlatform = platform;
  const tokenCss = Object.entries(tokens).map(([name, value]) => `${name}: ${value};`).join(" ");
  Object.defineProperty(window, "soilHost", {
    value: Object.freeze({
      name: "loam-window",
      platform,
      tokens: Object.freeze({ ...tokens }),
      close() { location.href = "loam://close"; }
    }),
    configurable: false,
    writable: false
  });
  const attach = () => {
    if (document.getElementById("soil-host-ui")) return;
    const style = document.createElement("style");
    style.id = "soil-host-ui";
    style.textContent = `
      :where(:root) { ${tokenCss} }
      :where(html) { -webkit-tap-highlight-color: var(--soil-tap-highlight); }
      :where(:focus-visible) { outline: var(--soil-focus-width) solid var(--soil-focus-color); outline-offset: var(--soil-focus-offset); }
      @media (prefers-reduced-motion: reduce) {
        :where(*, *::before, *::after) { scroll-behavior: auto !important; }
      }
    `;
    (document.head || root).append(style);
    window.dispatchEvent(new CustomEvent("soilhostready", { detail: { platform } }));
  };
  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", attach, { once: true });
  } else {
    attach();
  }
})();
"#;

const PROBE_SCRIPT: &str = r#"
(() => {
  const root = document.documentElement;
  const css = getComputedStyle(root);
  const body = document.body ? document.body.innerText : "";
  return {
    url: location.href,
    title: document.title,
    ready: document.readyState,
    host: root.getAttribute("data-soil-host"),
    platform: root.getAttribute("data-soil-platform"),
    radius: css.getPropertyValue("--soil-radius-md").trim(),
    control: css.getPropertyValue("--soil-control-height").trim(),
    focus: css.getPropertyValue("--soil-focus-width").trim(),
    readyEvent: typeof window.soilHost === "object" && window.soilHost.name === "loam-window",
    rows: document.querySelectorAll(".row,.card,.doc-list button,.tag").length,
    sheets: document.querySelectorAll("table.sheet").length,
    cells: document.querySelectorAll(".cell-input").length,
    text: body.replace(/\s+/g, " ").trim().slice(0, 180)
  };
})()
"#;

fn run(args: Args) -> Result<()> {
    let event_loop: EventLoop<UserEvent> = EventLoopBuilder::with_user_event().build();
    let probe_proxy = event_loop.create_proxy();
    let timeout_proxy = event_loop.create_proxy();
    let window = WindowBuilder::new()
        .with_title(args.title)
        .with_inner_size(tao::dpi::LogicalSize::new(args.size.0, args.size.1))
        .build(&event_loop)
        .context("create native window")?;
    let bootstrap = HOST_BOOTSTRAP.replace("__SOIL_PLATFORM__", platform());
    let mut builder = WebViewBuilder::new()
        .with_url(args.url)
        .with_initialization_script(bootstrap);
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
    if args.probe {
        builder = builder.with_on_page_load_handler(move |event, url| {
            if !matches!(event, PageLoadEvent::Finished) {
                return;
            }
            eprintln!("loam-window: probe page loaded: {url}");
            let proxy = probe_proxy.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(900));
                let _ = proxy.send_event(UserEvent::Probe);
            });
        });
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(20));
            let _ = timeout_proxy.send_event(UserEvent::ProbeTimeout);
        });
    }
    let webview = builder.build(&window).context("create webview")?;
    let probe_out = args.probe_out.clone();
    let probe = args.probe;
    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                *control_flow = ControlFlow::Exit;
            }
            Event::UserEvent(UserEvent::Probe) if probe => {
                let out = probe_out.clone();
                let evaluate = webview.evaluate_script_with_callback(PROBE_SCRIPT, move |json| {
                    let line = format!("SOIL_PROBE {json}\n");
                    let result = match &out {
                        Some(path) => std::fs::write(path, &line),
                        None => {
                            print!("{line}");
                            Ok(())
                        }
                    };
                    if let Err(error) = result {
                        eprintln!("loam-window: write probe: {error}");
                        std::process::exit(2);
                    }
                    std::process::exit(0);
                });
                if let Err(error) = evaluate {
                    eprintln!("loam-window: probe failed: {error}");
                    std::process::exit(2);
                }
            }
            Event::UserEvent(UserEvent::ProbeTimeout) if probe => {
                eprintln!("loam-window: probe timed out before the page reported a result");
                std::process::exit(2);
            }
            _ => {}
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bootstrap_declares_shared_tokens_and_platform() {
        let script = HOST_BOOTSTRAP.replace("__SOIL_PLATFORM__", "macos");
        assert!(script.contains("--soil-control-height"));
        assert!(script.contains("--soil-focus-width"));
        assert!(script.contains("dataset.soilHost"));
        assert!(script.contains("dataset.soilPlatform"));
        assert!(script.contains("Object.defineProperty(window, \"soilHost\""));
        assert!(script.contains("platform = \"macos\""));
        assert!(!script.contains("__SOIL_PLATFORM__"));
    }
}
