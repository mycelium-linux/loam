//! fungos:ngspice-service adapter — typed WIT over the shared libngspice sidecar.

wit_bindgen::generate!({ path: "wit", world: "plugin", generate_all });

use crate::exports::fungos::ngspice_service::simulate::*;
use crate::fungos::ngspice_service::types::{AnalysisKind, MeasureKind};
use loam::plugin::ipc;
use serde_json::{Value, json};

struct Component;

fn map_domain(kind: &str) -> Error {
    match kind {
        "denied" => Error::Denied, "not-found" => Error::NotFound, "over-budget" => Error::OverBudget,
        "unavailable" => Error::Unavailable, "unsupported" => Error::Unsupported, "solver" => Error::Solver,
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
fn text(v: &Value, key: &str) -> String { v.get(key).and_then(Value::as_str).unwrap_or_default().to_owned() }
fn opt_text(v: &Value, key: &str) -> Option<String> { v.get(key).and_then(Value::as_str).map(str::to_owned) }
fn opt_f64(v: &Value, key: &str) -> Option<f64> { v.get(key).and_then(Value::as_f64) }
fn f64s(v: &Value, key: &str) -> Vec<f64> { v.get(key).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_f64).collect()).unwrap_or_default() }
fn kind_name(k: &AnalysisKind) -> &'static str { match k { AnalysisKind::Op => "op", AnalysisKind::Ac => "ac", AnalysisKind::Dc => "dc", AnalysisKind::Transient => "transient" } }
fn measure_name(k: &MeasureKind) -> &'static str {
    match k { MeasureKind::Value => "value", MeasureKind::Magnitude => "magnitude", MeasureKind::Phase => "phase", MeasureKind::Max => "max", MeasureKind::Min => "min", MeasureKind::Mean => "mean", MeasureKind::Rms => "rms", MeasureKind::AtX => "at-x" }
}
fn analysis_json(a: &Analysis) -> Value { json!({"kind": kind_name(&a.kind), "start": a.start, "stop": a.stop, "points": a.points, "step": a.step}) }
fn analysis_from(v: &Value) -> Analysis {
    let kind = match v.get("kind").and_then(Value::as_str).unwrap_or("op") {
        "ac" => AnalysisKind::Ac, "dc" => AnalysisKind::Dc, "transient" => AnalysisKind::Transient, _ => AnalysisKind::Op,
    };
    Analysis { kind, start: opt_f64(v, "start"), stop: opt_f64(v, "stop"), points: v.get("points").and_then(Value::as_u64).map(|n| n as u32), step: opt_f64(v, "step") }
}
fn measurements_json(ms: &[Measurement]) -> Vec<Value> {
    ms.iter().map(|m| json!({"signal": m.signal, "kind": measure_name(&m.kind), "x": m.x})).collect()
}
fn measurement_from(v: &Value) -> MeasurementResult {
    let kind = match v.get("kind").and_then(Value::as_str).unwrap_or("value") {
        "magnitude" => MeasureKind::Magnitude, "phase" => MeasureKind::Phase, "max" => MeasureKind::Max,
        "min" => MeasureKind::Min, "mean" => MeasureKind::Mean, "rms" => MeasureKind::Rms, "at-x" => MeasureKind::AtX,
        _ => MeasureKind::Value,
    };
    MeasurementResult { signal: text(v, "signal"), kind, value: v.get("value").and_then(Value::as_f64).unwrap_or(f64::NAN), unit: opt_text(v, "unit"), x: opt_f64(v, "x"), valid: v.get("valid").and_then(Value::as_bool).unwrap_or(false) }
}
fn signal_from(v: &Value) -> Signal {
    let a = v.get("artifact").cloned().unwrap_or(Value::Null);
    Signal {
        name: text(v, "name"), plot: text(v, "plot"), scale: opt_text(v, "scale"), scale_unit: opt_text(v, "scale-unit"),
        unit: opt_text(v, "unit"), samples: v.get("samples").and_then(Value::as_u64).unwrap_or(0) as u32,
        complex: v.get("complex").and_then(Value::as_bool).unwrap_or(false),
        artifact: Artifact { path: text(&a, "path"), media_type: text(&a, "media-type"), bytes: a.get("bytes").and_then(Value::as_u64).unwrap_or(0), sha256: text(&a, "sha256") },
    }
}

impl Guest for Component {
    fn run(request: RunRequest) -> Result<RunResult, Error> {
        let v = call("run", json!({
            "netlist": request.netlist, "title": request.title, "analysis": analysis_json(&request.analysis),
            "measurements": measurements_json(&request.measurements), "artifact-name": request.artifact_name,
        }))?;
        let signals = v.get("signals").and_then(Value::as_array).map(|a| a.iter().map(signal_from).collect()).unwrap_or_default();
        let measurements = v.get("measurements").and_then(Value::as_array).map(|a| a.iter().map(measurement_from).collect()).unwrap_or_default();
        Ok(RunResult {
            id: text(&v, "id"), netlist_sha256: text(&v, "netlist-sha256"), analysis: analysis_from(v.get("analysis").unwrap_or(&Value::Null)),
            measurements, signals, diagnostics: text(&v, "diagnostics"), converged: v.get("converged").and_then(Value::as_bool).unwrap_or(false),
        })
    }
    fn signals(run_id: String) -> Result<Vec<Signal>, Error> {
        let v = call("signals", json!({"run-id": run_id}))?;
        Ok(v.as_array().map(|a| a.iter().map(signal_from).collect()).unwrap_or_default())
    }
    fn measure(run_id: String, measurements: Vec<Measurement>) -> Result<Vec<MeasurementResult>, Error> {
        let v = call("measure", json!({"run-id": run_id, "measurements": measurements_json(&measurements)}))?;
        Ok(v.as_array().map(|a| a.iter().map(measurement_from).collect()).unwrap_or_default())
    }
    fn read_signal(run_id: String, signal: String, offset: u32, limit: u32) -> Result<SignalSlice, Error> {
        let v = call("read-signal", json!({"run-id": run_id, "signal": signal, "offset": offset, "limit": limit}))?;
        Ok(SignalSlice {
            signal: text(&v, "signal"), offset: v.get("offset").and_then(Value::as_u64).unwrap_or(0) as u32,
            total: v.get("total").and_then(Value::as_u64).unwrap_or(0) as u32,
            complex: v.get("complex").and_then(Value::as_bool).unwrap_or(false),
            scale: f64s(&v, "scale"), real: f64s(&v, "real"), imag: f64s(&v, "imag"),
        })
    }
    fn state() -> Result<SolverState, Error> {
        let v = call("state", json!({}))?;
        Ok(SolverState { ready: v.get("ready").and_then(Value::as_bool).unwrap_or(false), backend: text(&v, "backend"), version: text(&v, "version") })
    }
}

export!(Component);
