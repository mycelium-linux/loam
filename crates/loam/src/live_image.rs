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
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use serde::Serialize;
use sha2::{Digest, Sha256};
use wasmtime::{
    Engine, Store,
    component::{Component, Instance, Linker},
};

wasmtime::component::bindgen!({
    path: "../../wit/loam-image.wit",
    world: "source-runner",
});

use crate::{
    command::RecordsBinding,
    host::{WasiHost, WasiHostBuilder},
    image::ImageHostPlan,
    image_handler::{ImageHandler, ImageHandlerState},
    live_activation::{ActivationStore, ActivationView, MAX_PATCH_VALUE},
    live_replacement::{ReplacementStore, View as ReplacementView},
    policy::WasiHostPolicy,
    records_host::RecordsBookHost,
};

const CALL_DEADLINE: Duration = Duration::from_secs(5);
const MAX_REPL_BYTES: usize = 4096;
const MAX_SOURCE_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageScope {
    Inspect,
    Call,
    Eval,
    Checkpoint,
    Restore,
    Attach,
    Patch,
    Activate,
    Rollback,
    Replace,
}

impl ImageScope {
    fn parse(value: &str) -> Result<Self> {
        match value {
            "inspect" => Ok(Self::Inspect),
            "call" => Ok(Self::Call),
            "eval" => Ok(Self::Eval),
            "checkpoint" => Ok(Self::Checkpoint),
            "restore" => Ok(Self::Restore),
            "attach" => Ok(Self::Attach),
            "patch" => Ok(Self::Patch),
            "activate" => Ok(Self::Activate),
            "rollback" => Ok(Self::Rollback),
            "replace" => Ok(Self::Replace),
            other => bail!("unknown image scope {other:?}"),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Inspect => "inspect",
            Self::Call => "call",
            Self::Eval => "eval",
            Self::Checkpoint => "checkpoint",
            Self::Restore => "restore",
            Self::Attach => "attach",
            Self::Patch => "patch",
            Self::Activate => "activate",
            Self::Rollback => "rollback",
            Self::Replace => "replace",
        }
    }
}

#[derive(Debug, Clone)]
pub struct LivePolicy {
    pub scopes: Vec<ImageScope>,
    pub signing_key: Option<String>,
    pub trusted_patch_keys: Vec<String>,
}

impl LivePolicy {
    pub fn all() -> Self {
        Self {
            scopes: vec![
                ImageScope::Inspect,
                ImageScope::Call,
                ImageScope::Eval,
                ImageScope::Checkpoint,
                ImageScope::Restore,
                ImageScope::Attach,
                ImageScope::Patch,
                ImageScope::Activate,
                ImageScope::Rollback,
                ImageScope::Replace,
            ],
            signing_key: None,
            trusted_patch_keys: Vec::new(),
        }
    }

    pub fn read_only() -> Self {
        Self {
            scopes: vec![
                ImageScope::Inspect,
                ImageScope::Call,
                ImageScope::Eval,
                ImageScope::Attach,
            ],
            signing_key: None,
            trusted_patch_keys: Vec::new(),
        }
    }

    pub fn from_parts(
        scopes: Option<Vec<String>>,
        signing_key: Option<String>,
        trusted_patch_keys: Vec<String>,
    ) -> Result<Self> {
        let scopes = scopes
            .map(|values| {
                values
                    .iter()
                    .map(|value| ImageScope::parse(value))
                    .collect()
            })
            .transpose()?
            .unwrap_or_else(|| Self::read_only().scopes);
        Ok(Self {
            scopes,
            signing_key: signing_key.filter(|key| !key.trim().is_empty()),
            trusted_patch_keys: trusted_patch_keys
                .into_iter()
                .filter(|key| !key.trim().is_empty())
                .collect(),
        })
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct LiveStatus {
    pub instance: String,
    pub scopes: Vec<String>,
    pub pid: u32,
    pub generation: u64,
    pub module_sha256: String,
    pub base_module_sha256: String,
    pub handler: ImageHandlerState,
    pub records_linked: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activation: Option<ActivationView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub desired: Option<ActivationView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub desired_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replacement: Option<ReplacementView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replacement_error: Option<String>,
}

pub struct LiveImage {
    engine: Engine,
    store: Store<WasiHost>,
    instance: Instance,
    linker: Linker<WasiHost>,
    handler: ImageHandler,
    instance_id: String,
    module_sha256: String,
    base_module_sha256: String,
    base_module_bytes: Vec<u8>,
    artifact_sha256: String,
    spore_id: String,
    base_digest: String,
    generation: u64,
    records_linked: bool,
    principal: String,
    activation_store: Option<ActivationStore>,
    activation: Option<ActivationView>,
    desired: Option<ActivationView>,
    desired_error: Option<String>,
    replacement_store: Option<ReplacementStore>,
    replacement: Option<ReplacementView>,
    replacement_error: Option<String>,
    scopes: Vec<ImageScope>,
    /// Present when the image module exports `loam:image/source@0.1.0`.
    source: Option<wasmtime::component::ComponentExportIndex>,
}

/// Build the one Wasmtime engine shared by native images in a daemon.
///
/// The engine owns compilation caches and configuration; each image still gets
/// its own Store, instance, linker and handler state. Sharing it avoids
/// reinitializing a runtime per image without sharing guest memory or authority.
pub fn shared_engine() -> Result<Engine> {
    let mut config = crate::wasmtime_config();
    config.epoch_interruption(true);
    Engine::new(&config).map_err(anyhow::Error::from)
}

impl LiveImage {
    pub fn start(
        plan: &ImageHostPlan,
        records: Option<RecordsBinding>,
        bus: Option<Arc<dyn crate::unibus::Bus>>,
        principal: Option<&str>,
        vfs_root: Option<&std::path::Path>,
        policy: &LivePolicy,
    ) -> Result<Self> {
        Self::start_with_engine(
            plan,
            records,
            bus,
            principal,
            vfs_root,
            policy,
            shared_engine()?,
        )
    }

    /// Start a native image on an already-created engine.
    ///
    /// A daemon uses this to share one engine across isolated images. The
    /// engine is not authority: grants, Stores, linkers and principals remain
    /// per image.
    pub fn start_with_engine(
        plan: &ImageHostPlan,
        records: Option<RecordsBinding>,
        bus: Option<Arc<dyn crate::unibus::Bus>>,
        principal: Option<&str>,
        vfs_root: Option<&std::path::Path>,
        policy: &LivePolicy,
        engine: Engine,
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
        let unibus_linked = plan
            .host_interfaces()
            .iter()
            .any(|interface| interface.starts_with("soil:unibus/"));
        if unibus_linked && bus.is_none() {
            bail!("native image imports soil:unibus but no unibus binding is configured");
        }

        let component = Component::new(&engine, &bytes)
            .map_err(anyhow::Error::from)
            .context("compile live image component")?;

        let providers = plan.provider_registry();
        let sidecar = multi_sidecar(&engine, &plan.providers)?
            .map(|sidecar| Box::new(sidecar) as Box<dyn crate::command::plugin_ipc::Backend>);
        let handler: ImageHandler = Arc::new(Mutex::new(ImageHandlerState::default()));
        let mut activation_store = vfs_root
            .map(|root| {
                ActivationStore::open_with(
                    root,
                    policy.signing_key.clone(),
                    policy.trusted_patch_keys.clone(),
                )
            })
            .transpose()?;
        let mut generation = 1;
        let mut activation = None;
        let mut desired = None;
        let mut desired_error = None;
        if let Some(store) = activation_store.as_mut() {
            // A stale, unsigned, or otherwise unusable desired record must not
            // brick the image. Start the built-in implementation and surface
            // the refusal; mutations still fail closed against the record.
            match store.current(&manifest.spore.id, &base_digest, &module_sha256) {
                Ok(Some(current)) => {
                    desired = Some(current.view(None));
                    // A record that arrived by VFS sync is desired state, not a
                    // local execution grant. Only the image principal that made
                    // the record may replay it without an explicit `(activate)`.
                    if current.actor == principal {
                        generation = current.generation;
                        if let Some(value) = current.value {
                            if value > MAX_PATCH_VALUE {
                                bail!(
                                    "active patch value {value} exceeds the bound {MAX_PATCH_VALUE}"
                                );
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
                Ok(None) => {}
                Err(error) => desired_error = Some(format!("{error:#}")),
            }
        }
        let mut builder =
            WasiHostBuilder::new(WasiHostPolicy::default()).image_handler(handler.clone());
        if let Some(sidecar) = sidecar {
            builder = builder.plugin_ipc(sidecar);
        }
        if let Some(binding) = records {
            builder = builder.records_book(RecordsBookHost::open(
                &binding.root,
                binding.book,
                binding.collection,
            )?);
        }
        if let Some(bus) = bus {
            builder = builder.bus(bus);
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
        if unibus_linked {
            crate::unibus::add_to_linker::<WasiHost>(&mut linker).context("link soil:unibus")?;
        }
        crate::image_handler::add_to_linker::<WasiHost>(&mut linker)
            .context("link loam:image/handler")?;
        if builder.has_plugin_ipc() {
            crate::command::plugin_ipc::add_to_linker::<WasiHost>(&mut linker)
                .context("link loam:plugin/ipc")?;
        }

        let mut store = Store::new(&engine, builder.build()?);
        store.set_epoch_deadline(1);
        let allowed: Vec<String> = plan
            .imports
            .iter()
            .map(|import| import.grant.clone())
            .collect();
        if !plan.imports.is_empty() {
            providers
                .link_allowed(&engine, &mut linker, &mut store, &component, &allowed)
                .context("link resolved image providers")?;
        }
        let mut instance = linker
            .instantiate(&mut store, &component)
            .map_err(anyhow::Error::from)
            .context("instantiate live image component")?;
        let source = instance.get_export_index(&mut store, None, "loam:image/source@0.1.0");
        if source.is_none() {
            // A compiled live image may use the bounded handler surface only.
            // A source image instead exports loam:image/source and owns its
            // own evaluator.
            instance
                .get_typed_func::<(), (u32,)>(&mut store, "probe")
                .map_err(anyhow::Error::from)
                .context("live image must export probe: func() -> u32 or loam:image/source")?;
        }

        let mut replacement_store = vfs_root.map(ReplacementStore::open).transpose()?;
        let mut replacement = None;
        let mut replacement_error = None;
        let mut active_sha = module_sha256.clone();
        if let Some(replacement_store) = replacement_store.as_mut() {
            match replacement_store.current(&manifest.spore.id, &base_digest, &module_sha256) {
                Ok(Some(current)) => {
                    if current.actor == principal {
                        let artifact = if current.artifact_sha256 == module_sha256 {
                            None
                        } else {
                            Some(replacement_store.artifact(&current.artifact_sha256)?)
                        };
                        let active_bytes = artifact.as_deref().unwrap_or(&bytes);
                        let active_component = Component::new(&engine, active_bytes)
                            .map_err(anyhow::Error::from)
                            .context("compile replacement component")?;
                        let candidate = linker
                            .instantiate(&mut store, &active_component)
                            .map_err(anyhow::Error::from)
                            .context("instantiate replacement component")?;
                        candidate
                            .get_typed_func::<(), (u32,)>(&mut store, "probe")
                            .map_err(anyhow::Error::from)
                            .context("replacement must export probe: func() -> u32")?;
                        if let Some(state) = current.state {
                            candidate
                                .get_typed_func::<(u64,), ()>(&mut store, "state-restore")
                                .map_err(anyhow::Error::from)
                                .context("replacement activation has state but no state-restore")?
                                .call(&mut store, (state,))
                                .map_err(anyhow::Error::from)
                                .context("restore replacement state")?;
                        }
                        instance = candidate;
                        active_sha = current.artifact_sha256.clone();
                        generation = generation.max(current.generation);
                        replacement = Some(current.view());
                    } else {
                        replacement_error = Some(
                            "replacement activation was authored by another principal; local activation is required"
                                .to_string(),
                        );
                    }
                }
                Ok(None) => {}
                Err(error) => replacement_error = Some(format!("{error:#}")),
            }
        }

        let started_ms = now_ms();
        let mut hasher = Sha256::new();
        hasher.update(manifest.spore.id.as_bytes());
        hasher.update(b"\0");
        hasher.update(base_digest.as_bytes());
        hasher.update(b"\0");
        hasher.update(active_sha.as_bytes());
        hasher.update(b"\0");
        hasher.update(std::process::id().to_be_bytes());
        hasher.update(b"\0");
        hasher.update(started_ms.to_be_bytes());
        let instance_id = format!("{:x}", hasher.finalize());
        Ok(Self {
            engine,
            store,
            instance,
            linker,
            handler,
            instance_id,
            module_sha256: active_sha.clone(),
            base_module_sha256: module_sha256,
            base_module_bytes: bytes,
            artifact_sha256: active_sha,
            spore_id: manifest.spore.id.clone(),
            base_digest,
            generation,
            records_linked,
            principal,
            activation_store,
            activation,
            desired,
            desired_error,
            replacement_store,
            replacement,
            replacement_error,
            scopes: policy.scopes.clone(),
            source,
        })
    }

    fn stage_component(&mut self, bytes: &[u8], state: Option<u64>) -> Result<Instance> {
        let component = Component::new(&self.engine, bytes)
            .map_err(anyhow::Error::from)
            .context("compile replacement component")?;
        let instance = self
            .linker
            .instantiate(&mut self.store, &component)
            .map_err(anyhow::Error::from)
            .context("instantiate replacement component")?;
        instance
            .get_typed_func::<(), (u32,)>(&mut self.store, "probe")
            .map_err(anyhow::Error::from)
            .context("replacement must export probe: func() -> u32")?;
        if let Some(state) = state {
            instance
                .get_typed_func::<(u64,), ()>(&mut self.store, "state-restore")
                .map_err(anyhow::Error::from)
                .context("replacement has state but no state-restore")?
                .call(&mut self.store, (state,))
                .map_err(anyhow::Error::from)
                .context("restore replacement state")?;
        }
        Ok(instance)
    }

    fn state_save(&mut self) -> Result<Option<u64>> {
        let Ok(save) = self
            .instance
            .get_typed_func::<(), (u64,)>(&mut self.store, "state-save")
        else {
            return Ok(None);
        };
        let (state,) = save
            .call(&mut self.store, ())
            .map_err(anyhow::Error::from)
            .context("call live image state-save")?;
        Ok(Some(state))
    }

    fn replace_artifact(&mut self, path: &str, expected_sha: &str, actor: &str) -> Result<()> {
        let bytes =
            std::fs::read(path).with_context(|| format!("read replacement artifact {path}"))?;
        if bytes.len() > crate::live_replacement::MAX_ARTIFACT_BYTES {
            bail!("replacement artifact exceeds the artifact bound");
        }
        let sha = format!("{:x}", Sha256::digest(&bytes));
        if sha != expected_sha {
            bail!("replacement artifact fingerprint mismatch: expected {expected_sha}, got {sha}");
        }
        let state = self.state_save()?;
        let instance = self.stage_component(&bytes, state)?;
        let Some(store) = self.replacement_store.as_mut() else {
            bail!("compiled replacement requires a durable VFS root");
        };
        let (_, version) = store.current_with_version(
            &self.spore_id,
            &self.base_digest,
            &self.base_module_sha256,
        )?;
        store.put_artifact(&sha, &bytes)?;
        let parent = self
            .replacement
            .as_ref()
            .map(|view| view.artifact_sha256.clone())
            .unwrap_or_else(|| self.base_module_sha256.clone());
        let (activated, view, _) = store.activate(
            &self.spore_id,
            &self.base_digest,
            &self.base_module_sha256,
            &sha,
            Some(parent),
            actor,
            version,
            self.generation.saturating_add(1),
            state,
        )?;
        self.instance = instance;
        self.module_sha256 = sha.clone();
        self.artifact_sha256 = sha;
        self.generation = activated.generation;
        self.replacement = Some(view);
        self.replacement_error = None;
        Ok(())
    }

    fn rollback_replacement(&mut self, actor: &str) -> Result<()> {
        let state = self.state_save()?;
        let Some(store) = self.replacement_store.as_mut() else {
            bail!("compiled rollback requires a durable VFS root");
        };
        let (activated, view, bytes) = store.rollback(
            &self.spore_id,
            &self.base_digest,
            &self.base_module_sha256,
            actor,
            self.generation.saturating_add(1),
            state,
        )?;
        let base = self.base_module_bytes.clone();
        let instance = if bytes.is_empty() {
            self.stage_component(&base, state)?
        } else {
            self.stage_component(&bytes, state)?
        };
        self.instance = instance;
        self.module_sha256 = activated.artifact_sha256.clone();
        self.artifact_sha256 = activated.artifact_sha256.clone();
        self.generation = activated.generation;
        self.replacement = Some(view);
        self.replacement_error = None;
        Ok(())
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

    #[cfg(test)]
    fn guest_state(&mut self) -> Result<u32> {
        self.store.set_epoch_deadline(1);
        arm_deadline(&self.engine);
        let guest = self
            .instance
            .get_typed_func::<(), (u32,)>(&mut self.store, "guest-state")
            .map_err(anyhow::Error::from)
            .context("live image lost guest-state export")?;
        let (value,) = guest
            .call(&mut self.store, ())
            .map_err(anyhow::Error::from)
            .context("call live image guest-state")?;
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
        if source.len() > MAX_SOURCE_BYTES {
            bail!("image source exceeds the {MAX_SOURCE_BYTES}-byte bound");
        }
        let command = parse_repl(source)?;
        let required = command.scope();
        if !self.scopes.contains(&required) {
            bail!(
                "image repl scope {:?} is not granted for this image",
                required.as_str()
            );
        }
        match command {
            Repl::Inspect => Ok(serde_json::to_value(self.status())?),
            Repl::Call => Ok(serde_json::json!({
                "pid": std::process::id(),
                "instance": self.instance_id,
                "generation": self.generation,
                "probe": self.probe()?,
            })),
            Repl::Eval(source) => self.source_eval(&source),
            Repl::Checkpoint => self.source_checkpoint(),
            Repl::Restore(checkpoint) => self.source_restore(&checkpoint),
            Repl::Attach => self.source_attach(),
            Repl::Clear => {
                self.check_generation(expected_generation)?;
                self.set_activation(actor, None)?;
                Ok(serde_json::to_value(self.status())?)
            }
            Repl::Replace {
                path,
                artifact_sha256,
            } => {
                self.check_generation(expected_generation)?;
                self.replace_artifact(&path, &artifact_sha256, actor)?;
                Ok(serde_json::to_value(self.status())?)
            }
            Repl::ReplaceRollback => {
                self.check_generation(expected_generation)?;
                self.rollback_replacement(actor)?;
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
                    &self.base_module_sha256,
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
                    &self.base_module_sha256,
                    actor,
                )?;
                self.apply_activation(&activated, Some(view))?;
                self.desired = self.activation.clone();
                Ok(serde_json::to_value(self.status())?)
            }
        }
    }

    fn source_interface(&self) -> Result<wasmtime::component::ComponentExportIndex> {
        self.source
            .context("live image does not export loam:image/source")
    }

    fn source_call(
        &mut self,
        function: &str,
        params: &[wasmtime::component::Val],
    ) -> Result<wasmtime::component::Val> {
        let interface = self.source_interface()?;
        let index = self
            .instance
            .get_export_index(&mut self.store, Some(&interface), function)
            .with_context(|| format!("live image source has no {function}"))?;
        let func = self
            .instance
            .get_func(&mut self.store, index)
            .with_context(|| format!("live image source {function} is not a function"))?;
        let mut results = vec![wasmtime::component::Val::Bool(false)];
        func.call(&mut self.store, params, &mut results)
            .map_err(anyhow::Error::from)
            .with_context(|| format!("call live image source {function}"))?;
        Ok(results.pop().expect("one source result"))
    }

    fn source_result(result: wasmtime::component::Val) -> Result<String> {
        use wasmtime::component::Val;
        match result {
            Val::Result(Ok(Some(value))) => match *value {
                Val::String(value) => Ok(value),
                other => bail!("source result was {other:?}, expected string"),
            },
            Val::Result(Err(Some(value))) => match *value {
                Val::String(message) => bail!("{message}"),
                Val::Enum(name) => bail!("source {name}"),
                other => bail!("source error {other:?}"),
            },
            Val::Result(Err(None)) => bail!("source error"),
            other => bail!("source returned {other:?}, expected result"),
        }
    }

    fn source_limits() -> wasmtime::component::Val {
        use wasmtime::component::Val;
        Val::Record(vec![
            ("max-source-bytes".into(), Val::U32(MAX_SOURCE_BYTES as u32)),
            (
                "timeout-ms".into(),
                Val::U32(CALL_DEADLINE.as_millis() as u32),
            ),
        ])
    }

    fn source_eval(&mut self, source: &str) -> Result<serde_json::Value> {
        use wasmtime::component::Val;
        self.store.set_epoch_deadline(1);
        arm_deadline(&self.engine);
        let value = self.source_call(
            "eval",
            &[
                Val::String("default".into()),
                Val::String(source.to_string()),
                Self::source_limits(),
            ],
        )?;
        Ok(serde_json::json!({
            "session": "default",
            "result": Self::source_result(value)?,
        }))
    }

    fn source_checkpoint(&mut self) -> Result<serde_json::Value> {
        use wasmtime::component::Val;
        let value = self.source_call("checkpoint", &[Val::String("default".into())])?;
        Ok(serde_json::json!({
            "session": "default",
            "checkpoint": Self::source_result(value)?,
        }))
    }

    fn source_restore(&mut self, checkpoint: &str) -> Result<serde_json::Value> {
        use wasmtime::component::Val;
        let value = self.source_call(
            "restore",
            &[
                Val::String("default".into()),
                Val::String(checkpoint.to_string()),
            ],
        )?;
        Ok(serde_json::json!({
            "session": "default",
            "restored": Self::source_result(value)?,
        }))
    }

    fn source_attach(&mut self) -> Result<serde_json::Value> {
        use wasmtime::component::Val;
        let value = self.source_call("attach", &[Val::String("default".into())])?;
        Ok(serde_json::json!({
            "session": "default",
            "attached": Self::source_result(value)?,
        }))
    }

    fn set_activation(&mut self, actor: &str, value: Option<u32>) -> Result<()> {
        if let Some(store) = self.activation_store.as_mut() {
            let (activated, view) = store.activate(
                &self.spore_id,
                &self.base_digest,
                &self.base_module_sha256,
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
        if activated.value.is_some_and(|value| value > MAX_PATCH_VALUE) {
            bail!("active patch value exceeds the bound {MAX_PATCH_VALUE}");
        }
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
            instance: self.instance_id.clone(),
            scopes: self
                .scopes
                .iter()
                .map(|scope| scope.as_str().to_string())
                .collect(),
            pid: std::process::id(),
            generation: self.generation,
            module_sha256: self.module_sha256.clone(),
            base_module_sha256: self.base_module_sha256.clone(),
            handler,
            records_linked: self.records_linked,
            activation: self.activation.clone(),
            desired: self.desired.clone(),
            desired_error: self.desired_error.clone(),
            replacement: self.replacement.clone(),
            replacement_error: self.replacement_error.clone(),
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

/// One native-sidecar adapter per resolved provider, routed by the provider's
/// exported function names. A single sidecar remains the common case; two
/// providers in one image no longer silently share the first sidecar.
struct MultiSidecar {
    routes: Vec<(
        std::collections::BTreeSet<String>,
        crate::command::plugin_ipc::Sidecar,
    )>,
}

impl crate::command::plugin_ipc::Backend for MultiSidecar {
    fn request(
        &mut self,
        method: &str,
        payload: &[u8],
    ) -> Result<Vec<u8>, crate::command::plugin_ipc::ipc::Error> {
        let mut chosen = None;
        for (index, (methods, _)) in self.routes.iter().enumerate() {
            if methods.contains(method) {
                if chosen.is_some() {
                    return Err(crate::command::plugin_ipc::ipc::Error::Invalid);
                }
                chosen = Some(index);
            }
        }
        let Some(index) = chosen else {
            return Err(crate::command::plugin_ipc::ipc::Error::Unavailable);
        };
        self.routes[index].1.request(method, payload)
    }
}

fn provider_methods(engine: &Engine, module: &Path) -> Result<std::collections::BTreeSet<String>> {
    let component = wasmtime::component::Component::from_file(engine, module)
        .map_err(anyhow::Error::from)
        .with_context(|| format!("compile image provider {}", module.display()))?;
    let mut methods = std::collections::BTreeSet::new();
    for (name, item) in component.component_type().exports(engine) {
        let wasmtime::component::types::ComponentItem::ComponentInstance(instance) = item.ty else {
            continue;
        };
        if !name.contains(':') {
            continue;
        }
        for (function, item) in instance.exports(engine) {
            if matches!(
                item.ty,
                wasmtime::component::types::ComponentItem::ComponentFunc(_)
            ) {
                methods.insert(function.to_string());
            }
        }
    }
    Ok(methods)
}

fn multi_sidecar(
    engine: &Engine,
    entries: &[crate::command::plugin::PluginEntry],
) -> Result<Option<MultiSidecar>> {
    let mut routes = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for entry in entries {
        let Some(program) = entry.native.as_deref() else {
            continue;
        };
        if !seen.insert(entry.module.clone()) {
            continue;
        }
        let path = Path::new(program);
        let local = entry.package.join(path);
        let (program, cwd) = if path.is_absolute() || local.is_file() {
            (local.display().to_string(), Some(entry.package.clone()))
        } else {
            (program.to_string(), Some(entry.package.clone()))
        };
        let methods = provider_methods(engine, &entry.module)?;
        let sidecar = crate::command::plugin_ipc::Sidecar::spawn(&program, &[], cwd.as_deref())?;
        routes.push((methods, sidecar));
    }
    Ok((!routes.is_empty()).then(|| MultiSidecar { routes }))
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
    Eval(String),
    Checkpoint,
    Restore(String),
    Attach,
    Clear,
    Activate,
    Rollback,
    Replace {
        path: String,
        artifact_sha256: String,
    },
    ReplaceRollback,
    Patch {
        name: String,
        value: u32,
    },
}

impl Repl {
    fn scope(&self) -> ImageScope {
        match self {
            Self::Inspect => ImageScope::Inspect,
            Self::Call => ImageScope::Call,
            Self::Eval(_) => ImageScope::Eval,
            Self::Checkpoint => ImageScope::Checkpoint,
            Self::Restore(_) => ImageScope::Restore,
            Self::Attach => ImageScope::Attach,
            Self::Clear | Self::Patch { .. } => ImageScope::Patch,
            Self::Activate => ImageScope::Activate,
            Self::Rollback => ImageScope::Rollback,
            Self::Replace { .. } | Self::ReplaceRollback => ImageScope::Replace,
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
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
        ("checkpoint", []) => Ok(Repl::Checkpoint),
        ("attach", []) => Ok(Repl::Attach),
        ("restore", [value]) => {
            let value = value
                .strip_prefix('"')
                .and_then(|value| value.strip_suffix('"'))
                .unwrap_or(value);
            if value.is_empty()
                || value.len() > MAX_SOURCE_BYTES * 2
                || !value.bytes().all(|byte| byte.is_ascii_hexdigit())
            {
                bail!("restore needs a hex checkpoint");
            }
            Ok(Repl::Restore(value.to_string()))
        }
        ("clear", []) => Ok(Repl::Clear),
        ("activate", []) => Ok(Repl::Activate),
        ("rollback", []) => Ok(Repl::Rollback),
        ("rollback-artifact", []) => Ok(Repl::ReplaceRollback),
        ("replace", [path, sha]) => {
            if path.len() > MAX_REPL_BYTES
                || sha.len() != 64
                || !sha.bytes().all(|byte| byte.is_ascii_hexdigit())
            {
                bail!("replace needs a bounded path and a 64-hex artifact sha");
            }
            Ok(Repl::Replace {
                path: (*path).to_string(),
                artifact_sha256: (*sha).to_ascii_lowercase(),
            })
        }
        ("patch", [name, value]) => Ok(Repl::Patch {
            name: (*name).to_string(),
            value: value.parse().context("patch value must be a u32")?,
        }),
        (
            "inspect" | "call" | "checkpoint" | "restore" | "attach" | "clear" | "activate"
            | "rollback" | "rollback-artifact" | "replace" | "patch",
            _,
        ) => bail!(
            "unsupported image admin command; use (inspect), (call), (checkpoint), (restore HEX), (attach), (clear), (activate), (rollback), (rollback-artifact), (replace PATH SHA256), or (patch NAME VALUE)"
        ),
        _ => Ok(Repl::Eval(source.to_string())),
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
        assert_eq!(
            parse_repl("(defun f (x) x)").unwrap(),
            Repl::Eval("(defun f (x) x)".into())
        );
        assert_eq!(parse_repl("(checkpoint)").unwrap(), Repl::Checkpoint);
        assert_eq!(parse_repl("(attach)").unwrap(), Repl::Attach);
        assert_eq!(
            parse_repl("(restore 00ff)").unwrap(),
            Repl::Restore("00ff".into())
        );
        assert!(parse_repl("(restore not-hex)").is_err());
        assert!(parse_repl("(patch record-count -1)").is_err());
        assert!(parse_repl("(patch record-count nope)").is_err());
        assert!(parse_repl("(patch record-count 7 8)").is_err());
        let sha = "a".repeat(64);
        assert_eq!(
            parse_repl(&format!("(replace /tmp/a.wasm {sha})")).unwrap(),
            Repl::Replace {
                path: "/tmp/a.wasm".into(),
                artifact_sha256: sha,
            }
        );
        assert_eq!(
            parse_repl("(rollback-artifact)").unwrap(),
            Repl::ReplaceRollback
        );
        assert!(parse_repl("(replace /tmp/a.wasm short)").is_err());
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
            (global $guest_hits (mut i32) (i32.const 0))
            (func (export "probe") (result i32)
              global.get $guest_hits
              i32.const 1
              i32.add
              global.set $guest_hits
              call $override
              i32.const -1
              i32.eq
              if (result i32)
                i32.const 3
              else
                call $value
              end)
            (func (export "guest-state") (result i32)
              global.get $guest_hits)
            (func (export "state-save") (result i64)
              global.get $guest_hits
              i64.extend_i32_u)
            (func (export "state-restore") (param i64)
              local.get 0
              i32.wrap_i64
              global.set $guest_hits))
          (core instance $i
            (instantiate $m
              (with "" (instance
                (export "override" (func $override_core))
                (export "value" (func $value_core))))))
          (func (export "probe") (result u32)
            (canon lift (core func $i "probe")))
          (func (export "guest-state") (result u32)
            (canon lift (core func $i "guest-state")))
          (func (export "state-save") (result u64)
            (canon lift (core func $i "state-save")))
          (func (export "state-restore") (param "value" u64)
            (canon lift (core func $i "state-restore"))))
    "#;

    fn package_with(root: &Path, name: &str, wat: &str, grants: &str) -> PathBuf {
        let package = root.join(name);
        std::fs::create_dir_all(package.join("signatures")).unwrap();
        std::fs::write(package.join("module.wasm"), wat::parse_str(wat).unwrap()).unwrap();
        std::fs::write(
            package.join("spore.toml"),
            format!(
                "schema = 1\n[spore]\nid = \"test.{name}\"\nname = \"{name}\"\nversion = \"0.1.0\"\nlicense = \"MIT\"\nsummary = \"live\"\n[engine]\nsoil = \">=0.1\"\ntarget = \"wasm32-wasip2\"\n[module]\npath = \"module.wasm\"\n[launch]\ndefault = \"native\"\nsurfaces = [\"native\"]\n[grants]\n\"loam:image\" = \"live handler\"\n{grants}"
            ),
        )
        .unwrap();
        let manifest = crate::spore::load_source(&package).unwrap();
        let lock = crate::spore::compute_lock(&package, &manifest).unwrap();
        std::fs::write(package.join("spore.lock"), lock.render()).unwrap();
        std::fs::write(package.join("signatures/test.asc"), b"test").unwrap();
        package
    }

    fn package(root: &Path) -> PathBuf {
        package_with(root, "live", LIVE, "")
    }

    fn unibus_package(root: &Path) -> PathBuf {
        let wat = LIVE.replacen(
            "(component",
            "(component\n          (import \"soil:unibus/bus@0.1.0\" (instance $bus))",
            1,
        );
        package_with(
            root,
            "live-unibus",
            &wat,
            "\"soil:unibus\" = \"live bus\"\n",
        )
    }

    #[test]
    fn two_images_share_one_engine_but_keep_isolated_stores() {
        let dir = tempfile::tempdir().unwrap();
        let first = package_with(dir.path(), "first-image", LIVE, "");
        let second = package_with(dir.path(), "second-image", LIVE, "");
        let registry = PluginRegistry::empty();
        let first_plan = ImageHostPlan::build(&first, &registry).unwrap();
        let second_plan = ImageHostPlan::build(&second, &registry).unwrap();
        let engine = shared_engine().unwrap();
        let a = LiveImage::start_with_engine(
            &first_plan,
            None,
            None,
            Some("person@example.test"),
            None,
            &LivePolicy::all(),
            engine.clone(),
        )
        .unwrap();
        let b = LiveImage::start_with_engine(
            &second_plan,
            None,
            None,
            Some("person@example.test"),
            None,
            &LivePolicy::all(),
            engine,
        )
        .unwrap();
        // Same engine and module bytes, but distinct Store/instance tokens.
        assert_eq!(a.status().module_sha256, b.status().module_sha256);
        assert_ne!(a.status().instance, b.status().instance);
    }

    #[test]
    fn unibus_host_import_fails_closed_without_a_bus_binding() {
        let dir = tempfile::tempdir().unwrap();
        let package = unibus_package(dir.path());
        let plan = ImageHostPlan::build(&package, &PluginRegistry::empty()).unwrap();
        assert!(
            plan.host_interfaces()
                .iter()
                .any(|interface| interface.starts_with("soil:unibus/"))
        );
        let error = LiveImage::start(
            &plan,
            None,
            None,
            Some("test@example.invalid"),
            None,
            &LivePolicy::all(),
        )
        .err()
        .expect("unibus import without a bus must fail");
        assert!(
            format!("{error:#}").contains("soil:unibus"),
            "error names the missing binding: {error:#}"
        );
    }

    #[test]
    fn durable_patch_replays_after_restart_and_rolls_back() {
        let dir = tempfile::tempdir().unwrap();
        let package = package(dir.path());
        let vfs = dir.path().join("vfs");
        let plan = ImageHostPlan::build(&package, &PluginRegistry::empty()).unwrap();
        let actor = "test@example.invalid";

        let mut image = LiveImage::start(
            &plan,
            None,
            None,
            Some(actor),
            Some(&vfs),
            &LivePolicy::all(),
        )
        .unwrap();
        assert_eq!(image.repl("(call)", Some(actor), None).unwrap()["probe"], 3);
        let patched = image
            .repl("(patch record-count 7)", Some(actor), Some(1))
            .unwrap();
        assert_eq!(patched["generation"], 2);
        assert!(patched["activation"]["patch_id"].is_string());
        drop(image);

        let mut image = LiveImage::start(
            &plan,
            None,
            None,
            Some(actor),
            Some(&vfs),
            &LivePolicy::all(),
        )
        .unwrap();
        let replayed = image.repl("(call)", Some(actor), None).unwrap();
        assert_eq!(replayed["probe"], 7);
        assert_eq!(replayed["generation"], 2);
        let rolled = image.repl("(rollback)", Some(actor), Some(2)).unwrap();
        assert_eq!(rolled["generation"], 3);
        assert_eq!(rolled["handler"]["override_value"], serde_json::Value::Null);
        assert_eq!(image.repl("(call)", Some(actor), None).unwrap()["probe"], 3);
        drop(image);

        let image = LiveImage::start(
            &plan,
            None,
            None,
            Some(actor),
            Some(&vfs),
            &LivePolicy::all(),
        )
        .unwrap();
        let after = image.status();
        assert_eq!(after.generation, 3);
        assert_eq!(after.handler.override_value, None);
    }

    #[test]
    fn an_incompatible_patch_is_surfaced_without_bricking_start() {
        let dir = tempfile::tempdir().unwrap();
        let package = package(dir.path());
        let vfs = dir.path().join("vfs");
        let plan = ImageHostPlan::build(&package, &PluginRegistry::empty()).unwrap();
        let actor = "test@example.invalid";
        let mut store = ActivationStore::open(&vfs).unwrap();
        let module = {
            let image =
                LiveImage::start(&plan, None, None, Some(actor), None, &LivePolicy::all()).unwrap();
            image.status().module_sha256
        };
        store
            .activate("test.live", &"0".repeat(64), &module, actor, Some(9))
            .unwrap();
        let mut image = LiveImage::start(
            &plan,
            None,
            None,
            Some(actor),
            Some(&vfs),
            &LivePolicy::all(),
        )
        .unwrap();
        let status = image.status();
        assert!(
            status
                .desired_error
                .as_deref()
                .is_some_and(|error| error.contains("incompatible activation")),
            "{:?}",
            status.desired_error
        );
        assert_eq!(image.repl("(call)", Some(actor), None).unwrap()["probe"], 3);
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
            let image = LiveImage::start(&plan, None, None, Some(author), None, &LivePolicy::all())
                .unwrap();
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

        let mut image = LiveImage::start(
            &plan,
            None,
            None,
            Some(node),
            Some(&vfs),
            &LivePolicy::all(),
        )
        .unwrap();
        assert!(image.status().desired.is_some());
        assert!(image.status().activation.is_none());
        assert_eq!(image.repl("(call)", Some(node), None).unwrap()["probe"], 3);
        let active = image.repl("(activate)", Some(node), None).unwrap();
        assert_eq!(active["handler"]["override_value"], 9);
        assert_eq!(image.repl("(call)", Some(node), None).unwrap()["probe"], 9);
        drop(image);

        let mut image = LiveImage::start(
            &plan,
            None,
            None,
            Some(node),
            Some(&vfs),
            &LivePolicy::all(),
        )
        .unwrap();
        assert_eq!(image.repl("(call)", Some(node), None).unwrap()["probe"], 9);
    }

    #[test]
    fn scoped_policy_denies_mutation_without_the_patch_scope() {
        let dir = tempfile::tempdir().unwrap();
        let package = package(dir.path());
        let plan = ImageHostPlan::build(&package, &PluginRegistry::empty()).unwrap();
        let actor = "test@example.invalid";
        let policy = LivePolicy {
            scopes: vec![ImageScope::Inspect, ImageScope::Call],
            signing_key: None,
            trusted_patch_keys: Vec::new(),
        };
        let mut image = LiveImage::start(&plan, None, None, Some(actor), None, &policy).unwrap();
        assert!(image.repl("(inspect)", Some(actor), None).is_ok());
        let error = image
            .repl("(patch record-count 7)", Some(actor), Some(1))
            .unwrap_err();
        assert!(error.to_string().contains("scope \"patch\" is not granted"));
    }

    #[test]
    fn a_trusted_patch_key_rejects_an_unsigned_local_patch() {
        let dir = tempfile::tempdir().unwrap();
        let package = package(dir.path());
        let vfs = dir.path().join("vfs");
        let plan = ImageHostPlan::build(&package, &PluginRegistry::empty()).unwrap();
        let actor = "test@example.invalid";
        let policy = LivePolicy {
            scopes: LivePolicy::all().scopes,
            signing_key: None,
            trusted_patch_keys: vec!["0000000000000000000000000000000000000000".into()],
        };
        let mut image =
            LiveImage::start(&plan, None, None, Some(actor), Some(&vfs), &policy).unwrap();
        let error = image
            .repl("(patch record-count 7)", Some(actor), Some(1))
            .unwrap_err();
        assert!(error.to_string().contains("unsigned"), "{error:#}");
    }

    #[test]
    fn a_memory_bus_links_and_serves_the_guest_import() {
        use crate::unibus::{BusHost, MemoryBus, bus as unibus_api};

        let dir = tempfile::tempdir().unwrap();
        let package = unibus_package(dir.path());
        let plan = ImageHostPlan::build(&package, &PluginRegistry::empty()).unwrap();
        assert!(
            plan.host_interfaces()
                .iter()
                .any(|interface| interface.starts_with("soil:unibus/"))
        );
        let bus = Arc::new(MemoryBus::default());
        let _image = LiveImage::start(
            &plan,
            None,
            Some(bus.clone()),
            Some("test@example.invalid"),
            None,
            &LivePolicy::all(),
        )
        .unwrap();
        let mut host = BusHost::new(Some(bus));
        let receipt = unibus_api::Host::publish(
            &mut host,
            "test.event.v1".into(),
            br#"{"ok":true}"#.to_vec(),
            None,
            0,
        )
        .unwrap();
        assert!(!receipt.request_id.is_empty());
        let page =
            unibus_api::Host::poll(&mut host, vec!["test.event.v1".into()], None, 8).unwrap();
        assert_eq!(page.frames.len(), 1);
        assert_eq!(page.frames[0].body, br#"{"ok":true}"#);
    }

    #[test]
    fn a_real_disposable_router_serves_bus_host_publish_and_poll() {
        use crate::unibus::{Bus, BusHost, UnibusBus, bus as unibus_api};
        use std::net::{TcpListener, TcpStream};
        use std::process::{Child, Command, Stdio};
        use std::time::{Duration, Instant};

        let Some(router_bin) = std::env::var_os("LOAM_UNIBUS_ROUTER") else {
            eprintln!("skip: set LOAM_UNIBUS_ROUTER to an unibus-router binary");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        std::fs::write(
            dir.path().join("publisher.token"),
            "publisher-token-0123456789abcdef0123456789abcdef",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("consumer.token"),
            "consumer-token-0123456789abcdef0123456789abcdef",
        )
        .unwrap();
        let config = serde_json::json!({
            "installation_id": "loam-live-test",
            "listen": format!("127.0.0.1:{port}"),
            "allow_insecure_lan": false,
            "routes": [{
                "kind": "loam.test.event.v1",
                "target": {"mode": "capability", "name": "loam-test-consumer"}
            }],
            "nodes": [
                {
                    "producer_id": "loam-test-publisher",
                    "token_file": "publisher.token",
                    "zones": ["default"],
                    "capabilities": ["loam-test-publisher"],
                    "publishes": ["loam.test.event.v1"],
                    "publish_zones": ["default"]
                },
                {
                    "producer_id": "loam-test-consumer",
                    "token_file": "consumer.token",
                    "zones": ["default"],
                    "capabilities": ["loam-test-consumer"],
                    "publishes": []
                }
            ]
        });
        std::fs::write(dir.path().join("router.json"), config.to_string()).unwrap();
        let mut child: Child = Command::new(router_bin)
            .arg(dir.path().join("router.json"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let wait = Instant::now() + Duration::from_secs(5);
        while TcpStream::connect(("127.0.0.1", port)).is_err() {
            assert!(Instant::now() < wait, "router did not bind loopback port");
            std::thread::sleep(Duration::from_millis(20));
        }

        let publisher_config = dir.path().join("publisher.json");
        let consumer_config = dir.path().join("consumer.json");
        std::fs::write(
            &publisher_config,
            serde_json::json!({
                "installation_id": "loam-live-test",
                "producer_id": "loam-test-publisher",
                "hub_endpoint": format!("127.0.0.1:{port}"),
                "token_file": "publisher.token",
                "zones": ["default"],
                "capabilities": ["loam-test-publisher"],
                "schema_version": 2
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            &consumer_config,
            serde_json::json!({
                "installation_id": "loam-live-test",
                "producer_id": "loam-test-consumer",
                "hub_endpoint": format!("127.0.0.1:{port}"),
                "token_file": "consumer.token",
                "zones": ["default"],
                "capabilities": ["loam-test-consumer"],
                "schema_version": 2
            })
            .to_string(),
        )
        .unwrap();

        let publisher = UnibusBus::from_config_file(&publisher_config).unwrap();
        let consumer = Arc::new(UnibusBus::from_config_file(&consumer_config).unwrap());
        let package = unibus_package(dir.path());
        let plan = ImageHostPlan::build(&package, &PluginRegistry::empty()).unwrap();
        let _image = LiveImage::start(
            &plan,
            None,
            Some(consumer.clone()),
            Some("test@example.invalid"),
            None,
            &LivePolicy::all(),
        )
        .unwrap();
        publisher
            .publish("loam.test.event.v1", br#"{"from":"router"}"#, None, 0)
            .unwrap();
        let mut host = BusHost::new(Some(consumer));
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let page =
                unibus_api::Host::poll(&mut host, vec!["loam.test.event.v1".into()], None, 8)
                    .unwrap();
            if let Some(frame) = page.frames.first() {
                assert_eq!(frame.body, br#"{"from":"router"}"#);
                break;
            }
            assert!(Instant::now() < deadline, "router did not deliver event");
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = child.kill();
        let _ = child.wait();
    }

    const GC_WAT: &str = r#"
        (component
          (import "loam:image/handler@0.1.0"
            (instance $h
              (export "override" (func $override (result s32)))
              (export "value" (func $value (result u32)))
              (export "calls" (func $calls (result u64)))))
          (alias export $h "override" (func $override))
          (core func $override_core (canon lower (func $override)))
          (core module $m
            (import "" "override" (func $override (result i32)))
            (type $box (struct (field i32)))
            (func (export "probe") (result i32)
              i32.const 7
              struct.new $box
              drop
              call $override
              drop
              i32.const 9))
          (core instance $i
            (instantiate $m
              (with "" (instance (export "override" (func $override_core))))))
          (func (export "probe") (result u32)
            (canon lift (core func $i "probe"))))
    "#;

    #[test]
    fn a_gc_component_runs_with_the_bounded_engine_config() {
        let dir = tempfile::tempdir().unwrap();
        let package = package_with(dir.path(), "gc", GC_WAT, "");
        let plan = ImageHostPlan::build(&package, &PluginRegistry::empty()).unwrap();
        let mut image = LiveImage::start(
            &plan,
            None,
            None,
            Some("test@example.invalid"),
            None,
            &LivePolicy::all(),
        )
        .unwrap();
        assert_eq!(
            image
                .repl("(call)", Some("test@example.invalid"), None)
                .unwrap()["probe"],
            9
        );
    }

    #[test]
    fn a_host_handler_patch_preserves_the_same_instance_and_guest_state() {
        let dir = tempfile::tempdir().unwrap();
        let package = package(dir.path());
        let plan = ImageHostPlan::build(&package, &PluginRegistry::empty()).unwrap();
        let mut image = LiveImage::start(
            &plan,
            None,
            None,
            Some("test@example.invalid"),
            None,
            &LivePolicy::all(),
        )
        .unwrap();
        assert_eq!(image.guest_state().unwrap(), 0);
        let before = image
            .repl("(call)", Some("test@example.invalid"), None)
            .unwrap();
        assert_eq!(before["probe"], 3);
        assert_eq!(image.guest_state().unwrap(), 1);
        let patched = image
            .repl(
                "(patch record-count 7)",
                Some("test@example.invalid"),
                Some(1),
            )
            .unwrap();
        assert_eq!(patched["instance"], before["instance"]);
        assert_eq!(patched["pid"], before["pid"]);
        let after = image
            .repl("(call)", Some("test@example.invalid"), None)
            .unwrap();
        assert_eq!(after["probe"], 7);
        assert_eq!(after["instance"], before["instance"]);
        assert_eq!(after["pid"], before["pid"]);
        assert_eq!(image.guest_state().unwrap(), 2);
    }

    #[cfg(feature = "vfs")]
    #[cfg(feature = "vfs")]
    #[test]
    fn a_generation_below_the_durable_fence_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let package = package(dir.path());
        let vfs = dir.path().join("vfs");
        let plan = ImageHostPlan::build(&package, &PluginRegistry::empty()).unwrap();
        let actor = "test@example.invalid";
        let module = {
            let image =
                LiveImage::start(&plan, None, None, Some(actor), None, &LivePolicy::all()).unwrap();
            image.status().module_sha256
        };
        let base = crate::spore::Lock::parse(
            &std::fs::read_to_string(package.join(crate::spore::LOCK_NAME)).unwrap(),
        )
        .unwrap()
        .digest;
        let mut raw = fungos_vfs::Vfs::open(&vfs).unwrap();
        raw.put(
            "loam/images/test.live/activation.json",
            serde_json::to_string(&serde_json::json!({
                "schema": 1,
                "spore": "test.live",
                "base_digest": base,
                "module_sha256": module,
                "generation": 1,
                "patch_id": null,
                "patch_digest": null,
                "actor": actor,
                "created_at_ms": 0,
                "value": null
            }))
            .unwrap()
            .as_bytes(),
            "application/json",
            fungos_vfs::Expect::Any,
        )
        .unwrap();
        let mut image = LiveImage::start(
            &plan,
            None,
            None,
            Some(actor),
            Some(&vfs),
            &LivePolicy::all(),
        )
        .unwrap();
        let status = image.status();
        assert!(
            status
                .desired_error
                .as_deref()
                .is_some_and(|error| error.contains("below the first durable fence")),
            "{:?}",
            status.desired_error
        );
        assert_eq!(image.repl("(call)", Some(actor), None).unwrap()["probe"], 3);
    }

    #[test]
    fn a_malformed_persisted_patch_is_surfaced_without_bricking_start() {
        let dir = tempfile::tempdir().unwrap();
        let package = package(dir.path());
        let vfs = dir.path().join("vfs");
        let plan = ImageHostPlan::build(&package, &PluginRegistry::empty()).unwrap();
        let actor = "test@example.invalid";
        let module = {
            let image =
                LiveImage::start(&plan, None, None, Some(actor), None, &LivePolicy::all()).unwrap();
            image.status().module_sha256
        };
        let base = crate::spore::Lock::parse(
            &std::fs::read_to_string(package.join(crate::spore::LOCK_NAME)).unwrap(),
        )
        .unwrap()
        .digest;
        let mut store = ActivationStore::open(&vfs).unwrap();
        let (_, view) = store
            .activate("test.live", &base, &module, actor, Some(7))
            .unwrap();
        let patch_id = view.patch_id.unwrap();
        let mut raw = fungos_vfs::Vfs::open(&vfs).unwrap();
        raw.put(
            &format!("loam/images/test.live/patches/{patch_id}.json"),
            b"{ this is not patch json",
            "application/json",
            fungos_vfs::Expect::Any,
        )
        .unwrap();
        let mut image = LiveImage::start(
            &plan,
            None,
            None,
            Some(actor),
            Some(&vfs),
            &LivePolicy::all(),
        )
        .unwrap();
        let status = image.status();
        assert!(
            status
                .desired_error
                .as_deref()
                .is_some_and(|error| error.contains("parse patch")),
            "{:?}",
            status.desired_error
        );
        assert_eq!(image.repl("(call)", Some(actor), None).unwrap()["probe"], 3);
    }

    fn stateless_replacement_wat() -> Vec<u8> {
        let wat = LIVE
            .replace(
                "\n            (func (export \"state-save\") (result i64)\n              global.get $guest_hits\n              i64.extend_i32_u)\n            (func (export \"state-restore\") (param i64)\n              local.get 0\n              i32.wrap_i64\n              global.set $guest_hits)",
                "",
            )
            .replace(
                "\n          (func (export \"state-save\") (result u64)\n            (canon lift (core func $i \"state-save\")))\n          (func (export \"state-restore\") (param \"value\" u64)\n            (canon lift (core func $i \"state-restore\")))",
                "",
            )
            .replace("i32.const 3", "i32.const 4");
        wat::parse_str(wat).unwrap()
    }

    fn replacement_wat() -> Vec<u8> {
        wat::parse_str(LIVE.replace("i32.const 3", "i32.const 4")).unwrap()
    }

    #[test]
    fn compiled_artifact_replacement_preserves_image_identity_and_host_state() {
        let dir = tempfile::tempdir().unwrap();
        let package = package(dir.path());
        let vfs = dir.path().join("vfs");
        let replacement_path = dir.path().join("replacement.wasm");
        let replacement = replacement_wat();
        std::fs::write(&replacement_path, &replacement).unwrap();
        let replacement_sha = format!("{:x}", Sha256::digest(&replacement));
        let plan = ImageHostPlan::build(&package, &PluginRegistry::empty()).unwrap();
        let actor = "test@example.invalid";
        let mut image = LiveImage::start(
            &plan,
            None,
            None,
            Some(actor),
            Some(&vfs),
            &LivePolicy::all(),
        )
        .unwrap();
        let base_sha = image.status().module_sha256;
        let before = image.repl("(call)", Some(actor), None).unwrap();
        assert_eq!(before["probe"], 3);
        let patched = image
            .repl("(patch record-count 7)", Some(actor), Some(1))
            .unwrap();
        assert_eq!(patched["generation"], 2);
        let replaced = image
            .repl(
                &format!("(replace {} {replacement_sha})", replacement_path.display()),
                Some(actor),
                Some(2),
            )
            .unwrap();
        assert_eq!(replaced["generation"], 3);
        assert_eq!(replaced["instance"], before["instance"]);
        assert_eq!(replaced["pid"], before["pid"]);
        assert_eq!(replaced["module_sha256"], replacement_sha);
        assert_eq!(image.guest_state().unwrap(), 1);
        assert_eq!(image.repl("(call)", Some(actor), None).unwrap()["probe"], 7);
        assert_eq!(image.guest_state().unwrap(), 2);
        assert_eq!(
            image.repl("(call)", Some(actor), None).unwrap()["instance"],
            before["instance"]
        );
        let stale = image
            .repl(
                &format!("(replace {} {replacement_sha})", replacement_path.display()),
                Some(actor),
                Some(2),
            )
            .unwrap_err();
        assert!(
            stale.to_string().contains("stale image generation"),
            "{stale:#}"
        );
        drop(image);

        let mut image = LiveImage::start(
            &plan,
            None,
            None,
            Some(actor),
            Some(&vfs),
            &LivePolicy::all(),
        )
        .unwrap();
        let status = image.status();
        assert_eq!(status.generation, 3);
        assert_eq!(status.module_sha256, replacement_sha);
        assert_eq!(image.guest_state().unwrap(), 1);
        assert_eq!(image.repl("(call)", Some(actor), None).unwrap()["probe"], 7);
        assert_eq!(image.guest_state().unwrap(), 2);
        let rolled = image
            .repl("(rollback-artifact)", Some(actor), Some(3))
            .unwrap();
        assert_eq!(rolled["generation"], 4);
        assert_eq!(rolled["module_sha256"], base_sha);
        assert_eq!(image.guest_state().unwrap(), 2);
        assert_eq!(image.repl("(call)", Some(actor), None).unwrap()["probe"], 7);
        assert_eq!(image.guest_state().unwrap(), 3);
    }

    #[test]
    fn a_wrong_artifact_fingerprint_does_not_change_the_running_instance() {
        let dir = tempfile::tempdir().unwrap();
        let package = package(dir.path());
        let vfs = dir.path().join("vfs");
        let replacement_path = dir.path().join("replacement.wasm");
        std::fs::write(&replacement_path, replacement_wat()).unwrap();
        let plan = ImageHostPlan::build(&package, &PluginRegistry::empty()).unwrap();
        let actor = "test@example.invalid";
        let mut image = LiveImage::start(
            &plan,
            None,
            None,
            Some(actor),
            Some(&vfs),
            &LivePolicy::all(),
        )
        .unwrap();
        let before = image.repl("(call)", Some(actor), None).unwrap();
        let error = image
            .repl(
                &format!(
                    "(replace {} {})",
                    replacement_path.display(),
                    "0".repeat(64)
                ),
                Some(actor),
                Some(1),
            )
            .unwrap_err();
        assert!(
            error.to_string().contains("fingerprint mismatch"),
            "{error:#}"
        );
        let after = image.repl("(call)", Some(actor), None).unwrap();
        assert_eq!(after["instance"], before["instance"]);
        assert_eq!(after["generation"], before["generation"]);
        assert_eq!(after["probe"], 3);
    }

    #[test]
    fn compiled_replacement_runs_on_the_marbles_alpha_image() {
        let package = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/marbles-live");
        let plan = ImageHostPlan::build(&package, &PluginRegistry::empty()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let vfs = dir.path().join("vfs");
        let records = dir.path().join("records");
        std::fs::create_dir_all(&records).unwrap();
        let replacement_path = dir.path().join("replacement.wasm");
        let replacement = stateless_replacement_wat();
        std::fs::write(&replacement_path, &replacement).unwrap();
        let replacement_sha = format!("{:x}", Sha256::digest(&replacement));
        let actor = "marbles@example.test";
        let binding = || crate::command::RecordsBinding {
            root: records.clone(),
            book: "test/live".into(),
            collection: "records".into(),
        };
        let mut image = LiveImage::start(
            &plan,
            Some(binding()),
            None,
            Some(actor),
            Some(&vfs),
            &LivePolicy::all(),
        )
        .unwrap();
        let before = image.repl("(call)", Some(actor), None).unwrap();
        let base_sha = image.status().module_sha256;
        let patched = image
            .repl("(patch record-count 7)", Some(actor), Some(1))
            .unwrap();
        assert_eq!(patched["generation"], 2);
        let replaced = image
            .repl(
                &format!("(replace {} {replacement_sha})", replacement_path.display()),
                Some(actor),
                Some(2),
            )
            .unwrap();
        assert_eq!(replaced["generation"], 3);
        assert_eq!(replaced["instance"], before["instance"]);
        assert_eq!(replaced["pid"], before["pid"]);
        assert_eq!(image.repl("(call)", Some(actor), None).unwrap()["probe"], 7);
        drop(image);

        let mut image = LiveImage::start(
            &plan,
            Some(binding()),
            None,
            Some(actor),
            Some(&vfs),
            &LivePolicy::all(),
        )
        .unwrap();
        assert_eq!(image.status().generation, 3);
        assert_eq!(image.repl("(call)", Some(actor), None).unwrap()["probe"], 7);
        let rolled = image
            .repl("(rollback-artifact)", Some(actor), Some(3))
            .unwrap();
        assert_eq!(rolled["generation"], 4);
        assert_eq!(rolled["module_sha256"], base_sha);
        assert_eq!(image.repl("(call)", Some(actor), None).unwrap()["probe"], 7);
    }

    #[test]
    fn a_replacement_without_probe_is_refused_before_activation() {
        let dir = tempfile::tempdir().unwrap();
        let package = package(dir.path());
        let vfs = dir.path().join("vfs");
        let replacement_path = dir.path().join("empty.wasm");
        let bytes = wat::parse_str("(component)").unwrap();
        std::fs::write(&replacement_path, &bytes).unwrap();
        let sha = format!("{:x}", Sha256::digest(&bytes));
        let plan = ImageHostPlan::build(&package, &PluginRegistry::empty()).unwrap();
        let actor = "test@example.invalid";
        let mut image = LiveImage::start(
            &plan,
            None,
            None,
            Some(actor),
            Some(&vfs),
            &LivePolicy::all(),
        )
        .unwrap();
        let before = image.repl("(call)", Some(actor), None).unwrap();
        let error = image
            .repl(
                &format!("(replace {} {sha})", replacement_path.display()),
                Some(actor),
                Some(1),
            )
            .unwrap_err();
        assert!(error.to_string().contains("probe"), "{error:#}");
        let after = image.repl("(call)", Some(actor), None).unwrap();
        assert_eq!(after["instance"], before["instance"]);
        assert_eq!(after["probe"], before["probe"]);
        assert_eq!(after["generation"], before["generation"]);
    }

    #[test]
    fn same_store_sees_a_safe_point_patch() {
        let dir = tempfile::tempdir().unwrap();
        let package = package(dir.path());
        let plan = ImageHostPlan::build(&package, &PluginRegistry::empty()).unwrap();
        assert!(plan.refused.is_empty());
        assert_eq!(plan.host_interfaces(), vec!["loam:image/handler@0.1.0"]);
        let mut image = LiveImage::start(
            &plan,
            None,
            None,
            Some("test@example.invalid"),
            None,
            &LivePolicy::all(),
        )
        .unwrap();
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
