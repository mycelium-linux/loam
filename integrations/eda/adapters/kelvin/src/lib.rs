//! fungos:kelvin-control adapter — typed WIT over the Kelvin native sidecar.
//! The adapter owns no MCP transport, project path, or approval policy.

wit_bindgen::generate!({ path: "wit", world: "plugin", generate_all });

use crate::exports::fungos::kelvin_control::control::*;
use loam::plugin::ipc;
use serde_json::{Value, json};

struct Component;

fn map_domain(kind: &str) -> Error {
    match kind {
        "denied" => Error::Denied,
        "approval-required" => Error::ApprovalRequired,
        "not-found" => Error::NotFound,
        "over-budget" => Error::OverBudget,
        "unavailable" => Error::Unavailable,
        "conflict" => Error::Conflict,
        "unsupported" => Error::Unsupported,
        _ => Error::Invalid,
    }
}

fn map_ipc(error: ipc::Error) -> Error {
    match error {
        ipc::Error::Denied => Error::Denied,
        ipc::Error::Invalid => Error::Invalid,
        ipc::Error::Io => Error::Io,
        ipc::Error::Unavailable => Error::Unavailable,
    }
}

fn call(method: &str, payload: Value) -> Result<Value, Error> {
    let bytes = ipc::request(method, payload.to_string().as_bytes()).map_err(map_ipc)?;
    let response: Value = serde_json::from_slice(&bytes).map_err(|_| Error::Io)?;
    if response.get("status").and_then(Value::as_str) == Some("error") {
        let kind = response.get("error").and_then(Value::as_str).unwrap_or("invalid");
        return Err(map_domain(kind));
    }
    Ok(response.get("value").cloned().unwrap_or(Value::Null))
}

fn text(v: &Value, key: &str) -> String {
    v.get(key).and_then(Value::as_str).unwrap_or_default().to_owned()
}
fn opt_text(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(str::to_owned)
}
fn strings(v: &Value, key: &str) -> Vec<String> {
    v.get(key).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect()).unwrap_or_default()
}
fn boolean(v: &Value, key: &str) -> bool {
    v.get(key).and_then(Value::as_bool).unwrap_or(false)
}
fn u32_of(v: &Value, key: &str) -> u32 {
    v.get(key).and_then(Value::as_u64).unwrap_or(0) as u32
}
fn artifact(v: &Value, key: &str) -> Option<Artifact> {
    let a = v.get(key)?;
    if a.is_null() { return None; }
    Some(Artifact {
        path: text(a, "path"),
        media_type: text(a, "media-type"),
        bytes: a.get("bytes").and_then(Value::as_u64).unwrap_or(0),
        sha256: text(a, "sha256"),
    })
}
fn artifact_value(a: Option<Artifact>) -> Result<Option<Artifact>, Error> { Ok(a) }
fn view_name(v: &RenderView) -> &'static str {
    match v {
        RenderView::Board => "board",
        RenderView::Schematic => "schematic",
        RenderView::ThreeD => "three-d",
        RenderView::Footprint => "footprint",
        RenderView::Symbol => "symbol",
    }
}
fn err_name(e: &Error) -> &'static str {
    match e {
        Error::Denied => "denied", Error::ApprovalRequired => "approval-required", Error::NotFound => "not-found",
        Error::Invalid => "invalid", Error::OverBudget => "over-budget", Error::Unavailable => "unavailable",
        Error::Conflict => "conflict", Error::Unsupported => "unsupported", Error::Io => "io",
    }
}
fn check_kind(v: &CheckKind) -> &'static str { match v { CheckKind::Erc => "erc", CheckKind::Drc => "drc" } }
fn check_format(v: &CheckFormat) -> &'static str { match v { CheckFormat::Report => "report", CheckFormat::Json => "json" } }

fn state_from(v: &Value) -> ProviderState {
    ProviderState { ready: boolean(v, "ready"), provider: text(v, "provider"), project: opt_text(v, "project"), write_enabled: boolean(v, "write-enabled") }
}

impl Guest for Component {
    fn open(project: String) -> Result<ProjectInfo, Error> {
        let v = call("open", json!({"project": project}))?;
        Ok(ProjectInfo {
            id: text(&v, "id"), revision: opt_text(&v, "revision"), summary: text(&v, "summary"),
            board_file: opt_text(&v, "board-file"), schematic_file: opt_text(&v, "schematic-file"),
            drc: opt_text(&v, "drc"), erc: opt_text(&v, "erc"),
        })
    }
    fn search(query: String, detail: bool, from_index: u32, limit: u32) -> Result<SearchResult, Error> {
        let v = call("search", json!({"query": query, "detail": detail, "from": from_index, "limit": limit}))?;
        Ok(SearchResult { text: text(&v, "text"), next_from: v.get("next-from").and_then(Value::as_u64).map(|n| n as u32) })
    }
    fn execute(request: ExecuteRequest) -> Result<ExecuteResult, Error> {
        let v = call("execute", json!({
            "code": request.code, "why": request.why, "save": request.save, "verify": request.verify,
            "accept": request.accept, "key": request.key,
        }))?;
        Ok(ExecuteResult {
            text: text(&v, "text"), revision: opt_text(&v, "revision"), persisted: boolean(&v, "persisted"),
            saved_files: strings(&v, "saved-files"), dropped_unsaved_edits: boolean(&v, "dropped-unsaved-edits"),
            look_failed: opt_text(&v, "look-failed"),
        })
    }
    fn render(request: RenderRequest) -> Result<RenderResult, Error> {
        let v = call("render", json!({
            "view": view_name(&request.view), "save": request.save, "size": request.size, "side": request.side,
            "focus": request.focus, "layers": request.layers, "annotate": request.annotate, "overwrite": request.overwrite,
        }))?;
        Ok(RenderResult { text: text(&v, "text"), artifact: artifact(&v, "artifact"), look_failed: opt_text(&v, "look-failed") })
    }
    fn check(request: CheckRequest) -> Result<CheckResult, Error> {
        let v = call("check", json!({
            "kind": check_kind(&request.kind), "refill-zones": request.refill_zones,
            "include-warnings": request.include_warnings, "format": check_format(&request.format),
            "report-name": request.report_name,
        }))?;
        let kind = if text(&v, "kind") == "erc" { CheckKind::Erc } else { CheckKind::Drc };
        Ok(CheckResult {
            kind, violations: u32_of(&v, "violations"), errors: u32_of(&v, "errors"), warnings: u32_of(&v, "warnings"),
            unconnected: u32_of(&v, "unconnected"), passed: boolean(&v, "passed"),
            artifact: artifact(&v, "artifact").unwrap(),
        })
    }
    fn bom(request: BomRequest) -> Result<BomResult, Error> {
        let v = call("bom", json!({
            "preset": request.preset, "format-preset": request.format_preset,
            "fields": request.fields, "variant-name": request.variant_name,
        }))?;
        Ok(BomResult { artifact: artifact(&v, "artifact").unwrap(), lines: u32_of(&v, "lines"), summary: text(&v, "summary") })
    }
    fn autoroute(request: AutorouteRequest) -> Result<AutorouteResult, Error> {
        let v = call("autoroute", json!({
            "nets": request.nets, "dry-run": request.dry_run, "max-seconds": request.max_seconds,
            "preset": request.preset, "require-complete": request.require_complete,
        }))?;
        Ok(AutorouteResult {
            text: text(&v, "text"), artifact: artifact(&v, "artifact"),
            complete: boolean(&v, "complete"), persisted: boolean(&v, "persisted"),
        })
    }
    fn state() -> Result<ProviderState, Error> {
        Ok(state_from(&call("state", json!({}))?))
    }
}

export!(Component);
