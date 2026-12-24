// SPDX-License-Identifier: MIT OR Apache-2.0
//! The one loam command.
//!
//! `loam` is the native host front door: it runs installed wasm commands
//! through the command registry. The Soil language, REPL, compiler and tools
//! live in the Soil repository, not in this runtime.

use anyhow::{Context, Result, bail};

fn usage() -> &'static str {
    r#"usage: loam <command>
commands:
  run [OPTIONS] NAME [ARGS...]    run an installed wasm command
  spore run PATH [OPTIONS] [--] [ARGS...]
                                  run a Spore's custom run(args) export
  install PATH [--root DIR] [--desktop ID | --desktops A,B | --global] [--allow-unsigned-dev] [--provider-root DIR]...
                                  verify, compose, warm, and atomically install a package
  apply PATH [--root DIR] [...]   alias for install; explicit lifecycle apply
  plan PATH [--root DIR] [--desktop ID | --desktops A,B | --global] [--json]
                                  typed read-only install/update/reinstall plan
  update PATH [--root DIR] [--desktop ID | --desktops A,B | --global] [...]
                                  update an already-installed package from PATH
  uninstall ID [--root DIR] [--desktop ID | --global]
                                  remove a managed install, preserving user data
  doctor [--root DIR] [ID] [--json] read-only install/lifecycle diagnosis
  repair [--root DIR] [ID] [--json] repair managed drift to known-good, preserving data
  status [--root DIR]... [--desktop ID | --global] [--json]
                                  show managed installs (default: command + Spore roots)
  operations [--root DIR]... [--json]
                                  list manifest-declared operations from active generations
  image plan PATH [--root DIR]... [--json]
                                  build the granted WIT/provider host plan for an image Spore
  package detect|plan|install ... platform package-provider detection/plan (typed argv)
  rollback ID [--root DIR] [--desktop ID | --global]
                                  switch an install back one generation
  surface FILE [--size WxH] [--capture FILE.rgba]
                                  open a native surface or capture one frame
  plugin [list|verify [PATH]|inspect ID|roots|pack DIR|compose ROOT PROVIDER IMPORT OUT|compose-cached ROOT PROVIDER IMPORT OUT]
                                  inspect, seal, or compose Spore capability exports
                                  (--json, --allow-unsigned-dev)
  edit <op> ... [--json]          edit a Spore source overlay
  doctor                          print the linked capability profile
  help                            this message"#
}

fn main() {
    if let Err(error) = run() {
        eprintln!("loam: {error:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(command) = args.first().map(String::as_str) else {
        bail!("{}", usage());
    };
    match command {
        "run" => {
            let code = soil::command::cli::run_under_loam(args[1..].to_vec())?;
            if code != 0 {
                std::process::exit(code);
            }
            Ok(())
        }
        "spore" => {
            #[cfg(feature = "wasi")]
            {
                spore_cli(&args[1..])
            }
            #[cfg(not(feature = "wasi"))]
            {
                bail!("this loam was built without the wasi feature")
            }
        }
        "surface" => {
            let mut path = None;
            let mut size = None;
            let mut capture = None;
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--size" => {
                        let value = args.get(i + 1).context("--size WxH")?;
                        let (w, h) = value.split_once('x').context("--size expects WxH")?;
                        size = Some((
                            w.parse().context("surface width")?,
                            h.parse().context("surface height")?,
                        ));
                        i += 2;
                    }
                    "--capture" => {
                        capture = Some(std::path::PathBuf::from(
                            args.get(i + 1).context("--capture FILE.rgba")?,
                        ));
                        i += 2;
                    }
                    value => {
                        path = Some(std::path::PathBuf::from(value));
                        i += 1;
                    }
                }
            }
            let path = path.context("surface needs a component path")?;
            let size = size.unwrap_or((1000, 700));
            if let Some(output) = capture {
                let frame = loam_surface::capture(&path, size)?
                    .context("surface fixture presented no frame")?;
                std::fs::write(&output, &frame.rgba)
                    .with_context(|| format!("write {}", output.display()))?;
                println!("{}x{} {}", frame.width, frame.height, output.display());
                Ok(())
            } else {
                loam_surface::run_window(&path, Some(size))
            }
        }
        "install" | "apply" => install_cli(&args[1..]),
        "plan" => plan_cli(&args[1..]),
        "update" => update_cli(&args[1..]),
        "uninstall" => uninstall_cli(&args[1..]),
        "image" => image_cli(&args[1..]),
        "package" => soil::packages::cli(&args[1..]),
        "status" => status_cli(&args[1..]),
        "operations" => operations_cli(&args[1..]),
        "rollback" => rollback_cli(&args[1..]),
        "plugin" => soil::command::plugin::cli(&args[1..]),
        "edit" => std::process::exit(soil::edit::run(&args[1..])),
        "doctor" => doctor_cli(&args[1..]),
        "repair" => repair_cli(&args[1..]),
        "help" | "--help" | "-h" => {
            println!("{}", usage());
            Ok(())
        }
        other => bail!("unknown loam command {other}\n{}", usage()),
    }
}

fn default_command_root() -> std::path::PathBuf {
    std::env::var_os("FUNGOS_COMMAND_ROOT")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var_os("HOME")
                .map(std::path::PathBuf::from)
                .unwrap_or_default()
                .join(".local/share/fungos/commands")
        })
}

fn default_roots() -> Vec<std::path::PathBuf> {
    let commands = default_command_root();
    let spores = soil::command::spore_root(&commands);
    if spores == commands {
        vec![commands]
    } else {
        vec![commands, spores]
    }
}

fn default_install_root(path: &std::path::Path) -> std::path::PathBuf {
    let commands = default_command_root();
    if path.join("spore.toml").is_file() {
        soil::command::spore_root(&commands)
    } else {
        commands
    }
}

fn desktop_scopes(
    desktop: Option<String>,
    desktops: Option<String>,
    global: bool,
) -> Result<Vec<Option<String>>> {
    if global && (desktop.is_some() || desktops.is_some()) {
        bail!("--global cannot be combined with --desktop or --desktops");
    }
    if global {
        return Ok(vec![None]);
    }
    if let Some(list) = desktops {
        let mut scopes: Vec<Option<String>> = Vec::new();
        for item in list.split(',') {
            let item = item.trim();
            if item.is_empty() {
                bail!("--desktops needs a comma-separated list of Desktop ids");
            }
            if scopes
                .iter()
                .any(|existing| existing.as_deref() == Some(item))
            {
                bail!("Desktop {item:?} appears twice in --desktops");
            }
            scopes.push(Some(item.to_owned()));
        }
        if scopes.is_empty() {
            bail!("--desktops needs at least one Desktop id");
        }
        return Ok(scopes);
    }
    Ok(vec![Some(
        desktop.unwrap_or_else(soil::install::default_desktop),
    )])
}

#[cfg(feature = "wasi")]
fn spore_cli(args: &[String]) -> Result<()> {
    let Some(action) = args.first().map(String::as_str) else {
        bail!("spore needs a command (run)");
    };
    if action != "run" {
        bail!("unknown spore command {action}");
    }
    let path = args.get(1).context("spore run needs PATH")?;
    let root = std::path::PathBuf::from(path);
    if !root.is_dir() {
        bail!(
            "spore run takes an extracted package directory, not {}",
            root.display()
        );
    }

    let mut records_root = None;
    let mut vfs_root = None;
    let mut book = None;
    let mut collection = None;
    let mut origins = Vec::new();
    let mut guest_args = Vec::new();
    let mut index = 2;
    while index < args.len() {
        if args[index] == "--" {
            guest_args.extend(args[index + 1..].iter().cloned());
            break;
        }
        let value = |index: usize| {
            args.get(index)
                .cloned()
                .with_context(|| format!("{} needs a value", args[index - 1]))
        };
        match args[index].as_str() {
            "--records-root" => {
                records_root = Some(std::path::PathBuf::from(value(index + 1)?));
                index += 2;
            }
            "--vfs-root" => {
                vfs_root = Some(std::path::PathBuf::from(value(index + 1)?));
                index += 2;
            }
            "--book" => {
                book = Some(value(index + 1)?);
                index += 2;
            }
            "--collection" => {
                collection = Some(value(index + 1)?);
                index += 2;
            }
            "--allow-origin" => {
                origins.push(value(index + 1)?);
                index += 2;
            }
            other => bail!("unknown spore run option `{other}` (separate guest args with --)"),
        }
    }

    let manifest = soil::spore::load_source(&root)?;
    let module = manifest
        .module
        .as_ref()
        .map(|module| module.path.clone())
        .with_context(|| format!("{} has no [module] to run", manifest.spore.id))?;
    let wasm =
        std::fs::read(root.join(&module)).with_context(|| format!("read module {module}"))?;

    let mut builder =
        soil::WasiHostBuilder::new(soil::WasiHostPolicy::default()).inherit_stdio(true);

    if manifest.grants.contains_key("soil:records") {
        let records_root = records_root
            .or_else(|| std::env::var_os("FUNGOS_RECORDS_ROOT").map(std::path::PathBuf::from))
            .or_else(|| std::env::var_os("SOIL_RECORDS_ROOT").map(std::path::PathBuf::from))
            .unwrap_or_else(|| {
                std::env::var_os("HOME")
                    .map(std::path::PathBuf::from)
                    .unwrap_or_default()
                    .join(".local/share/fungos/records")
            });
        std::fs::create_dir_all(&records_root)
            .with_context(|| format!("create {}", records_root.display()))?;
        let book = book
            .or_else(|| {
                manifest
                    .records
                    .as_ref()
                    .and_then(|records| records.book.clone())
            })
            .unwrap_or_else(|| "fungos".to_string());
        let collection = collection
            .or_else(|| {
                manifest
                    .records
                    .as_ref()
                    .and_then(|records| records.collection.clone())
            })
            // A Spore that declares a book but no literal collection names its
            // own namespace in its entrypoint (Contacts uses `contacts`). The
            // declared `collections` are schema ids, not host collection names.
            .or_else(|| manifest.records.as_ref().map(|_| book.clone()))
            .unwrap_or_else(|| "capture".to_string());
        builder = builder.records_book(soil::RecordsBookHost::open_json(
            &records_root,
            book,
            collection,
        )?);
    }

    #[cfg(feature = "vfs")]
    if manifest.grants.contains_key("soil:vfs") || manifest.grants.contains_key("soil:vfs-mut") {
        let vfs_root = vfs_root
            .or_else(|| std::env::var_os("FUNGOS_VFS_ROOT").map(std::path::PathBuf::from))
            .unwrap_or_else(|| {
                std::env::var_os("HOME")
                    .map(std::path::PathBuf::from)
                    .unwrap_or_default()
                    .join(".local/share/fungos/vfs")
            });
        std::fs::create_dir_all(&vfs_root)
            .with_context(|| format!("create {}", vfs_root.display()))?;
        builder = builder.vfs(soil::VfsHost::open(&vfs_root)?);
    }

    if manifest.grants.contains_key("soil:http") {
        let policy = soil::http_host::HttpPolicy::new(
            origins,
            8 * 1024 * 1024,
            std::time::Duration::from_secs(30),
        )?;
        builder = builder.with_http(soil::HttpCapability::new(
            policy,
            std::sync::Arc::new(soil::http_host::DirectTransport),
        ));
    }

    let service = soil::CommandService::from_bytes_named(manifest.spore.id.clone(), &wasm, builder)
        .with_context(|| format!("load {}", manifest.spore.id))?;
    service.run(guest_args)?;
    Ok(())
}

fn install_cli(args: &[String]) -> Result<()> {
    let mut path = None;
    let mut root = None;
    let mut desktop = None;
    let mut desktops = None;
    let mut global = false;
    let mut allow_unsigned_dev = false;
    let mut provider_roots = Vec::new();
    let mut composition_cache = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--root" => {
                root = Some(std::path::PathBuf::from(
                    args.get(i + 1).context("--root DIR")?,
                ));
                i += 2;
            }
            "--desktop" => {
                desktop = Some(args.get(i + 1).context("--desktop ID")?.clone());
                i += 2;
            }
            "--desktops" => {
                desktops = Some(args.get(i + 1).context("--desktops A,B")?.clone());
                i += 2;
            }
            "--global" => {
                global = true;
                i += 1;
            }
            "--provider-root" => {
                provider_roots.push(std::path::PathBuf::from(
                    args.get(i + 1).context("--provider-root DIR")?,
                ));
                i += 2;
            }
            "--compose-cache" => {
                composition_cache = Some(std::path::PathBuf::from(
                    args.get(i + 1).context("--compose-cache DIR")?,
                ));
                i += 2;
            }
            "--allow-unsigned-dev" => {
                allow_unsigned_dev = true;
                i += 1;
            }
            other if other.starts_with('-') => bail!("unknown install option {other}"),
            other => {
                if path.replace(std::path::PathBuf::from(other)).is_some() {
                    bail!("install takes one package path");
                }
                i += 1;
            }
        }
    }
    let path = path.context("install needs PATH")?;
    let root = root.unwrap_or_else(|| default_install_root(&path));
    let scopes = desktop_scopes(desktop, desktops, global)?;
    let mut reports = Vec::new();
    for scope in &scopes {
        let report = soil::install::install(soil::install::InstallOptions {
            path: path.clone(),
            root: root.clone(),
            allow_unsigned_dev,
            provider_roots: provider_roots.clone(),
            composition_cache: composition_cache.clone(),
            desktop: scope.clone(),
        })
        .with_context(|| {
            format!(
                "install {path:?} for {:?}",
                scope.as_deref().unwrap_or("device scope")
            )
        })?;
        reports.push(report);
    }
    if reports.len() == 1 {
        println!("{}", serde_json::to_string_pretty(&reports[0])?);
    } else {
        println!("{}", serde_json::to_string_pretty(&reports)?);
    }
    reload_daemon(&root).context("installed package, but loamd did not reload")?;
    Ok(())
}

struct LifecycleArgs {
    path: Option<std::path::PathBuf>,
    root: Option<std::path::PathBuf>,
    desktop: Option<String>,
    desktops: Option<String>,
    global: bool,
    allow_unsigned_dev: bool,
    provider_roots: Vec<std::path::PathBuf>,
    composition_cache: Option<std::path::PathBuf>,
    json: bool,
}

fn parse_lifecycle_args(args: &[String]) -> Result<LifecycleArgs> {
    let mut parsed = LifecycleArgs {
        path: None,
        root: None,
        desktop: None,
        desktops: None,
        global: false,
        allow_unsigned_dev: false,
        provider_roots: Vec::new(),
        composition_cache: None,
        json: false,
    };
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--root" => {
                parsed.root = Some(std::path::PathBuf::from(
                    args.get(i + 1).context("--root DIR")?,
                ));
                i += 2;
            }
            "--desktop" => {
                parsed.desktop = Some(args.get(i + 1).context("--desktop ID")?.clone());
                i += 2;
            }
            "--desktops" => {
                parsed.desktops = Some(args.get(i + 1).context("--desktops A,B")?.clone());
                i += 2;
            }
            "--global" => {
                parsed.global = true;
                i += 1;
            }
            "--provider-root" => {
                parsed.provider_roots.push(std::path::PathBuf::from(
                    args.get(i + 1).context("--provider-root DIR")?,
                ));
                i += 2;
            }
            "--compose-cache" => {
                parsed.composition_cache = Some(std::path::PathBuf::from(
                    args.get(i + 1).context("--compose-cache DIR")?,
                ));
                i += 2;
            }
            "--allow-unsigned-dev" => {
                parsed.allow_unsigned_dev = true;
                i += 1;
            }
            "--json" => {
                parsed.json = true;
                i += 1;
            }
            other if other.starts_with('-') => bail!("unknown option {other}"),
            other => {
                if parsed
                    .path
                    .replace(std::path::PathBuf::from(other))
                    .is_some()
                {
                    bail!("takes one package path");
                }
                i += 1;
            }
        }
    }
    Ok(parsed)
}

fn plan_cli(args: &[String]) -> Result<()> {
    let parsed = parse_lifecycle_args(args)?;
    let path = parsed.path.context("plan needs PATH")?;
    let root = parsed.root.unwrap_or_else(|| default_install_root(&path));
    let scopes = desktop_scopes(parsed.desktop, parsed.desktops, parsed.global)?;
    let mut plans = Vec::new();
    for scope in &scopes {
        let plan = soil::install::plan(&soil::install::InstallOptions {
            path: path.clone(),
            root: root.clone(),
            allow_unsigned_dev: parsed.allow_unsigned_dev,
            provider_roots: parsed.provider_roots.clone(),
            composition_cache: parsed.composition_cache.clone(),
            desktop: scope.clone(),
        })?;
        plans.push(plan);
    }
    if plans.len() == 1 {
        println!("{}", serde_json::to_string_pretty(&plans[0])?);
    } else {
        println!("{}", serde_json::to_string_pretty(&plans)?);
    }
    Ok(())
}

fn update_cli(args: &[String]) -> Result<()> {
    let parsed = parse_lifecycle_args(args)?;
    let path = parsed.path.context("update needs PATH")?;
    let root = parsed.root.unwrap_or_else(|| default_install_root(&path));
    let scopes = desktop_scopes(parsed.desktop, parsed.desktops, parsed.global)?;
    let mut reports = Vec::new();
    for scope in &scopes {
        let report = soil::install::update(soil::install::InstallOptions {
            path: path.clone(),
            root: root.clone(),
            allow_unsigned_dev: parsed.allow_unsigned_dev,
            provider_roots: parsed.provider_roots.clone(),
            composition_cache: parsed.composition_cache.clone(),
            desktop: scope.clone(),
        })?;
        reports.push(report);
    }
    if reports.len() == 1 {
        println!("{}", serde_json::to_string_pretty(&reports[0])?);
    } else {
        println!("{}", serde_json::to_string_pretty(&reports)?);
    }
    reload_daemon(&root).context("updated package, but loamd did not reload")?;
    Ok(())
}

fn uninstall_cli(args: &[String]) -> Result<()> {
    let parsed = parse_lifecycle_args(args)?;
    let id = parsed
        .path
        .as_ref()
        .and_then(|path| path.to_str())
        .context("uninstall needs ID")?
        .to_string();
    let root = match parsed.root {
        Some(root) => root,
        None => {
            let status = soil::install::status_roots(&default_roots())?;
            let mut matches = status
                .installs
                .into_iter()
                .filter(|record| record.id == id)
                .map(|record| record.root);
            let first = matches
                .next()
                .with_context(|| format!("no managed install {id:?}"))?;
            if let Some(second) = matches.next() {
                bail!(
                    "install {id:?} is in more than one root ({} and {}); pass --root",
                    first.display(),
                    second.display()
                );
            }
            first
        }
    };
    let report = if parsed.global {
        soil::install::uninstall_device(&root, &id)?
    } else {
        soil::install::uninstall_scoped(&root, &id, parsed.desktop.as_deref())?
    };
    println!("{}", serde_json::to_string_pretty(&report)?);
    reload_daemon(&root).context("uninstalled package, but loamd did not reload")?;
    Ok(())
}

struct DoctorArgs {
    root: Option<std::path::PathBuf>,
    id: Option<String>,
    socket: Option<std::path::PathBuf>,
    json: bool,
}

fn parse_doctor_args(args: &[String]) -> Result<DoctorArgs> {
    let mut parsed = DoctorArgs {
        root: None,
        id: None,
        socket: None,
        json: false,
    };
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--root" => {
                parsed.root = Some(std::path::PathBuf::from(
                    args.get(i + 1).context("--root DIR")?,
                ));
                i += 2;
            }
            "--socket" => {
                parsed.socket = Some(std::path::PathBuf::from(
                    args.get(i + 1).context("--socket PATH")?,
                ));
                i += 2;
            }
            "--json" => {
                parsed.json = true;
                i += 1;
            }
            other if other.starts_with('-') => bail!("unknown doctor option {other}"),
            other => {
                if parsed.id.replace(other.to_string()).is_some() {
                    bail!("doctor takes at most one install id");
                }
                i += 1;
            }
        }
    }
    Ok(parsed)
}

fn doctor_cli(args: &[String]) -> Result<()> {
    if args.is_empty() {
        println!("loam {}", env!("CARGO_PKG_VERSION"));
        for capability in soil::WASI_PROFILE {
            println!("  {capability}");
        }
        return Ok(());
    }
    let parsed = parse_doctor_args(args)?;
    let root = parsed
        .root
        .context("doctor needs --root DIR (or no arguments for capability profile)")?;
    let default_socket = daemon_socket();
    let socket = parsed.socket.as_deref().unwrap_or(&default_socket);
    let report = soil::install::doctor(&root, parsed.id.as_deref(), Some(socket))?;
    if parsed.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!(
            "ok={} issues={} stale_socket={}",
            report.ok,
            report.issues.len(),
            report.stale_socket
        );
        for issue in &report.issues {
            println!(
                "  {} [{}] {} (repairable={})",
                issue.id.as_deref().unwrap_or("-"),
                issue.kind,
                issue.detail,
                issue.repairable
            );
        }
    }
    if !report.ok {
        std::process::exit(1);
    }
    Ok(())
}

fn repair_cli(args: &[String]) -> Result<()> {
    let parsed = parse_doctor_args(args)?;
    let root = parsed.root.context("repair needs --root DIR")?;
    let default_socket = daemon_socket();
    let socket = parsed.socket.as_deref().unwrap_or(&default_socket);
    let report = soil::install::repair(&root, parsed.id.as_deref(), Some(socket))?;
    if parsed.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("ok={} actions={}", report.ok, report.actions.len());
        for action in &report.actions {
            println!("  {action}");
        }
        if let Some(receipt) = &report.receipt {
            println!("receipt={}", receipt.display());
        }
    }
    if !report.ok {
        std::process::exit(1);
    }
    Ok(())
}

fn daemon_roots() -> Vec<std::path::PathBuf> {
    let config = soil::config::Config::default_path()
        .and_then(|path| soil::config::Config::load(&path).ok());
    if let Some(config) = config
        && !config.roots.is_empty()
    {
        return config.roots;
    }
    default_roots()
}

fn daemon_socket() -> std::path::PathBuf {
    soil::config::Config::default_path()
        .and_then(|path| soil::config::Config::load(&path).ok())
        .and_then(|config| config.socket)
        .unwrap_or_else(soil::daemon::default_socket)
}

fn same_path(left: &std::path::Path, right: &std::path::Path) -> bool {
    if left == right {
        return true;
    }
    match (left.canonicalize(), right.canonicalize()) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

fn daemon_manages(root: &std::path::Path, roots: &[std::path::PathBuf]) -> bool {
    roots.iter().any(|managed| same_path(root, managed))
}

fn daemon_not_running(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.downcast_ref::<std::io::Error>().is_some_and(|error| {
            matches!(
                error.kind(),
                std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
            )
        })
    })
}

/// Tell a running daemon to rescan its managed roots after an install.
///
/// The package bytes are already durable, but a refused or failed reload means
/// the running host did not activate them: that is an error, not a warning.
/// An explicit `--root` outside the daemon's roots is never its concern, and a
/// stale socket with no listener is not a running daemon.
fn reload_daemon_at(
    socket: &std::path::Path,
    root: &std::path::Path,
    roots: &[std::path::PathBuf],
) -> Result<()> {
    if !daemon_manages(root, roots) || !socket.exists() {
        return Ok(());
    }
    let response = match soil::daemon::request(socket, &soil::daemon::Request::Reload) {
        Ok(response) => response,
        Err(error) if daemon_not_running(&error) => return Ok(()),
        Err(error) => return Err(error).context("request reload from running loamd"),
    };
    if response["ok"] == false {
        bail!(
            "{}",
            response["error"].as_str().unwrap_or("reload was refused")
        );
    }
    Ok(())
}

fn reload_daemon(root: &std::path::Path) -> Result<()> {
    reload_daemon_at(&daemon_socket(), root, &daemon_roots())
}

fn image_cli(args: &[String]) -> Result<()> {
    let Some(command) = args.first().map(String::as_str) else {
        bail!("image needs a command (plan)");
    };
    if command != "plan" {
        bail!("unknown image command {command}");
    }
    let mut path = None;
    let mut roots = Vec::new();
    let mut json = false;
    let mut allow_unsigned_dev = false;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--root" => {
                roots.push(std::path::PathBuf::from(
                    args.get(i + 1).context("--root DIR")?,
                ));
                i += 2;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            "--allow-unsigned-dev" => {
                allow_unsigned_dev = true;
                i += 1;
            }
            value if value.starts_with('-') => bail!("unknown image option {value}"),
            value => {
                if path.replace(std::path::PathBuf::from(value)).is_some() {
                    bail!("image plan takes one package path");
                }
                i += 1;
            }
        }
    }
    let package = path.context("image plan needs a package path")?;
    let registry = if roots.is_empty() {
        soil::command::plugin::PluginRegistry::scan_default_dev(allow_unsigned_dev)?
    } else {
        soil::command::plugin::PluginRegistry::scan_roots_dev(&roots, allow_unsigned_dev)?
    };
    let plan = soil::image::ImageHostPlan::build(&package, &registry)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&plan)?);
    } else {
        println!(
            "{} {}: {} granted import(s), {} refused",
            plan.spore_id,
            plan.spore_version,
            plan.imports.len(),
            plan.refused.len()
        );
        for import in &plan.imports {
            println!(
                "  {} -> {} {} ({})",
                import.interface,
                import.provider.id,
                import.provider.version,
                import.provider.module_sha256
            );
        }
        for refusal in &plan.refused {
            println!("  refused {}: {}", refusal.interface, refusal.reason);
        }
    }
    Ok(())
}

fn status_cli(args: &[String]) -> Result<()> {
    let mut roots = Vec::new();
    let mut desktop = None;
    let mut global = false;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--root" => {
                roots.push(std::path::PathBuf::from(
                    args.get(i + 1).context("--root DIR")?,
                ));
                i += 2;
            }
            "--desktop" => {
                desktop = Some(args.get(i + 1).context("--desktop ID")?.clone());
                i += 2;
            }
            "--global" => {
                global = true;
                i += 1;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            other => bail!("unknown status option {other}"),
        }
    }
    if roots.is_empty() {
        roots = default_roots();
    }
    if global && desktop.is_some() {
        bail!("--global cannot be combined with --desktop");
    }
    let mut report = match desktop.as_deref() {
        Some(desktop) => soil::install::status_for_desktop(&roots, desktop)?,
        None => soil::install::status_roots(&roots)?,
    };
    if global {
        report.installs.retain(|record| record.desktop.is_none());
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    if report.installs.is_empty() {
        for root in &report.roots {
            println!("no managed installs in {}", root.display());
        }
        return Ok(());
    }
    println!(
        "{:<24} {:<12} {:<12} {:<20} {:>5}  ROOT",
        "ID", "DESKTOP", "VERSION", "PACKAGE", "WARM"
    );
    for record in &report.installs {
        println!(
            "{:<24} {:<12} {:<12} {:<20} {:>5}  {}",
            record.id,
            record.desktop.as_deref().unwrap_or("-"),
            record.version,
            record.package,
            if record.warm { "yes" } else { "no" },
            record.root.display()
        );
    }
    Ok(())
}

fn operations_cli(args: &[String]) -> Result<()> {
    let mut roots = Vec::new();
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--root" => {
                roots.push(std::path::PathBuf::from(
                    args.get(i + 1).context("--root DIR")?,
                ));
                i += 2;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            other => bail!("unknown operations option {other}"),
        }
    }
    if roots.is_empty() {
        roots = default_roots();
    }
    let catalog = soil::operations::list_roots(&roots)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&catalog)?);
        return Ok(());
    }
    if catalog.operations.is_empty() {
        println!("no active operations");
    } else {
        println!(
            "{:<28} {:<8} {:<12} {:<24} EXPOSE",
            "OPERATION", "EFFECT", "RISK", "PACKAGE"
        );
        for operation in &catalog.operations {
            println!(
                "{:<28} {:<8} {:<12} {:<24} {}",
                operation.name,
                match operation.effect {
                    soil::spore::OperationEffect::Read => "read",
                    soil::spore::OperationEffect::Write => "write",
                    soil::spore::OperationEffect::External => "external",
                },
                match operation.risk {
                    soil::spore::OperationRisk::Low => "low",
                    soil::spore::OperationRisk::Medium => "medium",
                    soil::spore::OperationRisk::High => "high",
                },
                operation.package,
                operation.expose.join(",")
            );
        }
    }
    for conflict in &catalog.conflicts {
        println!(
            "conflict: {} claimed by {}",
            conflict.name,
            conflict.packages.join(", ")
        );
    }
    for skipped in &catalog.skipped {
        println!("skipped: {skipped}");
    }
    Ok(())
}

fn rollback_cli(args: &[String]) -> Result<()> {
    let mut id = None;
    let mut root = None;
    let mut desktop = None;
    let mut global = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--root" => {
                root = Some(std::path::PathBuf::from(
                    args.get(i + 1).context("--root DIR")?,
                ));
                i += 2;
            }
            "--desktop" => {
                desktop = Some(args.get(i + 1).context("--desktop ID")?.clone());
                i += 2;
            }
            "--global" => {
                global = true;
                i += 1;
            }
            other if other.starts_with('-') => bail!("unknown rollback option {other}"),
            other => {
                if id.replace(other.to_string()).is_some() {
                    bail!("rollback takes one install id");
                }
                i += 1;
            }
        }
    }
    if global && desktop.is_some() {
        bail!("--global cannot be combined with --desktop");
    }
    let id = id.context("rollback needs ID")?;
    let root = match root {
        Some(root) => root,
        None => {
            let status = soil::install::status_roots(&default_roots())?;
            let mut matches = status
                .installs
                .into_iter()
                .filter(|record| record.id == id)
                .map(|record| record.root);
            let first = matches
                .next()
                .with_context(|| format!("no managed install {id:?}"))?;
            if let Some(second) = matches.next() {
                bail!(
                    "install {id:?} is in more than one root ({} and {}); pass --root",
                    first.display(),
                    second.display()
                );
            }
            first
        }
    };
    let report = if global {
        soil::install::rollback_device(&root, &id)?
    } else {
        soil::install::rollback_scoped(&root, &id, desktop.as_deref())?
    };
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}
