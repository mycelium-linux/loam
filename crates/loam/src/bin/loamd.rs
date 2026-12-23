// SPDX-License-Identifier: MIT OR Apache-2.0
//! The per-user loam supervisor and its local control client.

use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

use anyhow::{Context, Result, bail};
use soil::{
    command::RecordsBinding,
    config::Config,
    daemon::{self, Options, Request},
};

const DEFAULT_MAX_INSTANCES: usize = 8;

fn usage() -> &'static str {
    r#"usage: loamd [serve] [--config FILE] [--socket PATH] [--root DIR]...
                     [--log-dir DIR] [--log-max-bytes N] [--log-keep N]
                     [--mycelium-home DIR] [--no-publish-leases]
                     [--session-root DIR] [--soil-root DIR] [--soil-lang PATH]
                     [--wt-listen ADDR] [--wt-public-url URL] [--ffmpeg PATH]
                     [--arcade-lifecycle-runtime PATH] [--arcade-lifecycle-state FILE]
                     [--arcade-lifecycle-reservation-hook PATH] [--arcade-lifecycle-display DISPLAY]
                     [--arcade-first-frame-timeout-ms N] [--arcade-reconnect-grace-ms N]
                     [--arcade-quit-grace-ms N]
       loamd start COMMAND [ARGS...] [--id ID] [--context ID] [--socket PATH]
       loamd install plan|apply|update PATH [--root DIR] [--allow-unsigned-dev] [--provider-root DIR]... [--socket PATH]
       loamd install uninstall ID [--root DIR] [--socket PATH]
       loamd image plan SPORE [--socket PATH]
       loamd image start SPORE [--id ID] [--context ID] [--socket PATH]
       loamd image eval ID SOURCE [--actor NAME] [--expect GENERATION] [--request-id ID] [--socket PATH]
       loamd image status ID [--socket PATH]
       loamd image stop ID [--socket PATH]
       loamd image list [--socket PATH]
       loamd window start URL [--id ID] [--title TITLE] [--size WxH] [--socket PATH]
       loamd window list [--socket PATH]
       loamd window stop ID [--socket PATH]
       loamd status [--socket PATH]
       loamd operations [--socket PATH]
       loamd surface list [--socket PATH]
       loamd surface start ID [--title TITLE] [--size WxH] [--socket PATH]
       loamd surface update ID --payload FILE [--socket PATH]
       loamd surface events ID [--timeout-ms N] [--socket PATH]
       loamd surface focus ID [--socket PATH]
       loamd surface place ID [--display N] [--region REGION] [--margin N] [--socket PATH]
       loamd surface close ID [--socket PATH]
       loamd surface close-orphan ID [--socket PATH]
       loamd list|ping|inspect ID|logs ID|stop ID|reload|shutdown [--socket PATH]"#
}

fn main() {
    if let Err(error) = run() {
        eprintln!("loamd: {error:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args
        .first()
        .is_some_and(|arg| matches!(arg.as_str(), "help" | "--help" | "-h"))
    {
        println!("{}", usage());
        return Ok(());
    }
    let (operation, args) = match args.first().map(String::as_str) {
        Some(
            operation @ ("serve" | "ping" | "list" | "status" | "inspect" | "logs" | "start"
            | "stop" | "reload" | "shutdown" | "image" | "window" | "install"
            | "operations" | "surface"),
        ) => (operation.to_string(), args[1..].to_vec()),
        _ => ("serve".to_string(), args),
    };

    if operation == "serve" {
        let options = parse_options(&args)?;
        return daemon::serve(options);
    }

    if operation == "image" {
        let (socket, request) = parse_image(&args)?;
        let response = daemon::request(&socket, &request)?;
        println!("{}", serde_json::to_string_pretty(&response)?);
        if response["ok"] == false {
            std::process::exit(1);
        }
        return Ok(());
    }

    if operation == "install" {
        let (socket, request) = parse_install(&args)?;
        let response = daemon::request(&socket, &request)?;
        println!("{}", serde_json::to_string_pretty(&response)?);
        if response["ok"] == false {
            std::process::exit(1);
        }
        return Ok(());
    }

    if operation == "window" {
        let (socket, request) = parse_window(&args)?;
        let response = daemon::request(&socket, &request)?;
        println!("{}", serde_json::to_string_pretty(&response)?);
        if response["ok"] == false {
            std::process::exit(1);
        }
        return Ok(());
    }

    if operation == "surface" {
        let (socket, request) = parse_surface(&args)?;
        let response = daemon::request(&socket, &request)?;
        println!("{}", serde_json::to_string_pretty(&response)?);
        if response["ok"] == false {
            std::process::exit(1);
        }
        return Ok(());
    }

    let (socket, request) = parse_client(&operation, &args)?;
    let response = daemon::request(&socket, &request)?;
    println!("{}", serde_json::to_string_pretty(&response)?);
    if response["ok"] == false {
        std::process::exit(1);
    }
    Ok(())
}

fn parse_options(args: &[String]) -> Result<Options> {
    let config = match config_path(args)? {
        Some(path) => Config::load(&path)?,
        None => Config::default(),
    };
    let mut socket = config.socket.unwrap_or_else(daemon::default_socket);
    let mut roots = config.roots;
    let mut max_instances = config.max_instances.unwrap_or(DEFAULT_MAX_INSTANCES);
    let mut records_root = None;
    let mut book = None;
    let mut collection = None;
    let mut unibus_config = None;
    let mut web_listen = config.web_listen;
    let mut image_runtime = config.image_runtime;
    let mut window_runtime = config.window_runtime;
    let mut canvas_ui_socket = config.canvas_ui_socket;
    let mut canvas_control_socket = config.canvas_control_socket;
    let mut log_dir = config.log_root;
    let mut log_max_bytes = config.log_max_bytes.unwrap_or(soil::log::DEFAULT_MAX_BYTES);
    let mut log_keep = config.log_keep.unwrap_or(soil::log::DEFAULT_KEEP);
    let mut mycelium_home = config.mycelium_home;
    let mut publish_leases = config.publish_leases.unwrap_or(true);
    let mut session_root = None;
    let mut soil_root = None;
    let mut soil_lang = None;
    let mut wt_listen = None;
    let mut wt_public_url = None;
    let mut ffmpeg_bin = None;
    let mut arcade_lifecycle_runtime = None;
    let mut arcade_lifecycle_state = None;
    let mut arcade_lifecycle_reservation_hook = None;
    let mut arcade_lifecycle_display = None;
    let mut arcade_lifecycle_first_frame_timeout_ms = None;
    let mut arcade_lifecycle_reconnect_grace_ms = None;
    let mut arcade_lifecycle_quit_grace_ms = None;
    let mut arcade_lifecycle_render_watchdog_ms = None;
    let mut arcade_lifecycle_render_watchdog_misses = None;
    let stream = config.stream.clone();
    let mut roots_from_cli = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--config" => {
                // Loaded before the loop, so this only consumes its value.
                let _ = args.get(i + 1).context("--config FILE")?;
                i += 2;
            }
            "--socket" => {
                socket = PathBuf::from(args.get(i + 1).context("--socket PATH")?);
                i += 2;
            }
            "--root" => {
                if !roots_from_cli {
                    roots.clear();
                    roots_from_cli = true;
                }
                roots.push(PathBuf::from(args.get(i + 1).context("--root DIR")?));
                i += 2;
            }
            "--max-instances" => {
                max_instances = args
                    .get(i + 1)
                    .context("--max-instances N")?
                    .parse()
                    .context("--max-instances N")?;
                i += 2;
            }
            "--records-root" => {
                records_root = Some(PathBuf::from(
                    args.get(i + 1).context("--records-root DIR")?,
                ));
                i += 2;
            }
            "--book" => {
                book = Some(args.get(i + 1).context("--book ID")?.clone());
                i += 2;
            }
            "--collection" => {
                collection = Some(args.get(i + 1).context("--collection NAME")?.clone());
                i += 2;
            }
            "--unibus-config" => {
                unibus_config = Some(PathBuf::from(
                    args.get(i + 1).context("--unibus-config FILE")?,
                ));
                i += 2;
            }
            "--web-listen" => {
                web_listen = Some(args.get(i + 1).context("--web-listen ADDR")?.clone());
                i += 2;
            }
            "--image-runtime" => {
                image_runtime = Some(PathBuf::from(
                    args.get(i + 1).context("--image-runtime PATH")?,
                ));
                i += 2;
            }
            "--window-runtime" => {
                window_runtime = Some(PathBuf::from(
                    args.get(i + 1).context("--window-runtime PATH")?,
                ));
                i += 2;
            }
            "--canvas-ui-socket" => {
                canvas_ui_socket = Some(PathBuf::from(
                    args.get(i + 1).context("--canvas-ui-socket PATH")?,
                ));
                i += 2;
            }
            "--canvas-control-socket" => {
                canvas_control_socket = Some(PathBuf::from(
                    args.get(i + 1).context("--canvas-control-socket PATH")?,
                ));
                i += 2;
            }
            "--log-dir" => {
                log_dir = Some(PathBuf::from(args.get(i + 1).context("--log-dir DIR")?));
                i += 2;
            }
            "--log-max-bytes" => {
                log_max_bytes = args
                    .get(i + 1)
                    .context("--log-max-bytes N")?
                    .parse()
                    .context("--log-max-bytes N")?;
                i += 2;
            }
            "--log-keep" => {
                log_keep = args
                    .get(i + 1)
                    .context("--log-keep N")?
                    .parse()
                    .context("--log-keep N")?;
                i += 2;
            }
            "--mycelium-home" => {
                mycelium_home = Some(PathBuf::from(
                    args.get(i + 1).context("--mycelium-home DIR")?,
                ));
                i += 2;
            }
            "--no-publish-leases" => {
                publish_leases = false;
                i += 1;
            }
            "--session-root" => {
                session_root = Some(PathBuf::from(
                    args.get(i + 1).context("--session-root DIR")?,
                ));
                i += 2;
            }
            "--soil-root" => {
                soil_root = Some(PathBuf::from(args.get(i + 1).context("--soil-root DIR")?));
                i += 2;
            }
            "--soil-lang" => {
                soil_lang = Some(PathBuf::from(args.get(i + 1).context("--soil-lang PATH")?));
                i += 2;
            }
            "--wt-listen" => {
                wt_listen = Some(args.get(i + 1).context("--wt-listen ADDR")?.clone());
                i += 2;
            }
            "--wt-public-url" => {
                wt_public_url = Some(args.get(i + 1).context("--wt-public-url URL")?.clone());
                i += 2;
            }
            "--ffmpeg" => {
                ffmpeg_bin = Some(PathBuf::from(args.get(i + 1).context("--ffmpeg PATH")?));
                i += 2;
            }
            "--arcade-lifecycle-runtime" => {
                arcade_lifecycle_runtime = Some(PathBuf::from(
                    args.get(i + 1).context("--arcade-lifecycle-runtime PATH")?,
                ));
                i += 2;
            }
            "--arcade-lifecycle-state" => {
                arcade_lifecycle_state = Some(PathBuf::from(
                    args.get(i + 1).context("--arcade-lifecycle-state FILE")?,
                ));
                i += 2;
            }
            "--arcade-lifecycle-reservation-hook" => {
                arcade_lifecycle_reservation_hook = Some(PathBuf::from(
                    args.get(i + 1)
                        .context("--arcade-lifecycle-reservation-hook PATH")?,
                ));
                i += 2;
            }
            "--arcade-lifecycle-display" => {
                arcade_lifecycle_display = Some(
                    args.get(i + 1)
                        .context("--arcade-lifecycle-display DISPLAY")?
                        .clone(),
                );
                i += 2;
            }
            "--arcade-first-frame-timeout-ms" => {
                arcade_lifecycle_first_frame_timeout_ms = Some(
                    args.get(i + 1)
                        .context("--arcade-first-frame-timeout-ms N")?
                        .parse()
                        .context("--arcade-first-frame-timeout-ms N")?,
                );
                i += 2;
            }
            "--arcade-reconnect-grace-ms" => {
                arcade_lifecycle_reconnect_grace_ms = Some(
                    args.get(i + 1)
                        .context("--arcade-reconnect-grace-ms N")?
                        .parse()
                        .context("--arcade-reconnect-grace-ms N")?,
                );
                i += 2;
            }
            "--arcade-quit-grace-ms" => {
                arcade_lifecycle_quit_grace_ms = Some(
                    args.get(i + 1)
                        .context("--arcade-quit-grace-ms N")?
                        .parse()
                        .context("--arcade-quit-grace-ms N")?,
                );
                i += 2;
            }
            "--arcade-render-watchdog-ms" => {
                arcade_lifecycle_render_watchdog_ms = Some(
                    args.get(i + 1)
                        .context("--arcade-render-watchdog-ms N")?
                        .parse()
                        .context("--arcade-render-watchdog-ms N")?,
                );
                i += 2;
            }
            "--arcade-render-watchdog-misses" => {
                arcade_lifecycle_render_watchdog_misses = Some(
                    args.get(i + 1)
                        .context("--arcade-render-watchdog-misses N")?
                        .parse()
                        .context("--arcade-render-watchdog-misses N")?,
                );
                i += 2;
            }
            other => bail!("unknown loamd option {other}"),
        }
    }

    if roots.is_empty() {
        let command_root = std::env::var_os("FUNGOS_COMMAND_ROOT")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .unwrap_or_default()
                    .join(".local/share/fungos/commands")
            });
        roots = soil::command::roots(command_root);
    }
    let records = match (records_root, book, collection) {
        (Some(root), Some(book), Some(collection)) => Some(RecordsBinding {
            root,
            book,
            collection,
        }),
        (None, None, None) => None,
        _ => bail!("records binding needs --records-root, --book and --collection"),
    };
    // LOAM_WAKE_UNIBUS_CONFIG first: plain UNIBUS_CONFIG is inherited by
    // image children, which then register competing sessions under the
    // wake consumer identity and evict loamd's hub connection slot
    // (live 2026-12-23: completion frames matched no live node).
    let bus = match unibus_config.or_else(|| {
        std::env::var_os("LOAM_WAKE_UNIBUS_CONFIG")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("UNIBUS_CONFIG")
                    .filter(|value| !value.is_empty())
                    .map(PathBuf::from)
            })
    }) {
        Some(path) => {
            Some(Arc::new(soil::UnibusBus::from_config_file(&path)?) as Arc<dyn soil::Bus>)
        }
        None => None,
    };

    // Resident Unibus wake (opt-in): block on the retained log and
    // append one receipt per exactly-once completion frame. The
    // director consumes receipts / the retained cursor; loamd itself
    // owns no review or task semantics.
    if let (Some(bus), Some(state_file)) = (
        bus.clone(),
        std::env::var_os("LOAM_WAKE_STATE_FILE")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from),
    ) {
        let receipt_file = std::env::var_os("LOAM_WAKE_RECEIPT_FILE")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| state_file.with_extension("receipts.jsonl"));
        let dispatcher = std::sync::Arc::new(soil::wake::WakeDispatcher::new(
            bus,
            vec![soil::wake::COMPLETION_KIND.to_string()],
            state_file,
        ));
        let (_stop, _handle) = dispatcher.spawn(move |frame| {
            use std::io::Write as _;
            let body: serde_json::Value =
                serde_json::from_slice(&frame.body).unwrap_or_default();
            let receipt = serde_json::json!({
                "kind": frame.kind,
                "producer": frame.producer,
                "issued_at_ms": frame.issued_at_ms,
                "dedupe_key": soil::wake::dedupe_key(frame),
                "body": body,
            });
            if let Some(parent) = receipt_file.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&receipt_file)
                .and_then(|mut file| writeln!(file, "{receipt}"))
                .map_err(|error| error.to_string())?;
            tracing::info!(kind = %frame.kind, "unibus wake receipt recorded");
            Ok(())
        });
        // Resident for the life of loamd; the thread is detached and
        // its state file is the resubscribe checkpoint.
        std::mem::forget(_handle);
    }

    Ok(Options {
        socket,
        roots,
        records,
        bus,
        max_instances,
        image_runtime,
        window_runtime,
        canvas_ui_socket,
        canvas_control_socket,
        web_listen,
        log_root: log_dir,
        log_max_bytes,
        log_keep,
        mycelium_home,
        publish_leases,
        session_root,
        soil_root,
        soil_lang,
        wt_listen,
        wt_public_url,
        ffmpeg_bin,
        arcade_lifecycle_runtime,
        arcade_lifecycle_state,
        arcade_lifecycle_reservation_hook,
        arcade_lifecycle_display,
        arcade_lifecycle_first_frame_timeout_ms,
        arcade_lifecycle_reconnect_grace_ms,
        arcade_lifecycle_quit_grace_ms,
        arcade_lifecycle_render_watchdog_ms,
        arcade_lifecycle_render_watchdog_misses,
        stream,
    })
}

fn config_path(args: &[String]) -> Result<Option<PathBuf>> {
    let mut explicit = None;
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--config" {
            let path = PathBuf::from(args.get(i + 1).context("--config FILE")?);
            if explicit.replace(path).is_some() {
                bail!("--config may be given once");
            }
            i += 2;
        } else {
            i += 1;
        }
    }
    if explicit.is_some() {
        return Ok(explicit);
    }
    if let Some(path) = std::env::var_os("LOAM_CONFIG").filter(|value| !value.is_empty()) {
        return Ok(Some(PathBuf::from(path)));
    }
    Ok(Config::default_path().filter(|path| path.is_file()))
}

fn parse_image(args: &[String]) -> Result<(PathBuf, Request)> {
    let mut socket = daemon::default_socket();
    let mut id = None;
    let mut context = None;
    let mut actor = None;
    let mut expected_generation = None;
    let mut request_id = None;
    let mut positional = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--socket" => {
                socket = PathBuf::from(args.get(i + 1).context("--socket PATH")?);
                i += 2;
            }
            "--id" => {
                id = Some(args.get(i + 1).context("--id ID")?.clone());
                i += 2;
            }
            "--context" => {
                context = Some(args.get(i + 1).context("--context ID")?.clone());
                i += 2;
            }
            "--actor" => {
                actor = Some(args.get(i + 1).context("--actor NAME")?.clone());
                i += 2;
            }
            "--expect" => {
                expected_generation = Some(
                    args.get(i + 1)
                        .context("--expect GENERATION")?
                        .parse()
                        .context("--expect GENERATION")?,
                );
                i += 2;
            }
            "--request-id" => {
                request_id = Some(args.get(i + 1).context("--request-id ID")?.clone());
                i += 2;
            }
            other if other.starts_with('-') => bail!("unknown image option {other}"),
            other => {
                positional.push(other.to_string());
                i += 1;
            }
        }
    }
    let command = positional.first().map(String::as_str).unwrap_or("list");
    let request = match command {
        "list" => Request::ImageList,
        "plan" => Request::ImagePlan {
            spore: positional.get(1).context("image plan needs SPORE")?.clone(),
        },
        "start" => {
            let spore = positional
                .get(1)
                .context("image start needs SPORE")?
                .clone();
            let id = id.unwrap_or_else(|| {
                PathBuf::from(&spore)
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "image".to_string())
            });
            Request::ImageStart { id, spore, context }
        }
        "eval" => {
            let id = positional.get(1).context("image eval needs ID")?.clone();
            let source = positional
                .get(2)
                .context("image eval needs SOURCE")?
                .clone();
            Request::ImageEval {
                id,
                source,
                actor,
                expected_generation,
                request_id,
            }
        }
        "status" => Request::ImageStatus {
            id: positional.get(1).context("image status needs ID")?.clone(),
        },
        "stop" => Request::ImageStop {
            id: positional.get(1).context("image stop needs ID")?.clone(),
        },
        other => bail!("unknown image operation {other}"),
    };
    Ok((socket, request))
}

fn parse_install(args: &[String]) -> Result<(PathBuf, Request)> {
    let mut socket = daemon::default_socket();
    let mut root = None;
    let mut allow_unsigned_dev = false;
    let mut provider_roots = Vec::new();
    let mut positional = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--socket" => {
                socket = PathBuf::from(args.get(i + 1).context("--socket PATH")?);
                i += 2;
            }
            "--root" => {
                root = Some(args.get(i + 1).context("--root DIR")?.clone());
                i += 2;
            }
            "--allow-unsigned-dev" => {
                allow_unsigned_dev = true;
                i += 1;
            }
            "--provider-root" => {
                provider_roots.push(args.get(i + 1).context("--provider-root DIR")?.clone());
                i += 2;
            }
            "--json" => i += 1,
            other if other.starts_with('-') => bail!("unknown install option {other}"),
            other => {
                positional.push(other.to_string());
                i += 1;
            }
        }
    }
    let action = positional.first().map(String::as_str).unwrap_or("plan");
    let request = match action {
        "plan" | "apply" | "update" => {
            let path = positional
                .get(1)
                .context("install plan|apply|update needs PATH")?
                .clone();
            match action {
                "plan" => Request::InstallPlan {
                    path,
                    root,
                    allow_unsigned_dev,
                    provider_roots,
                },
                "apply" => Request::InstallApply {
                    path,
                    root,
                    allow_unsigned_dev,
                    provider_roots,
                },
                _ => Request::InstallUpdate {
                    path,
                    root,
                    allow_unsigned_dev,
                    provider_roots,
                },
            }
        }
        "uninstall" => Request::InstallUninstall {
            id: positional
                .get(1)
                .context("install uninstall needs ID")?
                .clone(),
            root,
        },
        other => bail!("unknown install operation {other}"),
    };
    Ok((socket, request))
}

fn parse_surface(args: &[String]) -> Result<(PathBuf, Request)> {
    let mut socket = daemon::default_socket();
    let mut title = "Loam surface".to_string();
    let mut size = (640, 420);
    let mut payload = None;
    let mut timeout_ms = 0_u64;
    let mut display = 0_usize;
    let mut region = "center".to_string();
    let mut margin = 24_u16;
    let mut positional = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--socket" => {
                socket = PathBuf::from(args.get(i + 1).context("--socket PATH")?);
                i += 2;
            }
            "--title" => {
                title = args.get(i + 1).context("--title TITLE")?.clone();
                i += 2;
            }
            "--size" => {
                let value = args.get(i + 1).context("--size WxH")?;
                let (width, height) = value.split_once('x').context("--size needs WxH")?;
                size = (
                    width.parse().context("--size width")?,
                    height.parse().context("--size height")?,
                );
                i += 2;
            }
            "--payload" => {
                payload = Some(PathBuf::from(args.get(i + 1).context("--payload FILE")?));
                i += 2;
            }
            "--timeout-ms" => {
                timeout_ms = args
                    .get(i + 1)
                    .context("--timeout-ms N")?
                    .parse()
                    .context("--timeout-ms N")?;
                i += 2;
            }
            "--display" => {
                display = args
                    .get(i + 1)
                    .context("--display N")?
                    .parse()
                    .context("--display N")?;
                i += 2;
            }
            "--region" => {
                region = args.get(i + 1).context("--region REGION")?.clone();
                i += 2;
            }
            "--margin" => {
                margin = args
                    .get(i + 1)
                    .context("--margin N")?
                    .parse()
                    .context("--margin N")?;
                i += 2;
            }
            other if other.starts_with('-') => bail!("unknown surface option {other}"),
            other => {
                positional.push(other.to_string());
                i += 1;
            }
        }
    }
    let command = positional.first().map(String::as_str).unwrap_or("list");
    let request = match command {
        "list" => Request::SurfaceList,
        "start" => Request::SurfaceStart {
            id: positional.get(1).context("surface start needs ID")?.clone(),
            title,
            width: size.0,
            height: size.1,
        },
        "update" => {
            let id = positional
                .get(1)
                .context("surface update needs ID")?
                .clone();
            let path = payload.context("surface update needs --payload FILE")?;
            let text = std::fs::read_to_string(&path)
                .with_context(|| format!("read {}", path.display()))?;
            let payload = serde_json::from_str(&text)
                .with_context(|| format!("decode {}", path.display()))?;
            Request::SurfaceUpdate { id, payload }
        }
        "events" => Request::SurfaceEvents {
            id: positional
                .get(1)
                .context("surface events needs ID")?
                .clone(),
            timeout_ms,
        },
        "focus" => Request::SurfaceFocus {
            id: positional.get(1).context("surface focus needs ID")?.clone(),
        },
        "place" => Request::SurfacePlace {
            id: positional.get(1).context("surface place needs ID")?.clone(),
            display_ordinal: display,
            region,
            margin,
        },
        "close" => Request::SurfaceClose {
            id: positional.get(1).context("surface close needs ID")?.clone(),
        },
        "close-orphan" => Request::SurfaceCloseOrphan {
            id: positional
                .get(1)
                .context("surface close-orphan needs ID")?
                .clone(),
        },
        other => bail!("unknown surface operation {other}"),
    };
    Ok((socket, request))
}

fn parse_window(args: &[String]) -> Result<(PathBuf, Request)> {
    let mut socket = daemon::default_socket();
    let mut id = None;
    let mut title = "Loam".to_string();
    let mut size = (1000, 700);
    let mut positional = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--socket" => {
                socket = PathBuf::from(args.get(i + 1).context("--socket PATH")?);
                i += 2;
            }
            "--id" => {
                id = Some(args.get(i + 1).context("--id ID")?.clone());
                i += 2;
            }
            "--title" => {
                title = args.get(i + 1).context("--title TITLE")?.clone();
                i += 2;
            }
            "--size" => {
                let value = args.get(i + 1).context("--size WxH")?;
                let (width, height) = value.split_once('x').context("--size needs WxH")?;
                size = (
                    width.parse().context("--size width")?,
                    height.parse().context("--size height")?,
                );
                i += 2;
            }
            other if other.starts_with('-') => bail!("unknown window option {other}"),
            other => {
                positional.push(other.to_string());
                i += 1;
            }
        }
    }
    let command = positional.first().map(String::as_str).unwrap_or("list");
    let request = match command {
        "list" => Request::WindowList,
        "start" => {
            let url = positional.get(1).context("window start needs URL")?.clone();
            let id = id.unwrap_or_else(|| format!("window-{}", positional.len()));
            Request::WindowStart {
                id,
                url,
                title,
                width: size.0,
                height: size.1,
            }
        }
        "stop" => Request::WindowStop {
            id: positional.get(1).context("window stop needs ID")?.clone(),
        },
        other => bail!("unknown window operation {other}"),
    };
    Ok((socket, request))
}

fn parse_client(operation: &str, args: &[String]) -> Result<(PathBuf, Request)> {
    let mut socket = daemon::default_socket();
    let mut id = None;
    let mut context = None;
    let mut command = None;
    let mut argv = Vec::new();
    let mut env = BTreeMap::new();
    let mut cwd = None;
    let mut stdin = None;
    let mut timeout_ms = None;
    let mut max_stdout_bytes = None;
    let mut max_stderr_bytes = None;
    let mut max_memory_bytes = None;
    let mut positional = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--socket" => {
                socket = PathBuf::from(args.get(i + 1).context("--socket PATH")?);
                i += 2;
            }
            "--id" => {
                id = Some(args.get(i + 1).context("--id ID")?.clone());
                i += 2;
            }
            "--context" => {
                context = Some(args.get(i + 1).context("--context ID")?.clone());
                i += 2;
            }
            "--arg" => {
                argv.push(args.get(i + 1).context("--arg VALUE")?.clone());
                i += 2;
            }
            "--env" => {
                let assignment = args.get(i + 1).context("--env NAME=VALUE")?;
                let (name, value) = assignment
                    .split_once('=')
                    .with_context(|| format!("--env expects NAME=VALUE, got {assignment:?}"))?;
                env.insert(name.to_string(), value.to_string());
                i += 2;
            }
            "--cwd" => {
                cwd = Some(args.get(i + 1).context("--cwd DIR")?.clone());
                i += 2;
            }
            "--stdin" => {
                stdin = Some(args.get(i + 1).context("--stdin TEXT")?.clone());
                i += 2;
            }
            "--timeout-ms" => {
                timeout_ms = Some(
                    args.get(i + 1)
                        .context("--timeout-ms N")?
                        .parse()
                        .context("--timeout-ms N")?,
                );
                i += 2;
            }
            "--max-stdout-bytes" => {
                max_stdout_bytes = Some(
                    args.get(i + 1)
                        .context("--max-stdout-bytes N")?
                        .parse()
                        .context("--max-stdout-bytes N")?,
                );
                i += 2;
            }
            "--max-stderr-bytes" => {
                max_stderr_bytes = Some(
                    args.get(i + 1)
                        .context("--max-stderr-bytes N")?
                        .parse()
                        .context("--max-stderr-bytes N")?,
                );
                i += 2;
            }
            "--max-memory-bytes" => {
                max_memory_bytes = Some(
                    args.get(i + 1)
                        .context("--max-memory-bytes N")?
                        .parse()
                        .context("--max-memory-bytes N")?,
                );
                i += 2;
            }
            other if other.starts_with('-') => bail!("unknown loamd option {other}"),
            other => {
                positional.push(other.to_string());
                i += 1;
            }
        }
    }

    if operation == "start" {
        command = positional.first().cloned();
    } else if let Some(value) = positional.first() {
        id = Some(value.clone());
    }
    let request = match operation {
        "ping" => Request::Ping,
        "list" => Request::List,
        "operations" => Request::Operations,
        "status" => Request::Status,
        "inspect" => Request::Inspect {
            id: id.context("inspect needs ID")?,
        },
        "logs" => Request::Logs {
            id: id.context("logs needs ID")?,
        },
        "stop" => Request::Stop {
            id: id.context("stop needs ID")?,
        },
        "reload" => Request::Reload,
        "shutdown" => Request::Shutdown,
        "start" => {
            let command = command.context("start needs COMMAND")?;
            argv.extend(positional.into_iter().skip(1));
            Request::Start {
                id: id.unwrap_or_else(|| command.clone()),
                command,
                context,
                args: argv,
                env,
                cwd,
                stdin,
                timeout_ms,
                max_stdout_bytes,
                max_stderr_bytes,
                max_memory_bytes,
            }
        }
        other => bail!("unknown loamd operation {other}"),
    };
    Ok((socket, request))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_supplies_defaults_and_cli_overrides_them() {
        let temp = tempfile::tempdir().expect("temp");
        let config = temp.path().join("loam.conf.soil");
        std::fs::write(
            &config,
            format!(
                r#"(loam
                     (version 1)
                     (daemon
                       (socket "{socket}")
                       (max-instances 3)
                       (roots ("/config-root"))
                       (log (dir "{logs}") (max-bytes 4096) (keep 9))
                       (web (listen "127.0.0.1:9000")))
                     (mycelium (publish-leases #t)))"#,
                socket = temp.path().join("loamd.sock").display(),
                logs = temp.path().join("logs").display(),
            ),
        )
        .expect("config");
        let options = parse_options(&[
            "--config".into(),
            config.display().to_string(),
            "--root".into(),
            "/cli-root".into(),
            "--log-keep".into(),
            "2".into(),
            "--no-publish-leases".into(),
        ])
        .expect("options");
        assert_eq!(options.socket, temp.path().join("loamd.sock"));
        assert_eq!(options.max_instances, 3);
        assert_eq!(options.roots, [PathBuf::from("/cli-root")]);
        assert_eq!(options.web_listen.as_deref(), Some("127.0.0.1:9000"));
        assert_eq!(options.log_root, Some(temp.path().join("logs")));
        assert_eq!(options.log_max_bytes, 4096);
        assert_eq!(options.log_keep, 2);
        assert!(!options.publish_leases);
    }
}
