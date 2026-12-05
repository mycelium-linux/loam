//! An in-process live image store.
//!
//! This is the first native image path: Loam loads the installed component,
//! links its granted host imports through the same `WasiHost` used by commands
//! and HTTP services, and keeps one `Store` alive. The optional
//! `loam:image/handler` seam lets a provider select a host-owned implementation
//! at a safe point without replacing compiled code or reconnecting a consumer.
//!
//! It is not a second evaluator: the only source it accepts is the bounded
//! `image repl` command vocabulary in [`LiveImage::repl`]. There is no general
//! `eval`, no ambient grant, and no child process.

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use serde::Serialize;
use sha2::{Digest, Sha256};
use wasmtime::{
    Config, Engine, Store,
    component::{Component, Instance, Linker},
};

use crate::{
    command::RecordsBinding,
    host::{WasiHost, WasiHostBuilder},
    image::ImageHostPlan,
    image_handler::{ImageHandler, ImageHandlerState},
    live_activation::{ActivationStore, ActivationView},
    policy::WasiHostPolicy,
    records_host::RecordsBookHost,
};

const CALL_DEADLINE: Duration = Duration::from_secs(5);
const MAX_PATCH_VALUE: u32 = 1_000_000;

#[derive(Debug, Clone, Serialize)]
pub struct LiveStatus {
    pub pid: u32,
    pub generation: u64,
    pub module_sha256: String,
    pub handler: ImageHandlerState,
    pub records_linked: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activation: Option<ActivationView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub desired: Option<ActivationView>,
}

pub struct LiveImage {
    engine: Engine,
    store: Store<WasiHost>,
    instance: Instance,
    handler: ImageHandler,
    module_sha256: String,
    spore_id: String,
    base_digest: String,
    generation: u64,
    records_linked: bool,
    principal: String,
    activation_store: Option<ActivationStore>,
    activation: Option<ActivationView>,
    desired: Option<ActivationView>,
}

impl LiveImage {
    pub fn start(
        plan: &ImageHostPlan,
        records: Option<RecordsBinding>,
        principal: Option<&str>,
        vfs_root: Option<&std::path::Path>,
    ) -> Result<Self> {
        let Some(principal) = principal.filter(|actor| !actor.trim().is_empty()) else {
            bail!("a native image requires a named principal");
        };
        let principal = principal.to_string();
        let manifest = crate::spore::load_source(&plan.package)?;
        let module = manifest
            .module
            .as_ref()
            .context("native image package has no module")?;
        let module_path = plan.package.join(&module.path);
        let bytes = std::fs::read(&module_path)
            .with_context(|| format!("read image module {}", module_path.display()))?;
        let module_sha256 = format!("{:x}", Sha256::digest(&bytes));
        let lock_path = plan.package.join(crate::spore::LOCK_NAME);
        let lock = crate::spore::Lock::parse(
            &std::fs::read_to_string(&lock_path)
                .with_context(|| format!("read image lock {}", lock_path.display()))?,
        )
        .with_context(|| format!("parse image lock {}", lock_path.display()))?;
        if lock.id != manifest.spore.id {
            bail!(
                "image lock names {:?}, manifest names {:?}",
                lock.id,
                manifest.spore.id
            );
        }
        let base_digest = lock.digest;
        let records_linked = plan
            .host_interfaces()
            .iter()
            .any(|interface| interface.starts_with("soil:records/"));
        if records_linked && records.is_none() {
            bail!("native image imports soil:records but no records binding is configured");
        }

        let mut config = Config::new();
        config.wasm_component_model(true);
        config.epoch_interruption(true);
        let engine = Engine::new(&config)?;
        let component = Component::new(&engine, &bytes)
            .map_err(anyhow::Error::from)
            .context("compile live image component")?;

        let handler: ImageHandler = Arc::new(Mutex::new(ImageHandlerState::default()));
        let mut activation_store = vfs_root.map(ActivationStore::open).transpose()?;
        let mut generation = 1;
        let mut activation = None;
        let mut desired = None;
        if let Some(store) = activation_store.as_mut()
            && let Some(current) =
                store.current(&manifest.spore.id, &base_digest, &module_sha256)?
        {
            desired = Some(current.view(None));
            // A record that arrived by VFS sync is desired state, not a local
            // execution grant. Only the image principal that made the record
            // may replay it without an explicit `(activate)`.
            if current.actor == principal {
                generation = current.generation;
                if let Some(value) = current.value {
                    if value > MAX_PATCH_VALUE {
                        bail!("active patch value {value} exceeds the bound {MAX_PATCH_VALUE}");
                    }
                    let mut state = handler
                        .lock()
                        .map_err(|_| anyhow::anyhow!("handler lock poisoned"))?;
                    state.override_value = Some(value);
                    state.last_patch_actor = Some(current.actor.clone());
                }
                activation = Some(current.view(None));
            }
        }
        let mut builder =
            WasiHostBuilder::new(WasiHostPolicy::default()).image_handler(handler.clone());
        if let Some(binding) = records {
            builder = builder.records_book(RecordsBookHost::open(
                &binding.root,
                binding.book,
                binding.collection,
            )?);
        }

        let mut linker = Linker::<WasiHost>::new(&engine);
        wasmtime_wasi::p2::add_to_linker_sync(&mut linker)
            .map_err(anyhow::Error::from)
            .context("link WASI p2")?;
        crate::time::add_to_linker::<WasiHost>(&mut linker).context("link soil:time")?;
        if builder.has_records() {
            crate::records_host::add_to_linker::<WasiHost>(&mut linker)
                .context("link soil:records")?;
        }
        crate::image_handler::add_to_linker::<WasiHost>(&mut linker)
            .context("link loam:image/handler")?;

        let mut store = Store::new(&engine, builder.build()?);
        store.set_epoch_deadline(1);
        let instance = linker
            .instantiate(&mut store, &component)
            .map_err(anyhow::Error::from)
            .context("instantiate live image component")?;
        // Resolve once so a component that does not export the live surface
        // fails at start, not on the first REPL call.
        instance
            .get_typed_func::<(), (u32,)>(&mut store, "probe")
            .map_err(anyhow::Error::from)
            .context("live image must export probe: func() -> u32")?;

        Ok(Self {
            engine,
            store,
            instance,
            handler,
            module_sha256,
            spore_id: manifest.spore.id.clone(),
            base_digest,
            generation,
            records_linked,
            principal,
            activation_store,
            activation,
            desired,
        })
    }

    fn probe(&mut self) -> Result<u32> {
        self.store.set_epoch_deadline(1);
        arm_deadline(&self.engine);
        let probe = self
            .instance
            .get_typed_func::<(), (u32,)>(&mut self.store, "probe")
            .map_err(anyhow::Error::from)
            .context("live image lost probe export")?;
        let (value,) = probe
            .call(&mut self.store, ())
            .map_err(anyhow::Error::from)
            .context("call live image probe")?;
        Ok(value)
    }

    pub fn repl(
        &mut self,
        source: &str,
        actor: Option<&str>,
        expected_generation: Option<u64>,
    ) -> Result<serde_json::Value> {
        let Some(actor) = actor.filter(|actor| !actor.trim().is_empty()) else {
            bail!("image repl requires an authorized actor");
        };
        if actor != self.principal {
            bail!("image repl is not authorized for actor {actor:?}");
        }
        let command = parse_repl(source)?;
        match command {
            Repl::Inspect => Ok(serde_json::to_value(self.status())?),
            Repl::Call => Ok(serde_json::json!({
                "pid": std::process::id(),
                "generation": self.generation,
                "probe": self.probe()?,
            })),
            Repl::Clear => {
                self.check_generation(expected_generation)?;
                self.set_activation(actor, None)?;
                Ok(serde_json::to_value(self.status())?)
            }
            Repl::Patch { name, value } => {
                if name != "record-count" {
                    bail!("unknown live handler {name:?}");
                }
                if value > MAX_PATCH_VALUE {
                    bail!("patch value {value} exceeds the bound {MAX_PATCH_VALUE}");
                }
                self.check_generation(expected_generation)?;
                self.set_activation(actor, Some(value))?;
                Ok(serde_json::to_value(self.status())?)
            }
            Repl::Activate => {
                self.check_generation(expected_generation)?;
                let Some(store) = self.activation_store.as_mut() else {
                    bail!("activation requires a durable VFS record");
                };
                let (activated, view) = store.adopt(
                    &self.spore_id,
                    &self.base_digest,
                    &self.module_sha256,
                    actor,
                )?;
                self.apply_activation(&activated, Some(view))?;
                self.desired = self.activation.clone();
                Ok(serde_json::to_value(self.status())?)
            }
            Repl::Rollback => {
                self.check_generation(expected_generation)?;
                let Some(store) = self.activation_store.as_mut() else {
                    bail!("rollback requires a durable VFS activation");
                };
                let (activated, view) = store.rollback(
                    &self.spore_id,
                    &self.base_digest,
                    &self.module_sha256,
                    actor,
                )?;
                self.apply_activation(&activated, Some(view))?;
                self.desired = self.activation.clone();
                Ok(serde_json::to_value(self.status())?)
            }
        }
    }

    fn set_activation(&mut self, actor: &str, value: Option<u32>) -> Result<()> {
        if let Some(store) = self.activation_store.as_mut() {
            let (activated, view) = store.activate(
                &self.spore_id,
                &self.base_digest,
                &self.module_sha256,
                actor,
                value,
            )?;
            self.apply_activation(&activated, Some(view))?;
            self.desired = self.activation.clone();
            return Ok(());
        }
        {
            let mut state = self
                .handler
                .lock()
                .map_err(|_| anyhow::anyhow!("handler lock poisoned"))?;
            state.override_value = value;
            state.last_patch_actor = Some(actor.to_string());
        }
        self.generation = self.generation.saturating_add(1);
        Ok(())
    }

    fn apply_activation(
        &mut self,
        activated: &crate::live_activation::Activation,
        view: Option<ActivationView>,
    ) -> Result<()> {
        {
            let mut state = self
                .handler
                .lock()
                .map_err(|_| anyhow::anyhow!("handler lock poisoned"))?;
            state.override_value = activated.value;
            state.last_patch_actor = Some(activated.actor.clone());
        }
        self.generation = activated.generation;
        self.activation = view;
        Ok(())
    }

    fn check_generation(&self, expected: Option<u64>) -> Result<()> {
        if let Some(expected) = expected
            && expected != self.generation
        {
            bail!(
                "stale image generation: expected {expected}, current {}",
                self.generation
            );
        }
        Ok(())
    }

    pub fn status(&self) -> LiveStatus {
        let handler = self
            .handler
            .lock()
            .map(|state| state.clone())
            .unwrap_or_default();
        LiveStatus {
            pid: std::process::id(),
            generation: self.generation,
            module_sha256: self.module_sha256.clone(),
            handler,
            records_linked: self.records_linked,
            activation: self.activation.clone(),
            desired: self.desired.clone(),
        }
    }

    pub fn module_path(plan: &ImageHostPlan) -> Result<PathBuf> {
        let manifest = crate::spore::load_source(&plan.package)?;
        let module = manifest
            .module
            .as_ref()
            .context("native image package has no module")?;
        Ok(plan.package.join(&module.path))
    }
}

fn arm_deadline(engine: &Engine) {
    let engine = engine.clone();
    std::thread::spawn(move || {
        std::thread::sleep(CALL_DEADLINE);
        engine.increment_epoch();
    });
}

#[derive(Debug, PartialEq, Eq)]
enum Repl {
    Inspect,
    Call,
    Clear,
    Activate,
    Rollback,
    Patch { name: String, value: u32 },
}

/// A deliberately tiny REPL. It is not a Soil reader and it cannot reach a
/// capability: only these four commands are accepted.
fn parse_repl(source: &str) -> Result<Repl> {
    let source = source.trim();
    let inner = source
        .strip_prefix('(')
        .and_then(|rest| rest.strip_suffix(')'))
        .context("image repl expects a parenthesized command")?
        .trim();
    let mut parts = inner.split_whitespace();
    let head = parts.next().context("empty image repl command")?;
    let rest: Vec<&str> = parts.collect();
    match (head, rest.as_slice()) {
        ("inspect", []) => Ok(Repl::Inspect),
        ("call", []) => Ok(Repl::Call),
        ("clear", []) => Ok(Repl::Clear),
        ("activate", []) => Ok(Repl::Activate),
        ("rollback", []) => Ok(Repl::Rollback),
        ("patch", [name, value]) => Ok(Repl::Patch {
            name: (*name).to_string(),
            value: value.parse().context("patch value must be a u32")?,
        }),
        _ => bail!(
            "unsupported image repl command; use (inspect), (call), (clear), (activate), (rollback), or (patch NAME VALUE)"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repl_is_a_closed_vocabulary() {
        assert_eq!(parse_repl("(inspect)").unwrap(), Repl::Inspect);
        assert_eq!(parse_repl("(call)").unwrap(), Repl::Call);
        assert_eq!(parse_repl("(clear)").unwrap(), Repl::Clear);
        assert_eq!(parse_repl("(activate)").unwrap(), Repl::Activate);
        assert_eq!(parse_repl("(rollback)").unwrap(), Repl::Rollback);
        assert_eq!(
            parse_repl("(patch record-count 7)").unwrap(),
            Repl::Patch {
                name: "record-count".into(),
                value: 7
            }
        );
        assert!(parse_repl("(defun f (x) x)").is_err());
        assert!(parse_repl("(patch record-count -1)").is_err());
    }
}

#[cfg(test)]
mod live_tests {
    use super::*;
    use crate::command::plugin::PluginRegistry;
    use std::path::Path;

    const LIVE: &str = r#"
        (component
          (import "loam:image/handler@0.1.0"
            (instance $h
              (export "override" (func $override (result s32)))
              (export "value" (func $value (result u32)))
              (export "calls" (func $calls (result u64)))))
          (alias export $h "override" (func $override))
          (alias export $h "value" (func $value))
          (core func $override_core (canon lower (func $override)))
          (core func $value_core (canon lower (func $value)))
          (core module $m
            (import "" "override" (func $override (result i32)))
            (import "" "value" (func $value (result i32)))
            (func (export "probe") (result i32)
              call $override
              i32.const -1
              i32.eq
              if (result i32)
                i32.const 3
              else
                call $value
              end))
          (core instance $i
            (instantiate $m
              (with "" (instance
                (export "override" (func $override_core))
                (export "value" (func $value_core))))))
          (func (export "probe") (result u32)
            (canon lift (core func $i "probe"))))
    "#;

    fn package(root: &Path) -> PathBuf {
        let package = root.join("live");
        std::fs::create_dir_all(package.join("signatures")).unwrap();
        std::fs::write(package.join("module.wasm"), wat::parse_str(LIVE).unwrap()).unwrap();
        std::fs::write(
            package.join("spore.toml"),
            "schema = 1\n[spore]\nid = \"test.live\"\nname = \"live\"\nversion = \"0.1.0\"\nlicense = \"MIT\"\nsummary = \"live\"\n[engine]\nsoil = \">=0.1\"\ntarget = \"wasm32-wasip2\"\n[module]\npath = \"module.wasm\"\n[launch]\ndefault = \"native\"\nsurfaces = [\"native\"]\n[grants]\n\"loam:image\" = \"live handler\"\n",
        )
        .unwrap();
        let manifest = crate::spore::load_source(&package).unwrap();
        let lock = crate::spore::compute_lock(&package, &manifest).unwrap();
        std::fs::write(package.join("spore.lock"), lock.render()).unwrap();
        std::fs::write(package.join("signatures/test.asc"), b"test").unwrap();
        package
    }

    #[test]
    fn durable_patch_replays_after_restart_and_rolls_back() {
        let dir = tempfile::tempdir().unwrap();
        let package = package(dir.path());
        let vfs = dir.path().join("vfs");
        let plan = ImageHostPlan::build(&package, &PluginRegistry::empty()).unwrap();
        let actor = "test@example.invalid";

        let mut image = LiveImage::start(&plan, None, Some(actor), Some(&vfs)).unwrap();
        assert_eq!(image.repl("(call)", Some(actor), None).unwrap()["probe"], 3);
        let patched = image
            .repl("(patch record-count 7)", Some(actor), Some(1))
            .unwrap();
        assert_eq!(patched["generation"], 2);
        assert!(patched["activation"]["patch_id"].is_string());
        drop(image);

        let mut image = LiveImage::start(&plan, None, Some(actor), Some(&vfs)).unwrap();
        let replayed = image.repl("(call)", Some(actor), None).unwrap();
        assert_eq!(replayed["probe"], 7);
        assert_eq!(replayed["generation"], 2);
        let rolled = image.repl("(rollback)", Some(actor), Some(2)).unwrap();
        assert_eq!(rolled["generation"], 3);
        assert_eq!(rolled["handler"]["override_value"], serde_json::Value::Null);
        assert_eq!(image.repl("(call)", Some(actor), None).unwrap()["probe"], 3);
        drop(image);

        let image = LiveImage::start(&plan, None, Some(actor), Some(&vfs)).unwrap();
        let after = image.status();
        assert_eq!(after.generation, 3);
        assert_eq!(after.handler.override_value, None);
    }

    #[test]
    fn an_incompatible_patch_is_refused_at_start() {
        let dir = tempfile::tempdir().unwrap();
        let package = package(dir.path());
        let vfs = dir.path().join("vfs");
        let plan = ImageHostPlan::build(&package, &PluginRegistry::empty()).unwrap();
        let actor = "test@example.invalid";
        let mut store = ActivationStore::open(&vfs).unwrap();
        let module = {
            let image = LiveImage::start(&plan, None, Some(actor), None).unwrap();
            image.status().module_sha256
        };
        store
            .activate("test.live", &"0".repeat(64), &module, actor, Some(9))
            .unwrap();
        let error = match LiveImage::start(&plan, None, Some(actor), Some(&vfs)) {
            Ok(_) => panic!("an incompatible patch must not start"),
            Err(error) => error,
        };
        assert!(
            error.to_string().contains("incompatible activation"),
            "{error:#}"
        );
    }

    #[test]
    fn a_synced_patch_is_desired_until_the_local_principal_activates_it() {
        let dir = tempfile::tempdir().unwrap();
        let package = package(dir.path());
        let vfs = dir.path().join("vfs");
        let plan = ImageHostPlan::build(&package, &PluginRegistry::empty()).unwrap();
        let author = "a@example.invalid";
        let node = "b@example.invalid";
        let mut store = ActivationStore::open(&vfs).unwrap();
        let module = {
            let image = LiveImage::start(&plan, None, Some(author), None).unwrap();
            image.status().module_sha256
        };
        let base = crate::spore::Lock::parse(
            &std::fs::read_to_string(package.join(crate::spore::LOCK_NAME)).unwrap(),
        )
        .unwrap()
        .digest;
        store
            .activate("test.live", &base, &module, author, Some(9))
            .unwrap();

        let mut image = LiveImage::start(&plan, None, Some(node), Some(&vfs)).unwrap();
        assert!(image.status().desired.is_some());
        assert!(image.status().activation.is_none());
        assert_eq!(image.repl("(call)", Some(node), None).unwrap()["probe"], 3);
        let active = image.repl("(activate)", Some(node), None).unwrap();
        assert_eq!(active["handler"]["override_value"], 9);
        assert_eq!(image.repl("(call)", Some(node), None).unwrap()["probe"], 9);
        drop(image);

        let mut image = LiveImage::start(&plan, None, Some(node), Some(&vfs)).unwrap();
        assert_eq!(image.repl("(call)", Some(node), None).unwrap()["probe"], 9);
    }

    #[test]
    fn same_store_sees_a_safe_point_patch() {
        let dir = tempfile::tempdir().unwrap();
        let package = package(dir.path());
        let plan = ImageHostPlan::build(&package, &PluginRegistry::empty()).unwrap();
        assert!(plan.refused.is_empty());
        assert_eq!(plan.host_interfaces(), vec!["loam:image/handler@0.1.0"]);
        let mut image = LiveImage::start(&plan, None, Some("test@example.invalid"), None).unwrap();
        let before = image
            .repl("(call)", Some("test@example.invalid"), None)
            .unwrap();
        assert_eq!(before["probe"], 3);
        let patched = image
            .repl(
                "(patch record-count 7)",
                Some("test@example.invalid"),
                Some(1),
            )
            .unwrap();
        assert_eq!(patched["generation"], 2);
        assert_eq!(patched["pid"], before["pid"]);
        let after = image
            .repl("(call)", Some("test@example.invalid"), None)
            .unwrap();
        assert_eq!(after["probe"], 7);
        assert_eq!(after["pid"], before["pid"]);
        assert_eq!(after["generation"], 2);
        assert!(
            image
                .repl(
                    "(patch record-count 8)",
                    Some("test@example.invalid"),
                    Some(1)
                )
                .is_err()
        );
        assert!(
            image
                .repl("(defun f (x) x)", Some("test@example.invalid"), None)
                .is_err()
        );
        assert!(image.repl("(call)", None, None).is_err());
    }
}
