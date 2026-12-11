//! Native Canvas surface lifecycle over Canvas's existing sockets.
//!
//! Canvas already owns the window, placement and renderer. A producer opens a
//! surface on `<canvas>/ui.sock`, follows the line-delimited `hello` /
//! `present` / input / `close` protocol, and Canvas answers with `state`,
//! `error` and `frame` lines. Canvas's owner-local `control.sock` is the
//! separate, bounded path for enumerating the retained workspace, focus and
//! display placement.
//!
//! This module is deliberately a client, not a second protocol:
//!
//! * the transport is the same Unix sockets Canvas binds for every producer;
//! * the payload is the same `soil-scene` document `soil:surface` carries;
//! * no window handle, display geometry or path is invented here.
//!
//! What it adds is the plumbing Loam was missing: one place that can tell a
//! Spore's surface to exist, be updated, take focus, be placed, deliver input,
//! and close. Hysteresis policy, workspace navigation and Mu rendering stay out
//! of this module.

use std::{
    collections::{BTreeMap, VecDeque},
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::{Value, json};

/// One line on either Canvas socket is bounded like the daemon's own frames.
pub const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;
/// Input is a bounded queue: a producer that stops reading cannot grow without
/// limit while Canvas keeps receiving pointer events.
pub const MAX_PENDING_EVENTS: usize = 64;
/// A surface's hello/present round trip should not hold a daemon request open
/// indefinitely. Canvas is local, so two seconds is already generous.
pub const REPLY_TIMEOUT: Duration = Duration::from_secs(2);

static REQUEST_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// The four things a native Canvas surface can do here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SurfaceState {
    Running,
    Closed,
    Failed,
}

impl SurfaceState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Closed => "closed",
            Self::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SurfaceView {
    pub id: String,
    pub title: String,
    pub width: u32,
    pub height: u32,
    pub state: &'static str,
    pub generation: u64,
    pub frames: u64,
    pub pending_events: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug)]
struct ReplyState {
    sequence: u64,
    last: Option<Value>,
}

#[derive(Debug)]
struct RuntimeState {
    state: SurfaceState,
    generation: u64,
    frames: u64,
    error: Option<String>,
}

struct Surface {
    id: String,
    title: String,
    width: u32,
    height: u32,
    writer: Mutex<std::os::unix::net::UnixStream>,
    replies: Mutex<ReplyState>,
    reply_ready: Condvar,
    runtime: Mutex<RuntimeState>,
    events: Mutex<VecDeque<Value>>,
}

impl Surface {
    fn view(&self) -> SurfaceView {
        let runtime = self.runtime.lock().expect("canvas surface state poisoned");
        let pending = self
            .events
            .lock()
            .expect("canvas surface events poisoned")
            .len();
        SurfaceView {
            id: self.id.clone(),
            title: self.title.clone(),
            width: self.width,
            height: self.height,
            state: runtime.state.as_str(),
            generation: runtime.generation,
            frames: runtime.frames,
            pending_events: pending,
            error: runtime.error.clone(),
        }
    }

    fn send(&self, message: &Value) -> Result<()> {
        let mut line = serde_json::to_vec(message).context("encode Canvas message")?;
        if line.len() + 1 > MAX_LINE_BYTES {
            bail!("Canvas message is over the {MAX_LINE_BYTES} byte line limit");
        }
        line.push(b'\n');
        let mut writer = self.writer.lock().expect("canvas surface writer poisoned");
        writer.write_all(&line).context("write to Canvas ui.sock")?;
        writer.flush().context("flush Canvas ui.sock")
    }

    fn next_reply(&self) -> u64 {
        self.replies
            .lock()
            .expect("canvas surface replies poisoned")
            .sequence
    }

    fn wait_reply(&self, after: u64, timeout: Duration) -> Result<Value> {
        let deadline = Instant::now() + timeout;
        let mut replies = self
            .replies
            .lock()
            .expect("canvas surface replies poisoned");
        loop {
            if replies.sequence > after {
                return replies
                    .last
                    .clone()
                    .context("Canvas reply sequence advanced without a reply");
            }
            let now = Instant::now();
            if now >= deadline {
                bail!("Canvas did not answer within {}ms", timeout.as_millis());
            }
            let (next, _) = self
                .reply_ready
                .wait_timeout(replies, deadline - now)
                .expect("canvas surface reply wait poisoned");
            replies = next;
        }
    }

    fn observe_reply(&self, message: &Value) {
        let generation = message
            .get("generation")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let kind = message.get("kind").and_then(Value::as_str).unwrap_or("");
        let detail = message
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_owned);
        {
            let mut runtime = self.runtime.lock().expect("canvas surface state poisoned");
            if generation > runtime.generation {
                runtime.generation = generation;
            }
            if kind == "error" {
                runtime.error = detail.clone();
                runtime.state = SurfaceState::Failed;
            } else if kind == "state" && detail.as_deref() == Some("ok") {
                runtime.error = None;
                runtime.state = SurfaceState::Running;
            }
        }
        let mut replies = self
            .replies
            .lock()
            .expect("canvas surface replies poisoned");
        replies.sequence = replies.sequence.saturating_add(1);
        replies.last = Some(message.clone());
        self.reply_ready.notify_all();
    }
}

/// Native surface manager. One per daemon, because surfaces outlive a request.
pub struct CanvasSurfaces {
    ui_socket: PathBuf,
    control_socket: PathBuf,
    surfaces: Mutex<BTreeMap<String, Arc<Surface>>>,
}

impl CanvasSurfaces {
    /// Use the paths Canvas binds for this user. `None` means the platform
    /// default; tests pass temp paths so nothing touches a live Canvas.
    pub fn new(ui_socket: Option<PathBuf>, control_socket: Option<PathBuf>) -> Self {
        let (default_ui, default_control) = default_socket_paths();
        Self {
            ui_socket: ui_socket.unwrap_or(default_ui),
            control_socket: control_socket.unwrap_or(default_control),
            surfaces: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn ui_socket(&self) -> &Path {
        &self.ui_socket
    }

    pub fn control_socket(&self) -> &Path {
        &self.control_socket
    }

    /// Create one surface. The id names the surface for Canvas and for every
    /// later request. Canvas owns actual placement; `width`/`height` only seed
    /// the initial normalized bounds.
    pub fn create(&self, id: &str, title: &str, width: u32, height: u32) -> Result<SurfaceView> {
        if !safe_id(id) {
            bail!("canvas surface id must be 1..=64 safe characters");
        }
        if title.len() > 256 || title.bytes().any(|byte| byte.is_ascii_control()) {
            bail!("canvas surface title must be a printable string of at most 256 bytes");
        }
        if width == 0 || height == 0 {
            bail!("canvas surface size must be greater than zero");
        }
        let mut surfaces = self.surfaces.lock().expect("canvas surfaces poisoned");
        if surfaces.contains_key(id) {
            bail!("canvas surface {id:?} already exists");
        }
        let stream =
            std::os::unix::net::UnixStream::connect(&self.ui_socket).with_context(|| {
                format!(
                    "connect Canvas ui.sock at {} (is Canvas running?)",
                    self.ui_socket.display()
                )
            })?;
        stream
            .set_write_timeout(Some(REPLY_TIMEOUT))
            .context("set Canvas write timeout")?;
        stream
            .set_read_timeout(Some(REPLY_TIMEOUT))
            .context("set Canvas read timeout")?;
        let mut reader = BufReader::new(stream.try_clone().context("clone Canvas socket")?);
        let hello = json!({
            "kind": "hello",
            "surface_id": id,
            "title": title,
            "width": width,
            "height": height,
        });
        let mut line = serde_json::to_vec(&hello).context("encode Canvas hello")?;
        line.push(b'\n');
        {
            let mut writer = stream.try_clone().context("clone Canvas writer")?;
            writer.write_all(&line).context("write Canvas hello")?;
            writer.flush().context("flush Canvas hello")?;
        }
        let reply =
            read_reply_line(&mut reader, REPLY_TIMEOUT).context("read Canvas hello reply")?;
        if reply.get("kind").and_then(Value::as_str) != Some("state")
            || reply.get("message").and_then(Value::as_str) != Some("ok")
        {
            bail!(
                "Canvas refused surface {id:?}: {}",
                reply
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("no state reply")
            );
        }
        let generation = reply.get("generation").and_then(Value::as_u64).unwrap_or(1);
        let surface = Arc::new(Surface {
            id: id.to_owned(),
            title: title.to_owned(),
            width,
            height,
            writer: Mutex::new(stream),
            replies: Mutex::new(ReplyState {
                sequence: 1,
                last: Some(reply),
            }),
            reply_ready: Condvar::new(),
            runtime: Mutex::new(RuntimeState {
                state: SurfaceState::Running,
                generation,
                frames: 0,
                error: None,
            }),
            events: Mutex::new(VecDeque::new()),
        });
        spawn_reader(Arc::clone(&surface), reader);
        let view = surface.view();
        surfaces.insert(id.to_owned(), surface);
        Ok(view)
    }

    /// Update one surface with a `soil-scene` payload (`scene`, `rgba` or
    /// `gpu_lease`). Canvas validates the payload and answers `state`/`error`.
    pub fn update(&self, id: &str, payload: Value) -> Result<SurfaceView> {
        let surface = self.get(id)?;
        let after = surface.next_reply();
        surface.send(&json!({"kind": "present", "payload": payload}))?;
        let reply = surface.wait_reply(after, REPLY_TIMEOUT)?;
        let kind = reply.get("kind").and_then(Value::as_str).unwrap_or("");
        if kind != "state" {
            bail!(
                "Canvas refused surface {id:?}: {}",
                reply
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown error")
            );
        }
        Ok(surface.view())
    }

    /// Drain input Canvas delivered to the producer, waiting up to
    /// `timeout_ms` for at least one event.
    pub fn events(&self, id: &str, timeout_ms: u64) -> Result<Vec<Value>> {
        let surface = self.get(id)?;
        let deadline = Instant::now() + Duration::from_millis(timeout_ms.min(5_000));
        loop {
            {
                let mut queue = surface
                    .events
                    .lock()
                    .expect("canvas surface events poisoned");
                if !queue.is_empty() {
                    return Ok(queue.drain(..).collect::<Vec<_>>());
                }
            }
            if Instant::now() >= deadline {
                return Ok(Vec::new());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Release the surface. Canvas treats producer EOF as `Gone`; sending
    /// `close` first makes the intent explicit and lets Canvas reply before the
    /// socket is torn down.
    pub fn close(&self, id: &str) -> Result<SurfaceView> {
        let surface = self
            .surfaces
            .lock()
            .expect("canvas surfaces poisoned")
            .remove(id)
            .with_context(|| format!("unknown canvas surface {id:?}"))?;
        // Canvas's producer EOF path removes the surface but does not move
        // focus. If this surface is focused, the next document validation sees
        // an unknown focus and Canvas aborts. The control CloseSurface path does
        // reassign focus, so use it first and let the producer close be the
        // transport teardown. On a host without control.sock this is a no-op.
        let _ = self.close_orphan(id);
        let after = surface.next_reply();
        let _ = surface.send(&json!({"kind": "close"}));
        let _ = surface.wait_reply(after, REPLY_TIMEOUT);
        {
            let mut runtime = surface
                .runtime
                .lock()
                .expect("canvas surface state poisoned");
            runtime.state = SurfaceState::Closed;
        }
        let writer = surface
            .writer
            .lock()
            .expect("canvas surface writer poisoned");
        let _ = writer.shutdown(std::net::Shutdown::Both);
        Ok(surface.view())
    }

    /// Local surfaces plus Canvas's retained workspace. Canvas's control
    /// snapshot is the source of truth for surfaces this daemon did not create.
    pub fn list(&self) -> Result<Value> {
        let local = self
            .surfaces
            .lock()
            .expect("canvas surfaces poisoned")
            .values()
            .map(|surface| surface.view())
            .collect::<Vec<_>>();
        let canvas = self.control(&json!({"command": "inspect"})).ok();
        Ok(json!({
            "surfaces": local,
            "canvas": canvas,
        }))
    }

    /// Move focus to a surface through Canvas's existing control protocol.
    pub fn focus(&self, id: &str) -> Result<Value> {
        let receipt = self.control(&json!({"command": "read_document"}))?;
        let document = receipt
            .pointer("/document")
            .context("Canvas read_document receipt has no document")?;
        let workspace_id = document
            .get("id")
            .and_then(Value::as_str)
            .context("Canvas document has no id")?;
        let revision = document
            .get("revision")
            .and_then(Value::as_u64)
            .context("Canvas document has no revision")?;
        let patch = json!({
            "schema_version": 1,
            "workspace_id": workspace_id,
            "base_revision": revision,
            "revision": revision.saturating_add(1),
            "operations": [{"op": "set_focus", "surface_id": id}],
        });
        self.control(&json!({"command": "apply_patch", "patch": patch}))
    }

    /// Place a surface in one Canvas display region. Canvas owns the actual
    /// normalized geometry; the caller supplies only display ordinal, region
    /// and margin, which is the whole placement vocabulary the host exposes.
    pub fn place(
        &self,
        id: &str,
        display_ordinal: usize,
        region: &str,
        margin: u16,
    ) -> Result<Value> {
        if !matches!(
            region,
            "full" | "left" | "right" | "top" | "bottom" | "center"
        ) {
            bail!("canvas region must be full, left, right, top, bottom or center");
        }
        if !(1..=16).contains(&display_ordinal) {
            bail!("canvas display ordinal must be between 1 and 16");
        }
        if margin > 256 {
            bail!("canvas placement margin must be at most 256");
        }
        self.control(&json!({
            "command": "place_surface",
            "surface_id": id,
            "display_ordinal": display_ordinal,
            "region": region,
            "margin": margin,
        }))
    }

    /// Close a surface through Canvas's control protocol. Used for a surface
    /// this daemon did not create, or when the producer is already gone.
    pub fn close_orphan(&self, id: &str) -> Result<Value> {
        self.control(&json!({"command": "close_surface", "surface_id": id}))
    }

    fn get(&self, id: &str) -> Result<Arc<Surface>> {
        self.surfaces
            .lock()
            .expect("canvas surfaces poisoned")
            .get(id)
            .cloned()
            .with_context(|| format!("unknown canvas surface {id:?}"))
    }

    fn control(&self, command: &Value) -> Result<Value> {
        let response = control_request(&self.control_socket, command)?;
        if response.pointer("/outcome/status").and_then(Value::as_str) != Some("ok") {
            bail!(
                "Canvas control refused {}: {}",
                command
                    .get("command")
                    .and_then(Value::as_str)
                    .unwrap_or("?"),
                response
                    .pointer("/outcome/message")
                    .and_then(Value::as_str)
                    .unwrap_or("no message")
            );
        }
        Ok(response
            .pointer("/outcome/receipt")
            .cloned()
            .unwrap_or(Value::Null))
    }
}

fn spawn_reader(surface: Arc<Surface>, mut reader: BufReader<std::os::unix::net::UnixStream>) {
    std::thread::Builder::new()
        .name(format!("canvas-surface-{}", surface.id))
        .spawn(move || {
            let _ = reader
                .get_ref()
                .set_read_timeout(Some(Duration::from_millis(100)));
            loop {
                if matches!(
                    surface
                        .runtime
                        .lock()
                        .expect("canvas surface state poisoned")
                        .state,
                    SurfaceState::Closed
                ) {
                    break;
                }
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) => {
                        let mut runtime = surface
                            .runtime
                            .lock()
                            .expect("canvas surface state poisoned");
                        if runtime.state == SurfaceState::Running {
                            runtime.state = SurfaceState::Closed;
                        }
                        break;
                    }
                    Ok(_) if line.len() > MAX_LINE_BYTES => {
                        let mut runtime = surface
                            .runtime
                            .lock()
                            .expect("canvas surface state poisoned");
                        runtime.state = SurfaceState::Failed;
                        runtime.error = Some("Canvas line exceeded the 4 MiB limit".into());
                        break;
                    }
                    Ok(_) => {}
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) =>
                    {
                        continue;
                    }
                    Err(error) => {
                        let mut runtime = surface
                            .runtime
                            .lock()
                            .expect("canvas surface state poisoned");
                        runtime.state = SurfaceState::Failed;
                        runtime.error = Some(format!("read Canvas ui.sock: {error}"));
                        break;
                    }
                }
                let Ok(message) = serde_json::from_str::<Value>(line.trim()) else {
                    continue;
                };
                match message.get("kind").and_then(Value::as_str) {
                    Some("state" | "error") => surface.observe_reply(&message),
                    Some("frame") => {
                        let mut runtime = surface
                            .runtime
                            .lock()
                            .expect("canvas surface state poisoned");
                        runtime.frames = runtime.frames.saturating_add(1);
                    }
                    Some("pointer" | "scroll" | "key") => {
                        let mut events = surface
                            .events
                            .lock()
                            .expect("canvas surface events poisoned");
                        if events.len() < MAX_PENDING_EVENTS {
                            events.push_back(message);
                        }
                    }
                    _ => {}
                }
            }
        })
        .ok();
}

fn read_reply_line(
    reader: &mut BufReader<std::os::unix::net::UnixStream>,
    timeout: Duration,
) -> Result<Value> {
    let deadline = Instant::now() + timeout;
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => bail!("Canvas closed ui.sock before replying"),
            Ok(_) if line.len() > MAX_LINE_BYTES => {
                bail!("Canvas reply exceeded the {MAX_LINE_BYTES} byte line limit")
            }
            Ok(_) => return serde_json::from_str(line.trim()).context("decode Canvas reply"),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                if Instant::now() >= deadline {
                    bail!("Canvas did not reply within {}ms", timeout.as_millis());
                }
            }
            Err(error) => return Err(error).context("read Canvas reply"),
        }
    }
}

fn control_request(socket: &Path, command: &Value) -> Result<Value> {
    let stream = std::os::unix::net::UnixStream::connect(socket).with_context(|| {
        format!(
            "connect Canvas control.sock at {} (is Canvas running?)",
            socket.display()
        )
    })?;
    stream
        .set_write_timeout(Some(REPLY_TIMEOUT))
        .context("set Canvas control write timeout")?;
    stream
        .set_read_timeout(Some(REPLY_TIMEOUT))
        .context("set Canvas control read timeout")?;
    let request_id = format!(
        "loam-canvas-{}-{}",
        std::process::id(),
        REQUEST_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    );
    let request = json!({
        "schema_version": 1,
        "request_id": request_id,
        "command": command,
    });
    let mut line = serde_json::to_vec(&request).context("encode Canvas control request")?;
    if line.len() + 1 > MAX_LINE_BYTES {
        bail!("Canvas control request is over the line limit");
    }
    line.push(b'\n');
    let mut writer = stream.try_clone().context("clone Canvas control socket")?;
    writer
        .write_all(&line)
        .context("write Canvas control request")?;
    writer.flush().context("flush Canvas control request")?;
    let mut reader = BufReader::new(stream);
    let response = read_reply_line(&mut reader, REPLY_TIMEOUT)?;
    Ok(response)
}

fn safe_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

fn default_socket_paths() -> (PathBuf, PathBuf) {
    let root = canvas_root();
    (root.join("ui.sock"), root.join("control.sock"))
}

fn canvas_root() -> PathBuf {
    if let Some(root) = std::env::var_os("CANVAS_RUNTIME_ROOT") {
        return PathBuf::from(root);
    }
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_default();
        home.join("Library/Application Support/Dock/canvas")
    }
    #[cfg(not(target_os = "macos"))]
    {
        std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp"))
            .join("dock/canvas")
    }
}

/// True when the Canvas producer and control sockets are both present and
/// owned by this user. A capability probe, not an authorization decision.
pub fn available(ui_socket: Option<&Path>, control_socket: Option<&Path>) -> bool {
    let (default_ui, default_control) = default_socket_paths();
    let ui = ui_socket.unwrap_or(&default_ui);
    let control = control_socket.unwrap_or(&default_control);
    socket_owned_by_uid(ui) && socket_owned_by_uid(control)
}

fn socket_owned_by_uid(path: &Path) -> bool {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    fs::symlink_metadata(path)
        .map(|metadata| {
            metadata.file_type().is_socket() && metadata.uid() == unsafe { libc::geteuid() }
        })
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::{UnixListener, UnixStream};

    fn fake_canvas(
        root: &Path,
    ) -> (
        std::thread::JoinHandle<Vec<Value>>,
        std::sync::Arc<Mutex<Option<UnixStream>>>,
    ) {
        let listener = UnixListener::bind(root.join("ui.sock")).unwrap();
        let peer = std::sync::Arc::new(Mutex::new(None));
        let peer_for_thread = peer.clone();
        let handle = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut writer = stream.try_clone().unwrap();
            let peer_stream = stream.try_clone().unwrap();
            let reader = BufReader::new(stream);
            let mut seen = Vec::new();
            let mut generation = 0_u64;
            for line in reader.lines() {
                let message: Value = serde_json::from_str(&line.unwrap()).unwrap();
                let kind = message.get("kind").and_then(Value::as_str).unwrap_or("");
                seen.push(message.clone());
                match kind {
                    "hello" => {
                        generation += 1;
                        writeln!(
                            writer,
                            "{}",
                            json!({"kind":"state","message":"ok","generation":generation})
                        )
                        .unwrap();
                        writer.flush().unwrap();
                        *peer_for_thread.lock().unwrap() = Some(peer_stream.try_clone().unwrap());
                    }
                    "present" => {
                        generation += 1;
                        writeln!(
                            writer,
                            "{}",
                            json!({"kind":"state","message":"ok","generation":generation})
                        )
                        .unwrap();
                        writeln!(writer, "{}", json!({"kind":"frame","now_ms":1,"dt_ms":16}))
                            .unwrap();
                        writer.flush().unwrap();
                    }
                    "close" => {
                        writeln!(
                            writer,
                            "{}",
                            json!({"kind":"state","message":"ok","generation":generation})
                        )
                        .unwrap();
                        writer.flush().unwrap();
                        break;
                    }
                    _ => {}
                }
            }
            seen
        });
        (handle, peer)
    }

    #[test]
    fn one_surface_round_trip_create_update_input_close() {
        let root = tempfile::tempdir().unwrap();
        let (server, peer) = fake_canvas(root.path());
        let surfaces = CanvasSurfaces::new(
            Some(root.path().join("ui.sock")),
            Some(root.path().join("control.sock")),
        );
        let created = surfaces.create("probe", "Probe", 320, 200).expect("create");
        assert_eq!(created.state, "running");
        assert_eq!(created.generation, 1);
        let updated = surfaces
            .update(
                "probe",
                json!({"kind":"rgba","width":1,"height":1,"pixels":[0,0,0,255]}),
            )
            .expect("update");
        assert_eq!(updated.generation, 2);
        assert_eq!(updated.frames, 1);
        {
            let mut guard = peer.lock().unwrap();
            let stream = guard.as_mut().unwrap();
            writeln!(
                stream,
                "{}",
                json!({"kind":"pointer","phase":"press","x":0.5,"y":0.5})
            )
            .unwrap();
        }
        std::thread::sleep(Duration::from_millis(80));
        let events = surfaces.events("probe", 500).expect("events");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["kind"], "pointer");
        let closed = surfaces.close("probe").expect("close");
        assert_eq!(closed.state, "closed");
        let seen = server.join().unwrap();
        assert_eq!(seen[0]["kind"], "hello");
        assert_eq!(seen[0]["surface_id"], "probe");
        assert_eq!(seen[1]["kind"], "present");
        assert_eq!(seen[1]["payload"]["kind"], "rgba");
        assert_eq!(seen.last().unwrap()["kind"], "close");
    }

    #[test]
    fn close_uses_canvas_control_before_the_producer_eof() {
        let root = tempfile::tempdir().unwrap();
        let order = std::sync::Arc::new(Mutex::new(Vec::<String>::new()));

        let control_listener = UnixListener::bind(root.path().join("control.sock")).unwrap();
        let control_order = order.clone();
        let control = std::thread::spawn(move || {
            let (stream, _) = control_listener.accept().unwrap();
            let mut writer = stream.try_clone().unwrap();
            let reader = BufReader::new(stream);
            for line in reader.lines() {
                let request: Value = serde_json::from_str(&line.unwrap()).unwrap();
                assert_eq!(request["command"]["command"], "close_surface");
                control_order.lock().unwrap().push("control".into());
                writeln!(
                    writer,
                    "{}",
                    json!({
                        "schema_version": 1,
                        "request_id": request["request_id"],
                        "revision": 2,
                        "outcome": {"status": "ok", "receipt": {"kind": "surface_closed", "surface_id": request["command"]["surface_id"]}}
                    })
                )
                .unwrap();
                writer.flush().unwrap();
                break;
            }
        });

        let ui_listener = UnixListener::bind(root.path().join("ui.sock")).unwrap();
        let ui_order = order.clone();
        let ui = std::thread::spawn(move || {
            let (stream, _) = ui_listener.accept().unwrap();
            let mut writer = stream.try_clone().unwrap();
            let reader = BufReader::new(stream);
            let mut generation = 0_u64;
            for line in reader.lines() {
                let message: Value = serde_json::from_str(&line.unwrap()).unwrap();
                match message["kind"].as_str() {
                    Some("hello") => {
                        generation += 1;
                        writeln!(
                            writer,
                            "{}",
                            json!({"kind":"state","message":"ok","generation":generation})
                        )
                        .unwrap();
                    }
                    Some("present") => {
                        generation += 1;
                        writeln!(
                            writer,
                            "{}",
                            json!({"kind":"state","message":"ok","generation":generation})
                        )
                        .unwrap();
                    }
                    Some("close") => {
                        ui_order.lock().unwrap().push("ui".into());
                        writeln!(
                            writer,
                            "{}",
                            json!({"kind":"state","message":"ok","generation":generation})
                        )
                        .unwrap();
                        writer.flush().unwrap();
                        break;
                    }
                    _ => {}
                }
                writer.flush().unwrap();
            }
        });

        let surfaces = CanvasSurfaces::new(
            Some(root.path().join("ui.sock")),
            Some(root.path().join("control.sock")),
        );
        surfaces.create("probe", "Probe", 320, 200).unwrap();
        surfaces
            .update(
                "probe",
                json!({"kind":"rgba","width":1,"height":1,"pixels":[0,0,0,255]}),
            )
            .unwrap();
        surfaces.close("probe").unwrap();
        ui.join().unwrap();
        control.join().unwrap();
        assert_eq!(
            *order.lock().unwrap(),
            vec!["control".to_string(), "ui".to_string()]
        );
    }

    #[test]
    fn duplicate_and_unknown_ids_are_named_failures() {
        let root = tempfile::tempdir().unwrap();
        let (server, _peer) = fake_canvas(root.path());
        let surfaces = CanvasSurfaces::new(
            Some(root.path().join("ui.sock")),
            Some(root.path().join("control.sock")),
        );
        surfaces.create("probe", "Probe", 10, 10).unwrap();
        assert!(
            surfaces
                .create("probe", "Probe", 10, 10)
                .unwrap_err()
                .to_string()
                .contains("already exists")
        );
        assert!(
            surfaces
                .events("missing", 0)
                .unwrap_err()
                .to_string()
                .contains("unknown canvas surface")
        );
        surfaces.close("probe").unwrap();
        server.join().unwrap();
    }

    #[test]
    fn control_requests_use_the_existing_canvas_envelope() {
        let root = tempfile::tempdir().unwrap();
        let listener = UnixListener::bind(root.path().join("control.sock")).unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut writer = stream.try_clone().unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["schema_version"], 1);
            assert_eq!(request["command"]["command"], "inspect");
            writeln!(
                writer,
                "{}",
                json!({
                    "schema_version": 1,
                    "request_id": request["request_id"],
                    "revision": 1,
                    "outcome": {
                        "status": "ok",
                        "receipt": {"kind": "snapshot", "snapshot": {"surfaces": []}}
                    }
                })
            )
            .unwrap();
        });
        let surfaces = CanvasSurfaces::new(
            Some(root.path().join("ui.sock")),
            Some(root.path().join("control.sock")),
        );
        let listed = surfaces.list().unwrap();
        assert_eq!(listed["surfaces"].as_array().unwrap().len(), 0);
        assert_eq!(listed["canvas"]["kind"], "snapshot");
        server.join().unwrap();
    }
}
