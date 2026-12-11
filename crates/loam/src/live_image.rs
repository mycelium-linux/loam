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
    image_projection::ImageProjection,
    mcp_projection::{Invocation, Policy, ProjectedFunction, Projection},
    policy::WasiHostPolicy,
    records_host::RecordsBookHost,
    vfs_host::VfsHost,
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
}

pub struct LiveImage {
    engine: Engine,
    store: Store<WasiHost>,
    instance: Instance,
    handler: ImageHandler,
    module_sha256: String,
    generation: u64,
    records_linked: bool,
    principal: String,
    desktop: Option<String>,
    module_bytes: Vec<u8>,
}

impl LiveImage {
    pub fn start(
        plan: &ImageHostPlan,
        records: Option<RecordsBinding>,
        principal: Option<&str>,
    ) -> Result<Self> {
        Self::start_with_projection(plan, records, principal, None, None)
    }

    /// Start a live image with a protocol-neutral projection of another image.
    /// `principal` and `desktop` are the authenticated caller context derived
    /// by the host, never arguments supplied by the guest.
    pub fn start_with_projection(
        plan: &ImageHostPlan,
        records: Option<RecordsBinding>,
        principal: Option<&str>,
        desktop: Option<&str>,
        projection: Option<Arc<dyn ImageProjection>>,
    ) -> Result<Self> {
        Self::start_with_projection_vfs(plan, records, principal, desktop, projection, None)
    }

    /// Start a native image with an optional VFS root for providers that import
    /// `soil:vfs` or `soil:vfs-mut`. The package itself is also visible read-only
    /// under `/work` so a compiled service runtime can load its Soil sources.
    pub fn start_with_projection_vfs(
        plan: &ImageHostPlan,
        records: Option<RecordsBinding>,
        principal: Option<&str>,
        desktop: Option<&str>,
        projection: Option<Arc<dyn ImageProjection>>,
        vfs_root: Option<PathBuf>,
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
        let mut builder =
            WasiHostBuilder::new(WasiHostPolicy::default()).image_handler(handler.clone());
        if let Some(projection) = projection {
            builder = builder.image_projection(projection);
        }
        if let Some(binding) = records {
            builder = builder.records_book(RecordsBookHost::open(
                &binding.root,
                binding.book,
                binding.collection,
            )?);
        }
        let needs_vfs = plan
            .host_interfaces()
            .iter()
            .any(|interface| interface.starts_with("soil:vfs"));
        if needs_vfs {
            let root = vfs_root
                .as_ref()
                .context("native image imports soil:vfs but no vfs root is configured")?;
            builder = builder.vfs(VfsHost::open(root).context("open VFS for native image")?);
        }
        builder = builder.preopen_read_only(&plan.package, "/work");

        let mut linker = Linker::<WasiHost>::new(&engine);
        wasmtime_wasi::p2::add_to_linker_sync(&mut linker)
            .map_err(anyhow::Error::from)
            .context("link WASI p2")?;
        crate::time::add_to_linker::<WasiHost>(&mut linker).context("link soil:time")?;
        if builder.has_records() {
            crate::records_host::add_to_linker::<WasiHost>(&mut linker)
                .context("link soil:records")?;
        }
        if builder.has_vfs() {
            crate::vfs_host::add_to_linker::<WasiHost>(&mut linker).context("link soil:vfs")?;
            if plan
                .host_interfaces()
                .iter()
                .any(|interface| interface.starts_with("soil:vfs-mut"))
            {
                crate::vfs_host::add_mutation_to_linker::<WasiHost>(&mut linker)
                    .context("link soil:vfs-mut")?;
            }
        }
        crate::image_handler::add_to_linker::<WasiHost>(&mut linker)
            .context("link loam:image/handler")?;
        if builder.has_image_projection() {
            crate::image_projection::add_to_linker::<WasiHost>(&mut linker)
                .context("link loam:image-project")?;
        }

        let mut store = Store::new(&engine, builder.build()?);
        store.set_epoch_deadline(1);
        let instance = linker
            .instantiate(&mut store, &component)
            .map_err(anyhow::Error::from)
            .context("instantiate live image component")?;
        // A projection target need not export the REPL probe. Resolve it on
        // first use; a service/provider image is still a valid live store.
        Ok(Self {
            engine,
            store,
            instance,
            handler,
            module_sha256,
            generation: 1,
            records_linked,
            principal,
            desktop: desktop.map(str::to_string),
            module_bytes: bytes,
        })
    }

    /// Decode the component's embedded WIT and apply an operator export policy.
    /// The policy is the authority; an export is not visible because it exists.
    pub fn projection(&self, policy: &Policy) -> Result<Projection> {
        Projection::build(&self.module_bytes, policy)
    }

    pub fn principal(&self) -> &str {
        &self.principal
    }

    pub fn desktop(&self) -> Option<&str> {
        self.desktop.as_deref()
    }

    /// Raw protocol-neutral catalog for another Soil application.
    pub fn raw_catalog(&self) -> Result<Vec<ProjectedFunction>> {
        Ok(Projection::build_all(&self.module_bytes)?
            .functions()
            .to_vec())
    }

    /// Raw typed invocation with no MCP content mapping. The host primitive
    /// that calls this is responsible for caller policy.
    pub fn raw_invoke(&mut self, tool: &str, arguments: &serde_json::Value) -> Result<Invocation> {
        let projection = Projection::build_all(&self.module_bytes)?;
        projection.invoke(
            &mut self.store,
            &self.instance,
            tool,
            arguments,
            None,
            self.generation,
        )
    }

    /// Authorized exports for one policy, without invoking anything.
    pub fn exports(
        &self,
        policy: &Policy,
        actor: &str,
        desktop: &str,
    ) -> Result<Vec<ProjectedFunction>> {
        if actor != self.principal {
            bail!("image exports are not authorized for actor {actor:?}");
        }
        policy.authorize(actor, desktop)?;
        Ok(self.projection(policy)?.functions().to_vec())
    }

    /// Invoke one policy-authorized WIT export through the live Store. The
    /// component still sees only the host capabilities linked at start; this
    /// does not add a grant or instantiate a second component.
    pub fn invoke(
        &mut self,
        policy: &Policy,
        actor: &str,
        desktop: &str,
        tool: &str,
        arguments: &serde_json::Value,
        expected_generation: Option<u64>,
    ) -> Result<(Invocation, serde_json::Value)> {
        if actor != self.principal {
            bail!("image invocation is not authorized for actor {actor:?}");
        }
        policy.authorize(actor, desktop)?;
        let projection = self.projection(policy)?;
        let invocation = projection.invoke(
            &mut self.store,
            &self.instance,
            tool,
            arguments,
            expected_generation,
            self.generation,
        )?;
        let rendered = projection.render(&invocation)?;
        Ok((invocation, rendered))
    }

    fn probe(&mut self) -> Result<u32> {
        self.store.set_epoch_deadline(1);
        arm_deadline(&self.engine);
        let probe = self
            .instance
            .get_typed_func::<(), (u32,)>(&mut self.store, "probe")
            .map_err(anyhow::Error::from)
            .context("live image has no probe export")?;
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
                {
                    let mut state = self
                        .handler
                        .lock()
                        .map_err(|_| anyhow::anyhow!("handler lock poisoned"))?;
                    state.override_value = None;
                    state.last_patch_actor = Some(actor.to_string());
                }
                self.generation = self.generation.saturating_add(1);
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
                {
                    let mut state = self
                        .handler
                        .lock()
                        .map_err(|_| anyhow::anyhow!("handler lock poisoned"))?;
                    state.override_value = Some(value);
                    state.last_patch_actor = Some(actor.to_string());
                }
                self.generation = self.generation.saturating_add(1);
                Ok(serde_json::to_value(self.status())?)
            }
        }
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

pub(crate) fn arm_deadline(engine: &Engine) {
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
        ("patch", [name, value]) => Ok(Repl::Patch {
            name: (*name).to_string(),
            value: value.parse().context("patch value must be a u32")?,
        }),
        _ => bail!(
            "unsupported image repl command; use (inspect), (call), (clear), or (patch NAME VALUE)"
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

    const PROJECTION: &str = include_str!("../fixtures/projection/module.wat");

    fn projection_package(root: &Path) -> PathBuf {
        let package = root.join("projection");
        std::fs::create_dir_all(package.join("signatures")).unwrap();
        std::fs::write(
            package.join("module.wasm"),
            wat::parse_str(PROJECTION).unwrap(),
        )
        .unwrap();
        std::fs::write(
            package.join("spore.toml"),
            "schema = 1\n[spore]\nid = \"test.projection\"\nname = \"projection\"\nversion = \"0.1.0\"\nlicense = \"MIT\"\nsummary = \"projection fixture\"\n[engine]\nsoil = \">=0.1\"\ntarget = \"wasm32-wasip2\"\n[module]\npath = \"module.wasm\"\n[launch]\ndefault = \"native\"\nsurfaces = [\"native\"]\n[grants]\n\"loam:image\" = \"live handler\"\n",
        )
        .unwrap();
        let manifest = crate::spore::load_source(&package).unwrap();
        let lock = crate::spore::compute_lock(&package, &manifest).unwrap();
        std::fs::write(package.join("spore.lock"), lock.render()).unwrap();
        std::fs::write(package.join("signatures/test.asc"), b"test").unwrap();
        package
    }

    fn projection_policy() -> crate::mcp_projection::Policy {
        use crate::mcp_projection::{Content, Effect, ExportPolicy, Policy};
        use std::collections::BTreeMap;
        let export = |function: &str, content: Content, mime: Option<&str>| ExportPolicy {
            interface: "test:projection/api@0.1.0".into(),
            function: function.into(),
            effect: Effect::Read,
            content,
            mime_type: mime.map(str::to_string),
            max_bytes: 64,
        };
        Policy {
            schema_version: 1,
            principals: BTreeMap::from([("test@example.invalid".into(), vec!["fpl".into()])]),
            exports: vec![
                export("count", Content::Json, None),
                export("echo", Content::Json, None),
                export("shot", Content::Image, Some("image/png")),
                export("tone", Content::Audio, Some("audio/wav")),
                export("link", Content::ResourceLink, None),
            ],
        }
    }

    #[test]
    fn generic_wit_invocation_and_rich_content() {
        let dir = tempfile::tempdir().unwrap();
        let package = projection_package(dir.path());
        let plan = ImageHostPlan::build(&package, &PluginRegistry::empty()).unwrap();
        let mut image = LiveImage::start(&plan, None, Some("test@example.invalid")).unwrap();
        let policy = projection_policy();
        let exports = image
            .exports(&policy, "test@example.invalid", "fpl")
            .unwrap();
        assert_eq!(exports.len(), 5);
        assert!(exports.iter().any(|export| export.function == "shot"
            && export.content == crate::mcp_projection::Content::Image));

        let (count, rendered) = image
            .invoke(
                &policy,
                "test@example.invalid",
                "fpl",
                "test_projection_api_0_1_0_count",
                &serde_json::json!({}),
                None,
            )
            .unwrap();
        assert_eq!(count.value, serde_json::json!(7));
        assert_eq!(rendered["structuredContent"]["value"], 7);

        let (echo, _) = image
            .invoke(
                &policy,
                "test@example.invalid",
                "fpl",
                "test_projection_api_0_1_0_echo",
                &serde_json::json!({"s": "hello"}),
                None,
            )
            .unwrap();
        assert_eq!(echo.value, serde_json::json!("hello"));

        let (shot, rendered) = image
            .invoke(
                &policy,
                "test@example.invalid",
                "fpl",
                "test_projection_api_0_1_0_shot",
                &serde_json::json!({}),
                None,
            )
            .unwrap();
        assert_eq!(
            shot.value,
            serde_json::json!([137, 80, 78, 71, 13, 10, 26, 10])
        );
        assert_eq!(rendered["content"][0]["type"], "image");
        assert_eq!(rendered["content"][0]["mimeType"], "image/png");

        let (tone, rendered) = image
            .invoke(
                &policy,
                "test@example.invalid",
                "fpl",
                "test_projection_api_0_1_0_tone",
                &serde_json::json!({}),
                None,
            )
            .unwrap();
        assert_eq!(
            tone.value,
            serde_json::json!([137, 80, 78, 71, 13, 10, 26, 10])
        );
        assert_eq!(rendered["content"][0]["type"], "audio");
        assert_eq!(rendered["content"][0]["mimeType"], "audio/wav");

        let (link, rendered) = image
            .invoke(
                &policy,
                "test@example.invalid",
                "fpl",
                "test_projection_api_0_1_0_link",
                &serde_json::json!({}),
                None,
            )
            .unwrap();
        assert_eq!(link.value, serde_json::json!("vfs://x"));
        assert_eq!(rendered["content"][0]["type"], "resource_link");
        assert_eq!(rendered["content"][0]["uri"], "vfs://x");
    }

    #[test]
    fn projection_denies_stale_cross_actor_and_unlisted() {
        let dir = tempfile::tempdir().unwrap();
        let package = projection_package(dir.path());
        let plan = ImageHostPlan::build(&package, &PluginRegistry::empty()).unwrap();
        let mut image = LiveImage::start(&plan, None, Some("test@example.invalid")).unwrap();
        let policy = projection_policy();
        assert!(
            image
                .invoke(
                    &policy,
                    "other@example.invalid",
                    "fpl",
                    "test_projection_api_0_1_0_count",
                    &serde_json::json!({}),
                    None,
                )
                .is_err()
        );
        assert!(
            image
                .invoke(
                    &policy,
                    "test@example.invalid",
                    "other-desktop",
                    "test_projection_api_0_1_0_count",
                    &serde_json::json!({}),
                    None,
                )
                .is_err()
        );
        assert!(
            image
                .invoke(
                    &policy,
                    "test@example.invalid",
                    "fpl",
                    "test_projection_api_0_1_0_absent",
                    &serde_json::json!({}),
                    None,
                )
                .is_err()
        );
        assert!(
            image
                .invoke(
                    &policy,
                    "test@example.invalid",
                    "fpl",
                    "test_projection_api_0_1_0_count",
                    &serde_json::json!({}),
                    Some(99),
                )
                .is_err()
        );
    }

    #[test]
    fn same_store_sees_a_safe_point_patch() {
        let dir = tempfile::tempdir().unwrap();
        let package = package(dir.path());
        let plan = ImageHostPlan::build(&package, &PluginRegistry::empty()).unwrap();
        assert!(plan.refused.is_empty());
        assert_eq!(plan.host_interfaces(), vec!["loam:image/handler@0.1.0"]);
        let mut image = LiveImage::start(&plan, None, Some("test@example.invalid")).unwrap();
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
