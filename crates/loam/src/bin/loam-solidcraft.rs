//! Native SolidCraft adapter for the private VFS.
//!
//! This is deliberately a small host-side command, not a new CAD engine and not
//! a private file passthrough. It materializes one VFS design into a private
//! temporary directory, drives the documented SolidCraft MCP interface, performs
//! one semantic parameter edit, saves and reopens/export the result, then writes
//! the new design and a receipt back to the VFS with a content-id precondition.
//!
//! It never sends a shell command to SolidCraft, never accepts an arbitrary path
//! for the app, and never mutates the VFS until the save/export/reopen checks pass.
use std::{
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use fungos_vfs::{ContentId, Expect, NodeRole, Vfs};
use serde_json::{Value, json};

const DEFAULT_CLI: &str = "/Applications/SolidCraft.app/Contents/MacOS/solidcraft-cli";
const DESIGN_PREFIX: &str = "designs/";
const RECEIPT_PREFIX: &str = "solidcraft/receipts";
const EVENT_PREFIX: &str = "solidcraft/events";

#[derive(Debug)]
struct Args {
    vfs_root: PathBuf,
    cas: Option<PathBuf>,
    artifact: String,
    request_id: String,
    param: String,
    expression: String,
    expected_content_id: Option<String>,
    expected_revision: Option<u64>,
    connect: Option<String>,
    live: bool,
    token: Option<String>,
    cli: PathBuf,
}

impl Args {
    fn parse(raw: &[String]) -> Result<Self> {
        let mut vfs_root = std::env::var_os("FUNGOS_VFS_ROOT")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .unwrap_or_default()
                    .join(".local/share/fungos/vfs")
            });
        let mut cas = None;
        let mut artifact = None;
        let mut request_id = None;
        let mut param = None;
        let mut expression = None;
        let mut expected_content_id = None;
        let mut expected_revision = None;
        let mut connect = None;
        let mut live = false;
        let mut token = std::env::var("SOLIDCRAFT_CONTROL_TOKEN").ok();
        let mut cli = std::env::var_os("SOLIDCRAFT_CLI")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(DEFAULT_CLI));
        let mut index = 0;
        while index < raw.len() {
            let flag = raw[index].as_str();
            let mut value = || -> Result<String> {
                index += 1;
                raw.get(index)
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("{flag} needs a value"))
            };
            match flag {
                "--vfs-root" => vfs_root = PathBuf::from(value()?),
                "--cas" => cas = Some(PathBuf::from(value()?)),
                "--artifact" => artifact = Some(value()?),
                "--request-id" => request_id = Some(value()?),
                "--param" => param = Some(value()?),
                "--expression" => expression = Some(value()?),
                "--expected-content-id" => expected_content_id = Some(value()?),
                "--expected-revision" => {
                    expected_revision = Some(value()?.parse().context("--expected-revision")?)
                }
                "--connect" => connect = Some(value()?),
                "--token" => token = Some(value()?),
                "--solidcraft-cli" => cli = PathBuf::from(value()?),
                "--live" => live = true,
                "--help" | "-h" => {
                    print!("{USAGE}");
                    std::process::exit(0);
                }
                other => bail!("unknown option {other}"),
            }
            index += 1;
        }
        let artifact = artifact.context("--artifact is required")?;
        if !artifact.starts_with(DESIGN_PREFIX)
            || artifact.contains("..")
            || artifact.contains('\\')
        {
            bail!("artifact must be a VFS path under {DESIGN_PREFIX} without .. or backslash");
        }
        let request_id = request_id.context("--request-id is required")?;
        if request_id.is_empty()
            || !request_id
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
        {
            bail!("request id must contain only letters, digits, dot, underscore or hyphen");
        }
        Ok(Self {
            vfs_root,
            cas,
            artifact,
            request_id,
            param: param.context("--param is required")?,
            expression: expression.context("--expression is required")?,
            expected_content_id,
            expected_revision,
            connect,
            live,
            token,
            cli,
        })
    }
}

const USAGE: &str = "\
loam-solidcraft — one semantic CAD edit on a private VFS design
  --vfs-root DIR           fungOS VFS workspace (default $FUNGOS_VFS_ROOT or ~/.local/share/fungos/vfs)
  --cas DIR                private content store for the VFS (optional)
  --artifact PATH          designs/... .sc artifact to edit
  --request-id ID          idempotency key; a completed receipt is reused
  --param NAME             one parameter to change
  --expression EXPR        new expression/value, e.g. \"70 mm\"
  --expected-content-id ID require this current VFS content id
  --expected-revision N   require this SolidCraft design revision before editing
  --connect HOST:PORT     bridge to a running app instead of a headless session
  --live                  let MCP auto-discover a running app; headless if none
  --token TOKEN           control token (prefer SOLIDCRAFT_CONTROL_TOKEN)
  --solidcraft-cli PATH   app CLI (default /Applications/SolidCraft.app/...)
";

struct Mcp {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    next: u64,
}

impl Mcp {
    fn start(args: &Args, workdir: &Path) -> Result<Self> {
        let mut command = Command::new(&args.cli);
        command
            .arg("mcp")
            .arg("--structured")
            .arg("--allow-path")
            .arg(workdir);
        if let Some(connect) = &args.connect {
            command.arg("--connect").arg(connect);
            if let Some(token) = &args.token {
                command.arg("--token").arg(token);
            }
        } else if !args.live {
            command.arg("--headless");
        }
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        let mut child = command.spawn().context("start solidcraft MCP")?;
        let input = child.stdin.take().context("solidcraft stdin")?;
        let output = child.stdout.take().context("solidcraft stdout")?;
        let mut mcp = Self {
            child,
            input,
            output: BufReader::new(output),
            next: 0,
        };
        mcp.initialize()?;
        Ok(mcp)
    }

    fn initialize(&mut self) -> Result<()> {
        let value = self.request(
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "loam-solidcraft", "version": "0.1.0"}
            }),
        )?;
        if value.get("result").is_none() {
            bail!("SolidCraft MCP initialize failed: {value}");
        }
        self.send_raw(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))?;
        Ok(())
    }

    fn send_raw(&mut self, value: &Value) -> Result<()> {
        serde_json::to_writer(&mut self.input, value)?;
        self.input.write_all(b"\n")?;
        self.input.flush()?;
        Ok(())
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        self.next += 1;
        let id = self.next;
        self.send_raw(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))?;
        loop {
            let mut line = String::new();
            if self.output.read_line(&mut line)? == 0 {
                bail!("SolidCraft MCP closed before replying");
            }
            let value: Value = serde_json::from_str(&line).context("SolidCraft MCP JSON")?;
            if value.get("id").and_then(Value::as_u64) == Some(id) {
                if let Some(error) = value.get("error") {
                    bail!("SolidCraft MCP error: {error}");
                }
                return Ok(value);
            }
        }
    }

    fn tool(&mut self, name: &str, arguments: Value) -> Result<Value> {
        let reply = self.request("tools/call", json!({"name": name, "arguments": arguments}))?;
        let result = reply.get("result").cloned().unwrap_or(Value::Null);
        if result.get("isError").and_then(Value::as_bool) == Some(true) {
            bail!("SolidCraft tool {name} failed: {result}");
        }
        if let Some(data) = result
            .get("structuredContent")
            .and_then(|v| v.get("result"))
        {
            return Ok(data.clone());
        }
        let text = result
            .get("content")
            .and_then(Value::as_array)
            .and_then(|items| items.first())
            .and_then(|item| item.get("text"))
            .and_then(Value::as_str)
            .context("SolidCraft tool reply has no result")?;
        serde_json::from_str(text).context("SolidCraft tool result JSON")
    }

    fn stop(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}

fn read_source(vfs: &mut Vfs, artifact: &str) -> Result<(Vec<u8>, ContentId, u64)> {
    let entry = vfs
        .file(artifact)?
        .ok_or_else(|| anyhow::anyhow!("artifact not found: {artifact}"))?;
    let bytes = vfs.get(artifact)?;
    Ok((bytes, entry.content_id, entry.version))
}

fn write_receipt(vfs: &mut Vfs, args: &Args, receipt: &Value) -> Result<()> {
    let receipt_path = format!("{RECEIPT_PREFIX}/{}.json", args.request_id);
    let event_path = format!("{EVENT_PREFIX}/{}.json", args.request_id);
    let bytes = serde_json::to_vec_pretty(receipt)?;
    let event = json!({
        "schema": "mycelium.solidcraft.edit.event.v1",
        "request_id": args.request_id,
        "artifact": args.artifact,
        "receipt": receipt_path,
        "at_ms": now_ms(),
        "result": receipt.get("result"),
    });
    vfs.put(&receipt_path, &bytes, "application/json", Expect::Any)?;
    vfs.put(
        &event_path,
        &serde_json::to_vec_pretty(&event)?,
        "application/json",
        Expect::Any,
    )?;
    Ok(())
}

fn run(args: Args) -> Result<()> {
    let mut vfs = Vfs::open_with(&args.vfs_root, NodeRole::Full, args.cas.as_deref())
        .map_err(|error| anyhow::anyhow!("open VFS: {error}"))?;
    let receipt_path = format!("{RECEIPT_PREFIX}/{}.json", args.request_id);
    if let Ok(existing) = vfs.get(&receipt_path) {
        let existing: Value = serde_json::from_slice(&existing)?;
        if existing.get("status").and_then(Value::as_str) == Some("succeeded") {
            println!("{}", serde_json::to_string_pretty(&existing)?);
            return Ok(());
        }
    }
    let (source, source_id, source_version) = read_source(&mut vfs, &args.artifact)?;
    if let Some(expected) = &args.expected_content_id
        && ContentId::parse(expected)? != source_id
    {
        let failure = json!({
            "schema": "mycelium.solidcraft.edit.receipt.v1",
            "status": "failed",
            "request_id": args.request_id,
            "artifact": args.artifact,
            "error": format!("stale VFS content: expected {expected}, current {source_id}"),
        });
        write_receipt(&mut vfs, &args, &failure)?;
        bail!("stale VFS content: expected {expected}, current {source_id}");
    }

    let stamp = now_ms();
    let workdir =
        std::env::temp_dir().join(format!("loam-solidcraft-{}-{stamp}", std::process::id()));
    std::fs::create_dir_all(&workdir)?;
    let input_path = workdir.join("input.sc");
    let output_path = workdir.join("output.sc");
    let export_path = workdir.join("output.step");
    std::fs::write(&input_path, &source)?;
    let result = (|| -> Result<Value> {
        let mut mcp = Mcp::start(&args, &workdir)?;
        let version = mcp.tool("version", json!({}))?;
        let opened = mcp.tool("open", json!({"path": input_path}))?;
        let before = mcp.tool(
            "execute",
            json!({"command": "document.revision", "params": {}}),
        )?;
        let before_revision = before
            .get("revision")
            .and_then(Value::as_u64)
            .context("document.revision")?;
        if let Some(expected) = args.expected_revision
            && before_revision != expected
        {
            bail!("stale design revision: expected {expected}, current {before_revision}");
        }
        let inspected = mcp.tool(
            "inspect_design",
            json!({"sketches": false, "bodies": "names", "timeline": "summary", "joints": false}),
        )?;
        let edit = mcp.tool(
            "execute",
            json!({
                "command": "parameters.change",
                "params": {"name": args.param, "expression": args.expression}
            }),
        )?;
        let after = mcp.tool(
            "execute",
            json!({"command": "document.revision", "params": {}}),
        )?;
        let after_revision = after
            .get("revision")
            .and_then(Value::as_u64)
            .context("document.revision after edit")?;
        if after_revision == before_revision {
            bail!("SolidCraft reported no revision change for a semantic edit");
        }
        let saved = mcp.tool("save", json!({"path": output_path}))?;
        let exported = mcp.tool("export", json!({"path": export_path, "format": "step"}))?;
        let reopened = mcp.tool("open", json!({"path": output_path}))?;
        let reopened_revision = mcp
            .tool(
                "execute",
                json!({"command": "document.revision", "params": {}}),
            )?
            .get("revision")
            .and_then(Value::as_u64)
            .context("document.revision after reopen")?;
        let reopened_inspect = mcp.tool(
            "inspect_design",
            json!({"sketches": false, "bodies": "names", "timeline": "summary", "joints": false}),
        )?;
        mcp.stop();
        let output = std::fs::read(&output_path).context("read saved .sc")?;
        let step = std::fs::read(&export_path).context("read exported STEP")?;
        if output.is_empty() || step.is_empty() {
            bail!("SolidCraft produced an empty save or export");
        }
        if !step.starts_with(b"ISO-10303-21") {
            bail!("export is not a STEP file");
        }
        Ok(json!({
            "version": version,
            "opened": opened,
            "before": {"revision": before_revision, "inspect": inspected},
            "edit": edit,
            "after": {"revision": after_revision},
            "saved": saved,
            "exported": exported,
            "reopened": {"open": reopened, "revision": reopened_revision, "inspect": reopened_inspect},
            "output": {"bytes": output.len(), "sha256": blake3::hash(&output).to_hex().to_string()},
            "step": {"bytes": step.len(), "sha256": blake3::hash(&step).to_hex().to_string()},
            "_output_bytes": output,
            "_step_bytes": step,
        }))
    })();
    let _ = std::fs::remove_dir_all(&workdir);
    let mut result = match result {
        Ok(value) => value,
        Err(error) => {
            let failure = json!({
                "schema": "mycelium.solidcraft.edit.receipt.v1",
                "status": "failed",
                "request_id": args.request_id,
                "artifact": args.artifact,
                "error": error.to_string(),
            });
            write_receipt(&mut vfs, &args, &failure)?;
            return Err(error);
        }
    };
    let output = result
        .get("_output_bytes")
        .and_then(Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(Value::as_u64)
                .map(|v| v as u8)
                .collect::<Vec<_>>()
        })
        .context("internal output bytes")?;
    let step = result
        .get("_step_bytes")
        .and_then(Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(Value::as_u64)
                .map(|v| v as u8)
                .collect::<Vec<_>>()
        })
        .context("internal step bytes")?;
    if let Some(object) = result.as_object_mut() {
        object.remove("_output_bytes");
        object.remove("_step_bytes");
    }
    // The write is fenced on the exact source content id. A concurrent writer
    // wins and this command fails without replacing it.
    let output_entry = vfs.put(
        &args.artifact,
        &output,
        "application/x-solidcraft",
        Expect::Base(&source_id),
    )?;
    let export_artifact = format!("designs/exports/{}.step", args.request_id);
    vfs.put(&export_artifact, &step, "application/step", Expect::Any)?;
    let receipt = json!({
        "schema": "mycelium.solidcraft.edit.receipt.v1",
        "status": "succeeded",
        "request_id": args.request_id,
        "artifact": args.artifact,
        "source": {"content_id": source_id.to_string(), "version": source_version, "bytes": source.len()},
        "output": {"content_id": output_entry.content_id.to_string(), "version": output_entry.version, "bytes": output.len()},
        "export": {"artifact": export_artifact, "bytes": step.len(), "sha256": blake3::hash(&step).to_hex().to_string()},
        "mcp": result,
        "no_shell": true,
        "at_ms": now_ms(),
    });
    write_receipt(&mut vfs, &args, &receipt)?;
    println!("{}", serde_json::to_string_pretty(&receipt)?);
    Ok(())
}

fn main() -> Result<()> {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    if raw.iter().any(|arg| arg == "--help" || arg == "-h") {
        print!("{USAGE}");
        return Ok(());
    }
    run(Args::parse(&raw)?)
}
