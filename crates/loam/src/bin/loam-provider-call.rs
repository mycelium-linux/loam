// SPDX-License-Identifier: MIT OR Apache-2.0
//! Invoke one exported WIT function of an installed Spore provider.
//!
//! This is the host call seam for automatic WIT -> MCP projection: the caller
//! names an installed provider interface (for example
//! `mycelium:projects/projects@0.1.0`) and an exported function, and supplies
//! one JSON argument object. The provider is instantiated with the same
//! `WasiHost` profile Loam grants to a command or image: WASI p2, soil:records,
//! soil:time, soil:vfs and `loam:plugin/ipc` when its manifest declares a
//! sidecar. Sidecar IPC is an implementation detail behind the provider's WIT
//! export; callers never name the sidecar.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use soil::command::plugin::{PluginEntry, PluginRegistry};
use soil::command::plugin_ipc::{Backend, Sidecar};
use soil::{WasiHost, WasiHostBuilder, WasiHostPolicy};
use soil::records_host::RecordsBookHost;
use soil::vfs_host::VfsHost;
use wasmtime::component::{Component, Linker, Val};
use wasmtime::{Engine, Store};

struct DirectSidecar(Sidecar);

impl Backend for DirectSidecar {
    fn request(
        &mut self,
        method: &str,
        payload: &[u8],
    ) -> std::result::Result<Vec<u8>, soil::command::plugin_ipc::ipc::Error> {
        self.0.request(method, payload)
    }
}

struct Options {
    roots: Vec<PathBuf>,
    interface: String,
    function: String,
    args: Value,
    records_root: Option<PathBuf>,
    book: Option<String>,
    collection: Option<String>,
    vfs_root: Option<PathBuf>,
    env: Vec<(String, String)>,
    timeout_ms: u64,
}

fn usage() -> &'static str {
    "usage: loam-provider-call --root DIR [--root DIR]... --interface NAME --function NAME [--args JSON] [--records-root DIR --book BOOK --collection COLLECTION] [--vfs-root DIR] [--env KEY=VALUE]... [--timeout-ms N]"
}

fn parse_args() -> Result<Options> {
    let mut roots = Vec::new();
    let mut interface = None;
    let mut function = None;
    let mut args = json!({});
    let mut records_root = None;
    let mut book = None;
    let mut collection = None;
    let mut vfs_root = None;
    let mut env = Vec::new();
    let mut timeout_ms = 30_000u64;
    let mut i = 0usize;
    let argv: Vec<String> = std::env::args().skip(1).collect();
    while i < argv.len() {
        let next = |i: &mut usize, flag: &str| -> Result<String> {
            *i += 1;
            argv.get(*i)
                .cloned()
                .with_context(|| format!("{flag} needs a value"))
        };
        match argv[i].as_str() {
            "--root" => roots.push(PathBuf::from(next(&mut i, "--root")?)),
            "--interface" => interface = Some(next(&mut i, "--interface")?),
            "--function" => function = Some(next(&mut i, "--function")?),
            "--args" => {
                let raw = next(&mut i, "--args")?;
                args = serde_json::from_str(&raw).context("--args must be JSON")?;
            }
            "--records-root" => {
                records_root = Some(PathBuf::from(next(&mut i, "--records-root")?))
            }
            "--book" => book = Some(next(&mut i, "--book")?),
            "--collection" => collection = Some(next(&mut i, "--collection")?),
            "--vfs-root" => vfs_root = Some(PathBuf::from(next(&mut i, "--vfs-root")?)),
            "--env" => {
                let raw = next(&mut i, "--env")?;
                let (key, value) = raw
                    .split_once('=')
                    .context("--env must be KEY=VALUE")?;
                env.push((key.to_string(), value.to_string()));
            }
            "--timeout-ms" => {
                timeout_ms = next(&mut i, "--timeout-ms")?
                    .parse()
                    .context("--timeout-ms must be an integer")?;
            }
            "--help" | "-h" => {
                println!("{}", usage());
                std::process::exit(0);
            }
            other => bail!("unknown option {other}\n{}", usage()),
        }
        i += 1;
    }
    Ok(Options {
        roots,
        interface: interface.context("--interface is required")?,
        function: function.context("--function is required")?,
        args,
        records_root,
        book,
        collection,
        vfs_root,
        env,
        timeout_ms,
    })
}

fn engine() -> Result<Engine> {
    let mut config = wasmtime::Config::new();
    config.wasm_component_model(true);
    config.wasm_gc(true);
    config.gc_heap_reservation(4_194_304);
    config.gc_heap_initial_size(1_048_576);
    config.gc_heap_guard_size(65_536);
    config.gc_heap_reservation_for_growth(1_048_576);
    config.epoch_interruption(true);
    Engine::new(&config).map_err(Into::into)
}

fn json_to_val(value: &Value, ty: &wasmtime::component::types::Type) -> Result<Val> {
    use wasmtime::component::types::Type;
    Ok(match ty {
        Type::Bool => Val::Bool(value.as_bool().context("expected bool")?),
        Type::S8 => Val::S8(value.as_i64().context("expected i8")? as i8),
        Type::U8 => Val::U8(value.as_u64().context("expected u8")? as u8),
        Type::S16 => Val::S16(value.as_i64().context("expected i16")? as i16),
        Type::U16 => Val::U16(value.as_u64().context("expected u16")? as u16),
        Type::S32 => Val::S32(value.as_i64().context("expected i32")? as i32),
        Type::U32 => Val::U32(value.as_u64().context("expected u32")? as u32),
        Type::S64 => Val::S64(value.as_i64().context("expected i64")?),
        Type::U64 => Val::U64(value.as_u64().context("expected u64")?),
        Type::Float32 => Val::Float32(value.as_f64().context("expected f32")? as f32),
        Type::Float64 => Val::Float64(value.as_f64().context("expected f64")?),
        Type::Char => {
            let text = value.as_str().context("expected char")?;
            Val::Char(text.chars().next().context("empty char")?)
        }
        Type::String => Val::String(match value {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        }),
        Type::List(list) => {
            let items = value.as_array().context("expected list")?;
            let element = list.ty();
            Val::List(
                items
                    .iter()
                    .map(|item| json_to_val(item, &element))
                    .collect::<Result<Vec<_>>>()?,
            )
        }
        Type::Option(option) => match value {
            Value::Null => Val::Option(None),
            other => Val::Option(Some(Box::new(json_to_val(other, &option.ty())?))),
        },
        Type::Result(result) => match value.get("ok") {
            Some(other) => Val::Result(Ok(match result.ok() {
                Some(ty) => Some(Box::new(json_to_val(other, &ty)?)),
                None => None,
            })),
            None => Val::Result(Err(match result.err() {
                Some(ty) => Some(Box::new(json_to_val(
                    value.get("err").unwrap_or(&Value::Null),
                    &ty,
                )?)),
                None => None,
            })),
        },
        Type::Record(record) => {
            let object = value.as_object().context("expected record object")?;
            let mut fields = Vec::new();
            for field in record.fields() {
                let item = object.get(field.name).unwrap_or(&Value::Null);
                fields.push((field.name.to_string(), json_to_val(item, &field.ty)?));
            }
            Val::Record(fields)
        }
        Type::Tuple(tuple) => {
            let items = value.as_array().context("expected tuple array")?;
            let types: Vec<_> = tuple.types().collect();
            if items.len() != types.len() {
                bail!("tuple arity mismatch");
            }
            Val::Tuple(
                items
                    .iter()
                    .zip(types.iter())
                    .map(|(item, ty)| json_to_val(item, ty))
                    .collect::<Result<Vec<_>>>()?,
            )
        }
        Type::Enum(en) => {
            let name = value.as_str().context("expected enum string")?;
            if !en.names().any(|item| item == name) {
                bail!("unknown enum case {name}");
            }
            Val::Enum(name.to_string())
        }
        Type::Variant(variant) => {
            let (name, payload) = if let Some(object) = value.as_object() {
                let name = object
                    .get("case")
                    .and_then(Value::as_str)
                    .context("variant object needs case")?;
                (name.to_string(), object.get("value").unwrap_or(&Value::Null).clone())
            } else {
                (value.as_str().context("expected variant")?.to_string(), Value::Null)
            };
            let case = variant
                .cases()
                .find(|case| case.name == name)
                .with_context(|| format!("unknown variant case {name}"))?;
            let payload = match case.ty {
                Some(ty) => Some(Box::new(json_to_val(&payload, &ty)?)),
                None => None,
            };
            Val::Variant(name, payload)
        }
        other => bail!("unsupported WIT argument type {other:?}"),
    })
}

fn val_to_json(value: &Val) -> Value {
    match value {
        Val::Bool(v) => json!(v),
        Val::S8(v) => json!(v),
        Val::U8(v) => json!(v),
        Val::S16(v) => json!(v),
        Val::U16(v) => json!(v),
        Val::S32(v) => json!(v),
        Val::U32(v) => json!(v),
        Val::S64(v) => json!(v),
        Val::U64(v) => json!(v),
        Val::Float32(v) => json!(v),
        Val::Float64(v) => json!(v),
        Val::Char(v) => json!(v.to_string()),
        Val::String(v) => json!(v),
        Val::List(items) => Value::Array(items.iter().map(val_to_json).collect()),
        Val::Record(fields) => {
            let mut object = serde_json::Map::new();
            for (name, value) in fields {
                object.insert(name.clone(), val_to_json(value));
            }
            Value::Object(object)
        }
        Val::Tuple(items) => Value::Array(items.iter().map(val_to_json).collect()),
        Val::Option(Some(item)) => val_to_json(item),
        Val::Option(None) => Value::Null,
        Val::Result(Ok(Some(item))) => json!({"ok": val_to_json(item)}),
        Val::Result(Ok(None)) => json!({"ok": null}),
        Val::Result(Err(Some(item))) => json!({"err": val_to_json(item)}),
        Val::Result(Err(None)) => json!({"err": null}),
        Val::Variant(name, payload) => match payload {
            Some(value) => json!({"case": name, "value": val_to_json(value)}),
            None => json!(name),
        },
        Val::Enum(name) => json!(name),
        Val::Flags(items) => json!(items),
        other => json!(format!("<{other:?}>")),
    }
}

fn interface_names(component: &Component, engine: &Engine) -> BTreeMap<String, String> {
    let mut names = BTreeMap::new();
    for (name, item) in component.component_type().exports(engine) {
        if matches!(item.ty, wasmtime::component::types::ComponentItem::ComponentInstance(_)) {
            let short = name
                .split_once('/')
                .and_then(|(_, rest)| rest.split_once('@').map(|(name, _)| name))
                .unwrap_or(name);
            names.insert(short.to_string(), name.to_string());
        }
    }
    names
}

fn run() -> Result<Value> {
    let options = parse_args()?;
    if options.roots.is_empty() {
        bail!("at least one --root is required");
    }
    let registry = PluginRegistry::scan_roots_dev(&options.roots, true)?;
    let entry: &PluginEntry = registry.get(&options.interface).with_context(|| {
        format!(
            "installed provider for {} not found (refused: {:?})",
            options.interface,
            registry.refused()
        )
    })?;
    let engine = engine()?;
    let component = Component::from_file(&engine, &entry.module)
        .map_err(anyhow::Error::from)
        .with_context(|| format!("compile provider {}", entry.module.display()))?;
    let mut builder = WasiHostBuilder::new(WasiHostPolicy::default()).metrics_granted(true);
    if let Some(program) = &entry.native {
        let path = Path::new(program);
        let local = entry.package.join(path);
        let (program, cwd) = if path.is_absolute() || local.is_file() {
            (local.display().to_string(), Some(entry.package.clone()))
        } else {
            (program.clone(), Some(entry.package.clone()))
        };
        let sidecar = Sidecar::spawn(&program, &[], cwd.as_deref())?;
        builder = builder.plugin_ipc(Box::new(DirectSidecar(sidecar)));
    }
    let records = if let Some(root) = &options.records_root {
        let book = options.book.clone().unwrap_or_else(|| "soil".into());
        let collection = options.collection.clone().unwrap_or_else(|| "records".into());
        let host = RecordsBookHost::open(root, book, collection)?;
        builder = builder.records_book(host);
        true
    } else {
        false
    };
    let vfs = if let Some(root) = &options.vfs_root {
        let host = VfsHost::open(root)?;
        builder = builder.vfs(host);
        true
    } else {
        false
    };
    for (key, value) in &options.env {
        builder = builder.env(key.clone(), value.clone());
    }
    let mut linker = Linker::<WasiHost>::new(&engine);
    wasmtime_wasi::p2::add_to_linker_sync(&mut linker)
        .map_err(anyhow::Error::from)
        .context("link WASI p2")?;
    soil::time::add_to_linker::<WasiHost>(&mut linker).context("link soil:time")?;
    if records {
        soil::records_host::add_to_linker::<WasiHost>(&mut linker).context("link soil:records")?;
    }
    if vfs {
        soil::vfs_host::add_to_linker::<WasiHost>(&mut linker).context("link soil:vfs")?;
        soil::vfs_host::add_mutation_to_linker::<WasiHost>(&mut linker)
            .context("link soil:vfs-mut")?;
    }
    if builder.has_plugin_ipc() {
        soil::command::plugin_ipc::add_to_linker::<WasiHost>(&mut linker)
            .context("link loam:plugin/ipc")?;
    }
    let mut store = Store::new(&engine, builder.build()?);
    store.set_epoch_deadline(1);
    let timeout = options.timeout_ms;
    let deadline_engine = engine.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(timeout));
        deadline_engine.increment_epoch();
    });
    let instance = linker
        .instantiate(&mut store, &component)
        .map_err(anyhow::Error::from)
        .context("instantiate provider component")?;
    let names = interface_names(&component, &engine);
    let interface = names
        .get(&options.interface)
        .cloned()
        .or_else(|| {
            names
                .values()
                .find(|full| **full == options.interface)
                .cloned()
        })
        .with_context(|| {
            format!(
                "provider {} does not export {}; exports: {:?}",
                entry.id,
                options.interface,
                names.values().collect::<Vec<_>>()
            )
        })?;
    let iface_index = instance
        .get_export_index(&mut store, None, &interface)
        .with_context(|| format!("resolve interface export {interface}"))?;
    let func_index = instance
        .get_export_index(&mut store, Some(&iface_index), &options.function)
        .with_context(|| format!("resolve {interface}#{}", options.function))?;
    let func = instance
        .get_func(&mut store, func_index)
        .with_context(|| format!("{interface}#{} is not a function", options.function))?;
    let ty = func.ty(&store);
    let params_meta: Vec<(String, wasmtime::component::types::Type)> = ty
        .params()
        .map(|(name, ty)| (name.to_string(), ty))
        .collect();
    let results_meta: Vec<wasmtime::component::types::Type> = ty.results().collect();
    let mut params = Vec::with_capacity(params_meta.len());
    for (name, ty) in &params_meta {
        use wasmtime::component::types::Type;
        let value = match &options.args {
            Value::Object(object) => {
                if let Some(value) = object.get(name) {
                    value.clone()
                } else if params_meta.len() == 1 && matches!(ty, Type::String) {
                    Value::String(options.args.to_string())
                } else {
                    Value::Null
                }
            }
            other if params_meta.len() == 1 => other.clone(),
            _ => Value::Null,
        };
        params.push(json_to_val(&value, &ty)?);
    }
    let mut results = results_meta
        .iter()
        .map(|ty| match ty {
            wasmtime::component::types::Type::Result(_) => Val::Result(Ok(None)),
            wasmtime::component::types::Type::String => Val::String(String::new()),
            wasmtime::component::types::Type::Bool => Val::Bool(false),
            wasmtime::component::types::Type::U32 => Val::U32(0),
            wasmtime::component::types::Type::S32 => Val::S32(0),
            _ => Val::Bool(false),
        })
        .collect::<Vec<_>>();
    func.call(&mut store, &params, &mut results)
        .map_err(anyhow::Error::from)
        .with_context(|| format!("call {interface}#{}", options.function))?;
    if results.len() == 1 {
        if let Val::Result(Err(value)) = &results[0] {
            let message = match value {
                Some(value) => match value.as_ref() {
                    Val::String(text) => text.clone(),
                    other => val_to_json(other).to_string(),
                },
                None => "provider returned an error".into(),
            };
            return Ok(json!({"ok": false, "error": message}));
        }
    }
    let value = if results.len() == 1 {
        val_to_json(&results[0])
    } else {
        Value::Array(results.iter().map(val_to_json).collect())
    };
    Ok(json!({"ok": true, "result": value}))
}

fn main() {
    match run() {
        Ok(value) => println!("{}", value),
        Err(error) => {
            println!("{}", json!({"ok": false, "error": format!("{error:#}")}));
            std::process::exit(1);
        }
    }
}
