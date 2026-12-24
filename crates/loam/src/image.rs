//! Image host planning.
//!
//! An image Spore is a live Soil image. Loam does not mutate the image; it
//! starts the Soil image runtime and gives it the WIT imports its grants and
//! installed providers allow. This module turns those two inputs into a plan
//! that is inspectable before a process is started.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::command::plugin::{PluginEntry, PluginRegistry};

/// One provider selected for an image import.
#[derive(Debug, Clone, Serialize)]
pub struct ImageProvider {
    pub id: String,
    pub version: String,
    pub package: PathBuf,
    pub module: PathBuf,
    pub module_sha256: String,
    pub lock_digest: String,
    pub sidecar: Option<PathBuf>,
    pub sidecar_sha256: Option<String>,
}

/// One granted WIT import and the provider that satisfies it.
#[derive(Debug, Clone, Serialize)]
pub struct ImageImport {
    pub interface: String,
    pub grant: String,
    pub provider: ImageProvider,
}

/// One host-satisfied interface (Records, time, the image handler seam).
#[derive(Debug, Clone, Serialize)]
pub struct ImageHostImport {
    pub interface: String,
    pub grant: String,
}

/// Why one imported interface did not make it into the plan.
#[derive(Debug, Clone, Serialize)]
pub struct ImageRefusal {
    pub interface: String,
    /// Typed reason: `no-grant`, `principal-denied`, `manifest-denied`,
    /// `missing-provider`, `incompatible-version`, or `ambiguous-provider`.
    pub kind: String,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub required_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub available_version: Option<String>,
}

/// One pinned Tend package in the resolved image context.
#[derive(Debug, Clone, Serialize)]
pub struct TendPin {
    pub name: String,
    pub version: String,
    pub digest: String,
    pub path: String,
}

/// The verified Tend lock a source image was resolved against.
#[derive(Debug, Clone, Serialize)]
pub struct TendPlan {
    pub lock: PathBuf,
    pub digest: String,
    pub manifest: String,
    pub packages: Vec<TendPin>,
}

/// Everything Loam needs to start an image host without a string-dispatch
/// host-call table.
#[derive(Debug, Clone, Serialize)]
pub struct ImageHostPlan {
    pub spore_id: String,
    pub spore_version: String,
    pub package: PathBuf,
    pub grants: BTreeMap<String, String>,
    pub imports: Vec<ImageImport>,
    pub host: Vec<ImageHostImport>,
    pub refused: Vec<ImageRefusal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tend: Option<TendPlan>,
    /// Already-resolved provider entries. This is the exact set the image may
    /// link; a start must not rescan roots and choose a different version.
    #[serde(skip)]
    pub providers: Vec<PluginEntry>,
}

impl ImageHostPlan {
    /// Build a plan from a Spore package and the installed provider registry.
    pub fn build(package: &Path, providers: &PluginRegistry) -> Result<Self> {
        Self::build_with(package, providers, None, None)
    }

    /// Build a plan with an optional principal import ACL and a declared Tend
    /// lock. The principal ACL is intersected with the manifest grants; it can
    /// only narrow what the manifest already declared.
    pub fn build_with(
        package: &Path,
        providers: &PluginRegistry,
        principal_imports: Option<&[String]>,
        tend_lock: Option<&Path>,
    ) -> Result<Self> {
        let manifest = crate::spore::load_source(package)?;
        let mut candidates = std::collections::BTreeSet::new();
        let mut module_imports = false;
        if let Some(module) = &manifest.module {
            module_imports = true;
            let bytes = std::fs::read(package.join(&module.path))
                .with_context(|| format!("read image module {}", module.path))?;
            for interface in crate::spore::imported_interfaces(&bytes)? {
                if !interface.starts_with("wasi:") {
                    candidates.insert(interface);
                }
            }
        }
        if !module_imports {
            for grant in manifest.grants.keys() {
                if grant.contains('/') && providers.resolve(grant, &manifest.deps)?.is_some() {
                    candidates.insert(grant.clone());
                }
            }
        }
        // An image manifest can declare imports beyond a compiled module's
        // component type. They are resolved through the same ACL and provider
        // path; a module that does not import them simply does not use them.
        if let Some(image) = &manifest.image {
            for interface in &image.imports {
                candidates.insert(interface.clone());
            }
        }

        let tend = match tend_lock {
            Some(path) => Some(read_tend_plan(package, path)?),
            None => None,
        };

        let mut imports = Vec::new();
        let mut host = Vec::new();
        let mut refused = Vec::new();
        let mut resolved = Vec::new();
        for interface in candidates {
            if let Some(reason) = manifest.denied.get(&interface) {
                refused.push(ImageRefusal {
                    required_version: manifest.deps.get(&interface).cloned(),
                    interface,
                    kind: "manifest-denied".into(),
                    reason: format!("manifest denies this import: {}", reason.join(", ")),
                    available_version: None,
                });
                continue;
            }
            let Some(grant) = granting_key(&manifest.grants, &interface) else {
                refused.push(ImageRefusal {
                    interface,
                    kind: "no-grant".into(),
                    reason: "no covering [grants] entry".into(),
                    required_version: None,
                    available_version: None,
                });
                continue;
            };
            if let Some(allowed) = principal_imports
                && !allowed
                    .iter()
                    .any(|pattern| grant_covers(pattern, &interface))
            {
                refused.push(ImageRefusal {
                    interface,
                    kind: "principal-denied".into(),
                    reason: "principal ACL does not grant this import".into(),
                    required_version: None,
                    available_version: None,
                });
                continue;
            }
            if host_capability(&interface) {
                host.push(ImageHostImport {
                    interface,
                    grant: grant.to_owned(),
                });
                continue;
            }
            if let Some(refusal) = providers.refused().iter().find(|refusal| {
                refusal
                    .reason
                    .starts_with(&format!("{interface} is already provided by"))
            }) {
                refused.push(ImageRefusal {
                    interface,
                    kind: "ambiguous-provider".into(),
                    reason: refusal.reason.clone(),
                    required_version: None,
                    available_version: None,
                });
                continue;
            }
            let Some(candidate) = providers.get(&interface) else {
                refused.push(ImageRefusal {
                    required_version: manifest.deps.get(&interface).cloned(),
                    kind: "missing-provider".into(),
                    reason: format!("no provider for {interface}"),
                    interface,
                    available_version: None,
                });
                continue;
            };
            let required_version = manifest.deps.get(&candidate.id).cloned();
            let provider = match providers.resolve(&interface, &manifest.deps) {
                Ok(Some(provider)) => provider,
                Ok(None) => {
                    refused.push(ImageRefusal {
                        interface,
                        kind: "missing-provider".into(),
                        reason: "provider disappeared during resolution".into(),
                        required_version,
                        available_version: Some(candidate.version.clone()),
                    });
                    continue;
                }
                Err(error) => {
                    refused.push(ImageRefusal {
                        interface,
                        kind: "incompatible-version".into(),
                        reason: format!("{error:#}"),
                        required_version,
                        available_version: Some(candidate.version.clone()),
                    });
                    continue;
                }
            };
            resolved.push(provider.clone());
            let provider = provider_digest(provider)?;
            imports.push(ImageImport {
                interface,
                grant: grant.to_owned(),
                provider,
            });
        }

        Ok(Self {
            spore_id: manifest.spore.id,
            spore_version: manifest.spore.version,
            package: package.to_path_buf(),
            grants: manifest.grants,
            imports,
            host,
            refused,
            tend,
            providers: resolved,
        })
    }

    /// Provider interfaces the image host is allowed to link.
    pub fn granted_interfaces(&self) -> Vec<&str> {
        self.imports
            .iter()
            .map(|import| import.interface.as_str())
            .collect()
    }

    /// Interfaces satisfied by the host itself, not by an installed provider.
    pub fn host_interfaces(&self) -> Vec<&str> {
        self.host
            .iter()
            .map(|import| import.interface.as_str())
            .collect()
    }

    /// The exact resolved provider set for this plan.
    pub fn provider_registry(&self) -> PluginRegistry {
        PluginRegistry::from_entries(self.providers.clone())
    }
}

fn grant_covers(pattern: &str, interface: &str) -> bool {
    pattern == interface
        || interface.strip_prefix(pattern).is_some_and(|rest| {
            rest.starts_with('/') || rest.starts_with('@') || rest.starts_with('.')
        })
}

fn read_tend_plan(package: &Path, declared: &Path) -> Result<TendPlan> {
    let path = if declared.is_absolute() {
        declared.to_path_buf()
    } else {
        package.join(declared)
    };
    let bytes =
        std::fs::read(&path).with_context(|| format!("read Tend lock {}", path.display()))?;
    let digest = format!("sha256:{}", hex_sha256(&bytes));
    let value: serde_json::Value = serde_json::from_slice(&bytes)
        .with_context(|| format!("parse Tend lock {}", path.display()))?;
    if value.get("schema").and_then(serde_json::Value::as_str) != Some("tend.lock.v1") {
        anyhow::bail!("Tend lock {} is not tend.lock.v1", path.display());
    }
    let manifest = value
        .get("manifest")
        .and_then(|manifest| manifest.get("path"))
        .and_then(serde_json::Value::as_str)
        .context("Tend lock has no manifest.path")?
        .to_string();
    let manifest_path = path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(&manifest);
    let manifest_bytes = std::fs::read(&manifest_path)
        .with_context(|| format!("read Tend manifest {}", manifest_path.display()))?;
    let expected = value
        .get("manifest")
        .and_then(|manifest| manifest.get("digest"))
        .and_then(serde_json::Value::as_str)
        .context("Tend lock has no manifest.digest")?;
    let actual = format!("sha256:{}", hex_sha256(&manifest_bytes));
    if expected != actual {
        anyhow::bail!(
            "Tend lock {} pins manifest {} at {}, actual {}",
            path.display(),
            manifest,
            expected,
            actual
        );
    }
    let mut packages = Vec::new();
    for item in value
        .get("packages")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(name) = item.get("name").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let version = item
            .get("version")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let digest = item
            .get("digest")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let path = item
            .get("path")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        packages.push(TendPin {
            name: name.to_string(),
            version: version.to_string(),
            digest: digest.to_string(),
            path: path.to_string(),
        });
    }
    packages.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(TendPlan {
        lock: path,
        digest,
        manifest,
        packages,
    })
}

fn hex_sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Host capabilities an image may import directly. They still need a covering
/// grant; the host implementation is not an implicit provider.
fn host_capability(interface: &str) -> bool {
    [
        "soil:records/",
        "soil:index/",
        "soil:digest/",
        "soil:time/",
        "soil:unibus/",
        "soil:vpn/",
        "soil:vfs",
        "loam:image/",
    ]
    .iter()
    .any(|prefix| interface.starts_with(prefix))
}

fn granting_key<'a>(grants: &'a BTreeMap<String, String>, interface: &str) -> Option<&'a str> {
    grants.keys().find_map(|grant| {
        let covered = grant == interface
            || interface.strip_prefix(grant).is_some_and(|rest| {
                rest.starts_with('/') || rest.starts_with('@') || rest.starts_with('.')
            });
        covered.then_some(grant.as_str())
    })
}

fn provider_digest(provider: &PluginEntry) -> Result<ImageProvider> {
    let module = std::fs::read(&provider.module)
        .with_context(|| format!("read provider module {}", provider.module.display()))?;
    let sidecar_sha256 = provider
        .sidecar_path
        .as_ref()
        .map(|path| {
            std::fs::read(path)
                .map(|bytes| sha256(&bytes))
                .with_context(|| format!("read provider sidecar {}", path.display()))
        })
        .transpose()?;
    Ok(ImageProvider {
        id: provider.id.clone(),
        version: provider.version.clone(),
        package: provider.package.clone(),
        module: provider.module.clone(),
        module_sha256: sha256(&module),
        lock_digest: provider.lock_digest.clone(),
        sidecar: provider.sidecar_path.clone(),
        sidecar_sha256,
    })
}

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const PROVIDER: &str = r#"
        (component
          (core module $m (func (export "answer") (result i32) i32.const 42))
          (core instance $i (instantiate $m))
          (func $answer (result u32) (canon lift (core func $i "answer")))
          (instance $api (export "answer" (func $answer)))
          (export "soil:echo/echo@0.1.0" (instance $api))
        )
    "#;

    const IMAGE: &str = r#"
        (component
          (import "soil:echo/echo@0.1.0"
            (instance $api (export "answer" (func (result u32)))))
          (core func $answer (canon lower (func $api "answer")))
          (core module $m
            (import "" "answer" (func $answer (result i32)))
            (func (export "run") (result i32) call $answer)
          )
          (core instance $i
            (instantiate $m (with "" (instance (export "answer" (func $answer))))))
          (func (export "run") (result u32) (canon lift (core func $i "run")))
        )
    "#;

    fn package(root: &Path, name: &str, wat: &str, spore: &str) -> PathBuf {
        let package = root.join(name);
        fs::create_dir_all(package.join("signatures")).unwrap();
        fs::write(package.join("module.wasm"), wat::parse_str(wat).unwrap()).unwrap();
        fs::write(package.join("spore.toml"), spore).unwrap();
        let manifest = crate::spore::load_source(&package).unwrap();
        let lock = crate::spore::compute_lock(&package, &manifest).unwrap();
        fs::write(package.join("spore.lock"), lock.render()).unwrap();
        fs::write(package.join("signatures/test.asc"), b"test").unwrap();
        package
    }

    fn provider(root: &Path) -> PathBuf {
        package(
            root,
            "provider",
            PROVIDER,
            "schema = 1\n[spore]\nid = \"test.echo\"\nname = \"echo\"\nversion = \"0.1.0\"\nlicense = \"MIT\"\nsummary = \"provider\"\n[engine]\nsoil = \">=0.1\"\ntarget = \"wasm32-wasip2\"\n[module]\npath = \"module.wasm\"\n[launch]\ndefault = \"canvas\"\nsurfaces = [\"canvas\"]\n",
        )
    }

    fn image(root: &Path, grants: &str) -> PathBuf {
        package(
            root,
            "image",
            IMAGE,
            &format!(
                "schema = 1\n[spore]\nid = \"test.image\"\nname = \"image\"\nversion = \"0.1.0\"\nlicense = \"MIT\"\nsummary = \"image\"\n[engine]\nsoil = \">=0.1\"\ntarget = \"wasm32-wasip2\"\n[module]\npath = \"module.wasm\"\n[launch]\ndefault = \"canvas\"\nsurfaces = [\"canvas\"]\n{grants}"
            ),
        )
    }

    #[test]
    fn plans_a_granted_provider_and_its_digest() {
        let providers = tempfile::tempdir().unwrap();
        provider(providers.path());
        let registry = PluginRegistry::scan_roots(&[providers.path().to_path_buf()]).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let image = image(directory.path(), "[grants]\n\"soil:echo\" = \"echo\"\n");
        let plan = ImageHostPlan::build(&image, &registry).unwrap();
        assert_eq!(plan.imports.len(), 1);
        assert_eq!(plan.imports[0].interface, "soil:echo/echo@0.1.0");
        assert_eq!(plan.imports[0].provider.id, "test.echo");
        assert_eq!(plan.imports[0].provider.module_sha256.len(), 64);
        assert!(plan.refused.is_empty());
    }

    #[test]
    fn plans_a_host_capability_without_an_installed_provider() {
        let directory = tempfile::tempdir().unwrap();
        let image = package(
            directory.path(),
            "host-image",
            &IMAGE.replace("soil:echo/echo@0.1.0", "soil:records/records@0.1.0"),
            "schema = 1\n[spore]\nid = \"test.image\"\nname = \"image\"\nversion = \"0.1.0\"\nlicense = \"MIT\"\nsummary = \"image\"\n[engine]\nsoil = \">=0.1\"\ntarget = \"wasm32-wasip2\"\n[module]\npath = \"module.wasm\"\n[launch]\ndefault = \"canvas\"\nsurfaces = [\"canvas\"]\n[grants]\n\"soil:records\" = \"host records\"\n",
        );
        let plan = ImageHostPlan::build(&image, &PluginRegistry::empty()).unwrap();
        assert!(plan.imports.is_empty());
        assert!(plan.refused.is_empty());
        assert_eq!(plan.host_interfaces(), vec!["soil:records/records@0.1.0"]);
    }

    #[test]
    fn refuses_an_import_without_a_covering_grant() {
        let providers = tempfile::tempdir().unwrap();
        provider(providers.path());
        let registry = PluginRegistry::scan_roots(&[providers.path().to_path_buf()]).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let image = image(directory.path(), "");
        let plan = ImageHostPlan::build(&image, &registry).unwrap();
        assert!(plan.imports.is_empty());
        assert!(plan.refused[0].reason.contains("grants"));
    }
}
