//! Native window host for a Spore web surface.
//!
//! The window owns the webview. The Spore owns the HTML. The URL is the only
//! boundary between them; no component handle, filesystem path or credential
//! crosses it.

use std::{
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::ExitCode,
    thread,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use tao::{
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder},
    window::WindowBuilder,
};
use wry::WebViewBuilder;

#[derive(Debug)]
struct Args {
    url: String,
    title: String,
    size: (u32, u32),
    devtools: bool,
    image: Option<String>,
    image_socket: Option<PathBuf>,
    poll_ms: u64,
    show_generation: bool,
    floating: bool,
    focus: bool,
}

const GENERATION_OVERLAY: &str = r#"
window.addEventListener('load', function () {
  try {
    var generation = localStorage.getItem('loam-image-generation');
    if (!generation) return;
    var badge = document.createElement('div');
    badge.id = 'loam-generation';
    badge.textContent = 'Loam image generation ' + generation;
    badge.style.cssText = 'position:fixed;right:12px;bottom:12px;z-index:2147483647;background:#0b0f14;color:#9fe;padding:6px 10px;font:12px ui-monospace,monospace;border:1px solid #345;border-radius:6px;box-shadow:0 2px 8px #0008';
    document.documentElement.appendChild(badge);
  } catch (e) {}
});
"#;

#[derive(Debug)]
enum UserEvent {
    Reload(u64),
}

fn usage() -> &'static str {
    "usage: loam-window --url URL [--title TITLE] [--size WxH] [--devtools]\n                     [--image ID] [--image-socket PATH] [--poll-ms N]\n                     [--floating] [--focus]"
}

fn default_socket() -> PathBuf {
    if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR").filter(|value| !value.is_empty()) {
        return PathBuf::from(runtime).join("loam/loamd.sock");
    }
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local/share/loam/loamd.sock")
}

fn image_generation(socket: &Path, image: &str) -> Result<u64> {
    let mut stream =
        UnixStream::connect(socket).with_context(|| format!("connect to {}", socket.display()))?;
    let line = serde_json::json!({"op": "image-status", "id": image}).to_string();
    stream.write_all(line.as_bytes())?;
    stream.write_all(b"\n")?;
    stream.flush()?;
    let mut response = String::new();
    BufReader::new(stream).read_line(&mut response)?;
    let value: serde_json::Value = serde_json::from_str(&response)?;
    if value["ok"] != true {
        bail!(
            "{}",
            value["error"]
                .as_str()
                .unwrap_or("image status was refused")
        );
    }
    value["data"]["runtime"]["generation"]
        .as_u64()
        .or_else(|| value["data"]["view"]["generation"].as_u64())
        .context("image status has no generation")
}

fn parse_args() -> Result<Args> {
    let mut url = None;
    let mut title = "Loam".to_string();
    let mut size = (1000, 700);
    let mut devtools = false;
    let mut image = None;
    let mut image_socket = None;
    let mut poll_ms = 250;
    let mut show_generation = false;
    let mut floating = false;
    let mut focus = false;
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
            "--image" => image = Some(args.next().context("--image needs ID")?),
            "--image-socket" => {
                image_socket = Some(PathBuf::from(
                    args.next().context("--image-socket needs PATH")?,
                ))
            }
            "--poll-ms" => {
                poll_ms = args
                    .next()
                    .context("--poll-ms needs N")?
                    .parse()
                    .context("--poll-ms needs N")?
            }
            "--show-generation" => show_generation = true,
            "--floating" => floating = true,
            "--focus" => focus = true,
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
        image,
        image_socket,
        poll_ms,
        show_generation,
        floating,
        focus,
    })
}

fn run(args: Args) -> Result<()> {
    let mut event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    #[cfg(target_os = "macos")]
    {
        use tao::platform::macos::{ActivationPolicy, EventLoopExtMacOS};
        event_loop.set_activation_policy(ActivationPolicy::Regular);
        // Do not steal activation from the app the user is already using.
        event_loop.set_activate_ignoring_other_apps(false);
    }
    if let Some(image) = args.image.clone() {
        let socket = args.image_socket.clone().unwrap_or_else(default_socket);
        let proxy = event_loop.create_proxy();
        let poll = Duration::from_millis(args.poll_ms.max(50));
        thread::spawn(move || {
            let mut last = None;
            loop {
                match image_generation(&socket, &image) {
                    Ok(generation) => {
                        if last.is_some_and(|previous| previous != generation) {
                            let _ = proxy.send_event(UserEvent::Reload(generation));
                        }
                        last = Some(generation);
                    }
                    Err(error) => eprintln!("loam-window: image status: {error:#}"),
                }
                thread::sleep(poll);
            }
        });
    }
    let window = WindowBuilder::new()
        .with_title(args.title)
        .with_inner_size(tao::dpi::LogicalSize::new(args.size.0, args.size.1))
        .with_resizable(true)
        .with_minimizable(true)
        .with_maximizable(true)
        .with_closable(true)
        .with_always_on_top(args.floating)
        .with_focused(args.focus)
        .build(&event_loop)
        .context("create native window")?;
    let mut builder = WebViewBuilder::new().with_url(args.url);
    if args.devtools {
        builder = builder.with_devtools(true);
    }
    if args.show_generation {
        builder = builder.with_initialization_script(GENERATION_OVERLAY);
    }
    builder = builder.with_navigation_handler(|url| {
        // A launcher asks its host window to go away after it has handed the
        // app to a new window. No other scheme is intercepted.
        if url == "loam://close" || url == "mycelium://close" {
            std::process::exit(0);
        }
        true
    });
    let webview = builder.build(&window).context("create webview")?;
    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => *control_flow = ControlFlow::Exit,
            Event::UserEvent(UserEvent::Reload(generation)) => {
                let script = format!(
                    "localStorage.setItem('loam-image-generation', '{generation}'); window.location.reload();"
                );
                if let Err(error) = webview.evaluate_script(&script) {
                    eprintln!("loam-window: reload generation {generation}: {error}");
                } else {
                    eprintln!("loam-window: reloaded generation {generation}");
                }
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
