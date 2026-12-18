//! Native sidecars for the `soil:eda`, `soil:simulation` and `soil:dsp`
//! contracts. They are reached only through `loam:plugin/ipc` and never expose
//! ambient filesystem, process, socket or credential authority to a Spore.
//!
//! Every sidecar speaks the canonical Loam plugin IPC wire format:
//!   {"method": "...", "payload": ...} -> {"ok": true, "payload": {"status": ...}}
//! Transport-level errors use `ok:false`; provider-domain errors stay typed in
//! the payload so the wasm adapter can map them to the WIT error enum.

use std::{
    collections::BTreeMap,
    ffi::{CStr, CString},
    fs,
    io::{self, BufRead, BufReader, Write},
    net::{SocketAddr, TcpStream},
    path::{Component, Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::{Mutex, OnceLock},
    time::{SystemTime, UNIX_EPOCH},
};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

#[derive(Clone, Copy, Debug)]
pub enum Backend {
    Kelvin,
    PedalKernel,
    Simulation,
    Dsp,
}

#[derive(Debug)]
struct IpcError {
    code: &'static str,
    message: String,
}

impl IpcError {
    fn invalid(message: impl Into<String>) -> Self {
        Self { code: "invalid", message: message.into() }
    }
    fn io(message: impl Into<String>) -> Self {
        Self { code: "io", message: message.into() }
    }
}
#[derive(Debug)]
struct EdaError {
    code: &'static str,
    message: String,
}

impl EdaError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self { code, message: message.into() }
    }
    fn denied(message: impl Into<String>) -> Self { Self::new("denied", message) }
    fn approval(message: impl Into<String>) -> Self { Self::new("approval-required", message) }
    fn not_found(message: impl Into<String>) -> Self { Self::new("not-found", message) }
    fn invalid(message: impl Into<String>) -> Self { Self::new("invalid", message) }
    fn unavailable(message: impl Into<String>) -> Self { Self::new("unavailable", message) }
    fn unsupported(message: impl Into<String>) -> Self { Self::new("unsupported", message) }
    fn io(message: impl Into<String>) -> Self { Self::new("io", message) }
    fn solver(message: impl Into<String>) -> Self { Self::new("solver", message) }
}

pub fn serve(backend: Backend) -> Result<(), String> {
    let mut state = match backend {
        Backend::Kelvin => State::Kelvin(KelvinRuntime::from_env()?),
        Backend::PedalKernel => State::PedalKernel(PedalKernelRuntime::from_env()?),
        Backend::Simulation => State::Simulation(SimulationRuntime::new()?),
        Backend::Dsp => State::Dsp(DspRuntime::from_env()?),
    };
    let stdin = io::stdin();
    let mut stdout = io::stdout().lock();
    for line in stdin.lock().lines() {
        let line = line.map_err(|e| format!("read stdin: {e}"))?;
        if line.trim().is_empty() {
            continue;
        }
        let request: Value = match serde_json::from_str(&line) {
            Ok(value) => value,
            Err(error) => {
                let response = json!({"ok": false, "error": "invalid", "message": error.to_string()});
                writeln!(stdout, "{response}").map_err(|e| e.to_string())?;
                stdout.flush().map_err(|e| e.to_string())?;
                continue;
            }
        };
        let method = request.get("method").and_then(Value::as_str).unwrap_or_default();
        let payload = request.get("payload").cloned().unwrap_or(Value::Null);
        let response = match handle(&mut state, method, payload) {
            Ok(value) => json!({"ok": true, "payload": {"status": "ok", "value": value}}),
            Err(IpcError { code, message }) => {
                json!({"ok": false, "error": code, "message": message})
            }
        };
        writeln!(stdout, "{response}").map_err(|e| e.to_string())?;
        stdout.flush().map_err(|e| e.to_string())?;
    }
    Ok(())
}

enum State {
    Kelvin(KelvinRuntime),
    PedalKernel(PedalKernelRuntime),
    Simulation(SimulationRuntime),
    Dsp(DspRuntime),
}

fn handle(state: &mut State, method: &str, payload: Value) -> Result<Value, IpcError> {
    let result = match state {
        State::Kelvin(runtime) => runtime.handle(method, payload),
        State::PedalKernel(runtime) => runtime.handle(method, payload),
        State::Simulation(runtime) => runtime.handle(method, payload),
        State::Dsp(runtime) => runtime.handle(method, payload),
    };
    match result {
        Ok(value) => Ok(value),
        Err(error) => Ok(json!({
            "status": "error",
            "error": error.code,
            "message": error.message,
        })),
    }
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from)
}

fn now_ms() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0)
}

fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    format!("{digest:x}")
}

fn safe_relative(name: &str) -> Result<PathBuf, EdaError> {
    if name.trim().is_empty() {
        return Err(EdaError::invalid("artifact path must not be empty"));
    }
    let path = Path::new(name);
    if path.is_absolute() {
        return Err(EdaError::denied("absolute artifact paths are not allowed"));
    }
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            _ => return Err(EdaError::denied("artifact path escapes the granted root")),
        }
    }
    if out.as_os_str().is_empty() {
        return Err(EdaError::invalid("artifact path must name a file"));
    }
    Ok(out)
}

fn artifact_root(default: &Path) -> Result<PathBuf, EdaError> {
    let root = env_path("EDA_ARTIFACT_ROOT")
        .or_else(|| env_path("SIM_ARTIFACT_ROOT"))
        .unwrap_or_else(|| default.to_path_buf());
    let root = if root.is_absolute() { root } else { std::env::current_dir().map_err(|e| EdaError::io(e.to_string()))?.join(root) };
    fs::create_dir_all(&root).map_err(|e| EdaError::io(format!("create artifact root: {e}")))?;
    fs::canonicalize(&root).map_err(|e| EdaError::io(format!("canonicalize artifact root: {e}")))
}

fn write_artifact_in(root: &Path, name: &Path, media_type: &str, bytes: &[u8]) -> Result<Value, EdaError> {
    let abs = root.join(name);
    if let Some(parent) = abs.parent() {
        fs::create_dir_all(parent).map_err(|e| EdaError::io(format!("create artifact directory: {e}")))?;
    }
    fs::write(&abs, bytes).map_err(|e| EdaError::io(format!("write artifact {}: {e}", abs.display())))?;
    Ok(json!({
        "path": name.to_string_lossy().replace('\\', "/"),
        "media-type": media_type,
        "bytes": bytes.len() as u64,
        "sha256": sha256_hex(bytes),
    }))
}

fn artifact_bytes_at(root: &Path, name: &Path) -> Result<Value, EdaError> {
    let abs = root.join(name);
    let bytes = fs::read(&abs).map_err(|e| EdaError::io(format!("read artifact {}: {e}", abs.display())))?;
    let media = match abs.extension().and_then(|e| e.to_str()).unwrap_or("") {
        "json" => "application/json",
        "csv" => "text/csv",
        "png" => "image/png",
        "html" => "text/html",
        "txt" | "report" => "text/plain",
        "net" => "text/plain",
        _ => "application/octet-stream",
    };
    Ok(json!({
        "path": name.to_string_lossy().replace('\\', "/"),
        "media-type": media,
        "bytes": bytes.len() as u64,
        "sha256": sha256_hex(&bytes),
    }))
}

fn require_write_allowed(env_name: &str, what: &str) -> Result<(), EdaError> {
    if std::env::var(env_name).ok().as_deref() == Some("1") {
        Ok(())
    } else {
        Err(EdaError::approval(format!(
            "{what} requires host approval ({env_name}=1); refusing ambient write"
        )))
    }
}

// ---------------------------------------------------------------------------
// Kelvin adapter: MCP stdio for default tools, Kelvin CLI for typed reports.
// ---------------------------------------------------------------------------

struct McpChild {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    next_id: u64,
}

impl McpChild {
    fn spawn(project: &Path) -> Result<Self, EdaError> {
        let bin = std::env::var("KELVIN_BIN").unwrap_or_else(|_| "kelvin".into());
        let mut command = Command::new(&bin);
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit());
        if let Ok(port) = std::env::var("KELVIN_EDA_ATTACH_PORT") {
            command.args(["mcp", "--attach", port.trim()]);
        } else {
            command.arg("mcp");
            command.current_dir(project);
        }
        if let Ok(level) = std::env::var("KELVIN_EDA_LEVEL") {
            if !level.trim().is_empty() {
                command.args(["--level", level.trim()]);
            }
        }
        let mut child = command.spawn().map_err(|e| EdaError::unavailable(format!("spawn Kelvin MCP ({bin}): {e}")))?;
        let input = child.stdin.take().ok_or_else(|| EdaError::io("Kelvin MCP stdin unavailable"))?;
        let output = child.stdout.take().ok_or_else(|| EdaError::io("Kelvin MCP stdout unavailable"))?;
        let mut mcp = Self { child, input, output: BufReader::new(output), next_id: 1 };
        let init = mcp.rpc(json!({
            "jsonrpc": "2.0",
            "id": mcp.next_id,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "loam-kelvin-sidecar", "version": "0.1.0"}
            }
        }))?;
        if init.get("error").is_some() {
            return Err(EdaError::unavailable(format!("Kelvin MCP initialize failed: {init}")));
        }
        mcp.next_id += 1;
        mcp.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}}))?;
        Ok(mcp)
    }

    fn send(&mut self, value: Value) -> Result<(), EdaError> {
        let mut line = serde_json::to_vec(&value).map_err(|e| EdaError::io(e.to_string()))?;
        line.push(b'\n');
        self.input.write_all(&line).map_err(|e| EdaError::unavailable(format!("write Kelvin MCP: {e}")))?;
        self.input.flush().map_err(|e| EdaError::unavailable(format!("flush Kelvin MCP: {e}")))
    }

    fn read_reply(&mut self, id: u64) -> Result<Value, EdaError> {
        loop {
            let mut line = String::new();
            let read = self.output.read_line(&mut line).map_err(|e| EdaError::io(format!("read Kelvin MCP: {e}")))?;
            if read == 0 {
                return Err(EdaError::unavailable("Kelvin MCP exited"));
            }
            let value: Value = serde_json::from_str(line.trim()).map_err(|e| EdaError::io(format!("decode Kelvin MCP reply: {e}")))?;
            if value.get("id").and_then(Value::as_u64) == Some(id) {
                return Ok(value);
            }
        }
    }

    fn rpc(&mut self, mut request: Value) -> Result<Value, EdaError> {
        let id = self.next_id;
        request["id"] = json!(id);
        self.next_id += 1;
        self.send(request)?;
        self.read_reply(id)
    }

    fn call_tool(&mut self, name: &str, arguments: Value) -> Result<(Value, String, Option<String>), EdaError> {
        let reply = self.rpc(json!({
            "jsonrpc": "2.0",
            "method": "tools/call",
            "params": {"name": name, "arguments": arguments}
        }))?;
        if let Some(error) = reply.get("error") {
            return Err(EdaError::unavailable(format!("Kelvin MCP {name}: {error}")));
        }
        let result = reply.get("result").cloned().unwrap_or(Value::Null);
        let mut text = String::new();
        let mut image: Option<String> = None;
        if let Some(items) = result.get("content").and_then(Value::as_array) {
            for item in items {
                if item.get("type").and_then(Value::as_str) == Some("text") {
                    if let Some(part) = item.get("text").and_then(Value::as_str) {
                        if !text.is_empty() {
                            text.push('\n');
                        }
                        text.push_str(part);
                    }
                } else if item.get("type").and_then(Value::as_str) == Some("image") {
                    image = item.get("data").and_then(Value::as_str).map(str::to_string);
                }
            }
        }
        if result.get("isError").and_then(Value::as_bool) == Some(true) {
            return Err(map_kelvin_error(&text));
        }
        Ok((result, text, image))
    }
}

impl Drop for McpChild {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn map_kelvin_error(text: &str) -> EdaError {
    let lower = text.to_ascii_lowercase();
    if lower.contains("review") || lower.contains("approval") || lower.contains("proposal") || lower.contains("cancelled by the client") {
        EdaError::approval(text.trim().to_string())
    } else if lower.contains("unknown tool") || lower.contains("unknown command") {
        EdaError::unsupported(text.trim().to_string())
    } else if lower.contains("no project") || lower.contains("not found") || lower.contains("no such") || lower.contains("does not exist") {
        EdaError::not_found(text.trim().to_string())
    } else if lower.contains("invalid") || lower.contains("parse") || lower.contains("usage:") {
        EdaError::invalid(text.trim().to_string())
    } else if lower.contains("over") && lower.contains("limit") {
        EdaError::new("over-budget", text.trim().to_string())
    } else {
        EdaError::unavailable(text.trim().to_string())
    }
}

struct KelvinRuntime {
    project: Option<PathBuf>,
    project_id: Option<String>,
    mcp: Option<McpChild>,
}

impl KelvinRuntime {
    fn from_env() -> Result<Self, String> {
        let project = env_path("KELVIN_EDA_PROJECT");
        let project = match project {
            Some(path) => {
                let path = fs::canonicalize(&path).map_err(|e| format!("KELVIN_EDA_PROJECT {}: {e}", path.display()))?;
                Some(path)
            }
            None => None,
        };
        let project_id = std::env::var("KELVIN_EDA_PROJECT_ID").ok().filter(|v| !v.trim().is_empty());
        Ok(Self { project, project_id, mcp: None })
    }

    fn project(&self) -> Result<(PathBuf, String), EdaError> {
        let project = self.project.clone().ok_or_else(|| EdaError::denied("no Kelvin project path granted"))?;
        let id = self.project_id.clone().unwrap_or_else(|| {
            project.file_stem().and_then(|s| s.to_str()).unwrap_or("project").to_string()
        });
        Ok((project, id))
    }

    fn check_project_grant(&self, requested: &str) -> Result<(), EdaError> {
        let (project, id) = self.project()?;
        let requested = requested.trim();
        if requested.is_empty() || requested == "." || requested == id
            || requested == project.to_string_lossy()
            || requested == project.file_name().and_then(|s| s.to_str()).unwrap_or_default()
        {
            return Ok(());
        }
        let candidate = if Path::new(requested).is_absolute() { PathBuf::from(requested) } else { project.parent().unwrap_or(&project).join(requested) };
        if fs::canonicalize(candidate).ok().as_deref() == Some(project.as_path()) {
            Ok(())
        } else {
            Err(EdaError::denied(format!("project {requested:?} is outside the granted project path")))
        }
    }

    fn mcp(&mut self, project: &Path) -> Result<&mut McpChild, EdaError> {
        if self.mcp.is_none() {
            self.mcp = Some(McpChild::spawn(project)?);
        }
        Ok(self.mcp.as_mut().expect("mcp child initialized"))
    }

    fn artifact_root(&self, project: &Path) -> Result<PathBuf, EdaError> {
        let default = project.join(".soil-artifacts");
        artifact_root(&default)
    }

    fn kelvin_paths(&self, requested: Option<&str>, default_name: &str) -> Result<(PathBuf, String, String), EdaError> {
        let (project, _) = self.project()?;
        let root = self.artifact_root(&project)?;
        let name = requested.filter(|v| !v.trim().is_empty()).map(str::to_string)
            .unwrap_or_else(|| default_name.to_string());
        let rel = safe_relative(&name)?;
        let abs = root.join(&rel);
        if let Some(parent) = abs.parent() {
            fs::create_dir_all(parent).map_err(|e| EdaError::io(format!("create artifact directory: {e}")))?;
        }
        let project_rel = if let Ok(stripped) = abs.strip_prefix(&project) {
            stripped.to_string_lossy().replace('\\', "/")
        } else {
            let temp_rel = Path::new(".soil-artifacts").join(&rel);
            let temp_abs = project.join(&temp_rel);
            if let Some(parent) = temp_abs.parent() {
                fs::create_dir_all(parent).map_err(|e| EdaError::io(format!("create temp directory: {e}")))?;
            }
            temp_rel.to_string_lossy().replace('\\', "/")
        };
        Ok((abs, project_rel, rel.to_string_lossy().replace('\\', "/")))
    }

    fn finish_kelvin_artifact(&self, abs_root_path: &Path, project_rel: &str) -> Result<(), EdaError> {
        let (project, _) = self.project()?;
        let temp_abs = project.join(project_rel);
        if temp_abs != abs_root_path {
            if let Some(parent) = abs_root_path.parent() {
                fs::create_dir_all(parent).map_err(|e| EdaError::io(format!("create artifact directory: {e}")))?;
            }
            fs::copy(&temp_abs, abs_root_path).map_err(|e| EdaError::io(format!("copy Kelvin artifact: {e}")))?;
            let _ = fs::remove_file(&temp_abs);
        }
        Ok(())
    }

    fn cli(&self, args: &[String], cwd: &Path) -> Result<(std::process::ExitStatus, String, String), EdaError> {
        let bin = std::env::var("KELVIN_BIN").unwrap_or_else(|_| "kelvin".into());
        let output = Command::new(&bin).args(args).current_dir(cwd).output()
            .map_err(|e| EdaError::unavailable(format!("run Kelvin CLI ({bin}): {e}")))?;
        Ok((output.status, String::from_utf8_lossy(&output.stdout).into_owned(), String::from_utf8_lossy(&output.stderr).into_owned()))
    }

    fn handle(&mut self, method: &str, payload: Value) -> Result<Value, EdaError> {
        match method {
            "state" => self.state(),
            "open" => self.open(&payload),
            "search" => self.search(&payload),
            "execute" => self.execute(&payload),
            "render" => self.render(&payload),
            "check" => self.check(&payload),
            "bom" => self.bom(&payload),
            "autoroute" => self.autoroute(&payload),
            _ => Err(EdaError::unsupported(format!("unknown Kelvin method {method}"))),
        }
    }

    fn state(&mut self) -> Result<Value, EdaError> {
        let project = self.project.as_ref().map(|p| p.to_string_lossy().into_owned());
        Ok(json!({
            "ready": self.project.is_some(),
            "provider": "kelvin",
            "project": project,
            "write-enabled": std::env::var("KELVIN_EDA_ALLOW_WRITE").ok().as_deref() == Some("1"),
        }))
    }

    fn open(&mut self, payload: &Value) -> Result<Value, EdaError> {
        let requested = payload.get("project").and_then(Value::as_str).unwrap_or(".");
        self.check_project_grant(requested)?;
        let (project, id) = self.project()?;
        let (_, text, _) = self.mcp(&project)?.call_tool("open", json!({"path": "."}))?;
        let mut revision = None;
        let mut board_file = None;
        let mut schematic_file = None;
        let mut drc = None;
        let mut erc = None;
        let mut in_board = false;
        let mut in_schematic = false;
        for line in text.lines() {
            let trimmed = line.trim();
            if let Some(value) = line.strip_prefix("revision:") {
                revision = Some(value.trim().to_string());
            } else if trimmed == "board:" {
                in_board = true;
                in_schematic = false;
            } else if trimmed == "schematic:" {
                in_board = false;
                in_schematic = true;
            } else if line.starts_with("  ") && in_board {
                if let Some(value) = line.strip_prefix("  file:") {
                    board_file = Some(value.trim().to_string());
                } else if let Some(value) = line.strip_prefix("  drc:") {
                    drc = Some(value.trim().to_string());
                }
            } else if line.starts_with("  ") && in_schematic {
                if let Some(value) = line.strip_prefix("  erc:") {
                    erc = Some(value.trim().to_string());
                } else if let Some(value) = line.strip_prefix("  file:") {
                    schematic_file = Some(value.trim().to_string());
                }
            }
        }
        if board_file.is_none() {
            board_file = find_project_file(&project, "kicad_pcb");
        }
        if schematic_file.is_none() {
            schematic_file = find_project_file(&project, "kicad_sch");
        }
        Ok(json!({
            "id": id,
            "revision": revision,
            "summary": text,
            "board-file": board_file,
            "schematic-file": schematic_file,
            "drc": drc,
            "erc": erc,
        }))
    }

    fn search(&mut self, payload: &Value) -> Result<Value, EdaError> {
        let (project, _) = self.project()?;
        let args = json!({
            "query": payload.get("query").and_then(Value::as_str).unwrap_or_default(),
            "detail": payload.get("detail").and_then(Value::as_bool).unwrap_or(false),
            "from": payload.get("from").and_then(Value::as_u64).unwrap_or(0),
            "limit": payload.get("limit").and_then(Value::as_u64).unwrap_or(5),
        });
        let (_, text, _) = self.mcp(&project)?.call_tool("search", args)?;
        let next_from = text.lines().find_map(|line| {
            line.trim().strip_prefix("next_from:").and_then(|v| v.trim().parse::<u32>().ok())
        });
        Ok(json!({"text": text, "next-from": next_from}))
    }

    fn execute(&mut self, payload: &Value) -> Result<Value, EdaError> {
        let (project, _) = self.project()?;
        let save = payload.get("save").and_then(Value::as_bool).unwrap_or(false);
        if save {
            require_write_allowed("KELVIN_EDA_ALLOW_WRITE", "Kelvin persisted execute")?;
        }
        let mut args = json!({
            "code": payload.get("code").and_then(Value::as_str).unwrap_or_default(),
            "save": save,
        });
        if let Some(why) = payload.get("why").and_then(Value::as_str) {
            args["why"] = json!(why);
        }
        if let Some(verify) = payload.get("verify").and_then(Value::as_str) {
            args["verify"] = json!(verify);
        }
        if let Some(accept) = payload.get("accept").cloned() {
            args["accept"] = accept;
        }
        if let Some(key) = payload.get("key").and_then(Value::as_str) {
            args["key"] = json!(key);
        }
        let (_, text, _) = self.mcp(&project)?.call_tool("do", args)?;
        let revision = text.lines().find_map(|line| line.strip_prefix("revision:").map(|v| v.trim().to_string()));
        let look_failed = text.lines().find_map(|line| line.strip_prefix("look_failed:").map(|v| v.trim().to_string()));
        let dropped = text.to_ascii_lowercase().contains("dropped unsaved");
        let saved_files = text
            .lines()
            .filter_map(|line| line.trim().strip_prefix("path:").map(|v| v.trim().trim_matches('"').to_string()))
            .collect::<Vec<_>>();
        Ok(json!({
            "text": text,
            "revision": revision,
            "persisted": save,
            "saved-files": saved_files,
            "dropped-unsaved-edits": dropped,
            "look-failed": look_failed,
        }))
    }

    fn render(&mut self, payload: &Value) -> Result<Value, EdaError> {
        let (project, _) = self.project()?;
        let save_requested = payload.get("save").and_then(Value::as_str);
        let default_name = format!("render-{}.png", now_ms());
        let (abs, project_rel, rel) = self.kelvin_paths(save_requested, &default_name)?;
        let view = payload.get("view").and_then(Value::as_str).unwrap_or("board");
        let view = if view == "three-d" { "3d" } else { view };
        let mut args = json!({
            "view": view,
            "save": project_rel,
            "overwrite": payload.get("overwrite").and_then(Value::as_bool).unwrap_or(false),
        });
        if let Some(size) = payload.get("size").and_then(Value::as_u64) {
            args["size"] = json!(size);
        }
        if let Some(side) = payload.get("side").and_then(Value::as_str) {
            args["side"] = json!(side);
        }
        if let Some(focus) = payload.get("focus").and_then(Value::as_str) {
            args["focus"] = json!(focus);
        }
        if let Some(layers) = payload.get("layers") {
            args["layers"] = layers.clone();
        }
        if let Some(annotate) = payload.get("annotate") {
            args["annotate"] = annotate.clone();
        }
        let (_, text, image) = self.mcp(&project)?.call_tool("render", args)?;
        if !project.join(&project_rel).exists() {
            if let Some(data) = image.as_deref() {
                // Kelvin normally honors save; this fallback only runs if a
                // future provider returns inline PNG despite a save path.
                let bytes = base64_decode(data).ok_or_else(|| EdaError::io("Kelvin returned undecodable image"))?;
                let temp = project.join(&project_rel);
                if let Some(parent) = temp.parent() { fs::create_dir_all(parent).map_err(|e| EdaError::io(e.to_string()))?; }
                fs::write(&temp, bytes).map_err(|e| EdaError::io(e.to_string()))?;
            }
        }
        self.finish_kelvin_artifact(&abs, &project_rel)?;
        let artifact = artifact_bytes_at(&self.artifact_root(&project)?, Path::new(&rel))?;
        let look_failed = text.lines().find_map(|line| line.strip_prefix("look_failed:").map(|v| v.trim().to_string()));
        Ok(json!({"text": text, "artifact": artifact, "look-failed": look_failed}))
    }

    fn check(&mut self, payload: &Value) -> Result<Value, EdaError> {
        let (project, id) = self.project()?;
        let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("drc");
        let format = payload.get("format").and_then(Value::as_str).unwrap_or("json");
        let ext = if format == "json" { "json" } else { "rpt" };
        let default_name = format!("{id}-{kind}.{ext}");
        let requested = payload.get("report-name").and_then(Value::as_str).unwrap_or(&default_name);
        let (abs, project_rel, rel) = self.kelvin_paths(Some(requested), &default_name)?;
        let mut args: Vec<String> = Vec::new();
        let input = if kind == "erc" {
            args.extend(["sch".into(), "erc".into()]);
            let schematic = find_project_file(&project, "kicad_sch")
                .ok_or_else(|| EdaError::not_found("no .kicad_sch in granted project"))?;
            project.join(schematic).to_string_lossy().into_owned()
        } else {
            args.extend(["pcb".into(), "drc".into()]);
            if payload.get("refill-zones").and_then(Value::as_bool).unwrap_or(false) {
                args.push("--refill-zones".into());
            }
            let board = find_project_file(&project, "kicad_pcb")
                .ok_or_else(|| EdaError::not_found("no .kicad_pcb in granted project"))?;
            project.join(board).to_string_lossy().into_owned()
        };
        args.extend(["--format".into(), format.into(), "-o".into(), project_rel.clone()]);
        if !payload.get("include-warnings").and_then(Value::as_bool).unwrap_or(true) {
            args.push("--severity-error".into());
        }
        args.push(input);
        let (status, stdout, stderr) = self.cli(&args, &project)?;
        if !status.success() && !(kind == "drc" && status.code() == Some(5)) {
            return Err(EdaError::unavailable(format!("Kelvin {kind} failed ({}): {} {}", status, stdout, stderr)));
        }
        self.finish_kelvin_artifact(&abs, &project_rel)?;
        let artifact = artifact_bytes_at(&self.artifact_root(&project)?, Path::new(&rel))?;
        let data = fs::read(&abs).map_err(|e| EdaError::io(format!("read report: {e}")))?;
        let text = String::from_utf8_lossy(&data);
        let (violations, errors, warnings, unconnected) = if format == "json" {
            match serde_json::from_str::<Value>(&text) {
                Ok(value) => {
                    let items = value.get("violations").and_then(Value::as_array).cloned().unwrap_or_default();
                    let mut errors = 0u32;
                    let mut warnings = 0u32;
                    for item in &items {
                        match item.get("severity").and_then(Value::as_str).unwrap_or("warning") {
                            "error" => errors += 1,
                            _ => warnings += 1,
                        }
                    }
                    let unconnected = value.get("unconnected_items").and_then(Value::as_array).map(|a| a.len() as u32).unwrap_or(0);
                    let violations = items.len() as u32;
                    (violations, errors, warnings, unconnected)
                }
                Err(_) => parse_report_counts(&text),
            }
        } else {
            parse_report_counts(&text)
        };
        Ok(json!({
            "kind": kind,
            "violations": violations,
            "errors": errors,
            "warnings": warnings,
            "unconnected": unconnected,
            "passed": errors == 0 && unconnected == 0,
            "artifact": artifact,
        }))
    }

    fn bom(&mut self, payload: &Value) -> Result<Value, EdaError> {
        let (project, id) = self.project()?;
        let schematic = find_project_file(&project, "kicad_sch")
            .ok_or_else(|| EdaError::not_found("no .kicad_sch in granted project"))?;
        let default_name = format!("{id}-bom.csv");
        let (abs, project_rel, rel) = self.kelvin_paths(None, &default_name)?;
        let mut args: Vec<String> = vec!["sch".into(), "export".into(), "bom".into(), "-o".into(), project_rel.clone()];
        if let Some(fmt) = payload.get("format-preset").and_then(Value::as_str) { args.extend(["--format-preset".into(), fmt.into()]); }
        if let Some(fields) = payload.get("fields").and_then(Value::as_str) { args.extend(["--fields".into(), fields.into()]); }
        if let Some(variant) = payload.get("variant-name").and_then(Value::as_str) { args.extend(["--variant".into(), variant.into()]); }
        args.push(project.join(schematic).to_string_lossy().into_owned());
        let (status, stdout, stderr) = self.cli(&args, &project)?;
        if !status.success() {
            return Err(EdaError::invalid(format!("Kelvin BOM failed ({}): {} {}", status, stdout, stderr)));
        }
        self.finish_kelvin_artifact(&abs, &project_rel)?;
        let artifact = artifact_bytes_at(&self.artifact_root(&project)?, Path::new(&rel))?;
        let text = fs::read_to_string(&abs).map_err(|e| EdaError::io(e.to_string()))?;
        let lines = text.lines().filter(|l| !l.trim().is_empty() && !l.starts_with("Refs")).count() as u32;
        Ok(json!({"artifact": artifact, "lines": lines, "summary": stdout.trim()}))
    }

    fn autoroute(&mut self, payload: &Value) -> Result<Value, EdaError> {
        let (project, _) = self.project()?;
        let dry_run = payload.get("dry-run").and_then(Value::as_bool).unwrap_or(true);
        if !dry_run {
            require_write_allowed("KELVIN_EDA_ALLOW_WRITE", "Kelvin persisted autoroute")?;
        }
        let board = find_project_file(&project, "kicad_pcb")
            .ok_or_else(|| EdaError::not_found("no .kicad_pcb in granted project"))?;
        let default_name = format!("autoroute-{}.json", now_ms());
        let (abs, _, rel) = self.kelvin_paths(None, &default_name)?;
        let mut args: Vec<String> = vec!["pcb".into(), "autoroute".into(), project.join(board).to_string_lossy().into_owned()];
        if let Some(nets) = payload.get("nets").and_then(Value::as_array) {
            for net in nets {
                if let Some(net) = net.as_str() { args.extend(["--net".into(), net.into()]); }
            }
        }
        if let Some(max) = payload.get("max-seconds").and_then(Value::as_u64) { args.extend(["--max-seconds".into(), max.to_string()]); }
        if dry_run { args.push("--dry-run".into()); }
        if payload.get("require-complete").and_then(Value::as_bool).unwrap_or(false) { args.push("--require-complete".into()); }
        args.push("--json".into());
        let (status, stdout, stderr) = self.cli(&args, &project)?;
        if !status.success() {
            let message = format!("Kelvin autoroute failed ({}): {} {}", status, stdout, stderr);
            return Err(if stderr.to_ascii_lowercase().contains("drc") || stderr.to_ascii_lowercase().contains("check") { EdaError::new("conflict", message) } else { EdaError::invalid(message) });
        }
        let root = self.artifact_root(&project)?;
        fs::create_dir_all(abs.parent().unwrap_or(&root)).map_err(|e| EdaError::io(e.to_string()))?;
        fs::write(&abs, stdout.as_bytes()).map_err(|e| EdaError::io(e.to_string()))?;
        let artifact = artifact_bytes_at(&root, Path::new(&rel))?;
        let complete = serde_json::from_str::<Value>(&stdout).ok()
            .and_then(|v| v.get("complete").and_then(Value::as_bool).or_else(|| v.get("open").and_then(Value::as_array).map(|a| a.is_empty())))
            .unwrap_or(dry_run);
        Ok(json!({"text": stdout, "artifact": artifact, "complete": complete, "persisted": !dry_run}))
    }
}

fn find_project_file(project: &Path, ext: &str) -> Option<String> {
    let entries = fs::read_dir(project).ok()?;
    let mut names = entries.flatten()
        .filter_map(|e| e.file_name().to_str().map(str::to_string))
        .filter(|name| name.ends_with(&format!(".{ext}")))
        .collect::<Vec<_>>();
    names.sort();
    names.into_iter().next()
}

fn parse_report_counts(text: &str) -> (u32, u32, u32, u32) {
    let mut violations = 0u32;
    let mut unconnected = 0u32;
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("Found ") {
            let mut parts = rest.split_whitespace();
            if let (Some(num), Some(word)) = (parts.next(), parts.next()) {
                if let Ok(n) = num.parse::<u32>() {
                    if word == "violations" { violations = n; }
                    if word == "unconnected" { unconnected = n; }
                }
            }
        }
    }
    (violations, 0, violations, unconnected)
}

fn base64_decode(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf = 0u32;
    let mut bits = 0u8;
    for byte in input.bytes() {
        if byte == b'=' || byte.is_ascii_whitespace() { continue; }
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        buf = (buf << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// PedalKernel compiler adapter.
// ---------------------------------------------------------------------------

struct PedalKernelRuntime {
    source_root: PathBuf,
}

impl PedalKernelRuntime {
    fn from_env() -> Result<Self, String> {
        let root = env_path("PEDALKERNEL_SOURCE_ROOT").unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        let root = fs::canonicalize(&root).unwrap_or(root);
        Ok(Self { source_root: root })
    }

    fn bin() -> String {
        std::env::var("PEDALKERNEL_BIN").unwrap_or_else(|_| "pedalkernel".into())
    }

    fn handle(&mut self, method: &str, payload: Value) -> Result<Value, EdaError> {
        match method {
            "state" => self.state(),
            "compile" => self.compile(&payload),
            _ => Err(EdaError::unsupported(format!("unknown PedalKernel method {method}"))),
        }
    }

    fn state(&mut self) -> Result<Value, EdaError> {
        let bin = Self::bin();
        let probe = Command::new(&bin).arg("--help").output();
        let (ready, version) = match probe {
            Ok(output) if output.status.success() => {
                let text = String::from_utf8_lossy(&output.stdout);
                let first = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("pedalkernel").trim().to_string();
                (true, first)
            }
            _ => (false, "unavailable".into()),
        };
        Ok(json!({"ready": ready, "provider": "pedalkernel", "project": self.source_root.to_string_lossy(), "write-enabled": true, "version": version}))
    }

    fn compile(&mut self, payload: &Value) -> Result<Value, EdaError> {
        let bin = Self::bin();
        let source_name = payload.get("source").and_then(Value::as_str).unwrap_or_default();
        let rel = safe_relative(source_name)?;
        let candidate = self.source_root.join(&rel);
        let canonical = fs::canonicalize(&candidate).map_err(|e| EdaError::not_found(format!("source {}: {e}", candidate.display())))?;
        if !canonical.starts_with(&self.source_root) {
            return Err(EdaError::denied("source path escapes the granted source root"));
        }
        let ext = canonical.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
        let inferred = if ext == "board" { "board" } else { "pedal" };
        let format = payload.get("format").and_then(Value::as_str).unwrap_or(inferred);
        if !matches!(format, "pedal" | "board") {
            return Err(EdaError::unsupported(format!("unsupported PedalKernel source format {format}")));
        }
        if let Some(knobs) = payload.get("knobs").and_then(Value::as_array) {
            if !knobs.is_empty() {
                return Err(EdaError::unsupported("knobs are not supported by PedalKernel export subcommands"));
            }
        }
        let outputs = payload.get("outputs").and_then(Value::as_array)
            .map(|items| items.iter().filter_map(Value::as_str).map(str::to_string).collect::<Vec<_>>())
            .filter(|items| !items.is_empty())
            .unwrap_or_else(|| vec!["kicad-netlist".into(), "bom-csv".into()]);
        let text = fs::read_to_string(&canonical).map_err(|e| EdaError::io(format!("read source: {e}")))?;
        let name = text.lines().find_map(|line| {
            let rest = line.trim().strip_prefix("pedal ")?.trim();
            let rest = rest.strip_prefix('"')?;
            rest.split('"').next().map(str::to_string)
        }).unwrap_or_else(|| canonical.file_stem().and_then(|s| s.to_str()).unwrap_or("circuit").to_string());
        let root = artifact_root(&self.source_root.join(".soil-artifacts"))?;
        let stem = canonical.file_stem().and_then(|s| s.to_str()).unwrap_or("circuit");
        let mut artifacts = Vec::new();
        let mut diagnostics: Vec<String> = Vec::new();
        for output in outputs {
            let (args, artifact_name, media) = match output.as_str() {
                "kicad-netlist" => (vec!["export-kicad".to_string(), canonical.to_string_lossy().into_owned()], format!("{stem}.net"), "text/plain"),
                "bom-csv" => (vec!["export-bom".to_string(), canonical.to_string_lossy().into_owned(), "--format".into(), "csv".into()], format!("{stem}-bom.csv"), "text/csv"),
                "bom-table" => (vec!["export-bom".to_string(), canonical.to_string_lossy().into_owned(), "--format".into(), "table".into()], format!("{stem}-bom.txt"), "text/plain"),
                other => return Err(EdaError::unsupported(format!("unknown PedalKernel export {other}"))),
            };
            let out = Command::new(&bin).args(&args).output()
                .map_err(|e| EdaError::unavailable(format!("run {bin}: {e}")))?;
            if !out.status.success() {
                return Err(EdaError::invalid(format!("PedalKernel {output} failed ({}): {}", out.status, String::from_utf8_lossy(&out.stderr))));
            }
            for line in String::from_utf8_lossy(&out.stderr).lines() {
                let line = line.trim();
                if !line.is_empty() { diagnostics.push(line.to_string()); }
            }
            let rel_path = safe_relative(&artifact_name)?;
            artifacts.push(write_artifact_in(&root, &rel_path, media, &out.stdout)?);
        }
        Ok(json!({"name": name, "format": format, "artifacts": artifacts, "diagnostics": diagnostics}))
    }
}

// ---------------------------------------------------------------------------
// PedalKernel Studio real-time DSP host control adapter (JSON lines TCP).
// ---------------------------------------------------------------------------

struct DspRuntime {
    endpoint: SocketAddr,
}

impl DspRuntime {
    fn from_env() -> Result<Self, String> {
        let raw = std::env::var("PEDALKERNEL_DSP_ENDPOINT").unwrap_or_else(|_| "127.0.0.1:9473".into());
        let endpoint: SocketAddr = raw.parse().map_err(|e| format!("PEDALKERNEL_DSP_ENDPOINT {raw}: {e}"))?;
        if !endpoint.ip().is_loopback() {
            return Err("PedalKernel DSP endpoint must be loopback".into());
        }
        Ok(Self { endpoint })
    }

    fn request(&self, request_id: &str, mut command: Value) -> Result<Value, EdaError> {
        let object = command.as_object_mut().ok_or_else(|| EdaError::invalid("command must be an object"))?;
        object.insert("request_id".into(), json!(request_id));
        let mut stream = TcpStream::connect(self.endpoint)
            .map_err(|e| EdaError::unavailable(format!("connect PedalKernel DSP host {}: {e}", self.endpoint)))?;
        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(30)));
        let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(10)));
        let mut bytes = serde_json::to_vec(&command).map_err(|e| EdaError::io(e.to_string()))?;
        bytes.push(b'\n');
        stream.write_all(&bytes).map_err(|e| EdaError::io(format!("write DSP control: {e}")))?;
        stream.flush().map_err(|e| EdaError::io(format!("flush DSP control: {e}")))?;
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).map_err(|e| EdaError::io(format!("read DSP control: {e}")))?;
        if line.trim().is_empty() {
            return Err(EdaError::unavailable("DSP host closed control connection"));
        }
        let response: Value = serde_json::from_str(line.trim()).map_err(|e| EdaError::io(format!("decode DSP response: {e}")))?;
        if response.get("result").and_then(Value::as_str) == Some("error") {
            let message = response.get("message").and_then(Value::as_str).unwrap_or("DSP host error").to_string();
            let lower = message.to_ascii_lowercase();
            let code = if lower.contains("no plugin") || lower.contains("not active") || lower.contains("not found") { "not-found" }
                else if lower.contains("already") || lower.contains("active") { "conflict" }
                else if lower.contains("unsupported") { "unsupported" }
                else if lower.contains("invalid") || lower.contains("requires") || lower.contains("must") { "invalid" }
                else { "unavailable" };
            return Err(EdaError::new(code, message));
        }
        Ok(response)
    }

    fn handle(&mut self, method: &str, payload: Value) -> Result<Value, EdaError> {
        let request_id = format!("loam-{}-{}", std::process::id(), now_ms());
        let command = match method {
            "discover" => json!({"command": "discover"}),
            "status" => json!({"command": "status"}),
            "configure" => json!({
                "command": "configure",
                "protocol": 1,
                "session": {
                    "id": payload.get("id").cloned().unwrap_or(json!("")),
                    "sample_rate_hz": payload.get("sample-rate-hz").cloned().unwrap_or(json!(48000)),
                    "block_frames": payload.get("block-frames").cloned().unwrap_or(json!(512)),
                    "input_channels": payload.get("input-channels").cloned().unwrap_or(json!(2)),
                    "output_channels": payload.get("output-channels").cloned().unwrap_or(json!(2)),
                }
            }),
            "load-installed" => json!({
                "command": "load_installed_vst3",
                "instance": payload.get("instance").cloned().unwrap_or(Value::Null),
                "class_id": payload.get("class-id").cloned().unwrap_or(Value::Null),
            }),
            "parameters" => json!({"command": "get_parameters", "instance": payload.get("instance").cloned().unwrap_or(Value::Null)}),
            "set-parameter" => json!({
                "command": "set_parameter",
                "instance": payload.get("instance").cloned().unwrap_or(Value::Null),
                "parameter_id": payload.get("parameter-id").cloned().unwrap_or(json!(0)),
                "normalized": payload.get("normalized").cloned().unwrap_or(json!(0.0)),
                "sample_offset": payload.get("sample-offset").cloned().unwrap_or(json!(0)),
            }),
            "set-bypass" => json!({"command": "set_bypass", "instance": payload.get("instance").cloned().unwrap_or(Value::Null), "bypassed": payload.get("bypassed").cloned().unwrap_or(json!(false))}),
            "set-output-gain" => json!({"command": "set_output_gain", "instance": payload.get("instance").cloned().unwrap_or(Value::Null), "gain": payload.get("gain").cloned().unwrap_or(json!(1.0))}),
            "set-output-mute" => json!({"command": "set_output_mute", "instance": payload.get("instance").cloned().unwrap_or(Value::Null), "muted": payload.get("muted").cloned().unwrap_or(json!(false))}),
            "open-editor" => json!({"command": "open_editor", "instance": payload.get("instance").cloned().unwrap_or(Value::Null)}),
            "close-editor" => json!({"command": "close_editor", "instance": payload.get("instance").cloned().unwrap_or(Value::Null)}),
            "unload" => json!({"command": "unload", "instance": payload.get("instance").cloned().unwrap_or(Value::Null)}),
            "stop" => json!({"command": "stop"}),
            _ => return Err(EdaError::unsupported(format!("unknown DSP method {method}"))),
        };
        let result = self.request(&request_id, command)?;
        Ok(map_dsp_result(method, &result))
    }
}

fn map_dsp_result(method: &str, result: &Value) -> Value {
    let kind = result.get("result").and_then(Value::as_str).unwrap_or("ok");
    match (method, kind) {
        ("status", "status") | ("status", _) => json!({
            "configured": result.get("configured").and_then(Value::as_bool).unwrap_or(false),
            "instance": result.get("instance").cloned().unwrap_or(Value::Null),
            "output-gain": result.get("output_gain").and_then(Value::as_f64).unwrap_or(0.0),
            "output-muted": result.get("output_muted").and_then(Value::as_bool).unwrap_or(false),
        }),
        ("discover", "plugins") => {
            let plugins = result.get("plugins").and_then(Value::as_array).cloned().unwrap_or_default();
            Value::Array(plugins.into_iter().map(|p| json!({
                "name": p.get("name").cloned().unwrap_or(Value::Null),
                "vendor": p.get("vendor").cloned().unwrap_or(Value::Null),
                "version": p.get("version").cloned().unwrap_or(Value::Null),
                "category": p.get("category").cloned().unwrap_or(Value::Null),
                "class-id": p.get("class_id").cloned().unwrap_or(Value::Null),
                "audio-inputs": p.get("audio_inputs").cloned().unwrap_or(json!(0)),
                "audio-outputs": p.get("audio_outputs").cloned().unwrap_or(json!(0)),
                "has-midi-input": p.get("has_midi_input").cloned().unwrap_or(json!(false)),
                "has-midi-output": p.get("has_midi_output").cloned().unwrap_or(json!(false)),
                "has-gui": p.get("has_gui").cloned().unwrap_or(json!(false)),
            })).collect())
        }
        ("parameters", _) => {
            let params = result.get("parameters").and_then(Value::as_array).cloned().unwrap_or_default();
            Value::Array(params.into_iter().map(|p| json!({
                "id": p.get("id").cloned().unwrap_or(json!(0)),
                "name": p.get("name").cloned().unwrap_or(Value::Null),
                "normalized": p.get("normalized").cloned().unwrap_or(json!(0.0)),
                "default-normalized": p.get("default_normalized").cloned().unwrap_or(json!(0.0)),
                "unit": p.get("unit").cloned().unwrap_or(json!("")),
                "step-count": p.get("step_count").cloned().unwrap_or(json!(0)),
                "can-automate": p.get("can_automate").cloned().unwrap_or(json!(false)),
                "read-only": p.get("read_only").cloned().unwrap_or(json!(false)),
                "bypass": p.get("bypass").cloned().unwrap_or(json!(false)),
            })).collect())
        }
        ("open-editor", _) | ("close-editor", _) => json!({
            "instance": result.get("instance").cloned().unwrap_or(Value::Null),
            "open": result.get("open").cloned().unwrap_or(json!(false)),
            "width": result.get("width").cloned().unwrap_or(json!(0)),
            "height": result.get("height").cloned().unwrap_or(json!(0)),
        }),
        _ => Value::Null,
    }
}

// ---------------------------------------------------------------------------
// Shared libngspice simulation service.
// ---------------------------------------------------------------------------

static NG_LOG: OnceLock<Mutex<Vec<String>>> = OnceLock::new();

fn ng_log() -> &'static Mutex<Vec<String>> {
    NG_LOG.get_or_init(|| Mutex::new(Vec::new()))
}

fn push_ng_log(message: &str) {
    if let Ok(mut log) = ng_log().lock() {
        for line in message.lines() {
            let line = line.trim();
            if !line.is_empty() && log.len() < 4096 {
                log.push(line.to_string());
            }
        }
    }
}

extern "C" fn ng_send_char(message: *mut std::os::raw::c_char, _ident: std::os::raw::c_int, _user: *mut std::os::raw::c_void) -> std::os::raw::c_int {
    if !message.is_null() {
        if let Ok(text) = unsafe { CStr::from_ptr(message) }.to_str() {
            push_ng_log(text);
        }
    }
    0
}
extern "C" fn ng_send_stat(_message: *mut std::os::raw::c_char, _ident: std::os::raw::c_int, _user: *mut std::os::raw::c_void) -> std::os::raw::c_int { 0 }
extern "C" fn ng_controlled_exit(_status: std::os::raw::c_int, _immediate: bool, _quit: bool, _ident: std::os::raw::c_int, _user: *mut std::os::raw::c_void) -> std::os::raw::c_int { 0 }
extern "C" fn ng_send_data(_data: *mut std::os::raw::c_void, _ident: std::os::raw::c_int, _user: *mut std::os::raw::c_void) -> std::os::raw::c_int { 0 }
extern "C" fn ng_send_init_data(_data: *mut std::os::raw::c_void, _ident: std::os::raw::c_int, _user: *mut std::os::raw::c_void) -> std::os::raw::c_int { 0 }
extern "C" fn ng_bg_running(_running: bool, _ident: std::os::raw::c_int, _user: *mut std::os::raw::c_void) -> std::os::raw::c_int { 0 }

#[repr(C)]
#[derive(Clone, Copy)]
struct NgComplex {
    cx_real: f64,
    cx_imag: f64,
}

#[repr(C)]
struct NgVectorInfo {
    v_name: *mut std::os::raw::c_char,
    v_type: std::os::raw::c_int,
    v_flags: std::os::raw::c_short,
    v_realdata: *mut f64,
    v_compdata: *mut NgComplex,
    v_length: std::os::raw::c_int,
}

type NgInit = unsafe extern "C" fn(
    extern "C" fn(*mut std::os::raw::c_char, std::os::raw::c_int, *mut std::os::raw::c_void) -> std::os::raw::c_int,
    extern "C" fn(*mut std::os::raw::c_char, std::os::raw::c_int, *mut std::os::raw::c_void) -> std::os::raw::c_int,
    extern "C" fn(std::os::raw::c_int, bool, bool, std::os::raw::c_int, *mut std::os::raw::c_void) -> std::os::raw::c_int,
    extern "C" fn(*mut std::os::raw::c_void, std::os::raw::c_int, *mut std::os::raw::c_void) -> std::os::raw::c_int,
    extern "C" fn(*mut std::os::raw::c_void, std::os::raw::c_int, *mut std::os::raw::c_void) -> std::os::raw::c_int,
    extern "C" fn(bool, std::os::raw::c_int, *mut std::os::raw::c_void) -> std::os::raw::c_int,
    *mut std::os::raw::c_void,
) -> std::os::raw::c_int;

struct SimulationRuntime {
    library: libloading::Library,
    ng_init: NgInit,
    ng_circ: unsafe extern "C" fn(*mut *mut std::os::raw::c_char) -> std::os::raw::c_int,
    ng_command: unsafe extern "C" fn(*mut std::os::raw::c_char) -> std::os::raw::c_int,
    ng_cur_plot: unsafe extern "C" fn() -> *mut std::os::raw::c_char,
    ng_all_plots: unsafe extern "C" fn() -> *mut *mut std::os::raw::c_char,
    ng_all_vecs: unsafe extern "C" fn(*mut std::os::raw::c_char) -> *mut *mut std::os::raw::c_char,
    ng_vec_info: unsafe extern "C" fn(*mut std::os::raw::c_char) -> *mut NgVectorInfo,
    lib_path: String,
    runs: BTreeMap<String, RunData>,
}

#[derive(Clone)]
struct SignalData {
    name: String,
    plot: String,
    scale: Option<String>,
    scale_values: Vec<f64>,
    real: Vec<f64>,
    imag: Vec<f64>,
    complex: bool,
    unit: Option<String>,
    scale_unit: Option<String>,
    artifact_path: String,
}

struct RunData {
    analysis: Value,
    signals: Vec<SignalData>,
    diagnostics: String,
    converged: bool,
}

impl SimulationRuntime {
    fn new() -> Result<Self, String> {
        let lib_path = std::env::var("NGSPICE_LIBRARY").ok().or_else(|| {
            [
                "/tmp/ngspice-pkg/usr/lib/x86_64-linux-gnu/libngspice.so.0.0.14",
                "/usr/lib/x86_64-linux-gnu/libngspice.so.0",
                "/usr/lib/x86_64-linux-gnu/libngspice.so",
                "/usr/lib/libngspice.so.0",
                "/usr/lib/libngspice.so",
                "/usr/local/lib/libngspice.so",
            ].iter().find(|p| Path::new(p).exists()).map(|p| p.to_string())
        }).ok_or_else(|| "libngspice shared library not found; set NGSPICE_LIBRARY".to_string())?;
        let library = unsafe { libloading::Library::new(&lib_path) }.map_err(|e| format!("load {lib_path}: {e}"))?;
        let ng_init = unsafe { *library.get::<NgInit>(b"ngSpice_Init\0").map_err(|e| format!("ngSpice_Init: {e}"))? };
        let ng_circ = unsafe { *library.get::<unsafe extern "C" fn(*mut *mut std::os::raw::c_char) -> std::os::raw::c_int>(b"ngSpice_Circ\0").map_err(|e| format!("ngSpice_Circ: {e}"))? };
        let ng_command = unsafe { *library.get::<unsafe extern "C" fn(*mut std::os::raw::c_char) -> std::os::raw::c_int>(b"ngSpice_Command\0").map_err(|e| format!("ngSpice_Command: {e}"))? };
        let ng_cur_plot = unsafe { *library.get::<unsafe extern "C" fn() -> *mut std::os::raw::c_char>(b"ngSpice_CurPlot\0").map_err(|e| format!("ngSpice_CurPlot: {e}"))? };
        let ng_all_plots = unsafe { *library.get::<unsafe extern "C" fn() -> *mut *mut std::os::raw::c_char>(b"ngSpice_AllPlots\0").map_err(|e| format!("ngSpice_AllPlots: {e}"))? };
        let ng_all_vecs = unsafe { *library.get::<unsafe extern "C" fn(*mut std::os::raw::c_char) -> *mut *mut std::os::raw::c_char>(b"ngSpice_AllVecs\0").map_err(|e| format!("ngSpice_AllVecs: {e}"))? };
        let ng_vec_info = unsafe { *library.get::<unsafe extern "C" fn(*mut std::os::raw::c_char) -> *mut NgVectorInfo>(b"ngGet_Vec_Info\0").map_err(|e| format!("ngGet_Vec_Info: {e}"))? };
        let status = unsafe { ng_init(ng_send_char, ng_send_stat, ng_controlled_exit, ng_send_data, ng_send_init_data, ng_bg_running, std::ptr::null_mut()) };
        if status != 0 {
            return Err(format!("ngSpice_Init returned {status}"));
        }
        Ok(Self { library, ng_init, ng_circ, ng_command, ng_cur_plot, ng_all_plots, ng_all_vecs, ng_vec_info, lib_path, runs: BTreeMap::new() })
    }

    fn handle(&mut self, method: &str, payload: Value) -> Result<Value, EdaError> {
        match method {
            "state" => self.state(),
            "run" => self.run(&payload),
            "signals" => self.signals(&payload),
            "measure" => self.measure(&payload),
            "read-signal" => self.read_signal(&payload),
            _ => Err(EdaError::unsupported(format!("unknown simulation method {method}"))),
        }
    }

    fn state(&mut self) -> Result<Value, EdaError> {
        let version = std::env::var("NGSPICE_VERSION").unwrap_or_else(|_| "sharedspice-45.x".into());
        Ok(json!({"ready": true, "backend": "libngspice", "version": version}))
    }

    fn run(&mut self, payload: &Value) -> Result<Value, EdaError> {
        let netlist = payload.get("netlist").and_then(Value::as_str).unwrap_or_default();
        if netlist.trim().is_empty() {
            return Err(EdaError::invalid("netlist is required"));
        }
        if netlist.len() > 2 * 1024 * 1024 {
            return Err(EdaError::new("over-budget", "netlist exceeds 2 MiB host budget"));
        }
        let analysis = payload.get("analysis").cloned().unwrap_or_else(|| json!({"kind": "op"}));
        let kind = analysis.get("kind").and_then(Value::as_str).unwrap_or("op");
        let effective = ensure_analysis_line(netlist, &analysis, kind);
        if let Ok(mut log) = ng_log().lock() { log.clear(); }
        let _ = self.command("destroy all");
        let _ = self.command("remcirc");
        let mut c_lines = Vec::new();
        for line in effective.lines() {
            let line = line.trim_end();
            if line.trim().is_empty() { continue; }
            c_lines.push(CString::new(line).map_err(|_| EdaError::invalid("netlist contains NUL byte"))?);
        }
        if c_lines.is_empty() {
            return Err(EdaError::invalid("netlist is empty"));
        }
        let mut pointers: Vec<*mut std::os::raw::c_char> = c_lines.iter_mut().map(|line| line.as_ptr() as *mut _).collect();
        pointers.push(std::ptr::null_mut());
        let rc = unsafe { (self.ng_circ)(pointers.as_mut_ptr()) };
        if rc != 0 {
            return Err(EdaError::solver(format!("ngSpice_Circ returned {rc}: {}", self.log_text())));
        }
        let rc = self.command("run");
        let diagnostics = self.log_text();
        let converged = rc == 0 && !diagnostics.to_ascii_lowercase().contains("doanalyses:") && !diagnostics.contains("simulation(s) aborted");
        if !converged && rc != 0 {
            return Err(EdaError::solver(format!("ngspice run failed ({rc}): {diagnostics}")));
        }
        let root = artifact_root(&std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")).join(".soil-artifacts"))?;
        let run_id = format!("run-{}-{}", now_ms(), (self.runs.len() + 1));
        let base_name = payload.get("artifact-name").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| run_id.clone());
        let base_rel = safe_relative(&base_name)?;
        let mut signals = Vec::new();
        let plots = self.plot_names();
        for plot in &plots {
            if plot == "const" { continue; }
            let vecs = self.vec_names(plot);
            let scale_name = choose_scale(plot, &vecs);
            let scale_values = scale_name.as_deref().map(|name| self.read_values(plot, name).map(|v| v.0).unwrap_or_default()).unwrap_or_default();
            for name in &vecs {
                if Some(name) == scale_name.as_ref() { continue; }
                if name.starts_with("const-") { continue; }
                let (real, imag, complex) = self.read_values(plot, name)?;
                if real.is_empty() && imag.is_empty() { continue; }
                let safe_signal = sanitize_name(name);
                let artifact_rel = base_rel.join(format!("{}-{}.json", sanitize_name(plot), safe_signal));
                let artifact_bytes = serde_json::to_vec(&json!({
                    "signal": name,
                    "plot": plot,
                    "scale": scale_name,
                    "scale_values": scale_values,
                    "complex": complex,
                    "real": real,
                    "imag": imag,
                })).map_err(|e| EdaError::io(e.to_string()))?;
                let artifact = write_artifact_in(&root, &artifact_rel, "application/json", &artifact_bytes)?;
                let unit = signal_unit(name);
                let scale_unit = scale_name.as_deref().and_then(scale_unit);
                signals.push(SignalData {
                    name: name.clone(),
                    plot: plot.clone(),
                    scale: scale_name.clone(),
                    scale_values: scale_values.clone(),
                    real,
                    imag,
                    complex,
                    unit,
                    scale_unit,
                    artifact_path: artifact["path"].as_str().unwrap_or_default().to_string(),
                });
            }
        }
        if signals.is_empty() {
            return Err(EdaError::solver(format!("ngspice produced no vectors: {diagnostics}")));
        }
        let measurement_specs = payload.get("measurements").cloned().unwrap_or_else(|| json!([]));
        let measurements = self.evaluate_measurements(&signals, &measurement_specs);
        let signal_values: Vec<Value> = signals.iter().map(|s| signal_descriptor(&root, s)).collect::<Result<_, _>>()?;
        let netlist_sha = sha256_hex(netlist.as_bytes());
        let title = payload.get("title").and_then(Value::as_str).unwrap_or("untitled");
        let title = if title.trim().is_empty() { "untitled" } else { title.trim() };
        let meta_rel = base_rel.join("run.json");
        let meta_bytes = serde_json::to_vec(&json!({
            "id": run_id,
            "title": title,
            "netlist_sha256": netlist_sha,
            "analysis": analysis,
            "signals": signal_values,
            "measurements": measurements,
            "diagnostics": diagnostics,
            "converged": converged,
        })).map_err(|e| EdaError::io(e.to_string()))?;
        let _meta = write_artifact_in(&root, &meta_rel, "application/json", &meta_bytes)?;
        let id = run_id.clone();
        self.runs.insert(id.clone(), RunData {
            analysis: analysis.clone(),
            signals,
            diagnostics: diagnostics.clone(),
            converged,
        });
        Ok(json!({
            "id": id,
            "netlist-sha256": netlist_sha,
            "analysis": analysis,
            "measurements": measurements,
            "signals": signal_values,
            "diagnostics": diagnostics,
            "converged": converged,
        }))
    }

    fn signals(&mut self, payload: &Value) -> Result<Value, EdaError> {
        let id = payload.get("run-id").and_then(Value::as_str).unwrap_or_default();
        let run = self.runs.get(id).ok_or_else(|| EdaError::not_found("simulation run not found"))?;
        let root = artifact_root(&std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")).join(".soil-artifacts"))?;
        let mut out = Vec::new();
        for signal in &run.signals {
            out.push(signal_descriptor(&root, signal)?);
        }
        Ok(Value::Array(out))
    }

    fn measure(&mut self, payload: &Value) -> Result<Value, EdaError> {
        let id = payload.get("run-id").and_then(Value::as_str).unwrap_or_default();
        let run = self.runs.get(id).ok_or_else(|| EdaError::not_found("simulation run not found"))?;
        let specs = payload.get("measurements").cloned().unwrap_or_else(|| json!([]));
        Ok(Value::Array(self.evaluate_measurements(&run.signals, &specs)))
    }

    fn read_signal(&mut self, payload: &Value) -> Result<Value, EdaError> {
        let id = payload.get("run-id").and_then(Value::as_str).unwrap_or_default();
        let run = self.runs.get(id).ok_or_else(|| EdaError::not_found("simulation run not found"))?;
        let requested = payload.get("signal").and_then(Value::as_str).unwrap_or_default();
        let signal = find_signal(&run.signals, requested).ok_or_else(|| EdaError::not_found(format!("signal {requested:?} not found")))?;
        let offset = payload.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
        let limit = payload.get("limit").and_then(Value::as_u64).unwrap_or(256).min(4096) as usize;
        if offset > signal.real.len() && offset > signal.imag.len() {
            return Err(EdaError::new("over-budget", "offset past end of signal"));
        }
        let end = offset.saturating_add(limit).min(signal.real.len().max(signal.imag.len()));
        let real = if offset < signal.real.len() { signal.real[offset..end.min(signal.real.len())].to_vec() } else { Vec::new() };
        let imag = if signal.complex && offset < signal.imag.len() { signal.imag[offset..end.min(signal.imag.len())].to_vec() } else { Vec::new() };
        let scale = if offset < signal.scale_values.len() { signal.scale_values[offset..end.min(signal.scale_values.len())].to_vec() } else { Vec::new() };
        Ok(json!({
            "signal": signal.name,
            "offset": offset,
            "total": if signal.complex { signal.imag.len() } else { signal.real.len() },
            "complex": signal.complex,
            "scale": scale,
            "real": real,
            "imag": imag,
        }))
    }

    fn evaluate_measurements(&self, signals: &[SignalData], specs: &Value) -> Vec<Value> {
        let specs = specs.as_array().cloned().unwrap_or_default();
        specs.iter().map(|spec| {
            let signal_name = spec.get("signal").and_then(Value::as_str).unwrap_or_default();
            let kind = spec.get("kind").and_then(Value::as_str).unwrap_or("value");
            let x = spec.get("x").and_then(Value::as_f64);
            let Some(signal) = find_signal(signals, signal_name) else {
                return json!({"signal": signal_name, "kind": kind, "value": null, "unit": null, "x": x, "valid": false});
            };
            let result = measure_signal(signal, kind, x);
            let (value, unit) = match result {
                Some(v) => (json!(v), unit_for_measure(signal, kind)),
                None => (Value::Null, Value::Null),
            };
            json!({"signal": signal.name, "kind": kind, "value": value, "unit": unit, "x": x, "valid": !value.is_null()})
        }).collect()
    }

    fn command(&self, command: &str) -> i32 {
        if let Ok(command) = CString::new(command) {
            unsafe { (self.ng_command)(command.as_ptr() as *mut _) }
        } else {
            -1
        }
    }

    fn log_text(&self) -> String {
        ng_log().lock().map(|log| log.join("\n")).unwrap_or_default()
    }

    fn plot_names(&self) -> Vec<String> {
        let mut out = Vec::new();
        unsafe {
            let plots = (self.ng_all_plots)();
            if plots.is_null() { return out; }
            let mut index = 0isize;
            loop {
                let ptr = *plots.offset(index);
                if ptr.is_null() { break; }
                if let Ok(name) = CStr::from_ptr(ptr).to_str() { out.push(name.to_string()); }
                index += 1;
                if index > 1024 { break; }
            }
        }
        if out.is_empty() {
            let current = unsafe { (self.ng_cur_plot)() };
            if !current.is_null() {
                if let Ok(name) = unsafe { CStr::from_ptr(current) }.to_str() { out.push(name.to_string()); }
            }
        }
        out
    }

    fn vec_names(&self, plot: &str) -> Vec<String> {
        let mut out = Vec::new();
        let Ok(plot_c) = CString::new(plot) else { return out; };
        unsafe {
            let vecs = (self.ng_all_vecs)(plot_c.as_ptr() as *mut _);
            if vecs.is_null() { return out; }
            let mut index = 0isize;
            loop {
                let ptr = *vecs.offset(index);
                if ptr.is_null() { break; }
                if let Ok(name) = CStr::from_ptr(ptr).to_str() { out.push(name.to_string()); }
                index += 1;
                if index > 65536 { break; }
            }
        }
        out
    }

    fn read_values(&self, plot: &str, name: &str) -> Result<(Vec<f64>, Vec<f64>, bool), EdaError> {
        let full = if name.starts_with(&format!("{plot}.")) { name.to_string() } else { format!("{plot}.{name}") };
        let c_name = CString::new(full.as_str()).map_err(|_| EdaError::invalid("vector name contains NUL"))?;
        unsafe {
            let info = (self.ng_vec_info)(c_name.as_ptr() as *mut _);
            if info.is_null() {
                return Err(EdaError::not_found(format!("vector {full} not found")));
            }
            let info = &*info;
            let len = info.v_length.max(0) as usize;
            let complex = info.v_type == 3 || (!info.v_compdata.is_null() && info.v_realdata.is_null());
            if complex && !info.v_compdata.is_null() {
                let slice = std::slice::from_raw_parts(info.v_compdata, len);
                Ok((slice.iter().map(|c| c.cx_real).collect(), slice.iter().map(|c| c.cx_imag).collect(), true))
            } else if !info.v_realdata.is_null() {
                let slice = std::slice::from_raw_parts(info.v_realdata, len);
                Ok((slice.to_vec(), Vec::new(), false))
            } else {
                Ok((Vec::new(), Vec::new(), complex))
            }
        }
    }
}

impl Drop for SimulationRuntime {
    fn drop(&mut self) {
        let _ = &self.library;
        let _ = self.ng_init;
    }
}

fn ensure_analysis_line(netlist: &str, analysis: &Value, kind: &str) -> String {
    let has_analysis = netlist.lines().any(|line| {
        let line = line.trim_start().to_ascii_lowercase();
        line.starts_with(".op") || line.starts_with(".ac") || line.starts_with(".dc") || line.starts_with(".tran")
    });
    if has_analysis {
        return netlist.to_string();
    }
    let line = match kind {
        "ac" => {
            let sweep = analysis.get("sweep").and_then(Value::as_str).unwrap_or("dec");
            let points = analysis.get("points").and_then(Value::as_u64).unwrap_or(10);
            let start = analysis.get("start").and_then(Value::as_f64).unwrap_or(10.0);
            let stop = analysis.get("stop").and_then(Value::as_f64).unwrap_or(100_000.0);
            format!(".ac {sweep} {points} {start} {stop}")
        }
        "dc" => {
            let source = analysis.get("source").and_then(Value::as_str).unwrap_or("V1");
            let start = analysis.get("start").and_then(Value::as_f64).unwrap_or(0.0);
            let stop = analysis.get("stop").and_then(Value::as_f64).unwrap_or(5.0);
            let step = analysis.get("step").and_then(Value::as_f64).unwrap_or(0.1);
            format!(".dc {source} {start} {stop} {step}")
        }
        "transient" => {
            let step = analysis.get("step").and_then(Value::as_f64).unwrap_or(1e-6);
            let stop = analysis.get("stop").and_then(Value::as_f64).unwrap_or(1e-3);
            format!(".tran {step} {stop}")
        }
        _ => ".op".to_string(),
    };
    let mut out = String::new();
    for line in netlist.lines() {
        if line.trim().eq_ignore_ascii_case(".end") {
            out.push_str(&line);
            out.push('\n');
            out.push_str(&line);
            out.push('\n');
            return out;
        }
        out.push_str(line);
        out.push('\n');
    }
    out.push_str(&line);
    out.push('\n');
    out.push_str(".end\n");
    out
}

fn choose_scale(plot: &str, vec_names: &[String]) -> Option<String> {
    let lower = plot.to_ascii_lowercase();
    if !lower.starts_with("ac") && !lower.starts_with("tran") && !lower.starts_with("dc") {
        return None;
    }
    let preferred: &[&str] = if lower.starts_with("ac") {
        &["frequency", "freq"]
    } else {
        &["time", "sweep"]
    };
    for wanted in preferred {
        if let Some(name) = vec_names.iter().find(|name| name.eq_ignore_ascii_case(wanted)) {
            return Some(name.clone());
        }
    }
    vec_names.first().cloned()
}

fn scale_unit(name: &str) -> Option<String> {
    match name.to_ascii_lowercase().as_str() {
        "frequency" | "freq" => Some("Hz".into()),
        "time" => Some("s".into()),
        _ => None,
    }
}

fn signal_unit(name: &str) -> Option<String> {
    let lower = name.to_ascii_lowercase();
    if lower.starts_with("i(") || lower.contains("#branch") {
        Some("A".into())
    } else if lower.starts_with("v(") || !lower.contains('#') {
        Some("V".into())
    } else {
        None
    }
}

fn sanitize_name(name: &str) -> String {
    name.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') { c } else { '_' }).collect()
}

fn signal_descriptor(root: &Path, signal: &SignalData) -> Result<Value, EdaError> {
    let artifact = artifact_bytes_at(root, Path::new(&signal.artifact_path))?;
    Ok(json!({
        "name": signal.name,
        "plot": signal.plot,
        "scale": signal.scale,
        "scale-unit": signal.scale_unit,
        "unit": signal.unit,
        "samples": if signal.complex { signal.imag.len() } else { signal.real.len() },
        "complex": signal.complex,
        "artifact": artifact,
    }))
}

fn find_signal<'a>(signals: &'a [SignalData], requested: &str) -> Option<&'a SignalData> {
    let req = requested.trim();
    let lower = req.to_ascii_lowercase();
    let alias = lower.strip_prefix("v(").and_then(|v| v.strip_suffix(')')).unwrap_or(&lower).to_string();
    signals.iter().find(|s| s.name == req)
        .or_else(|| signals.iter().find(|s| s.name.eq_ignore_ascii_case(req)))
        .or_else(|| signals.iter().find(|s| {
            let n = s.name.to_ascii_lowercase();
            n == lower || n == alias || format!("v({n})") == lower
        }))
}

fn measure_signal(signal: &SignalData, kind: &str, x: Option<f64>) -> Option<f64> {
    let values: Vec<f64> = if signal.complex {
        signal.real.iter().zip(signal.imag.iter()).map(|(r, i)| (r * r + i * i).sqrt()).collect()
    } else {
        signal.real.clone()
    };
    if values.is_empty() { return None; }
    match kind {
        "value" => {
            if let Some(x) = x { interpolate(&signal.scale_values, &values, x) } else { values.first().copied() }
        }
        "magnitude" => {
            if let Some(x) = x { interpolate(&signal.scale_values, &values, x) } else { values.first().copied() }
        }
        "phase" => {
            if !signal.complex { return None; }
            let index = if let Some(x) = x { nearest_index(&signal.scale_values, x)? } else { 0 };
            Some(signal.imag.get(index).copied().unwrap_or(0.0).atan2(signal.real.get(index).copied().unwrap_or(0.0)).to_degrees())
        }
        "max" => values.iter().cloned().reduce(f64::max),
        "min" => values.iter().cloned().reduce(f64::min),
        "mean" => Some(values.iter().sum::<f64>() / values.len() as f64),
        "rms" => Some((values.iter().map(|v| v * v).sum::<f64>() / values.len() as f64).sqrt()),
        "at-x" => interpolate(&signal.scale_values, &values, x?),
        _ => None,
    }
}

fn nearest_index(scale: &[f64], x: f64) -> Option<usize> {
    if scale.is_empty() { return None; }
    let mut best = 0usize;
    let mut distance = f64::INFINITY;
    for (index, value) in scale.iter().enumerate() {
        let d = (value - x).abs();
        if d < distance { distance = d; best = index; }
    }
    Some(best)
}

fn interpolate(scale: &[f64], values: &[f64], x: f64) -> Option<f64> {
    if scale.is_empty() || values.is_empty() { return Some(values.first().copied().unwrap_or(x * 0.0)); }
    for window in scale.windows(2).enumerate() {
        let (i, pair) = window;
        if (x >= pair[0] && x <= pair[1]) || (x <= pair[0] && x >= pair[1]) {
            let a = values.get(i)?;
            let b = values.get(i + 1)?;
            let span = pair[1] - pair[0];
            if span.abs() < f64::EPSILON { return Some(*a); }
            let t = (x - pair[0]) / span;
            return Some(a + (b - a) * t);
        }
    }
    nearest_index(scale, x).and_then(|i| values.get(i).copied())
}

fn unit_for_measure(signal: &SignalData, kind: &str) -> Value {
    match kind {
        "phase" => json!("deg"),
        _ => match &signal.unit {
            Some(unit) => json!(unit),
            None => Value::Null,
        },
    }
}
