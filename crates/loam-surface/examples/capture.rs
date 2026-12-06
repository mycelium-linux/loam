//! Headless proof of the actual `soil:surface` WIT: run one component, capture
//! its RGBA frame, and write it out for an independent digest check.
//!
//! ```text
//! cargo run -p loam-surface --example capture -- \
//!   --module fixture.wasm --size 320x200 --out frame.rgba
//! ```

use std::{path::PathBuf, process::ExitCode};

fn usage() -> &'static str {
    "usage: capture --module PATH [--size WxH] [--out PATH]"
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("loam-surface capture: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let mut module = None;
    let mut size = (320, 200);
    let mut out = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--module" => module = Some(PathBuf::from(args.next().ok_or("--module needs PATH")?)),
            "--size" => {
                let value = args.next().ok_or("--size needs WxH")?;
                let (width, height) = value.split_once('x').ok_or("--size needs WxH")?;
                size = (
                    width.parse().map_err(|_| "--size width")?,
                    height.parse().map_err(|_| "--size height")?,
                );
            }
            "--out" => out = Some(PathBuf::from(args.next().ok_or("--out needs PATH")?)),
            "-h" | "--help" => {
                println!("{}", usage());
                return Ok(());
            }
            other => return Err(format!("unknown option {other}")),
        }
    }
    let module = module.ok_or("--module is required")?;
    let frame = loam_surface::capture(&module, size)
        .map_err(|error| format!("{error:#}"))?
        .ok_or("guest presented no frame")?;
    if let Some(out) = &out {
        std::fs::write(out, &frame.rgba)
            .map_err(|error| format!("write {}: {error}", out.display()))?;
    }
    println!(
        "{{\"schema_version\":1,\"kind\":\"soil-surface-capture\",\"module\":\"{}\",\"width\":{},\"height\":{},\"rgba_bytes\":{},\"out\":{}}}",
        module.display(),
        frame.width,
        frame.height,
        frame.rgba.len(),
        out.as_ref()
            .map(|path| format!("\"{}\"", path.display()))
            .unwrap_or_else(|| "null".to_owned())
    );
    Ok(())
}
