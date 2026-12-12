//! Per-user `loamd` supervisor.
//!
//! The daemon owns one process, a command registry, a plugin registry and the
//! command instances it starts. It is deliberately per-user: the socket is
//! created in the user's runtime directory and a peer is accepted only when its
//! Unix uid matches the daemon's effective uid. There is no root mode, group
//! ACL or remote control surface in this slice.
//!
//! The control protocol is a single newline-delimited JSON request and response
//! over a Unix stream. It is a local admin surface, not a wasm capability and
//! not a second package format.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::{
        Arc, Mutex, OnceLock, RwLock, Weak,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use wasmtime::Engine;

use crate::{
    Bus,
    command::{
        CommandRegistry, CommandRunner, RecordsBinding, RunLimits, RunOutput, RunRequest,
        plugin::PluginRegistry,
    },
    log::LogStore,
    spore::{Manifest, SurfaceKind},
    web::{SporeApi, StaticSurface},
};

/// How many live instances one daemon may own.
pub const DEFAULT_MAX_INSTANCES: usize = 8;

/// A request from `loamd`'s local control client.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "kebab-case")]
pub enum Request {
    Ping,
    List,
    Inspect {
        id: String,
    },
    Logs {
        id: String,
    },
    Start {
        id: String,
        command: String,
        /// Host-owned generic execution context. The context resolves VFS,
        /// Records and principal bindings; the caller supplies only its id.
        #[serde(default)]
        context: Option<String>,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
        #[serde(default)]
        cwd: Option<String>,
        #[serde(default)]
        stdin: Option<String>,
        #[serde(default)]
        timeout_ms: Option<u64>,
        #[serde(default)]
        max_stdout_bytes: Option<usize>,
        #[serde(default)]
        max_stderr_bytes: Option<usize>,
        #[serde(default)]
        max_memory_bytes: Option<usize>,
    },
    Stop {
        id: String,
    },
    ImageList,
    ImagePlan {
        spore: String,
    },
    ImageStart {
        id: String,
        spore: String,
        /// Host-owned generic execution context id.
        #[serde(default)]
        context: Option<String>,
        /// Host-owned generic HTTP service address. None starts a native image.
        #[serde(default)]
        http_listen: Option<String>,
    },
    ImageEval {
        id: String,
        source: String,
        /// Caller identity for the native live-image REPL.
        #[serde(default)]
        actor: Option<String>,
        /// Optimistic concurrency check for a patch or clear.
        #[serde(default)]
        expected_generation: Option<u64>,
    },
    ImageExports {
        id: String,
        /// Operator-owned MCP export policy. The caller is local admin; the
        /// image cannot authorize its own exports.
        policy: Value,
        actor: String,
        desktop: String,
    },
    ImageInvoke {
        id: String,
        tool: String,
        arguments: Value,
        policy: Value,
        actor: String,
        desktop: String,
        #[serde(default)]
        expected_generation: Option<u64>,
    },
    ImageStatus {
        id: String,
    },
    ImageAttachHandle {
        id: String,
        #[serde(default)]
        role: Option<String>,
    },
    ImageEvalHandle {
        handle: String,
        source: String,
        expected_generation: u64,
        expected_lease_epoch: u64,
        deadline_ms: u64,
    },
    ImageLoadHandle {
        handle: String,
        path: String,
        expected_generation: u64,
        expected_lease_epoch: u64,
        deadline_ms: u64,
    },
    ImageFlushHandle {
        handle: String,
        expected_generation: u64,
        expected_lease_epoch: u64,
        deadline_ms: u64,
    },
    ImageCancelHandle {
        handle: String,
    },
    ImageDetachHandle {
        handle: String,
    },
    ImageStatusHandle {
        handle: String,
    },
    ImageStop {
        id: String,
    },
    WindowList,
    WindowStart {
        id: String,
        url: String,
        title: String,
        width: u32,
        height: u32,
    },
    WindowStop {
        id: String,
    },
    Reload,
    Shutdown,
}

/// What the daemon needs to start.
pub struct Options {
    pub socket: PathBuf,
    pub roots: Vec<PathBuf>,
    pub records: Option<RecordsBinding>,
    pub bus: Option<Arc<dyn Bus>>,
    pub max_instances: usize,
    /// The live Soil image runtime. `None` means use `soil-image` on PATH.
    pub image_runtime: Option<PathBuf>,
    /// The native webview host. `None` means use `loam-window` on PATH.
    pub window_runtime: Option<PathBuf>,
    /// Static web surface listener. `None` leaves manifest web surfaces unserved.
    pub web_listen: Option<String>,
    /// Durable instance logs. `None` uses the per-user state directory.
    pub log_root: Option<PathBuf>,
    /// Rotate an instance log before it grows past this many bytes.
    pub log_max_bytes: u64,
    /// Generations kept beside the current file.
    pub log_keep: usize,
    /// The Mycelium home used to publish manifest web leases. `None` uses
    /// `$MYCELIUM_HOME` or `~/.mycelium`.
    pub mycelium_home: Option<PathBuf>,
    /// Whether manifest web surfaces publish a Mycelium service lease.
    pub publish_leases: bool,
    /// `soil:streams` listeners. Built without a transport feature they are
    /// reported and skipped, not fatal: a host may be configured for a stream
    /// it was not compiled to serve.
    pub stream: Option<crate::config::StreamConfig>,
    /// Target image whose exports a Soil application Spore may project.
    pub projection_target: Option<String>,
}

impl Options {
    pub fn new(socket: impl Into<PathBuf>, roots: Vec<PathBuf>) -> Self {
        Self {
            socket: socket.into(),
            roots,
            records: None,
            bus: None,
            max_instances: DEFAULT_MAX_INSTANCES,
            image_runtime: None,
            window_runtime: None,
            web_listen: None,
            log_root: None,
            log_max_bytes: crate::log::DEFAULT_MAX_BYTES,
            log_keep: crate::log::DEFAULT_KEEP,
            mycelium_home: None,
            publish_leases: true,
            stream: None,
            projection_target: None,
        }
    }
}

/// The default per-user socket.
pub fn default_socket() -> PathBuf {
    if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR").filter(|value| !value.is_empty()) {
        return PathBuf::from(runtime).join("loam/loamd.sock");
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    home.join(".local/share/loam/loamd.sock")
}

/// Send one request to a running daemon.
pub fn request(socket: &Path, request: &Request) -> Result<Value> {
    let mut stream =
        UnixStream::connect(socket).with_context(|| format!("connect to {}", socket.display()))?;
    let line = serde_json::to_string(request)?;
    stream.write_all(line.as_bytes())?;
    stream.write_all(b"\n")?;
    stream.flush()?;

    let mut response = String::new();
    BufReader::new(stream).read_line(&mut response)?;
    if response.trim().is_empty() {
        bail!("daemon closed the connection without a response");
    }
    Ok(serde_json::from_str(&response)?)
}

/// Run the per-user daemon until a `shutdown` request.
pub fn serve(options: Options) -> Result<()> {
    if options.max_instances == 0 {
        bail!("--max-instances must be greater than zero");
    }
    let logs = LogStore::new(
        options
            .log_root
            .clone()
            .unwrap_or_else(crate::log::default_root),
        options.log_max_bytes,
        options.log_keep,
    )
    .context("open instance log directory")?;
    let _ = logs.append(
        "loamd",
        format!("{} loamd started roots={:?}\n", now_millis(), options.roots).as_bytes(),
    );
    let streams = crate::stream::StreamHub::new();
    start_stream_transports(options.stream.clone(), streams.clone())?;
    let registry = Arc::new(CommandRegistry::scan_roots(&options.roots)?);
    let plugins = PluginRegistry::scan_roots(&options.roots)?;
    let daemon = Arc::new(Daemon {
        roots: options.roots,
        registry: RwLock::new(registry),
        plugins: RwLock::new(plugins),
        records: options.records,
        bus: options.bus,
        max_instances: options.max_instances,
        streams,
        image_runtime: options.image_runtime,
        window_runtime: options.window_runtime,
        web: RwLock::new(None),
        launches: Mutex::new(BTreeMap::new()),
        logs: logs.clone(),
        instances: Mutex::new(BTreeMap::new()),
        images: Mutex::new(BTreeMap::new()),
        windows: Mutex::new(BTreeMap::new()),
        self_ref: OnceLock::new(),
        attachments: Mutex::new(BTreeMap::new()),
        projection_target: options.projection_target,
        shutdown: AtomicBool::new(false),
    });
    let _ = daemon.self_ref.set(Arc::downgrade(&daemon));
    let api: Arc<dyn SporeApi> = Arc::new(DaemonApi {
        daemon: Arc::downgrade(&daemon),
    });
    let web = WebHost::start(
        daemon.roots.clone(),
        options.web_listen.clone(),
        options.mycelium_home.clone(),
        options.publish_leases,
        api,
        logs.clone(),
    )?;
    *daemon.web.write().expect("web host lock poisoned") = Some(web);
    let listener = bind_socket(&options.socket)?;
    listener.set_nonblocking(true)?;

    while !daemon.shutdown.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                let daemon = Arc::clone(&daemon);
                thread::spawn(move || {
                    if let Err(error) = handle_client(stream, &daemon) {
                        eprintln!("loamd: control connection: {error:#}");
                    }
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(50));
            }
            Err(error) => return Err(error).context("accept loamd control connection"),
        }
    }

    let _ = logs.append(
        "loamd",
        format!("{} loamd stopped\n", now_millis()).as_bytes(),
    );
    let _ = fs::remove_file(&options.socket);
    Ok(())
}

/// Run the configured `soil:streams` listeners on their own runtime thread.
///
/// The daemon is std-thread based; the transports are async. One thread runs a
/// tokio runtime that owns every listener, sharing the single StreamHub with the
/// instance runner. A configured transport that this build lacks is logged and
/// skipped rather than failing the daemon.
fn start_stream_transports(
    config: Option<crate::config::StreamConfig>,
    hub: crate::stream::StreamHub,
) -> Result<()> {
    let Some(_config) = config else { return Ok(()) };
    #[cfg(not(any(feature = "stream-ws", feature = "stream-iroh")))]
    {
        let _ = &hub;
        eprintln!(
            "loamd: stream listeners configured but this build has no transport feature \
             (stream-ws, stream-iroh); nothing accepted"
        );
        Ok(())
    }
    #[cfg(any(feature = "stream-ws", feature = "stream-iroh"))]
    {
        std::thread::Builder::new()
            .name("loamd-streams".into())
            .spawn(move || {
                let runtime = match tokio::runtime::Runtime::new() {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        eprintln!("loamd: stream runtime: {error}");
                        return;
                    }
                };
                runtime.block_on(async move {
                    // Each transport is independent: a bad address for one must
                    // not disable the other, so every failure is logged and
                    // skipped rather than returning from the block.
                    #[cfg(feature = "stream-ws")]
                    if let Some(ws) = _config.ws.clone() {
                        match ws.listen.parse::<std::net::SocketAddr>() {
                            Ok(listen) => {
                                let options = crate::stream_ws::WsOptions {
                                    listen,
                                    tls: match (ws.cert.clone(), ws.key.clone()) {
                                        (Some(cert), Some(key)) => {
                                            Some(crate::stream_ws::Tls { cert, key })
                                        }
                                        _ => None,
                                    },
                                    protocols: ws.protocols.clone(),
                                };
                                let hub = hub.clone();
                                tokio::spawn(async move {
                                    if let Err(error) = crate::stream_ws::serve(hub, options).await
                                    {
                                        eprintln!("loamd: stream ws: {error:#}");
                                    }
                                });
                            }
                            Err(error) => {
                                eprintln!("loamd: stream ws listen {:?}: {error}", ws.listen)
                            }
                        }
                    }
                    #[cfg(not(feature = "stream-ws"))]
                    if _config.ws.is_some() {
                        eprintln!("loamd: stream ws configured but built without stream-ws");
                    }
                    #[cfg(feature = "stream-iroh")]
                    if let Some(iroh) = _config.iroh.clone() {
                        let allow = iroh
                            .allow
                            .iter()
                            .map(|id| id.parse::<iroh::EndpointId>())
                            .collect::<std::result::Result<Vec<_>, _>>();
                        match (iroh.bind.parse::<std::net::SocketAddr>(), allow) {
                            (Ok(bind), Ok(allow)) => {
                                let options = crate::stream_iroh::IrohOptions {
                                    bind,
                                    alpns: iroh.alpns.clone(),
                                    key: iroh.key.clone(),
                                    allow,
                                };
                                let hub = hub.clone();
                                tokio::spawn(async move {
                                    if let Err(error) =
                                        crate::stream_iroh::serve(hub, options).await
                                    {
                                        eprintln!("loamd: stream iroh: {error:#}");
                                    }
                                });
                            }
                            (Err(error), _) => {
                                eprintln!("loamd: stream iroh bind {:?}: {error}", iroh.bind)
                            }
                            (_, Err(error)) => eprintln!("loamd: stream iroh allow: {error}"),
                        }
                    }
                    #[cfg(not(feature = "stream-iroh"))]
                    if _config.iroh.is_some() {
                        eprintln!("loamd: stream iroh configured but built without stream-iroh");
                    }
                    std::future::pending::<()>().await;
                });
            })
            .context("spawn stream runtime thread")?;
        Ok(())
    }
}

/// Static web surfaces have two lives: the listener that answers requests and
/// the leases that make those names routable. Both follow the package roots.
/// Watching the roots here is what lets an install of a new web Spore add its
/// name, publish its lease, and extend the frontdoor certificate without a
/// daemon restart.
struct WebHost {
    roots: Vec<PathBuf>,
    address: String,
    mycelium_home: Option<PathBuf>,
    publish_leases: bool,
    surfaces: Arc<RwLock<Vec<StaticSurface>>>,
    serving: Mutex<Option<WebServing>>,
    api: Arc<dyn SporeApi>,
    logs: LogStore,
}

struct WebServing {
    endpoint: String,
}

impl WebHost {
    fn start(
        roots: Vec<PathBuf>,
        listen: Option<String>,
        mycelium_home: Option<PathBuf>,
        publish_leases: bool,
        api: Arc<dyn SporeApi>,
        logs: LogStore,
    ) -> Result<Arc<Self>> {
        let host = Arc::new(Self {
            roots,
            address: listen.unwrap_or_else(|| "127.0.0.1:8799".into()),
            mycelium_home,
            publish_leases,
            surfaces: Arc::new(RwLock::new(Vec::new())),
            serving: Mutex::new(None),
            api,
            logs,
        });
        host.refresh()?;

        let leases = Arc::clone(&host);
        let _ = thread::Builder::new()
            .name("loamd-web-lease".into())
            .spawn(move || {
                loop {
                    thread::sleep(Duration::from_secs(leases.renew_secs()));
                    leases.publish();
                }
            });

        let watcher = Arc::clone(&host);
        let _ = thread::Builder::new()
            .name("loamd-web-watch".into())
            .spawn(move || {
                loop {
                    thread::sleep(Duration::from_secs(5));
                    if let Err(error) = watcher.refresh() {
                        eprintln!("loamd: static web surface refresh: {error:#}");
                    }
                }
            });
        Ok(host)
    }

    fn surfaces(&self) -> Vec<StaticSurface> {
        self.surfaces
            .read()
            .expect("web surface lock poisoned")
            .clone()
    }

    fn refresh(self: &Arc<Self>) -> Result<()> {
        let surfaces = crate::web::discover(&self.roots)?;
        if surface_stamp(&surfaces) == surface_stamp(&self.surfaces()) {
            return Ok(());
        }

        let endpoint = {
            let mut serving = self.serving.lock().expect("web serving lock poisoned");
            if serving.is_none() && !surfaces.is_empty() {
                let listener = std::net::TcpListener::bind(&self.address)
                    .with_context(|| format!("bind static web surface {}", self.address))?;
                let endpoint = crate::web::loopback_endpoint(&listener)?;
                *serving = Some(WebServing {
                    endpoint: endpoint.clone(),
                });
                let shared = Arc::clone(&self.surfaces);
                let api = Arc::clone(&self.api);
                let address = self.address.clone();
                let _ = thread::Builder::new()
                    .name("loamd-web".into())
                    .spawn(move || {
                        if let Err(error) = crate::web::serve(shared, api, listener) {
                            eprintln!("loamd: static web surface {address}: {error:#}");
                        }
                    });
                endpoint
            } else {
                serving
                    .as_ref()
                    .map(|serving| serving.endpoint.clone())
                    .unwrap_or_default()
            }
        };

        *self.surfaces.write().expect("web surface lock poisoned") = surfaces.clone();
        if self.publish_leases && !endpoint.is_empty() {
            publish_web_leases(&surfaces, &endpoint, self.mycelium_home.as_deref());
        }
        if self.publish_leases {
            self.ensure_certificate();
        }
        Ok(())
    }

    fn publish(&self) {
        if !self.publish_leases {
            return;
        }
        let endpoint = self
            .serving
            .lock()
            .expect("web serving lock poisoned")
            .as_ref()
            .map(|serving| serving.endpoint.clone());
        let Some(endpoint) = endpoint else {
            return;
        };
        publish_web_leases(&self.surfaces(), &endpoint, self.mycelium_home.as_deref());
    }

    fn renew_secs(&self) -> u64 {
        self.surfaces()
            .iter()
            .map(|surface| surface.ttl_secs)
            .min()
            .unwrap_or(240)
            / 3
    }

    /// Ask Mycelium to renew its frontdoor leaf for the catalog we just wrote.
    /// The CA is reused; this must not turn a routine install into a new trust
    /// decision. A pre-#61 install with no `ca-key.pem` is told exactly which
    /// one-time command migrates it.
    fn ensure_certificate(&self) {
        let home = self
            .mycelium_home
            .clone()
            .or_else(|| std::env::var_os("MYCELIUM_HOME").map(PathBuf::from))
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".mycelium")));
        let Some(home) = home else { return };
        let Some(binary) = mycelium_binary(&home) else {
            eprintln!(
                "loamd: no mycelium binary found; a new .myc name will need `mycelium frontdoor install --write --trust-cert`"
            );
            return;
        };
        let output = match Command::new(&binary)
            .args(["frontdoor", "renew", "--write", "--path"])
            .arg(&home)
            .output()
        {
            Ok(output) => output,
            Err(error) => {
                eprintln!("loamd: run {}: {error}", binary.display());
                return;
            }
        };
        if output.status.success() {
            let message = String::from_utf8_lossy(&output.stdout);
            if let Some(line) = message.lines().find(|line| !line.trim().is_empty()) {
                let _ = self.logs.append(
                    "loamd",
                    format!("{} frontdoor certificate: {line}\n", now_millis()).as_bytes(),
                );
            }
        } else {
            let message = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            eprintln!("loamd: frontdoor certificate: {message}");
            let _ = self.logs.append(
                "loamd",
                format!("{} frontdoor certificate failed: {message}\n", now_millis()).as_bytes(),
            );
        }
    }
}

fn surface_stamp(surfaces: &[StaticSurface]) -> Vec<(String, String, String, String)> {
    let mut stamp = surfaces
        .iter()
        .map(|surface| {
            (
                surface.package.display().to_string(),
                surface.name.clone(),
                surface.version.clone(),
                surface.entry.display().to_string(),
            )
        })
        .collect::<Vec<_>>();
    stamp.sort();
    stamp
}

fn loam_window_binary() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("LOAM_WINDOW_BIN").filter(|value| !value.is_empty()) {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
    }
    if let Ok(current) = std::env::current_exe() {
        let sibling = current.with_file_name("loam-window");
        if sibling.is_file() {
            return Some(sibling);
        }
    }
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        for dir in [home.join(".local/bin"), home.join(".cargo/bin")] {
            let candidate = dir.join("loam-window");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .map(|dir| dir.join("loam-window"))
            .find(|candidate| candidate.is_file())
    })
}

fn loam_binary() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("LOAM_BIN").filter(|value| !value.is_empty()) {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
    }
    if let Ok(current) = std::env::current_exe() {
        let sibling = current.with_file_name("loam");
        if sibling.is_file() {
            return Some(sibling);
        }
    }
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        for dir in [home.join(".local/bin"), home.join(".cargo/bin")] {
            let candidate = dir.join("loam");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .map(|dir| dir.join("loam"))
            .find(|candidate| candidate.is_file())
    })
}

fn mycelium_binary(home: &Path) -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("LOAM_MYCELIUM_BIN").filter(|value| !value.is_empty()) {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
    }
    let installed = home.join("bin/mycelium");
    if installed.is_file() {
        return Some(installed);
    }
    std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .map(|dir| dir.join("mycelium"))
            .find(|candidate| candidate.is_file())
    })
}

fn publish_web_leases(
    surfaces: &[crate::web::StaticSurface],
    endpoint: &str,
    mycelium_home: Option<&Path>,
) {
    let home = mycelium_home
        .map(Path::to_path_buf)
        .or_else(|| std::env::var_os("MYCELIUM_HOME").map(PathBuf::from))
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".mycelium")));
    let Some(home) = home else { return };
    let mut identity = match crate::spore::identity::Identity::read(&home) {
        Ok(identity) => identity,
        Err(error) => {
            eprintln!("loamd: static web surface has no Mycelium identity: {error}");
            return;
        }
    };
    // `Identity` carries the short certificate digest; Mycelium leases use the
    // full peer key. Prefer the daemon's published id, then an explicit env var.
    if let Some(node_id) = std::env::var("MYCELIUM_NODE_ID")
        .ok()
        .filter(|id| id.len() == 64)
    {
        identity.node_id = node_id;
    } else if let Ok(bytes) = fs::read(home.join("application-services.json"))
        && let Ok(value) = serde_json::from_slice::<Value>(&bytes)
        && let Some(id) = value["observations"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|entry| entry["provenance"]["observer"].as_str())
            .find(|id| id.len() == 64)
    {
        identity.node_id = id.to_owned();
    }
    let publisher = crate::spore::publisher::TrustedPublisher {
        principal: "loam-local".into(),
        grant_id: "loam-local".into(),
        key_id: "loam-local".into(),
    };
    let path = home.join("application-services.json");
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs());
    let mut document: Value = fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_else(|| json!({"schema_version": 1, "observations": []}));
    let Some(observations) = document
        .get_mut("observations")
        .and_then(Value::as_array_mut)
    else {
        eprintln!("loamd: application-services.json is not a catalog");
        return;
    };
    for surface in surfaces {
        let lock = fs::read_to_string(surface.package.join("spore.lock"))
            .ok()
            .and_then(|source| crate::spore::Lock::parse(&source).ok())
            .unwrap_or_else(|| crate::spore::Lock {
                id: surface.spore_id.clone(),
                version: surface.version.clone(),
                files: Vec::new(),
                digest: "sha256:local".into(),
            });
        let rendered = match crate::spore::lease::document_for(
            &surface.spore_id,
            &surface.version,
            &surface.anycast,
            &lock,
            &publisher,
            &identity,
            &[endpoint.to_owned()],
            now,
        ) {
            Ok(document) => document,
            Err(error) => {
                eprintln!("loamd: static web lease {}: {error}", surface.name);
                continue;
            }
        };
        let service_id = match crate::spore::lease::service_id_for(&surface.anycast, &identity) {
            Ok(service_id) => service_id,
            Err(_) => continue,
        };
        observations.retain(|entry| {
            entry["service_id"] != service_id
                && !(entry["value"]["kind"] == surface.kind
                    && entry["value"]["names"]
                        .as_array()
                        .is_some_and(|names| names.iter().any(|name| name == &surface.name)))
        });
        if let Some(observation) = rendered["observations"].get(0).cloned() {
            observations.push(observation);
        }
    }
    if let Ok(text) = serde_json::to_vec_pretty(&document)
        && let Err(error) = fs::write(&path, text)
    {
        eprintln!("loamd: write {}: {error}", path.display());
    }
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

fn bind_socket(path: &Path) -> Result<UnixListener> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("chmod {}", parent.display()))?;
    }
    if path.exists() {
        if UnixStream::connect(path).is_ok() {
            bail!("loamd is already listening on {}", path.display());
        }
        fs::remove_file(path).with_context(|| format!("remove stale {}", path.display()))?;
    }
    let listener = UnixListener::bind(path).with_context(|| format!("bind {}", path.display()))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .with_context(|| format!("chmod {}", path.display()))?;
    Ok(listener)
}

fn handle_client(stream: UnixStream, daemon: &Arc<Daemon>) -> Result<()> {
    let peer = peer_uid(&stream)?;
    let me = unsafe { libc::geteuid() };
    if peer != me {
        bail!("peer uid {peer} is not this daemon's uid {me}");
    }

    let mut line = String::new();
    let mut reader = BufReader::new(&stream);
    reader.read_line(&mut line)?;
    if line.trim().is_empty() {
        bail!("empty control request");
    }
    let request: Request = serde_json::from_str(&line)?;
    let response = daemon.handle(request);
    let mut stream = stream;
    serde_json::to_writer(&mut stream, &response)?;
    stream.write_all(b"\n")?;
    stream.flush()?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn peer_uid(stream: &UnixStream) -> Result<u32> {
    use std::{mem::size_of, os::fd::AsRawFd};

    let mut credentials: libc::ucred = unsafe { std::mem::zeroed() };
    let mut length = size_of::<libc::ucred>() as libc::socklen_t;
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut credentials as *mut _ as *mut libc::c_void,
            &mut length,
        )
    };
    if result != 0 {
        return Err(std::io::Error::last_os_error()).context("read peer credentials");
    }
    Ok(credentials.uid)
}

#[cfg(target_os = "macos")]
fn peer_uid(stream: &UnixStream) -> Result<u32> {
    use std::os::fd::AsRawFd;

    let mut uid: libc::uid_t = 0;
    let mut gid: libc::gid_t = 0;
    let result = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) };
    if result != 0 {
        return Err(std::io::Error::last_os_error()).context("read peer credentials");
    }
    Ok(uid)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn peer_uid(_stream: &UnixStream) -> Result<u32> {
    bail!("peer credential checks are not implemented on this Unix")
}

#[derive(Clone)]
struct AttachmentRecord {
    handle: String,
    image: String,
    started_ms: u64,
    /// The image instance is the lease. A restarted/reattached image has a new
    /// started_ms, so an old handle cannot address it.
    lease_epoch: u64,
    actor: String,
    desktop: String,
    image_role: Option<String>,
    config_path: Option<String>,
    runtime_path: Option<String>,
    cancelled: Arc<AtomicBool>,
}

struct Daemon {
    roots: Vec<PathBuf>,
    registry: RwLock<Arc<CommandRegistry>>,
    plugins: RwLock<PluginRegistry>,
    records: Option<RecordsBinding>,
    bus: Option<Arc<dyn Bus>>,
    max_instances: usize,
    image_runtime: Option<PathBuf>,
    window_runtime: Option<PathBuf>,
    web: RwLock<Option<Arc<WebHost>>>,
    launches: Mutex<BTreeMap<String, SporeLaunch>>,
    logs: LogStore,
    /// One queue for every Spore session this host accepts, from every
    /// transport. A Spore `accept`s by protocol, not by transport.
    streams: crate::stream::StreamHub,
    instances: Mutex<BTreeMap<String, InstanceRecord>>,
    images: Mutex<BTreeMap<String, ImageRecord>>,
    windows: Mutex<BTreeMap<String, WindowRecord>>,
    /// Weak handle used by the generic image-control host seam. Set once after
    /// the daemon is wrapped in Arc; never set by a guest.
    self_ref: OnceLock<Weak<Daemon>>,
    /// Opaque connection-scoped attachment handles. They do not own the image.
    attachments: Mutex<BTreeMap<String, AttachmentRecord>>,
    /// Optional target image for a Soil application Spore started in this
    /// daemon. The target is looked up by id at start time; no guest can choose
    /// an arbitrary image or actor.
    projection_target: Option<String>,
    shutdown: AtomicBool,
}

struct SporeLaunch {
    surface: String,
    target: String,
    child: Option<Child>,
    started_ms: u64,
}

struct DaemonApi {
    daemon: Weak<Daemon>,
}

impl DaemonApi {
    fn daemon(&self) -> std::result::Result<Arc<Daemon>, String> {
        self.daemon
            .upgrade()
            .ok_or_else(|| "loamd is shutting down".into())
    }
}

impl SporeApi for DaemonApi {
    fn entries(&self) -> std::result::Result<Value, String> {
        self.daemon()?.spore_entries()
    }

    fn launch(&self, id: &str, surface: &str, native: bool) -> std::result::Result<Value, String> {
        self.daemon()?.spore_launch(id, surface, native)
    }

    fn running(&self) -> std::result::Result<Value, String> {
        Ok(self.daemon()?.spore_running())
    }

    fn stop(&self, id: &str) -> std::result::Result<Value, String> {
        self.daemon()?.spore_stop(id)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum State {
    Running,
    Stopping,
    Exited,
    Failed,
    Stopped,
}

#[derive(Debug)]
struct InstanceRecord {
    id: String,
    command: String,
    context: Option<String>,
    args: Vec<String>,
    started_ms: u64,
    limits: RunLimits,
    state: State,
    cancel: Option<Engine>,
    output: Option<RunOutput>,
    error: Option<String>,
}

struct ImageHttp {
    address: String,
    abort: tokio::task::AbortHandle,
    thread: Option<thread::JoinHandle<()>>,
}

impl Drop for ImageHttp {
    fn drop(&mut self) {
        self.abort.abort();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct ImageRecord {
    id: String,
    spore: String,
    plan: Value,
    /// External `soil-image` child, when this is the legacy path.
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    stdout: Option<BufReader<ChildStdout>>,
    /// In-process live image store, when this is the native path.
    native: Option<Arc<Mutex<crate::live_image::LiveImage>>>,
    started_ms: u64,
    context: Option<String>,
    vfs_root: Option<PathBuf>,
    records_root: Option<PathBuf>,
    records_book: Option<String>,
    principal_actor: Option<String>,
    principal_kind: Option<String>,
    /// Authenticated Desktop context, when the host owns one.
    desktop: Option<String>,
    /// Configuration role and source paths for a config/runtime image.
    image_role: Option<String>,
    config_path: Option<String>,
    runtime_path: Option<String>,
    /** Generic HTTP service surface, when this image exports wasi:http. */
    http: Option<ImageHttp>,
}

/// A host-owned, opaque execution context. Loam does not know higher-level
/// organizational semantics: it knows that an instance may be bound to a VFS
/// root, a Records book, and a Soil principal. The host that owns those
/// resources writes this file; the caller names only the context id.
#[derive(Debug, Clone, Deserialize)]
struct ExecutionContextConfig {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    vfs_root: Option<String>,
    #[serde(default)]
    records_root: Option<String>,
    #[serde(default)]
    records_book: Option<String>,
    #[serde(default)]
    records_collection: Option<String>,
    #[serde(default)]
    principal_actor: Option<String>,
    #[serde(default)]
    principal_kind: Option<String>,
    #[serde(default)]
    desktop: Option<String>,
    #[serde(default)]
    projection_target: Option<String>,
    #[serde(default)]
    image_role: Option<String>,
    #[serde(default)]
    config_path: Option<String>,
    #[serde(default)]
    runtime_path: Option<String>,
}

#[derive(Debug, Clone)]
struct ExecutionContext {
    id: String,
    vfs_root: Option<PathBuf>,
    records_root: Option<PathBuf>,
    records_book: Option<String>,
    records_collection: Option<String>,
    principal_actor: Option<String>,
    principal_kind: Option<String>,
    desktop: Option<String>,
    projection_target: Option<String>,
    image_role: Option<String>,
    config_path: Option<String>,
    runtime_path: Option<String>,
}

impl ExecutionContext {
    fn records_binding(&self) -> Option<RecordsBinding> {
        Some(RecordsBinding {
            root: self.records_root.clone()?,
            book: self.records_book.clone()?,
            collection: match self.records_collection.as_deref() {
                Some("*") => String::new(),
                Some(collection) => collection.to_string(),
                None => "records".to_string(),
            },
        })
    }
}

fn context_dir() -> PathBuf {
    std::env::var_os("LOAM_CONTEXTS_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
                .join(".config")
                .join("loam")
                .join("contexts")
        })
}

fn expand_home(value: &str) -> PathBuf {
    if let Some(rest) = value.strip_prefix("~/") {
        PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(rest)
    } else {
        PathBuf::from(value)
    }
}

fn canonical_dir(value: &str, what: &str) -> Result<PathBuf> {
    let path = expand_home(value);
    let path =
        fs::canonicalize(&path).with_context(|| format!("resolve {what} {}", path.display()))?;
    if !path.is_dir() {
        bail!("{what} is not a directory: {}", path.display());
    }
    Ok(path)
}

fn read_execution_context_from(dir: &Path, id: &str) -> Result<ExecutionContext> {
    if id.is_empty()
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        bail!("context id must be a simple name");
    }
    let path = dir.join(format!("{id}.toml"));
    let text = fs::read_to_string(&path)
        .with_context(|| format!("read execution context {}", path.display()))?;
    let config: ExecutionContextConfig = toml::from_str(&text)
        .with_context(|| format!("parse execution context {}", path.display()))?;
    Ok(ExecutionContext {
        id: config.id.unwrap_or_else(|| id.to_string()),
        vfs_root: config
            .vfs_root
            .as_deref()
            .map(|value| canonical_dir(value, "context vfs_root"))
            .transpose()?,
        records_root: config
            .records_root
            .as_deref()
            .map(|value| canonical_dir(value, "context records_root"))
            .transpose()?,
        records_book: config.records_book.filter(|value| !value.trim().is_empty()),
        records_collection: config
            .records_collection
            .filter(|value| !value.trim().is_empty()),
        principal_actor: config
            .principal_actor
            .filter(|value| !value.trim().is_empty()),
        principal_kind: config
            .principal_kind
            .filter(|value| !value.trim().is_empty()),
        desktop: config.desktop.filter(|value| !value.trim().is_empty()),
        projection_target: config
            .projection_target
            .filter(|value| !value.trim().is_empty()),
        image_role: config.image_role.filter(|value| !value.trim().is_empty()),
        config_path: config.config_path.filter(|value| !value.trim().is_empty()),
        runtime_path: config.runtime_path.filter(|value| !value.trim().is_empty()),
    })
}

fn read_execution_context(id: &str) -> Result<ExecutionContext> {
    read_execution_context_from(&context_dir(), id)
}

struct ImageProjectionBridge {
    target: Arc<Mutex<crate::live_image::LiveImage>>,
    caller_principal: String,
    caller_desktop: String,
}

impl crate::image_projection::ImageProjection for ImageProjectionBridge {
    fn catalog(&self) -> anyhow::Result<Vec<crate::mcp_projection::ProjectedFunction>> {
        let target = self
            .target
            .lock()
            .map_err(|_| anyhow::anyhow!("target image lock poisoned"))?;
        if target.principal() != self.caller_principal
            || target.desktop() != Some(self.caller_desktop.as_str())
        {
            anyhow::bail!("image projection is not authorized for this principal/Desktop");
        }
        target.raw_catalog()
    }

    fn call(
        &self,
        tool: &str,
        arguments: &str,
    ) -> anyhow::Result<crate::mcp_projection::Invocation> {
        let arguments: Value = serde_json::from_str(arguments)
            .map_err(|error| anyhow::anyhow!("invalid projection arguments: {error}"))?;
        let mut target = self
            .target
            .lock()
            .map_err(|_| anyhow::anyhow!("target image lock poisoned"))?;
        if target.principal() != self.caller_principal
            || target.desktop() != Some(self.caller_desktop.as_str())
        {
            anyhow::bail!("image projection is not authorized for this principal/Desktop");
        }
        target.raw_invoke(tool, &arguments)
    }
}

struct WindowRecord {
    id: String,
    url: String,
    title: String,
    width: u32,
    height: u32,
    child: Child,
    started_ms: u64,
    state: State,
    error: Option<String>,
}

#[derive(Debug, Serialize)]
struct WindowView {
    id: String,
    url: String,
    title: String,
    width: u32,
    height: u32,
    state: State,
    started_ms: u64,
    pid: u32,
    error: Option<String>,
}

impl WindowRecord {
    fn refresh(&mut self) {
        if self.state != State::Running {
            return;
        }
        match self.child.try_wait() {
            Ok(Some(status)) => {
                self.state = State::Exited;
                if !status.success() {
                    self.error = Some(format!("window exited: {status}"));
                }
            }
            Ok(None) => {}
            Err(error) => {
                self.state = State::Failed;
                self.error = Some(format!("wait for window: {error}"));
            }
        }
    }

    fn view(&self) -> WindowView {
        WindowView {
            id: self.id.clone(),
            url: self.url.clone(),
            title: self.title.clone(),
            width: self.width,
            height: self.height,
            state: self.state,
            started_ms: self.started_ms,
            pid: self.child.id(),
            error: self.error.clone(),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct ImageView {
    id: String,
    spore: String,
    started_ms: u64,
    mode: String,
    http: Option<String>,
    pid: Option<u32>,
    generation: Option<u64>,
    module_sha256: Option<String>,
    handler: Option<crate::image_handler::ImageHandlerState>,
    imports: Vec<String>,
    refused: Vec<String>,
    context: Option<String>,
    vfs_root: Option<String>,
    records_root: Option<String>,
    records_book: Option<String>,
    principal_actor: Option<String>,
    principal_kind: Option<String>,
    desktop: Option<String>,
}

fn start_http_image(
    id: String,
    spore: String,
    bytes: Vec<u8>,
    builder: crate::host::WasiHostBuilder,
    listen: String,
) -> anyhow::Result<(String, ImageHttp)> {
    use std::sync::mpsc;
    let listener = std::net::TcpListener::bind(&listen)
        .with_context(|| format!("bind http image {listen}"))?;
    listener.set_nonblocking(true)?;
    let address = listener.local_addr()?.to_string();
    let (sender, receiver) = mpsc::channel();
    let thread = thread::Builder::new()
        .name(format!("loamd-image-http-{id}"))
        .spawn(move || {
            let result = (|| -> anyhow::Result<()> {
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()?;
                let _runtime_guard = runtime.enter();
                let listener = tokio::net::TcpListener::from_std(listener)?;
                let service = std::sync::Arc::new(crate::service::HttpService::from_bytes_named(
                    &spore, &bytes, builder,
                )?);
                let task = runtime.spawn(async move {
                    if let Err(failure) = service.serve(listener).await {
                        eprintln!("loamd: http image {spore}: {failure:#}");
                    }
                });
                let _ = sender.send(Ok(task.abort_handle()));
                runtime.block_on(task).map_err(anyhow::Error::from)?;
                Ok(())
            })();
            if let Err(failure) = result {
                let _ = sender.send(Err(format!("{failure:#}")));
            }
        })?;
    let abort = receiver
        .recv()
        .map_err(|_| anyhow::anyhow!("http image thread exited before serving"))?
        .map_err(anyhow::Error::msg)?;
    let bound = address.clone();
    Ok((
        address,
        ImageHttp {
            address: bound,
            abort,
            thread: Some(thread),
        },
    ))
}

#[derive(Clone)]
struct DaemonImageControl {
    daemon: Weak<Daemon>,
    principal: String,
    desktop: String,
    image_role: Option<String>,
    config_path: Option<String>,
    runtime_path: Option<String>,
}

impl DaemonImageControl {
    fn daemon(&self) -> Result<Arc<Daemon>, crate::image_control::Error> {
        self.daemon
            .upgrade()
            .ok_or(crate::image_control::Error::Unavailable)
    }

    fn image(&self, id: &str) -> Result<crate::image_control::Image, crate::image_control::Error> {
        let (view, _) = self.with_image(id)?;
        Ok(image_from_view(&view))
    }

    fn with_image(&self, id: &str) -> Result<(ImageView, u64), crate::image_control::Error> {
        let daemon = self.daemon()?;
        let images = daemon
            .images
            .lock()
            .map_err(|_| crate::image_control::Error::Unavailable)?;
        let image = images
            .get(id)
            .ok_or(crate::image_control::Error::NotFound)?;
        if image.principal_actor.as_deref() != Some(self.principal.as_str())
            || image.desktop.as_deref() != Some(self.desktop.as_str())
        {
            return Err(crate::image_control::Error::Denied);
        }
        Ok((image.view(), image.started_ms))
    }

    fn attachment(
        &self,
        handle: &str,
    ) -> Result<(AttachmentRecord, ImageView), crate::image_control::Error> {
        let daemon = self.daemon()?;
        let record = daemon
            .attachments
            .lock()
            .map_err(|_| crate::image_control::Error::Unavailable)?
            .get(handle)
            .cloned()
            .ok_or(crate::image_control::Error::NotFound)?;
        if record.actor != self.principal || record.desktop != self.desktop {
            return Err(crate::image_control::Error::Denied);
        }
        let images = daemon
            .images
            .lock()
            .map_err(|_| crate::image_control::Error::Unavailable)?;
        let image = images
            .get(&record.image)
            .ok_or(crate::image_control::Error::NotFound)?;
        if image.started_ms != record.started_ms {
            return Err(crate::image_control::Error::Denied);
        }
        if image.principal_actor.as_deref() != Some(self.principal.as_str())
            || image.desktop.as_deref() != Some(self.desktop.as_str())
        {
            return Err(crate::image_control::Error::Denied);
        }
        Ok((record, image.view()))
    }
}

fn image_from_view(view: &ImageView) -> crate::image_control::Image {
    crate::image_control::Image {
        id: view.id.clone(),
        spore: view.spore.clone(),
        generation: view.generation.unwrap_or_default(),
        actor: view.principal_actor.clone().unwrap_or_default(),
        desktop: view.desktop.clone().unwrap_or_default(),
        state: view.mode.clone(),
    }
}

fn control_error(value: &Value) -> crate::image_control::Error {
    let text = value
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    if text.contains("denied") || text.contains("not authorized") {
        crate::image_control::Error::Denied
    } else if text.contains("not found") || text.contains("unknown image") {
        crate::image_control::Error::NotFound
    } else if text.contains("already exists") {
        crate::image_control::Error::Busy
    } else if text.contains("invalid") || text.contains("requires") || text.contains("must") {
        crate::image_control::Error::Invalid
    } else if text.contains("over") || text.contains("budget") {
        crate::image_control::Error::OverBudget
    } else {
        crate::image_control::Error::Unavailable
    }
}

impl crate::image_control::ImageControl for DaemonImageControl {
    fn create(
        &self,
        id: String,
        spore: String,
        context: String,
    ) -> Result<crate::image_control::Image, crate::image_control::Error> {
        if self.principal.is_empty() || self.desktop.is_empty() {
            return Err(crate::image_control::Error::Denied);
        }
        let daemon = self.daemon()?;
        let response = daemon.image_start(id.clone(), spore, Some(context), None);
        if response["ok"] != true {
            return Err(control_error(&response));
        }
        let view = response
            .get("data")
            .and_then(|data| data.get("view"))
            .ok_or(crate::image_control::Error::Unavailable)?;
        let view: ImageView = serde_json::from_value(view.clone())
            .map_err(|_| crate::image_control::Error::Unavailable)?;
        if view.principal_actor.as_deref() != Some(self.principal.as_str())
            || view.desktop.as_deref() != Some(self.desktop.as_str())
        {
            let _ = daemon.image_stop(&id);
            return Err(crate::image_control::Error::Denied);
        }
        Ok(image_from_view(&view))
    }

    fn attach(
        &self,
        id: String,
    ) -> Result<crate::image_control::Image, crate::image_control::Error> {
        self.image(&id)
    }

    fn status(
        &self,
        id: String,
    ) -> Result<crate::image_control::Image, crate::image_control::Error> {
        self.image(&id)
    }

    fn capabilities(
        &self,
        id: String,
    ) -> Result<Vec<crate::image_control::Capability>, crate::image_control::Error> {
        let daemon = self.daemon()?;
        let images = daemon
            .images
            .lock()
            .map_err(|_| crate::image_control::Error::Unavailable)?;
        let image = images
            .get(&id)
            .ok_or(crate::image_control::Error::NotFound)?;
        if image.principal_actor.as_deref() != Some(self.principal.as_str())
            || image.desktop.as_deref() != Some(self.desktop.as_str())
        {
            return Err(crate::image_control::Error::Denied);
        }
        let native = image
            .native
            .as_ref()
            .ok_or(crate::image_control::Error::Unavailable)?;
        let native = native
            .lock()
            .map_err(|_| crate::image_control::Error::Unavailable)?;
        let catalog = native
            .raw_catalog()
            .map_err(|_| crate::image_control::Error::Unavailable)?;
        Ok(catalog
            .into_iter()
            .map(|function| crate::image_control::Capability {
                interface_name: function.interface,
                function: function.function,
                input_schema: function.tool.input_schema.to_string(),
                output_schema: function.tool.output_schema.to_string(),
                result_kind: function.result_kind,
            })
            .collect())
    }

    fn eval(&self, id: String, source: String) -> Result<String, crate::image_control::Error> {
        self.image(&id)?;
        let daemon = self.daemon()?;
        let response = daemon.image_eval(&id, &source, Some(&self.principal), None);
        if response["ok"] != true {
            return Err(control_error(&response));
        }
        Ok(serde_json::to_string(&response["data"])
            .map_err(|_| crate::image_control::Error::Unavailable)?)
    }

    fn invoke(
        &self,
        id: String,
        function: String,
        arguments: String,
    ) -> Result<String, crate::image_control::Error> {
        let daemon = self.daemon()?;
        let images = daemon
            .images
            .lock()
            .map_err(|_| crate::image_control::Error::Unavailable)?;
        let image = images
            .get(&id)
            .ok_or(crate::image_control::Error::NotFound)?;
        if image.principal_actor.as_deref() != Some(self.principal.as_str())
            || image.desktop.as_deref() != Some(self.desktop.as_str())
        {
            return Err(crate::image_control::Error::Denied);
        }
        let native = image
            .native
            .as_ref()
            .ok_or(crate::image_control::Error::Unavailable)?;
        let mut native = native
            .lock()
            .map_err(|_| crate::image_control::Error::Unavailable)?;
        let arguments: Value =
            serde_json::from_str(&arguments).map_err(|_| crate::image_control::Error::Invalid)?;
        let invocation = native
            .raw_invoke(&function, &arguments)
            .map_err(|_| crate::image_control::Error::Invalid)?;
        serde_json::to_string(&invocation.value)
            .map_err(|_| crate::image_control::Error::Unavailable)
    }

    fn attach_handle(
        &self,
        id: String,
    ) -> Result<crate::image_control::Attachment, crate::image_control::Error> {
        let (view, started_ms) = self.with_image(&id)?;
        let daemon = self.daemon()?;
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let handle = format!("att-{}-{n}", std::process::id());
        daemon
            .attachments
            .lock()
            .map_err(|_| crate::image_control::Error::Unavailable)?
            .insert(
                handle.clone(),
                AttachmentRecord {
                    handle: handle.clone(),
                    image: id,
                    started_ms,
                    lease_epoch: started_ms,
                    actor: self.principal.clone(),
                    desktop: self.desktop.clone(),
                    image_role: self.image_role.clone(),
                    config_path: self.config_path.clone(),
                    runtime_path: self.runtime_path.clone(),
                    cancelled: Arc::new(AtomicBool::new(false)),
                },
            );
        Ok(crate::image_control::Attachment {
            handle,
            image: view.id,
            generation: view.generation.unwrap_or_default(),
            actor: view.principal_actor.unwrap_or_default(),
            desktop: view.desktop.unwrap_or_default(),
            state: view.mode,
            started_ms,
            lease_epoch: started_ms,
        })
    }

    fn detach(&self, handle: String) -> Result<(), crate::image_control::Error> {
        let (record, _) = self.attachment(&handle)?;
        let daemon = self.daemon()?;
        daemon
            .attachments
            .lock()
            .map_err(|_| crate::image_control::Error::Unavailable)?
            .remove(&record.handle);
        Ok(())
    }

    fn status_handle(
        &self,
        handle: String,
    ) -> Result<crate::image_control::Image, crate::image_control::Error> {
        let (_, view) = self.attachment(&handle)?;
        Ok(image_from_view(&view))
    }

    fn capabilities_handle(
        &self,
        handle: String,
    ) -> Result<Vec<crate::image_control::Capability>, crate::image_control::Error> {
        let (record, _) = self.attachment(&handle)?;
        self.capabilities(record.image)
    }

    fn eval_handle(
        &self,
        handle: String,
        source: String,
    ) -> Result<String, crate::image_control::Error> {
        let (record, _) = self.attachment(&handle)?;
        self.eval(record.image, source)
    }

    fn eval_handle_guarded(
        &self,
        handle: String,
        source: String,
        expected_generation: u64,
        expected_lease_epoch: u64,
        deadline_ms: u64,
    ) -> Result<crate::image_control::EvalResult, crate::image_control::Error> {
        const MAX_DEADLINE_MS: u64 = 30_000;
        if deadline_ms == 0 || deadline_ms > MAX_DEADLINE_MS {
            return Err(crate::image_control::Error::OverBudget);
        }
        let (record, view) = self.attachment(&handle)?;
        if view.generation.unwrap_or_default() != expected_generation
            || record.lease_epoch != expected_lease_epoch
        {
            return Err(crate::image_control::Error::Stale);
        }
        if record.cancelled.load(Ordering::Relaxed) {
            return Err(crate::image_control::Error::Cancelled);
        }
        let daemon = self.daemon()?;
        let image = record.image.clone();
        let cancel = Arc::clone(&record.cancelled);
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let response = daemon.image_eval(&image, &source, None, None);
            let _ = sender.send(response);
        });
        let response = match receiver.recv_timeout(Duration::from_millis(deadline_ms)) {
            Ok(response) => response,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                cancel.store(true, Ordering::Relaxed);
                return Err(crate::image_control::Error::OverBudget);
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(crate::image_control::Error::Unavailable);
            }
        };
        if record.cancelled.load(Ordering::Relaxed) {
            return Err(crate::image_control::Error::Cancelled);
        }
        if response["ok"] != true {
            return Err(control_error(&response));
        }
        Ok(crate::image_control::EvalResult {
            handle: record.handle,
            image: record.image,
            generation: view.generation.unwrap_or_default(),
            lease_epoch: record.lease_epoch,
            actor: record.actor,
            desktop: record.desktop,
            value: serde_json::to_string(&response["data"])
                .map_err(|_| crate::image_control::Error::Unavailable)?,
        })
    }

    fn load_handle(
        &self,
        handle: String,
        path: String,
        expected_generation: u64,
        expected_lease_epoch: u64,
        deadline_ms: u64,
    ) -> Result<String, crate::image_control::Error> {
        const MAX_DEADLINE_MS: u64 = 30_000;
        if deadline_ms == 0 || deadline_ms > MAX_DEADLINE_MS {
            return Err(crate::image_control::Error::OverBudget);
        }
        let (record, view) = self.attachment(&handle)?;
        if view.generation.unwrap_or_default() != expected_generation
            || record.lease_epoch != expected_lease_epoch
        {
            return Err(crate::image_control::Error::Stale);
        }
        if let Some(config_path) = self.config_path.as_deref() {
            if path == config_path && self.image_role.as_deref() != Some("supervisor") {
                return Err(crate::image_control::Error::Denied);
            }
            if self.image_role.as_deref() == Some("runtime")
                && self.runtime_path.as_deref() != Some(path.as_str())
            {
                return Err(crate::image_control::Error::Denied);
            }
        }
        let daemon = self.daemon()?;
        let response = daemon.image_load(&record.image, &path);
        if response["ok"] != true {
            return Err(control_error(&response));
        }
        serde_json::to_string(&response["data"])
            .map_err(|_| crate::image_control::Error::Unavailable)
    }

    fn flush_handle(
        &self,
        handle: String,
        expected_generation: u64,
        expected_lease_epoch: u64,
        deadline_ms: u64,
    ) -> Result<String, crate::image_control::Error> {
        const MAX_DEADLINE_MS: u64 = 30_000;
        if deadline_ms == 0 || deadline_ms > MAX_DEADLINE_MS {
            return Err(crate::image_control::Error::OverBudget);
        }
        let (record, view) = self.attachment(&handle)?;
        if view.generation.unwrap_or_default() != expected_generation
            || record.lease_epoch != expected_lease_epoch
        {
            return Err(crate::image_control::Error::Stale);
        }
        let daemon = self.daemon()?;
        let response = daemon.image_flush(&record.image);
        if response["ok"] != true {
            return Err(control_error(&response));
        }
        serde_json::to_string(&response["data"])
            .map_err(|_| crate::image_control::Error::Unavailable)
    }

    fn cancel_handle(&self, handle: String) -> Result<(), crate::image_control::Error> {
        let (record, _) = self.attachment(&handle)?;
        record.cancelled.store(true, Ordering::Relaxed);
        let daemon = self.daemon()?;
        daemon
            .attachments
            .lock()
            .map_err(|_| crate::image_control::Error::Unavailable)?
            .remove(&record.handle);
        Ok(())
    }

    fn stop(&self, id: String) -> Result<(), crate::image_control::Error> {
        self.image(&id)?;
        let daemon = self.daemon()?;
        let response = daemon.image_stop(&id);
        if response["ok"] != true {
            return Err(control_error(&response));
        }
        daemon
            .attachments
            .lock()
            .map_err(|_| crate::image_control::Error::Unavailable)?
            .retain(|_, attachment| attachment.image != id);
        Ok(())
    }
}

impl ImageRecord {
    fn view(&self) -> ImageView {
        let native = self
            .native
            .as_ref()
            .and_then(|native| native.lock().ok().map(|native| native.status()));
        ImageView {
            id: self.id.clone(),
            spore: self.spore.clone(),
            started_ms: self.started_ms,
            mode: if self.http.is_some() {
                "http"
            } else if native.is_some() {
                "native"
            } else {
                "external"
            }
            .to_string(),
            http: self.http.as_ref().map(|http| http.address.clone()),
            pid: native
                .as_ref()
                .map(|status| status.pid)
                .or_else(|| self.child.as_ref().map(Child::id)),
            generation: native.as_ref().map(|status| status.generation),
            module_sha256: native.as_ref().map(|status| status.module_sha256.clone()),
            handler: native.as_ref().map(|status| status.handler.clone()),
            imports: self
                .plan
                .get("imports")
                .and_then(Value::as_array)
                .map(|imports| {
                    imports
                        .iter()
                        .filter_map(|import| import.get("interface").and_then(Value::as_str))
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default(),
            refused: self
                .plan
                .get("refused")
                .and_then(Value::as_array)
                .map(|refused| {
                    refused
                        .iter()
                        .filter_map(|item| item.get("interface").and_then(Value::as_str))
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default(),
            context: self.context.clone(),
            vfs_root: self
                .vfs_root
                .as_ref()
                .map(|path| path.display().to_string()),
            records_root: self
                .records_root
                .as_ref()
                .map(|path| path.display().to_string()),
            records_book: self.records_book.clone(),
            principal_actor: self.principal_actor.clone(),
            principal_kind: self.principal_kind.clone(),
            desktop: self.desktop.clone(),
        }
    }

    fn request(&mut self, request: Value) -> Result<Value> {
        let stdin = self
            .stdin
            .as_mut()
            .context("external image runtime has no stdin")?;
        let stdout = self
            .stdout
            .as_mut()
            .context("external image runtime has no stdout")?;
        let line = serde_json::to_string(&request)?;
        stdin.write_all(line.as_bytes())?;
        stdin.write_all(b"\n")?;
        stdin.flush()?;
        let mut response = String::new();
        if stdout.read_line(&mut response)? == 0 {
            bail!("image runtime closed stdout");
        }
        Ok(serde_json::from_str(&response)?)
    }
}

#[derive(Debug, Serialize)]
struct InstanceView {
    id: String,
    command: String,
    context: Option<String>,
    args: Vec<String>,
    state: State,
    started_ms: u64,
    timeout_ms: u64,
    max_memory_bytes: usize,
    exit_code: Option<i32>,
    stdout_bytes: usize,
    stderr_bytes: usize,
    error: Option<String>,
}

impl InstanceRecord {
    fn view(&self) -> InstanceView {
        InstanceView {
            id: self.id.clone(),
            command: self.command.clone(),
            context: self.context.clone(),
            args: self.args.clone(),
            state: self.state,
            started_ms: self.started_ms,
            timeout_ms: self.limits.timeout_ms,
            max_memory_bytes: self.limits.max_memory_bytes,
            exit_code: self.output.as_ref().map(|output| output.code),
            stdout_bytes: self.output.as_ref().map_or(0, |output| output.stdout.len()),
            stderr_bytes: self.output.as_ref().map_or(0, |output| output.stderr.len()),
            error: self.error.clone(),
        }
    }

    fn logs(&self) -> Value {
        json!({
            "id": self.id,
            "stdout": self.output.as_ref().map(|output| String::from_utf8_lossy(&output.stdout).into_owned()),
            "stderr": self.output.as_ref().map(|output| String::from_utf8_lossy(&output.stderr).into_owned()),
            "error": self.error,
        })
    }
}

fn instance_log(record: &InstanceRecord, result: &Result<RunOutput>) -> Vec<u8> {
    let mut text = format!(
        "=== {} {} {} ===\n",
        record.started_ms,
        record.command,
        record.args.join(" ")
    )
    .into_bytes();
    match result {
        Ok(output) => {
            text.extend_from_slice(b"--- stdout ---\n");
            text.extend_from_slice(&output.stdout);
            if !output.stdout.ends_with(b"\n") {
                text.push(b'\n');
            }
            text.extend_from_slice(b"--- stderr ---\n");
            text.extend_from_slice(&output.stderr);
            if !output.stderr.ends_with(b"\n") {
                text.push(b'\n');
            }
            text.extend_from_slice(format!("--- exit {} ---\n", output.code).as_bytes());
        }
        Err(failure) => {
            text.extend_from_slice(format!("--- error: {failure:#} ---\n").as_bytes());
        }
    }
    text
}

impl Daemon {
    fn handle(self: &Arc<Self>, request: Request) -> Value {
        match request {
            Request::Ping => ok(json!({"pong": true})),
            Request::List => {
                let instances: Vec<_> = self
                    .instances
                    .lock()
                    .expect("instance lock poisoned")
                    .values()
                    .map(InstanceRecord::view)
                    .collect();
                ok(json!({"instances": instances}))
            }
            Request::Inspect { id } => match self
                .instances
                .lock()
                .expect("instance lock poisoned")
                .get(&id)
            {
                Some(record) => ok(json!(record.view())),
                None => error(format!("unknown instance {id:?}")),
            },
            Request::Logs { id } => match self
                .instances
                .lock()
                .expect("instance lock poisoned")
                .get(&id)
            {
                Some(record) => ok(record.logs()),
                None => match self.logs.read(&id) {
                    Ok(Some(text)) => ok(json!({"id": id, "persisted": true, "text": text})),
                    Ok(None) => error(format!("unknown instance {id:?}")),
                    Err(failure) => error(format!("read instance {id:?} log: {failure}")),
                },
            },
            Request::Start {
                id,
                command,
                context,
                args,
                env,
                cwd,
                stdin,
                timeout_ms,
                max_stdout_bytes,
                max_stderr_bytes,
                max_memory_bytes,
            } => self.start(
                id,
                command,
                context,
                args,
                env,
                cwd,
                stdin,
                timeout_ms,
                max_stdout_bytes,
                max_stderr_bytes,
                max_memory_bytes,
            ),
            Request::Stop { id } => self.stop(&id),
            Request::ImageList => self.image_list(),
            Request::ImagePlan { spore } => self.image_plan(&spore),
            Request::ImageStart {
                id,
                spore,
                context,
                http_listen,
            } => self.image_start(id, spore, context, http_listen),
            Request::ImageEval {
                id,
                source,
                actor,
                expected_generation,
            } => self.image_eval(&id, &source, actor.as_deref(), expected_generation),
            Request::ImageExports {
                id,
                policy,
                actor,
                desktop,
            } => self.image_exports(&id, policy, &actor, &desktop),
            Request::ImageInvoke {
                id,
                tool,
                arguments,
                policy,
                actor,
                desktop,
                expected_generation,
            } => self.image_invoke(
                &id,
                &tool,
                arguments,
                policy,
                &actor,
                &desktop,
                expected_generation,
            ),
            Request::ImageStatus { id } => self.image_status(&id),
            Request::ImageAttachHandle { id, role } => {
                self.image_attach_handle(&id, role.as_deref())
            }
            Request::ImageEvalHandle {
                handle,
                source,
                expected_generation,
                expected_lease_epoch,
                deadline_ms,
            } => self.image_eval_handle(
                &handle,
                &source,
                expected_generation,
                expected_lease_epoch,
                deadline_ms,
            ),
            Request::ImageLoadHandle {
                handle,
                path,
                expected_generation,
                expected_lease_epoch,
                deadline_ms,
            } => self.image_load_handle(
                &handle,
                &path,
                expected_generation,
                expected_lease_epoch,
                deadline_ms,
            ),
            Request::ImageFlushHandle {
                handle,
                expected_generation,
                expected_lease_epoch,
                deadline_ms,
            } => self.image_flush_handle(
                &handle,
                expected_generation,
                expected_lease_epoch,
                deadline_ms,
            ),
            Request::ImageCancelHandle { handle } => self.image_cancel_handle(&handle),
            Request::ImageDetachHandle { handle } => self.image_detach_handle(&handle),
            Request::ImageStatusHandle { handle } => self.image_status_handle(&handle),
            Request::ImageStop { id } => self.image_stop(&id),
            Request::WindowList => self.window_list(),
            Request::WindowStart {
                id,
                url,
                title,
                width,
                height,
            } => self.window_start(id, url, title, width, height),
            Request::WindowStop { id } => self.window_stop(&id),
            Request::Reload => self.reload_request(),
            Request::Shutdown => self.shutdown(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn start(
        self: &Arc<Self>,
        id: String,
        command: String,
        context: Option<String>,
        args: Vec<String>,
        env: BTreeMap<String, String>,
        cwd: Option<String>,
        stdin: Option<String>,
        timeout_ms: Option<u64>,
        max_stdout_bytes: Option<usize>,
        max_stderr_bytes: Option<usize>,
        max_memory_bytes: Option<usize>,
    ) -> Value {
        if id.trim().is_empty() {
            return error("instance id must not be empty");
        }
        let mut entry = self
            .registry
            .read()
            .expect("registry lock poisoned")
            .get(&command)
            .cloned();
        if entry.is_none() {
            if let Err(failure) = self.reload() {
                return error(format!("reload command roots: {failure:#}"));
            }
            entry = self
                .registry
                .read()
                .expect("registry lock poisoned")
                .get(&command)
                .cloned();
        }
        let Some(entry) = entry else {
            return error(format!("unknown command {command:?}"));
        };
        let limits = RunLimits {
            timeout_ms: timeout_ms.unwrap_or(entry.timeout_ms),
            max_stdout_bytes: max_stdout_bytes.unwrap_or(entry.max_stdout_bytes),
            max_stderr_bytes: max_stderr_bytes.unwrap_or(entry.max_stderr_bytes),
            max_memory_bytes: max_memory_bytes.unwrap_or(entry.max_memory_bytes),
        };
        if limits.timeout_ms == 0 {
            return error("timeout_ms must be greater than zero");
        }
        if limits.max_memory_bytes == 0 {
            return error("max_memory_bytes must be greater than zero");
        }

        let instances = self.instances.lock().expect("instance lock poisoned");
        if instances.contains_key(&id) {
            return error(format!("instance {id:?} already exists"));
        }
        let live = instances
            .values()
            .filter(|record| matches!(record.state, State::Running | State::Stopping))
            .count();
        if live >= self.max_instances {
            return error(format!("instance limit reached ({})", self.max_instances));
        }
        drop(instances);

        let execution = match context.as_deref().map(read_execution_context).transpose() {
            Ok(context) => context,
            Err(failure) => return error(format!("{failure:#}")),
        };
        let records = execution
            .as_ref()
            .and_then(ExecutionContext::records_binding)
            .or_else(|| self.records.clone());
        let plugins = self.plugins.read().expect("plugin lock poisoned").clone();
        let mut runner = match CommandRunner::new(records, self.bus.clone()) {
            Ok(runner) => runner
                .with_plugins(plugins)
                .with_streams(self.streams.clone()),
            Err(failure) => return error(format!("{failure:#}")),
        };
        if execution
            .as_ref()
            .and_then(|execution| execution.principal_actor.as_deref())
            .is_some()
            && let Some(projection) = self.projection_bridge_for(
                &id,
                execution
                    .as_ref()
                    .and_then(|execution| execution.principal_actor.as_deref()),
                execution
                    .as_ref()
                    .and_then(|execution| execution.desktop.as_deref()),
                execution
                    .as_ref()
                    .and_then(|execution| execution.projection_target.as_deref()),
            )
        {
            runner = runner.with_image_projection(projection);
        }
        let cancel = runner.engine().clone();
        let mut env = env;
        if let Some(execution) = &execution {
            env.insert("LOAM_CONTEXT".into(), execution.id.clone());
            if let Some(actor) = &execution.principal_actor {
                env.insert("LOAM_PRINCIPAL_ACTOR".into(), actor.clone());
            }
            if let Some(kind) = &execution.principal_kind {
                env.insert("LOAM_PRINCIPAL_KIND".into(), kind.clone());
            }
        }
        let request = RunRequest {
            args: args.clone(),
            stdin: stdin.unwrap_or_default().into_bytes(),
            env: env.into_iter().collect(),
            cwd,
        };
        let started_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_millis() as u64);

        self.instances
            .lock()
            .expect("instance lock poisoned")
            .insert(
                id.clone(),
                InstanceRecord {
                    id: id.clone(),
                    command,
                    context: execution.as_ref().map(|execution| execution.id.clone()),
                    args,
                    started_ms,
                    limits,
                    state: State::Running,
                    cancel: Some(cancel),
                    output: None,
                    error: None,
                },
            );

        let daemon = Arc::clone(self);
        let instance_id = id.clone();
        thread::spawn(move || {
            let result = runner.run_with_limits(&entry, &request, limits);
            let mut instances = daemon.instances.lock().expect("instance lock poisoned");
            let Some(record) = instances.get_mut(&instance_id) else {
                return;
            };
            let report = instance_log(record, &result);
            record.cancel = None;
            match result {
                Ok(output) => {
                    record.state = State::Exited;
                    record.output = Some(output);
                }
                Err(failure) => {
                    record.state = if record.state == State::Stopping {
                        State::Stopped
                    } else {
                        State::Failed
                    };
                    record.error = Some(format!("{failure:#}"));
                }
            }
            drop(instances);
            if let Err(failure) = daemon.logs.append(&instance_id, &report) {
                eprintln!("loamd: write instance {instance_id:?} log: {failure}");
            }
        });

        ok(json!({"id": id, "state": "running"}))
    }

    fn projection_bridge_for(
        &self,
        caller_id: &str,
        caller_principal: Option<&str>,
        caller_desktop: Option<&str>,
        target_override: Option<&str>,
    ) -> Option<Arc<dyn crate::image_projection::ImageProjection>> {
        let target_id = target_override.or(self.projection_target.as_deref())?;
        if target_id == caller_id {
            return None;
        }
        let principal = caller_principal?.to_string();
        let desktop = caller_desktop?.to_string();
        let images = self.images.lock().ok()?;
        let target = images.get(target_id)?.native.as_ref()?.clone();
        Some(Arc::new(ImageProjectionBridge {
            target,
            caller_principal: principal,
            caller_desktop: desktop,
        }))
    }

    fn image_list(&self) -> Value {
        let images = self.images.lock().expect("image lock poisoned");
        ok(json!({
            "images": images.values().map(ImageRecord::view).collect::<Vec<_>>(),
        }))
    }

    fn plan_for(&self, spore: &str) -> Result<crate::image::ImageHostPlan> {
        let plugins = self.plugins.read().expect("plugin lock poisoned");
        crate::image::ImageHostPlan::build(Path::new(spore), &plugins)
    }

    fn image_plan(&self, spore: &str) -> Value {
        match self.plan_for(spore) {
            Ok(plan) => match serde_json::to_value(plan) {
                Ok(plan) => ok(plan),
                Err(failure) => error(format!("serialize image plan: {failure}")),
            },
            Err(failure) => error(format!("{failure:#}")),
        }
    }

    fn image_start(
        &self,
        id: String,
        spore: String,
        context: Option<String>,
        http_listen: Option<String>,
    ) -> Value {
        if id.trim().is_empty() {
            return error("image id must not be empty");
        }
        let execution = match context.as_deref().map(read_execution_context).transpose() {
            Ok(context) => context,
            Err(failure) => return error(format!("{failure:#}")),
        };
        let vfs_root = execution
            .as_ref()
            .and_then(|execution| execution.vfs_root.clone())
            .or_else(|| std::env::var_os("LOAM_IMAGE_WORKSPACE").map(PathBuf::from));
        let records_root = execution
            .as_ref()
            .and_then(|execution| execution.records_root.clone())
            .or_else(|| std::env::var_os("LOAM_IMAGE_RECORDS").map(PathBuf::from));
        let records_book = execution
            .as_ref()
            .and_then(|execution| execution.records_book.clone())
            .or_else(|| std::env::var("LOAM_IMAGE_BOOK").ok());
        if let Some(http_listen) = http_listen {
            let manifest = match crate::spore::load_source(Path::new(&spore)) {
                Ok(manifest) => manifest,
                Err(failure) => return error(format!("load http image manifest: {failure:#}")),
            };
            let Some(module) = manifest.module.as_ref() else {
                return error("http image package has no module");
            };
            let module_path = Path::new(&spore).join(&module.path);
            let bytes = match std::fs::read(&module_path) {
                Ok(bytes) => bytes,
                Err(failure) => {
                    return error(format!(
                        "read http image module {}: {failure}",
                        module_path.display()
                    ));
                }
            };
            let principal = execution
                .as_ref()
                .and_then(|execution| execution.principal_actor.as_deref());
            let desktop = execution
                .as_ref()
                .and_then(|execution| execution.desktop.as_deref());
            let target = execution
                .as_ref()
                .and_then(|execution| execution.projection_target.as_deref());
            let projection = self.projection_bridge_for(&id, principal, desktop, target);
            let mut builder =
                crate::host::WasiHostBuilder::new(crate::policy::WasiHostPolicy::default());
            builder = builder.preopen_read_only(Path::new(&spore), "/work");
            if let Some(projection) = projection {
                builder = builder.image_projection(projection);
            }
            if let (Some(principal), Some(desktop), Some(weak)) =
                (principal, desktop, self.self_ref.get().cloned())
            {
                builder = builder.image_control(Arc::new(DaemonImageControl {
                    daemon: weak,
                    principal: principal.to_string(),
                    desktop: desktop.to_string(),
                    image_role: execution
                        .as_ref()
                        .and_then(|execution| execution.image_role.clone()),
                    config_path: execution
                        .as_ref()
                        .and_then(|execution| execution.config_path.clone()),
                    runtime_path: execution
                        .as_ref()
                        .and_then(|execution| execution.runtime_path.clone()),
                }));
            }
            let (address, http) =
                match start_http_image(id.clone(), spore.clone(), bytes, builder, http_listen) {
                    Ok(result) => result,
                    Err(failure) => return error(format!("start http image: {failure:#}")),
                };
            let started_ms = now_millis();
            let mut images = self.images.lock().expect("image lock poisoned");
            if images.contains_key(&id) {
                return error(format!("image {id:?} already exists"));
            }
            let record = ImageRecord {
                id: id.clone(),
                spore,
                plan: serde_json::json!({"http": true}),
                child: None,
                stdin: None,
                stdout: None,
                native: None,
                started_ms,
                context: execution.as_ref().map(|execution| execution.id.clone()),
                vfs_root,
                records_root,
                records_book,
                principal_actor: execution
                    .as_ref()
                    .and_then(|execution| execution.principal_actor.clone()),
                principal_kind: execution
                    .as_ref()
                    .and_then(|execution| execution.principal_kind.clone()),
                desktop: execution
                    .as_ref()
                    .and_then(|execution| execution.desktop.clone()),
                image_role: execution
                    .as_ref()
                    .and_then(|execution| execution.image_role.clone()),
                config_path: execution
                    .as_ref()
                    .and_then(|execution| execution.config_path.clone()),
                runtime_path: execution
                    .as_ref()
                    .and_then(|execution| execution.runtime_path.clone()),
                http: Some(http),
            };
            images.insert(id.clone(), record);
            return ok(json!({"id": id, "http": address, "view": images[&id].view()}));
        }

        let typed_plan = match self.plan_for(&spore) {
            Ok(plan) => plan,
            Err(failure) => return error(format!("{failure:#}")),
        };
        let plan = match serde_json::to_value(&typed_plan) {
            Ok(plan) => plan,
            Err(failure) => return error(format!("serialize image plan: {failure}")),
        };
        if !plan["refused"].as_array().is_none_or(Vec::is_empty) {
            return error(format!(
                "image has refused imports: {}",
                plan["refused"]
                    .as_array()
                    .map(|refused| refused
                        .iter()
                        .filter_map(|item| item["interface"].as_str())
                        .collect::<Vec<_>>()
                        .join(", "))
                    .unwrap_or_default()
            ));
        }
        let explicit_runtime = self
            .image_runtime
            .clone()
            .or_else(|| std::env::var_os("LOAM_IMAGE_RUNTIME").map(PathBuf::from));
        let manifest = match crate::spore::load_source(Path::new(&spore)) {
            Ok(manifest) => manifest,
            Err(failure) => return error(format!("{failure:#}")),
        };
        let native_requested = explicit_runtime
            .as_deref()
            .is_some_and(|runtime| runtime == Path::new("native"))
            || (explicit_runtime.is_none() && manifest.module.is_some());

        let mut images = self.images.lock().expect("image lock poisoned");
        if images.contains_key(&id) {
            return error(format!("image {id:?} already exists"));
        }
        let started_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_millis() as u64);

        if native_requested {
            let records = execution
                .as_ref()
                .and_then(ExecutionContext::records_binding)
                .or_else(|| self.records.clone());
            let principal = execution
                .as_ref()
                .and_then(|execution| execution.principal_actor.as_deref());
            let desktop = execution
                .as_ref()
                .and_then(|execution| execution.desktop.as_deref());
            let target = execution
                .as_ref()
                .and_then(|execution| execution.projection_target.as_deref());
            let projection = self.projection_bridge_for(&id, principal, desktop, target);
            let native = match crate::live_image::LiveImage::start_with_projection_vfs(
                &typed_plan,
                records,
                principal,
                desktop,
                projection,
                vfs_root.clone(),
            ) {
                Ok(native) => native,
                Err(failure) => return error(format!("start native image: {failure:#}")),
            };
            let native = Arc::new(Mutex::new(native));
            let record = ImageRecord {
                id: id.clone(),
                spore,
                plan,
                child: None,
                stdin: None,
                stdout: None,
                native: Some(native),
                started_ms,
                http: None,
                context: execution.as_ref().map(|execution| execution.id.clone()),
                vfs_root,
                records_root,
                records_book,
                principal_actor: execution
                    .as_ref()
                    .and_then(|execution| execution.principal_actor.clone()),
                principal_kind: execution
                    .as_ref()
                    .and_then(|execution| execution.principal_kind.clone()),
                desktop: execution
                    .as_ref()
                    .and_then(|execution| execution.desktop.clone()),
                image_role: execution
                    .as_ref()
                    .and_then(|execution| execution.image_role.clone()),
                config_path: execution
                    .as_ref()
                    .and_then(|execution| execution.config_path.clone()),
                runtime_path: execution
                    .as_ref()
                    .and_then(|execution| execution.runtime_path.clone()),
            };
            images.insert(id.clone(), record);
            return ok(json!({"id": id, "view": images[&id].view()}));
        }

        let runtime = explicit_runtime.unwrap_or_else(|| PathBuf::from("soil-image"));
        let mut command = Command::new(&runtime);
        command
            .env("LOAM_IMAGE_SPORE", &spore)
            .env("LOAM_IMAGE_PLAN", plan.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        if let Some(vfs_root) = &vfs_root {
            command.env("LOAM_IMAGE_WORKSPACE", vfs_root);
        }
        if let Some(records_root) = &records_root {
            command.env("LOAM_IMAGE_RECORDS", records_root);
        }
        if let Some(records_book) = &records_book {
            command.env("LOAM_IMAGE_BOOK", records_book);
        }
        if let Some(execution) = &execution {
            command.env("LOAM_IMAGE_CONTEXT", &execution.id);
            if let Some(actor) = &execution.principal_actor {
                command.env("LOAM_IMAGE_PRINCIPAL", actor);
            }
            if let Some(kind) = &execution.principal_kind {
                command.env("LOAM_IMAGE_PRINCIPAL_KIND", kind);
            }
        }
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(failure) => {
                return error(format!(
                    "start image runtime {}: {failure}",
                    runtime.display()
                ));
            }
        };
        let stdin = match child.stdin.take() {
            Some(stdin) => stdin,
            None => {
                let _ = child.kill();
                return error("image runtime has no stdin");
            }
        };
        let stdout = match child.stdout.take() {
            Some(stdout) => stdout,
            None => {
                let _ = child.kill();
                return error("image runtime has no stdout");
            }
        };
        let mut record = ImageRecord {
            id: id.clone(),
            spore,
            plan,
            child: Some(child),
            stdin: Some(stdin),
            stdout: Some(BufReader::new(stdout)),
            native: None,
            started_ms,
            http: None,
            context: execution.as_ref().map(|execution| execution.id.clone()),
            vfs_root,
            records_root,
            records_book,
            principal_actor: execution
                .as_ref()
                .and_then(|execution| execution.principal_actor.clone()),
            principal_kind: execution
                .as_ref()
                .and_then(|execution| execution.principal_kind.clone()),
            desktop: execution
                .as_ref()
                .and_then(|execution| execution.desktop.clone()),
            image_role: execution
                .as_ref()
                .and_then(|execution| execution.image_role.clone()),
            config_path: execution
                .as_ref()
                .and_then(|execution| execution.config_path.clone()),
            runtime_path: execution
                .as_ref()
                .and_then(|execution| execution.runtime_path.clone()),
        };
        let workspace = record
            .vfs_root
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_default();
        let records_root = record
            .records_root
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_default();
        let book = record
            .records_book
            .clone()
            .unwrap_or_else(|| "soil".to_string());
        let response = record.request(json!({
            "op": "attach",
            "name": id,
            "workspace": workspace,
            "records": records_root,
            "book": book,
        }));
        match response {
            Ok(response) => {
                images.insert(id.clone(), record);
                ok(json!({"id": id, "response": response, "view": images[&id].view()}))
            }
            Err(failure) => {
                if let Some(child) = record.child.as_mut() {
                    let _ = child.kill();
                }
                error(format!("start image: {failure:#}"))
            }
        }
    }

    fn image_eval(
        &self,
        id: &str,
        source: &str,
        actor: Option<&str>,
        expected_generation: Option<u64>,
    ) -> Value {
        let mut images = self.images.lock().expect("image lock poisoned");
        let Some(image) = images.get_mut(id) else {
            return error(format!("unknown image {id:?}"));
        };
        if let Some(native) = image.native.as_ref() {
            let mut native = match native.lock() {
                Ok(native) => native,
                Err(_) => return error("image lock poisoned"),
            };
            return match native.repl(source, actor, expected_generation) {
                Ok(response) => ok(response),
                Err(failure) => error(format!("{failure:#}")),
            };
        }
        match image.request(json!({"op": "eval", "name": id, "source": source})) {
            Ok(response) => ok(response),
            Err(failure) => error(format!("{failure:#}")),
        }
    }

    fn image_exports(&self, id: &str, policy: Value, actor: &str, desktop: &str) -> Value {
        let images = self.images.lock().expect("image lock poisoned");
        let Some(image) = images.get(id) else {
            return error(format!("unknown image {id:?}"));
        };
        let Some(native) = image.native.as_ref() else {
            return error("image exports require a native image");
        };
        let native = match native.lock() {
            Ok(native) => native,
            Err(_) => return error("image lock poisoned"),
        };
        let policy = match serde_json::from_value::<crate::mcp_projection::Policy>(policy) {
            Ok(policy) => policy,
            Err(failure) => return error(format!("invalid MCP projection policy: {failure}")),
        };
        match native.projection(&policy) {
            Ok(projection) => {
                if let Err(failure) = policy.authorize(actor, desktop) {
                    return error(format!("{failure:#}"));
                }
                if actor != native.principal() {
                    return error("image exports are not authorized for this actor");
                }
                ok(json!({
                    "id": id,
                    "interface_catalog": projection.catalog(),
                    "catalog_digest": projection.catalog_digest(),
                    "functions": projection.functions(),
                    "mode": "native",
                }))
            }
            Err(failure) => error(format!("{failure:#}")),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn image_invoke(
        &self,
        id: &str,
        tool: &str,
        arguments: Value,
        policy: Value,
        actor: &str,
        desktop: &str,
        expected_generation: Option<u64>,
    ) -> Value {
        let mut images = self.images.lock().expect("image lock poisoned");
        let Some(image) = images.get_mut(id) else {
            return error(format!("unknown image {id:?}"));
        };
        let Some(native) = image.native.as_ref() else {
            return error("image invocation requires a native image");
        };
        let mut native = match native.lock() {
            Ok(native) => native,
            Err(_) => return error("image lock poisoned"),
        };
        let policy = match serde_json::from_value::<crate::mcp_projection::Policy>(policy) {
            Ok(policy) => policy,
            Err(failure) => return error(format!("invalid MCP projection policy: {failure}")),
        };
        match native.invoke(
            &policy,
            actor,
            desktop,
            tool,
            &arguments,
            expected_generation,
        ) {
            Ok((invocation, rendered)) => {
                let generation = native.status().generation;
                drop(native);
                ok(json!({
                    "tool": invocation.tool,
                    "interface": invocation.interface,
                    "function": invocation.function,
                    "value": invocation.value,
                    "generation": generation,
                    "result": rendered,
                }))
            }
            Err(failure) => error(format!("{failure:#}")),
        }
    }

    fn control_for_actor(
        &self,
        actor: String,
        desktop: String,
    ) -> std::result::Result<DaemonImageControl, crate::image_control::Error> {
        let daemon = self
            .self_ref
            .get()
            .cloned()
            .ok_or(crate::image_control::Error::Unavailable)?;
        Ok(DaemonImageControl {
            daemon,
            principal: actor,
            desktop,
            image_role: None,
            config_path: None,
            runtime_path: None,
        })
    }

    fn control_for_image(
        &self,
        id: &str,
        role: Option<&str>,
    ) -> std::result::Result<DaemonImageControl, crate::image_control::Error> {
        let images = self
            .images
            .lock()
            .map_err(|_| crate::image_control::Error::Unavailable)?;
        let image = images
            .get(id)
            .ok_or(crate::image_control::Error::NotFound)?;
        let actor = image
            .principal_actor
            .clone()
            .ok_or(crate::image_control::Error::Denied)?;
        let desktop = image
            .desktop
            .clone()
            .ok_or(crate::image_control::Error::Denied)?;
        let config_path = image.config_path.clone();
        let runtime_path = image.runtime_path.clone();
        drop(images);
        let mut control = self.control_for_actor(actor, desktop)?;
        control.image_role = role.map(str::to_string).or_else(|| Some("runtime".into()));
        control.config_path = config_path;
        control.runtime_path = runtime_path;
        Ok(control)
    }

    fn control_for_handle(
        &self,
        handle: &str,
    ) -> std::result::Result<DaemonImageControl, crate::image_control::Error> {
        let record = self
            .attachments
            .lock()
            .map_err(|_| crate::image_control::Error::Unavailable)?
            .get(handle)
            .cloned()
            .ok_or(crate::image_control::Error::NotFound)?;
        let mut control = self.control_for_actor(record.actor, record.desktop)?;
        control.image_role = record.image_role;
        control.config_path = record.config_path;
        control.runtime_path = record.runtime_path;
        Ok(control)
    }

    fn image_attach_handle(&self, id: &str, role: Option<&str>) -> Value {
        let result = self.control_for_image(id, role).and_then(|control| {
            <DaemonImageControl as crate::image_control::ImageControl>::attach_handle(
                &control,
                id.to_string(),
            )
        });
        match result {
            Ok(attachment) => ok(json!({
                "handle": attachment.handle,
                "image": attachment.image,
                "generation": attachment.generation,
                "lease_epoch": attachment.lease_epoch,
                "actor": attachment.actor,
                "desktop": attachment.desktop,
                "state": attachment.state,
                "started_ms": attachment.started_ms,
            })),
            Err(failure) => error(format!("{failure:?}")),
        }
    }

    fn image_eval_handle(
        &self,
        handle: &str,
        source: &str,
        expected_generation: u64,
        expected_lease_epoch: u64,
        deadline_ms: u64,
    ) -> Value {
        let result = self.control_for_handle(handle).and_then(|control| {
            <DaemonImageControl as crate::image_control::ImageControl>::eval_handle_guarded(
                &control,
                handle.to_string(),
                source.to_string(),
                expected_generation,
                expected_lease_epoch,
                deadline_ms,
            )
        });
        match result {
            Ok(value) => ok(json!({
                "handle": value.handle,
                "image": value.image,
                "generation": value.generation,
                "lease_epoch": value.lease_epoch,
                "actor": value.actor,
                "desktop": value.desktop,
                "value": value.value,
            })),
            Err(failure) => error(format!("{failure:?}")),
        }
    }

    fn image_load_handle(
        &self,
        handle: &str,
        path: &str,
        expected_generation: u64,
        expected_lease_epoch: u64,
        deadline_ms: u64,
    ) -> Value {
        let result = self.control_for_handle(handle).and_then(|control| {
            <DaemonImageControl as crate::image_control::ImageControl>::load_handle(
                &control,
                handle.to_string(),
                path.to_string(),
                expected_generation,
                expected_lease_epoch,
                deadline_ms,
            )
        });
        match result {
            Ok(value) => ok(json!({"value": value})),
            Err(failure) => error(format!("{failure:?}")),
        }
    }

    fn image_flush_handle(
        &self,
        handle: &str,
        expected_generation: u64,
        expected_lease_epoch: u64,
        deadline_ms: u64,
    ) -> Value {
        let result = self.control_for_handle(handle).and_then(|control| {
            <DaemonImageControl as crate::image_control::ImageControl>::flush_handle(
                &control,
                handle.to_string(),
                expected_generation,
                expected_lease_epoch,
                deadline_ms,
            )
        });
        match result {
            Ok(value) => ok(json!({"value": value})),
            Err(failure) => error(format!("{failure:?}")),
        }
    }

    fn image_cancel_handle(&self, handle: &str) -> Value {
        let result = self.control_for_handle(handle).and_then(|control| {
            <DaemonImageControl as crate::image_control::ImageControl>::cancel_handle(
                &control,
                handle.to_string(),
            )
        });
        match result {
            Ok(()) => ok(json!({"cancelled": handle})),
            Err(failure) => error(format!("{failure:?}")),
        }
    }

    fn image_detach_handle(&self, handle: &str) -> Value {
        let result = self.control_for_handle(handle).and_then(|control| {
            <DaemonImageControl as crate::image_control::ImageControl>::detach(
                &control,
                handle.to_string(),
            )
        });
        match result {
            Ok(()) => ok(json!({"detached": handle})),
            Err(failure) => error(format!("{failure:?}")),
        }
    }

    fn image_status_handle(&self, handle: &str) -> Value {
        let result = self.control_for_handle(handle).and_then(|control| {
            <DaemonImageControl as crate::image_control::ImageControl>::status_handle(
                &control,
                handle.to_string(),
            )
        });
        match result {
            Ok(image) => ok(json!({
                "id": image.id,
                "spore": image.spore,
                "generation": image.generation,
                "actor": image.actor,
                "desktop": image.desktop,
                "state": image.state,
            })),
            Err(failure) => error(format!("{failure:?}")),
        }
    }

    fn image_load(&self, id: &str, path: &str) -> Value {
        let mut images = self.images.lock().expect("image lock poisoned");
        let Some(image) = images.get_mut(id) else {
            return error(format!("unknown image {id:?}"));
        };
        if image.native.is_some() || image.http.is_some() {
            return error("image load is only available for an external soil-image");
        }
        match image.request(json!({"op": "load", "name": id, "path": path})) {
            Ok(response) => ok(response),
            Err(failure) => error(format!("{failure:#}")),
        }
    }

    fn image_flush(&self, id: &str) -> Value {
        let mut images = self.images.lock().expect("image lock poisoned");
        let Some(image) = images.get_mut(id) else {
            return error(format!("unknown image {id:?}"));
        };
        if image.native.is_some() || image.http.is_some() {
            return error("image flush is only available for an external soil-image");
        }
        match image.request(json!({"op": "flush", "name": id, "dry_run": false})) {
            Ok(response) => ok(response),
            Err(failure) => error(format!("{failure:#}")),
        }
    }

    fn image_status(&self, id: &str) -> Value {
        let mut images = self.images.lock().expect("image lock poisoned");
        let Some(image) = images.get_mut(id) else {
            return error(format!("unknown image {id:?}"));
        };
        if image.http.is_some() {
            return ok(json!({"view": image.view()}));
        }
        if let Some(native) = image.native.as_ref() {
            let runtime = match native.lock() {
                Ok(native) => native.status(),
                Err(_) => return error("image lock poisoned"),
            };
            let view = image.view();
            return ok(json!({"view": view, "runtime": runtime}));
        }
        match image.request(json!({"op": "status", "name": id})) {
            Ok(response) => ok(json!({"view": image.view(), "runtime": response})),
            Err(failure) => error(format!("{failure:#}")),
        }
    }

    fn image_stop(&self, id: &str) -> Value {
        let mut images = self.images.lock().expect("image lock poisoned");
        let Some(mut image) = images.remove(id) else {
            return error(format!("unknown image {id:?}"));
        };
        if image.native.is_some() {
            image.native = None;
            return ok(json!({"id": id, "state": "stopped", "mode": "native"}));
        }
        if let Some(http) = image.http.take() {
            let address = http.address.clone();
            drop(http);
            return ok(json!({"id": id, "state": "stopped", "mode": "http", "http": address}));
        }
        let response = image.request(json!({"op": "detach", "name": id}));
        if let Some(child) = image.child.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
        match response {
            Ok(response) => ok(json!({"id": id, "response": response})),
            Err(failure) => error(format!("{failure:#}")),
        }
    }

    fn window_list(&self) -> Value {
        let mut windows = self.windows.lock().expect("window lock poisoned");
        for window in windows.values_mut() {
            window.refresh();
        }
        ok(json!({
            "windows": windows.values().map(WindowRecord::view).collect::<Vec<_>>(),
        }))
    }

    fn window_start(
        &self,
        id: String,
        url: String,
        title: String,
        width: u32,
        height: u32,
    ) -> Value {
        if id.trim().is_empty() {
            return error("window id must not be empty");
        }
        if url.trim().is_empty() {
            return error("window url must not be empty");
        }
        if width == 0 || height == 0 {
            return error("window size must be greater than zero");
        }
        let runtime = self
            .window_runtime
            .clone()
            .or_else(|| std::env::var_os("LOAM_WINDOW_RUNTIME").map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from("loam-window"));
        let mut windows = self.windows.lock().expect("window lock poisoned");
        if windows.contains_key(&id) {
            return error(format!("window {id:?} already exists"));
        }
        let started_ms = now_millis();
        let child = match Command::new(&runtime)
            .arg("--url")
            .arg(&url)
            .arg("--title")
            .arg(&title)
            .arg("--size")
            .arg(format!("{width}x{height}"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
        {
            Ok(child) => child,
            Err(failure) => {
                return error(format!(
                    "start window runtime {}: {failure}",
                    runtime.display()
                ));
            }
        };
        windows.insert(
            id.clone(),
            WindowRecord {
                id: id.clone(),
                url,
                title,
                width,
                height,
                child,
                started_ms,
                state: State::Running,
                error: None,
            },
        );
        ok(json!({"id": id, "state": "running"}))
    }

    fn window_stop(&self, id: &str) -> Value {
        let mut windows = self.windows.lock().expect("window lock poisoned");
        let Some(mut window) = windows.remove(id) else {
            return error(format!("unknown window {id:?}"));
        };
        let _ = window.child.kill();
        let _ = window.child.wait();
        ok(json!({"id": id, "state": "stopped"}))
    }

    fn reload(&self) -> Result<()> {
        let registry = Arc::new(CommandRegistry::scan_roots(&self.roots)?);
        let plugins = PluginRegistry::scan_roots(&self.roots)?;
        *self.registry.write().expect("registry lock poisoned") = registry;
        *self.plugins.write().expect("plugin lock poisoned") = plugins;
        if let Some(web) = self.web.read().expect("web host lock poisoned").clone() {
            web.refresh()?;
        }
        Ok(())
    }

    fn spore_entries(&self) -> std::result::Result<Value, String> {
        let plugins = self.plugins.read().expect("plugin lock poisoned");
        let commands = self.registry.read().expect("registry lock poisoned");
        let mut entries = BTreeMap::new();
        let mut refused = Vec::new();
        for root in &self.roots {
            let directory = match fs::read_dir(root) {
                Ok(directory) => directory,
                Err(_) => continue,
            };
            for entry in directory.flatten() {
                let package = entry.path();
                if !package.is_dir()
                    || (!package.join("spore.toml").is_file()
                        && !package.join("spore.soil").is_file())
                {
                    continue;
                }
                let manifest = match crate::spore::load_source(&package) {
                    Ok(manifest) => manifest,
                    Err(error) => {
                        refused.push(json!({
                            "path": package.display().to_string(),
                            "reason": format!("{error:#}"),
                        }));
                        continue;
                    }
                };
                let id = manifest.spore.id.clone();
                if entries.contains_key(&id) {
                    continue;
                }
                let provides = plugins
                    .entries()
                    .filter(|plugin| plugin.package == package)
                    .flat_map(|plugin| plugin.provides.clone())
                    .collect::<BTreeSet<_>>();
                let commands = commands
                    .entries()
                    .filter(|command| command.package == package)
                    .map(|command| command.name.clone())
                    .collect::<Vec<_>>();
                let surfaces = manifest
                    .surfaces
                    .iter()
                    .filter_map(|surface| {
                        Some(json!({
                            "name": surface.name,
                            "kind": surface.kind.as_str(),
                            "entry": surface.entry(manifest.ui.as_ref())?,
                            "requires": surface.requires,
                        }))
                    })
                    .collect::<Vec<_>>();
                let role = if !provides.is_empty() {
                    "plugin"
                } else if !surfaces.is_empty() {
                    "app"
                } else {
                    "package"
                };
                let mark = manifest
                    .presentation
                    .as_ref()
                    .and_then(|presentation| presentation.mark.as_ref())
                    .and_then(|path| fs::read_to_string(package.join(path)).ok());
                entries.insert(
                    id.clone(),
                    json!({
                        "id": id,
                        "name": manifest.spore.name,
                        "title": manifest.spore.title.clone().unwrap_or_else(|| manifest.spore.name.clone()),
                        "version": manifest.spore.version,
                        "summary": manifest.spore.summary,
                        "default_surface": manifest.launch.default,
                        "surfaces": surfaces,
                        "mark": mark,
                        "badge": manifest.presentation.as_ref().map(|presentation| presentation.badge.clone()),
                        "color": manifest.presentation.as_ref().map(|presentation| presentation.color.clone()),
                        "role": role,
                        "provides": provides,
                        "commands": commands,
                        "anycast": manifest.anycast.as_ref().map(|anycast| json!({
                            "name": anycast.name,
                            "kind": anycast.kind,
                        })),
                    }),
                );
            }
        }
        let mut entries = entries.into_values().collect::<Vec<_>>();
        entries.sort_by_key(|entry| {
            entry["title"]
                .as_str()
                .unwrap_or_default()
                .to_ascii_lowercase()
        });
        Ok(json!({
            "entries": entries,
            "refused": refused,
            "running": self.spore_running()["ids"].clone(),
        }))
    }

    fn find_spore(&self, id: &str) -> std::result::Result<(PathBuf, Manifest), String> {
        for root in &self.roots {
            let Ok(directory) = fs::read_dir(root) else {
                continue;
            };
            for entry in directory.flatten() {
                let package = entry.path();
                if !package.is_dir()
                    || (!package.join("spore.toml").is_file()
                        && !package.join("spore.soil").is_file())
                {
                    continue;
                }
                let Ok(manifest) = crate::spore::load_source(&package) else {
                    continue;
                };
                if manifest.spore.id == id {
                    return Ok((package, manifest));
                }
            }
        }
        Err(format!("no installed Spore {id:?}"))
    }

    fn spore_launch(
        &self,
        id: &str,
        requested: &str,
        native: bool,
    ) -> std::result::Result<Value, String> {
        let (package, manifest) = self.find_spore(id)?;
        let surface_name = if requested.is_empty() {
            manifest.launch.default.clone()
        } else {
            requested.to_owned()
        };
        let surface = manifest
            .surfaces
            .iter()
            .find(|surface| surface.name == surface_name)
            .or_else(|| {
                SurfaceKind::parse(&surface_name).and_then(|kind| {
                    manifest
                        .surfaces
                        .iter()
                        .find(|surface| surface.kind == kind)
                })
            })
            .ok_or_else(|| format!("{id} declares no surface {surface_name:?}"))?;
        let entry = surface
            .entry(manifest.ui.as_ref())
            .ok_or_else(|| format!("{id} surface {surface_name:?} has no entry"))?;
        let target = match surface.kind {
            SurfaceKind::Web => {
                let target = manifest
                    .anycast
                    .as_ref()
                    .map(|anycast| format!("https://{}.myc/", anycast.name))
                    .unwrap_or_else(|| format!("http://{}/", self.web_address()));
                if native {
                    let mut launches = self.launches.lock().expect("launch lock poisoned");
                    let running = launches
                        .get_mut(id)
                        .and_then(|launch| launch.child.as_mut())
                        .is_some_and(|child| matches!(child.try_wait(), Ok(None)));
                    if !running {
                        let binary = loam_window_binary()
                            .ok_or_else(|| "loam-window not found".to_owned())?;
                        let title = manifest
                            .spore
                            .title
                            .clone()
                            .unwrap_or_else(|| manifest.spore.name.clone());
                        let child = Command::new(binary)
                            .arg("--url")
                            .arg(&target)
                            .arg("--title")
                            .arg(&title)
                            .arg("--size")
                            .arg("1280x900")
                            .stdin(Stdio::null())
                            .stdout(Stdio::null())
                            .stderr(Stdio::inherit())
                            .spawn()
                            .map_err(|error| format!("launch {target}: {error}"))?;
                        if let Some(mut previous) = launches.remove(id)
                            && let Some(mut child) = previous.child.take()
                        {
                            let _ = child.kill();
                            let _ = child.wait();
                        }
                        launches.insert(
                            id.to_owned(),
                            SporeLaunch {
                                surface: surface.name.clone(),
                                target: target.clone(),
                                child: Some(child),
                                started_ms: now_millis(),
                            },
                        );
                    }
                }
                target
            }
            SurfaceKind::Canvas => {
                let module = package.join(entry);
                let binary = loam_binary().ok_or_else(|| "loam binary not found".to_owned())?;
                let child = Command::new(binary)
                    .arg("surface")
                    .arg(&module)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::inherit())
                    .spawn()
                    .map_err(|error| format!("launch {}: {error}", module.display()))?;
                let mut launches = self.launches.lock().expect("launch lock poisoned");
                if let Some(mut previous) = launches.remove(id)
                    && let Some(mut child) = previous.child.take()
                {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                launches.insert(
                    id.to_owned(),
                    SporeLaunch {
                        surface: surface.name.clone(),
                        target: module.display().to_string(),
                        child: Some(child),
                        started_ms: now_millis(),
                    },
                );
                module.display().to_string()
            }
        };
        Ok(json!({
            "id": id,
            "surface": surface.name,
            "kind": surface.kind.as_str(),
            "target": target,
        }))
    }

    fn spore_running(&self) -> Value {
        let mut launches = self.launches.lock().expect("launch lock poisoned");
        launches.retain(|_, launch| match launch.child.as_mut() {
            Some(child) => !matches!(child.try_wait(), Ok(Some(_))),
            None => true,
        });
        let mut ids = launches.keys().cloned().collect::<Vec<_>>();
        ids.sort();
        json!({
            "ids": ids,
            "launches": launches.iter().map(|(id, launch)| json!({
                "id": id,
                "surface": launch.surface,
                "target": launch.target,
                "started_ms": launch.started_ms,
            })).collect::<Vec<_>>(),
        })
    }

    fn spore_stop(&self, id: &str) -> std::result::Result<Value, String> {
        let Some(mut launch) = self
            .launches
            .lock()
            .expect("launch lock poisoned")
            .remove(id)
        else {
            return Err(format!("{id:?} is not running"));
        };
        if let Some(mut child) = launch.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        Ok(json!({"id": id, "stopped": true}))
    }

    fn web_address(&self) -> String {
        self.web
            .read()
            .expect("web host lock poisoned")
            .as_ref()
            .map(|web| web.address.clone())
            .unwrap_or_else(|| "127.0.0.1:8799".into())
    }

    fn reload_request(&self) -> Value {
        match self.reload() {
            Ok(()) => {
                let registry = self.registry.read().expect("registry lock poisoned");
                let plugins = self.plugins.read().expect("plugin lock poisoned");
                ok(json!({
                    "commands": registry.path(),
                    "providers": plugins.interfaces().count(),
                    "surfaces": self.web.read().expect("web host lock poisoned").as_ref().map(|web| web.surfaces()).unwrap_or_default().iter().map(|surface| json!({
                        "name": surface.name,
                        "package": surface.package.display().to_string(),
                        "entry": surface.entry.display().to_string(),
                    })).collect::<Vec<_>>(),
                    "refused": plugins.refused().iter().map(|refusal| {
                        json!({"name": refusal.name, "reason": refusal.reason})
                    }).collect::<Vec<_>>(),
                }))
            }
            Err(failure) => error(format!("{failure:#}")),
        }
    }

    fn stop(&self, id: &str) -> Value {
        let engine = {
            let mut instances = self.instances.lock().expect("instance lock poisoned");
            let Some(record) = instances.get_mut(id) else {
                return error(format!("unknown instance {id:?}"));
            };
            if record.state != State::Running {
                return error(format!("instance {id:?} is not running"));
            }
            record.state = State::Stopping;
            record.cancel.clone()
        };
        if let Some(engine) = engine {
            engine.increment_epoch();
        }
        ok(json!({"id": id, "state": "stopping"}))
    }

    fn shutdown(&self) -> Value {
        let engines: Vec<_> = {
            let mut instances = self.instances.lock().expect("instance lock poisoned");
            instances
                .values_mut()
                .filter_map(|record| {
                    if record.state == State::Running {
                        record.state = State::Stopping;
                        record.cancel.clone()
                    } else {
                        None
                    }
                })
                .collect()
        };
        for engine in engines {
            engine.increment_epoch();
        }
        let mut images = self.images.lock().expect("image lock poisoned");
        for image in images.values_mut() {
            if image.native.is_some() {
                image.native = None;
                continue;
            }
            let _ = image.request(json!({"op": "stop"}));
            if let Some(child) = image.child.as_mut() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        images.clear();
        let mut windows = self.windows.lock().expect("window lock poisoned");
        for window in windows.values_mut() {
            let _ = window.child.kill();
            let _ = window.child.wait();
        }
        windows.clear();
        self.shutdown.store(true, Ordering::Relaxed);
        ok(json!({"shutdown": true}))
    }
}

fn ok(data: Value) -> Value {
    json!({"ok": true, "data": data})
}

fn error(message: impl Into<String>) -> Value {
    json!({"ok": false, "error": message.into()})
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image_control::ImageControl;

    #[test]
    fn default_socket_is_per_user() {
        let socket = default_socket();
        assert!(socket.ends_with("loam/loamd.sock"));
    }

    #[test]
    fn peer_credentials_are_the_local_uid() {
        let (left, right) = UnixStream::pair().unwrap();
        assert_eq!(peer_uid(&left).unwrap(), unsafe { libc::geteuid() });
        assert_eq!(peer_uid(&right).unwrap(), unsafe { libc::geteuid() });
    }

    #[test]
    fn reload_picks_up_a_new_command_package() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("loamd.sock");
        let mut options = Options::new(&socket, vec![dir.path().to_path_buf()]);
        options.log_root = Some(dir.path().join("logs"));
        let server = thread::spawn(move || serve(options));
        for _ in 0..40 {
            if socket.exists() {
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        let package = dir.path().join("hello");
        fs::create_dir_all(&package).unwrap();
        fs::write(package.join("module.wasm"), b"\0asm").unwrap();
        fs::write(
            package.join("command.toml"),
            "schema = 1\n[command]\nname = \"hello\"\nversion = \"0.1.0\"\nsummary = \"test\"\nmodule = \"module.wasm\"\n",
        )
        .unwrap();
        let reload = request(&socket, &Request::Reload).unwrap();
        assert_eq!(reload["ok"], true);
        assert!(
            reload["data"]["commands"]
                .as_array()
                .unwrap()
                .iter()
                .any(|name| name == "hello")
        );
        let shutdown = request(&socket, &Request::Shutdown).unwrap();
        assert_eq!(shutdown["ok"], true);
        server.join().unwrap().unwrap();
    }

    #[test]
    fn reload_picks_up_a_new_web_surface_and_renews_its_certificate() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("mycelium");
        let bin = home.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let renew = bin.join("mycelium");
        fs::write(
            &renew,
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$(dirname \"$0\")/../renew.args\"\n",
        )
        .unwrap();
        fs::set_permissions(&renew, fs::Permissions::from_mode(0o755)).unwrap();

        let socket = dir.path().join("loamd.sock");
        let mut options = Options::new(&socket, vec![dir.path().to_path_buf()]);
        options.log_root = Some(dir.path().join("logs"));
        options.web_listen = Some("127.0.0.1:0".into());
        options.mycelium_home = Some(home.clone());
        let server = thread::spawn(move || serve(options));
        for _ in 0..40 {
            if socket.exists() {
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }

        let package = dir.path().join("site");
        fs::create_dir_all(&package).unwrap();
        fs::write(
            package.join("spore.soil"),
            r#"(spore
                 (id "org.mycelium.web")
                 (version "0.1.0")
                 (anycast (name "web") (kind "web") (alpns ("soil/http/1")))
                 (surfaces (surface "web" (kind "web") (entry "index.html"))))"#,
        )
        .unwrap();
        fs::write(package.join("index.html"), "<h1>site</h1>").unwrap();

        let reload = request(&socket, &Request::Reload).unwrap();
        assert_eq!(reload["ok"], true);
        assert_eq!(reload["data"]["surfaces"][0]["name"], "web");
        let args = fs::read_to_string(home.join("renew.args")).unwrap();
        assert!(args.contains("frontdoor\nrenew\n--write\n--path"), "{args}");
        assert!(args.contains(&home.display().to_string()), "{args}");

        assert_eq!(request(&socket, &Request::Shutdown).unwrap()["ok"], true);
        server.join().unwrap().unwrap();
    }

    #[test]
    fn the_spore_bridge_lists_and_launches_installed_surfaces() {
        use std::io::{Read as _, Write as _};

        let dir = tempfile::tempdir().unwrap();
        let package = dir.path().join("web");
        fs::create_dir_all(package.join("web")).unwrap();
        fs::write(package.join("module.wasm"), b"\0asm").unwrap();
        fs::write(package.join("web/index.html"), "<h1>web</h1>").unwrap();
        fs::write(
            package.join("spore.toml"),
            r#"schema = 1
[spore]
id = "test.web"
name = "web"
version = "0.1.0"
license = "MIT"
summary = "test web surface"
[engine]
soil = ">=0.1"
target = "wasm32-wasip2"
[module]
path = "module.wasm"
[launch]
default = "web"
surfaces = ["web"]
[[surfaces]]
name = "web"
kind = "web"
entry = "web/index.html"
[grants]
"soil:spore.catalog" = "launch from the test"
[anycast]
name = "web"
kind = "web"
"#,
        )
        .unwrap();

        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        let socket = dir.path().join("loamd.sock");
        let mut options = Options::new(&socket, vec![dir.path().to_path_buf()]);
        options.log_root = Some(dir.path().join("logs"));
        options.web_listen = Some(format!("127.0.0.1:{port}"));
        options.publish_leases = false;
        let server = thread::spawn(move || serve(options));
        for _ in 0..80 {
            if socket.exists() {
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }

        let get = |path: &str| {
            let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
            write!(
                stream,
                "GET {path} HTTP/1.1\r\nHost: test.local\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            let mut response = String::new();
            stream.read_to_string(&mut response).unwrap();
            let body = response.split("\r\n\r\n").nth(1).unwrap();
            serde_json::from_str::<Value>(body).unwrap()
        };
        let entries = get("/api/spore/entries");
        assert_eq!(entries["entries"][0]["id"], "test.web");
        assert_eq!(entries["entries"][0]["role"], "app");

        let body = json!({"id": "test.web", "surface": "web"}).to_string();
        let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        write!(
            stream,
            "POST /api/spore/launch HTTP/1.1\r\nHost: test.local\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
        .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        let body = response.split("\r\n\r\n").nth(1).unwrap();
        let launched: Value = serde_json::from_str(body).unwrap();
        assert_eq!(launched["target"], "https://web.myc/");

        assert_eq!(request(&socket, &Request::Shutdown).unwrap()["ok"], true);
        server.join().unwrap().unwrap();
    }

    #[test]
    fn supervises_a_window_runtime() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("loamd.sock");
        let runtime = dir.path().join("window-runtime");
        fs::write(&runtime, "#!/bin/sh\nexec sleep 30\n").unwrap();
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o755)).unwrap();
        let mut options = Options::new(&socket, vec![dir.path().to_path_buf()]);
        options.window_runtime = Some(runtime);
        let server = thread::spawn(move || serve(options));
        for _ in 0..40 {
            if socket.exists() {
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }

        let started = request(
            &socket,
            &Request::WindowStart {
                id: "window".into(),
                url: "http://127.0.0.1:1/".into(),
                title: "test".into(),
                width: 800,
                height: 600,
            },
        )
        .unwrap();
        assert_eq!(started["ok"], true);

        let list = request(&socket, &Request::WindowList).unwrap();
        assert_eq!(list["data"]["windows"][0]["state"], "running");

        let stopped = request(
            &socket,
            &Request::WindowStop {
                id: "window".into(),
            },
        )
        .unwrap();
        assert_eq!(stopped["ok"], true);
        assert_eq!(
            request(&socket, &Request::WindowList).unwrap()["data"]["windows"]
                .as_array()
                .unwrap()
                .len(),
            0
        );

        assert_eq!(request(&socket, &Request::Shutdown).unwrap()["ok"], true);
        server.join().unwrap().unwrap();
    }

    #[test]
    fn serves_ping_list_and_shutdown() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("loamd.sock");
        let mut options = Options::new(&socket, vec![dir.path().to_path_buf()]);
        options.log_root = Some(dir.path().join("logs"));
        let server = thread::spawn(move || serve(options));

        for _ in 0..40 {
            if socket.exists() {
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        assert!(socket.exists(), "daemon did not create its socket");

        let pong = request(&socket, &Request::Ping).unwrap();
        assert_eq!(pong["ok"], true);
        assert_eq!(pong["data"]["pong"], true);

        let list = request(&socket, &Request::List).unwrap();
        assert_eq!(list["ok"], true);
        assert!(list["data"]["instances"].as_array().unwrap().is_empty());

        let start = request(
            &socket,
            &Request::Start {
                id: "missing".into(),
                command: "missing".into(),
                context: None,
                args: Vec::new(),
                env: BTreeMap::new(),
                cwd: None,
                stdin: None,
                timeout_ms: None,
                max_stdout_bytes: None,
                max_stderr_bytes: None,
                max_memory_bytes: None,
            },
        )
        .unwrap();
        assert_eq!(start["ok"], false);

        let shutdown = request(&socket, &Request::Shutdown).unwrap();
        assert_eq!(shutdown["ok"], true);
        server.join().unwrap().unwrap();
        assert!(!socket.exists(), "daemon left a stale socket");
    }
    #[test]
    fn execution_context_uses_the_host_catalog_and_rejects_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let contexts = dir.path().join("contexts");
        let vfs = dir.path().join("vfs");
        let records = dir.path().join("records");
        fs::create_dir_all(&contexts).unwrap();
        fs::create_dir_all(&vfs).unwrap();
        fs::create_dir_all(&records).unwrap();
        fs::write(
            contexts.join("alpha.toml"),
            format!(
                "id = \"alpha\"\nvfs_root = \"{}\"\nrecords_root = \"{}\"\nrecords_book = \"team/alpha/records\"\nprincipal_actor = \"person@example.test\"\nprincipal_kind = \"human\"\n",
                vfs.display(),
                records.display()
            ),
        )
        .unwrap();
        let context = read_execution_context_from(&contexts, "alpha").unwrap();
        assert_eq!(context.id, "alpha");
        assert_eq!(context.vfs_root, Some(fs::canonicalize(&vfs).unwrap()));
        assert_eq!(
            context.records_root,
            Some(fs::canonicalize(&records).unwrap())
        );
        assert_eq!(context.records_book.as_deref(), Some("team/alpha/records"));
        assert_eq!(
            context.principal_actor.as_deref(),
            Some("person@example.test")
        );
        assert_eq!(context.principal_kind.as_deref(), Some("human"));
        assert!(context.records_binding().is_some());
        assert!(read_execution_context_from(&contexts, "../alpha").is_err());
        assert!(read_execution_context_from(&contexts, "missing").is_err());
    }
    fn test_daemon(options: Options) -> Arc<Daemon> {
        let logs = LogStore::new(
            options
                .log_root
                .clone()
                .unwrap_or_else(crate::log::default_root),
            options.log_max_bytes,
            options.log_keep,
        )
        .unwrap();
        let registry = Arc::new(CommandRegistry::scan_roots(&options.roots).unwrap());
        let plugins = PluginRegistry::scan_roots(&options.roots).unwrap();
        let daemon = Arc::new(Daemon {
            roots: options.roots,
            registry: RwLock::new(registry),
            plugins: RwLock::new(plugins),
            records: options.records,
            bus: options.bus,
            max_instances: options.max_instances,
            streams: crate::stream::StreamHub::new(),
            image_runtime: options.image_runtime,
            window_runtime: options.window_runtime,
            web: RwLock::new(None),
            launches: Mutex::new(BTreeMap::new()),
            logs,
            instances: Mutex::new(BTreeMap::new()),
            images: Mutex::new(BTreeMap::new()),
            windows: Mutex::new(BTreeMap::new()),
            self_ref: OnceLock::new(),
            attachments: Mutex::new(BTreeMap::new()),
            projection_target: options.projection_target,
            shutdown: AtomicBool::new(false),
        });
        let _ = daemon.self_ref.set(Arc::downgrade(&daemon));
        daemon
    }

    fn test_image_package(dir: &Path) -> PathBuf {
        let package = dir.join("image");
        fs::create_dir_all(&package).unwrap();
        fs::write(
            package.join("spore.toml"),
            r#"schema = 1
[spore]
id = "test.attach-eval"
name = "attach-eval"
version = "0.1.0"
license = "MIT"
summary = "isolated attach/eval regression"
[engine]
soil = ">=0.1"
target = "wasm32-wasip1"
[launch]
default = "native"
surfaces = ["native"]
[module]
path = "module.wasm"
"#,
        )
        .unwrap();
        fs::write(
            package.join("module.wasm"),
            wat::parse_str("(component)").unwrap(),
        )
        .unwrap();
        package
    }

    #[test]
    fn attached_image_eval_is_fenced_persistent_and_detach_does_not_stop() {
        let soil_image = std::env::var_os("LOAM_TEST_SOIL_IMAGE")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                PathBuf::from("/home/ajmwagar/src/singularity/soil/target/debug/soil-image")
            });
        let prelude = std::env::var_os("LOAM_TEST_SOIL_PRELUDE")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                PathBuf::from(
                    "/home/ajmwagar/src/singularity/soil/crates/soil-lang/stdlib/prelude.soil",
                )
            });
        if !soil_image.is_file() || !prelude.is_file() {
            eprintln!(
                "skip: set LOAM_TEST_SOIL_IMAGE and LOAM_TEST_SOIL_PRELUDE to run the external image regression"
            );
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let wrapper = dir.path().join("soil-image-wrapper");
        fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\nexport SOIL_PRELUDE='{}'\nexec '{}' \"$@\"\n",
                prelude.display(),
                soil_image.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
        for name in ["vfs-a", "vfs-b", "records-a", "records-b"] {
            fs::create_dir_all(dir.path().join(name)).unwrap();
        }
        let contexts = dir.path().join("contexts");
        fs::create_dir_all(&contexts).unwrap();
        for (id, vfs, records) in [("a", "vfs-a", "records-a"), ("b", "vfs-b", "records-b")] {
            fs::write(
                contexts.join(format!("{id}.toml")),
                format!(
                    "id = \"{id}\"\nvfs_root = \"{}\"\nrecords_root = \"{}\"\nprincipal_actor = \"avery@fpl.dev\"\nprincipal_kind = \"human\"\ndesktop = \"fpl\"\n",
                    dir.path().join(vfs).display(),
                    dir.path().join(records).display()
                ),
            )
            .unwrap();
        }
        // SAFETY: this targeted regression owns the process environment for its
        // context directory; no other test depends on LOAM_CONTEXTS_DIR.
        unsafe { std::env::set_var("LOAM_CONTEXTS_DIR", &contexts) };
        let package = test_image_package(dir.path());

        let mut options = Options::new(
            dir.path().join("loamd.sock"),
            vec![dir.path().to_path_buf()],
        );
        options.image_runtime = Some(wrapper);
        options.log_root = Some(dir.path().join("logs"));
        options.publish_leases = false;
        let daemon = test_daemon(options);
        let started = daemon.image_start(
            "a".into(),
            package.display().to_string(),
            Some("a".into()),
            None,
        );
        assert_eq!(started["ok"], true, "{started}");
        let started_b = daemon.image_start(
            "b".into(),
            package.display().to_string(),
            Some("b".into()),
            None,
        );
        assert_eq!(started_b["ok"], true, "{started_b}");

        let control = DaemonImageControl {
            daemon: Arc::downgrade(&daemon),
            principal: "avery@fpl.dev".into(),
            desktop: "fpl".into(),
            image_role: None,
            config_path: None,
            runtime_path: None,
        };
        let foreign = DaemonImageControl {
            daemon: Arc::downgrade(&daemon),
            principal: "other@example.test".into(),
            desktop: "fpl".into(),
            image_role: None,
            config_path: None,
            runtime_path: None,
        };
        let a = control.attach_handle("a".into()).unwrap();
        let b = control.attach_handle("b".into()).unwrap();
        assert!(a.lease_epoch > 0);

        let defined = control
            .eval_handle_guarded(
                a.handle.clone(),
                "(defun f () 1)".into(),
                a.generation,
                a.lease_epoch,
                5_000,
            )
            .unwrap();
        assert_eq!(defined.image, "a");
        assert_eq!(defined.generation, a.generation);
        assert_eq!(defined.lease_epoch, a.lease_epoch);

        let first = control
            .eval_handle_guarded(
                a.handle.clone(),
                "(f)".into(),
                a.generation,
                a.lease_epoch,
                5_000,
            )
            .unwrap();
        assert!(first.value.contains('1'), "{}", first.value);

        control
            .eval_handle_guarded(
                a.handle.clone(),
                "(defun f () 2)".into(),
                a.generation,
                a.lease_epoch,
                5_000,
            )
            .unwrap();
        let persistent = control
            .eval_handle_guarded(
                a.handle.clone(),
                "(f)".into(),
                a.generation,
                a.lease_epoch,
                5_000,
            )
            .unwrap();
        assert!(persistent.value.contains('2'), "{}", persistent.value);

        let stale = control.eval_handle_guarded(
            a.handle.clone(),
            "(f)".into(),
            a.generation + 1,
            a.lease_epoch,
            5_000,
        );
        assert_eq!(stale.unwrap_err(), crate::image_control::Error::Stale);
        let stale_lease = control.eval_handle_guarded(
            a.handle.clone(),
            "(f)".into(),
            a.generation,
            a.lease_epoch + 1,
            5_000,
        );
        assert_eq!(stale_lease.unwrap_err(), crate::image_control::Error::Stale);
        assert_eq!(
            foreign
                .eval_handle_guarded(
                    a.handle.clone(),
                    "(f)".into(),
                    a.generation,
                    a.lease_epoch,
                    5_000
                )
                .unwrap_err(),
            crate::image_control::Error::Denied
        );

        control
            .eval_handle_guarded(
                b.handle.clone(),
                "(defun f () 9)".into(),
                b.generation,
                b.lease_epoch,
                5_000,
            )
            .unwrap();
        let b_value = control
            .eval_handle_guarded(
                b.handle.clone(),
                "(f)".into(),
                b.generation,
                b.lease_epoch,
                5_000,
            )
            .unwrap();
        assert!(b_value.value.contains('9'), "{}", b_value.value);

        control.detach(a.handle.clone()).unwrap();
        assert_eq!(
            control.status_handle(a.handle.clone()).unwrap_err(),
            crate::image_control::Error::NotFound
        );
        assert_eq!(daemon.image_status("a")["ok"], true);
        let after_detach = control
            .eval_handle_guarded(
                b.handle.clone(),
                "(f)".into(),
                b.generation,
                b.lease_epoch,
                5_000,
            )
            .unwrap();
        assert!(after_detach.value.contains('9'), "{}", after_detach.value);

        control.cancel_handle(b.handle.clone()).unwrap();
        assert_eq!(
            control
                .eval_handle_guarded(b.handle, "(f)".into(), b.generation, b.lease_epoch, 5_000)
                .unwrap_err(),
            crate::image_control::Error::NotFound
        );
        assert_eq!(daemon.image_status("b")["ok"], true);
        daemon.image_stop("a");
        daemon.image_stop("b");
        unsafe { std::env::remove_var("LOAM_CONTEXTS_DIR") };
    }
}
