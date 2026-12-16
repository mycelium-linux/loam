//! Native window host for a Spore web surface.
//!
//! The window owns the webview. The Spore owns the HTML. The URL is the only
//! boundary between them; no component handle, filesystem path or credential
//! crosses it.

use std::{process::ExitCode, thread, time::Duration};

use anyhow::{Context, Result, bail};
use tao::{
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder},
    window::WindowBuilder,
};
use wry::WebViewBuilder;

#[derive(Debug)]
enum UserEvent {
    Reload,
}

struct Args {
    url: String,
    title: String,
    size: (u32, u32),
    devtools: bool,
    reload_ms: Option<u64>,
}

fn usage() -> &'static str {
    "usage: loam-window --url URL [--title TITLE] [--size WxH] [--devtools] [--reload-ms N]"
}

fn parse_args() -> Result<Args> {
    let mut url = None;
    let mut title = "Loam".to_string();
    let mut size = (1000, 700);
    let mut devtools = false;
    let mut reload_ms = None;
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
            "--reload-ms" => {
                let value: u64 = args
                    .next()
                    .context("--reload-ms needs milliseconds")?
                    .parse()
                    .context("--reload-ms milliseconds")?;
                if value < 100 {
                    bail!("--reload-ms must be at least 100");
                }
                reload_ms = Some(value);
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
        reload_ms,
    })
}

fn run(args: Args) -> Result<()> {
    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    if let Some(interval) = args.reload_ms {
        let proxy = event_loop.create_proxy();
        thread::spawn(move || loop {
            thread::sleep(Duration::from_millis(interval));
            if proxy.send_event(UserEvent::Reload).is_err() {
                break;
            }
        });
    }
    let window = WindowBuilder::new()
        .with_title(args.title)
        .with_inner_size(tao::dpi::LogicalSize::new(args.size.0, args.size.1))
        .build(&event_loop)
        .context("create native window")?;
    let mut builder = WebViewBuilder::new().with_url(args.url);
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
    let webview = builder.build(&window).context("create webview")?;
    let _ = &webview;
    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => *control_flow = ControlFlow::Exit,
            Event::UserEvent(UserEvent::Reload) => {
                let _ = webview.reload();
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
