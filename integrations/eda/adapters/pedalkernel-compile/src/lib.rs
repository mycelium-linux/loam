//! fungos:pedalkernel-control/compile adapter — typed WIT over the PedalKernel CLI sidecar.

wit_bindgen::generate!({ path: "wit", world: "plugin", generate_all });

use crate::exports::fungos::pedalkernel_control::compile::*;
use crate::fungos::pedalkernel_control::types::{Error, ExportKind, SourceFormat};
use loam::plugin::ipc;
use serde_json::{Value, json};

struct Component;

fn map_domain(kind: &str) -> Error {
    match kind {
        "denied" => Error::Denied, "not-found" => Error::NotFound, "over-budget" => Error::OverBudget,
        "unavailable" => Error::Unavailable, "conflict" => Error::Conflict, "unsupported" => Error::Unsupported,
        "io" => Error::Io, _ => Error::Invalid,
    }
}
fn map_ipc(e: ipc::Error) -> Error {
    match e { ipc::Error::Denied => Error::Denied, ipc::Error::Invalid => Error::Invalid, ipc::Error::Io => Error::Io, ipc::Error::Unavailable => Error::Unavailable }
}
fn call(method: &str, payload: Value) -> Result<Value, Error> {
    let bytes = ipc::request(method, payload.to_string().as_bytes()).map_err(map_ipc)?;
    let response: Value = serde_json::from_slice(&bytes).map_err(|_| Error::Io)?;
    if response.get("status").and_then(Value::as_str) == Some("error") {
        return Err(map_domain(response.get("error").and_then(Value::as_str).unwrap_or("invalid")));
    }
    Ok(response.get("value").cloned().unwrap_or(Value::Null))
}
fn format_name(f: &SourceFormat) -> &'static str { match f { SourceFormat::Pedal => "pedal", SourceFormat::Board => "board" } }
fn export_name(k: &ExportKind) -> &'static str { match k { ExportKind::KicadNetlist => "kicad-netlist", ExportKind::BomCsv => "bom-csv", ExportKind::BomTable => "bom-table" } }
fn text(v: &Value, key: &str) -> String { v.get(key).and_then(Value::as_str).unwrap_or_default().to_owned() }
fn opt_text(v: &Value, key: &str) -> Option<String> { v.get(key).and_then(Value::as_str).map(str::to_owned) }
fn strings(v: &Value, key: &str) -> Vec<String> { v.get(key).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect()).unwrap_or_default() }
fn artifact(v: &Value) -> Artifact { Artifact { path: text(v, "path"), media_type: text(v, "media-type"), bytes: v.get("bytes").and_then(Value::as_u64).unwrap_or(0), sha256: text(v, "sha256") } }

impl Guest for Component {
    fn compile(request: CompileRequest) -> Result<CompileResult, Error> {
        let outputs: Vec<&str> = request.outputs.iter().map(export_name).collect();
        let v = call("compile", json!({
            "source": request.source,
            "format": request.format.as_ref().map(format_name),
            "outputs": outputs,
            "knobs": request.knobs,
        }))?;
        let format = if text(&v, "format") == "board" { SourceFormat::Board } else { SourceFormat::Pedal };
        let artifacts = v.get("artifacts").and_then(Value::as_array).map(|a| a.iter().map(artifact).collect()).unwrap_or_default();
        Ok(CompileResult { name: text(&v, "name"), format, artifacts, diagnostics: strings(&v, "diagnostics") })
    }
    fn state() -> Result<ProviderState, Error> {
        let v = call("state", json!({}))?;
        Ok(ProviderState {
            ready: v.get("ready").and_then(Value::as_bool).unwrap_or(false),
            provider: text(&v, "provider"),
            project: opt_text(&v, "project"),
            write_enabled: v.get("write-enabled").and_then(Value::as_bool).unwrap_or(false),
        })
    }
}

export!(Component);
