//! Installed-operation projection.
//!
//! A Spore declares its CLI/MCP tools as `[[operations]]` in its manifest. The
//! manifest contract is validated at install time; this module binds those
//! declarations to the *active* generation recorded by [`crate::install`].
//!
//! Nothing here reads a source checkout or an arbitrary package path: the
//! registry walks `loam status`, skips drifted generations, and loads the
//! manifest from `.loam/generations/<package>/<current>/`. A rollback therefore
//! changes the projected catalog in the same step as the active pointer.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use serde::Serialize;

use crate::install;
use crate::spore::{OperationEffect, OperationRisk};

/// One operation declared by an active installed Spore generation.
#[derive(Debug, Clone, Serialize)]
pub struct InstalledOperation {
    pub name: String,
    pub summary: String,
    pub input: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    pub effect: OperationEffect,
    pub risk: OperationRisk,
    pub requires: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resource: Option<String>,
    pub expose: Vec<String>,
    pub idempotent: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    /// Installed package identity that owns the declaration.
    pub package: String,
    pub version: String,
    pub package_digest: String,
    pub generation: String,
    pub root: PathBuf,
    pub installed_at: u64,
}

/// Two active packages claiming the same public operation name. The projection
/// does not pick a winner: the caller must resolve the collision explicitly.
#[derive(Debug, Clone, Serialize)]
pub struct OperationConflict {
    pub name: String,
    pub packages: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct OperationCatalog {
    pub roots: Vec<PathBuf>,
    pub operations: Vec<InstalledOperation>,
    pub conflicts: Vec<OperationConflict>,
    /// Active installs whose generation is missing/corrupt and were therefore
    /// not projected. `loam status` reports the detail; the catalog names them
    /// so an MCP surface can fail closed instead of silently hiding tools.
    pub skipped: Vec<String>,
}

/// List operations from the active generations under `roots`.
pub fn list_roots(roots: &[PathBuf]) -> Result<OperationCatalog> {
    let status = install::status_roots(roots)?;
    let mut operations = Vec::new();
    let mut skipped = Vec::new();
    for record in status.installs {
        if let Some(drift) = &record.drift {
            skipped.push(format!("{}: {drift}", record.id));
            continue;
        }
        let generation = record
            .root
            .join(".loam")
            .join("generations")
            .join(&record.package)
            .join(&record.current);
        if !generation.is_dir() {
            skipped.push(format!(
                "{}: generation missing: {}",
                record.id,
                generation.display()
            ));
            continue;
        }
        let manifest = match crate::spore::load_source(&generation) {
            Ok(manifest) => manifest,
            Err(error) => {
                skipped.push(format!("{}: {error:#}", record.id));
                continue;
            }
        };
        if manifest.spore.id != record.id {
            skipped.push(format!(
                "{}: generation manifest id {} does not match the active install",
                record.id, manifest.spore.id
            ));
            continue;
        }
        for operation in manifest.operations {
            operations.push(InstalledOperation {
                name: operation.name,
                summary: operation.summary,
                input: operation.input,
                output: operation.output,
                effect: operation.effect,
                risk: operation.risk,
                requires: operation.requires,
                resource: operation.resource,
                expose: operation.expose,
                idempotent: operation.idempotent,
                command: operation.command,
                action: operation.action,
                package: record.id.clone(),
                version: record.version.clone(),
                package_digest: record.package_digest.clone(),
                generation: record.current.clone(),
                root: record.root.clone(),
                installed_at: record.installed_at,
            });
        }
    }
    operations.sort_by(|left, right| {
        left.name
            .cmp(&right.name)
            .then_with(|| left.package.cmp(&right.package))
            .then_with(|| left.root.cmp(&right.root))
    });
    let mut by_name: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for operation in &operations {
        let owners = by_name.entry(operation.name.clone()).or_default();
        if !owners.contains(&operation.package) {
            owners.push(operation.package.clone());
        }
    }
    let conflicts = by_name
        .into_iter()
        .filter(|(_, packages)| packages.len() > 1)
        .map(|(name, packages)| OperationConflict { name, packages })
        .collect();
    Ok(OperationCatalog {
        roots: roots.to_vec(),
        operations,
        conflicts,
        skipped,
    })
}

/// List operations for one install root.
pub fn list(root: &Path) -> Result<OperationCatalog> {
    list_roots(std::slice::from_ref(&root.to_path_buf()))
}

/// Fail closed when a caller names an operation that is absent or ambiguous.
pub fn resolve<'a>(catalog: &'a OperationCatalog, name: &str) -> Result<&'a InstalledOperation> {
    if let Some(conflict) = catalog
        .conflicts
        .iter()
        .find(|conflict| conflict.name == name)
    {
        bail!(
            "operation {name:?} is claimed by multiple installed packages: {}",
            conflict.packages.join(", ")
        );
    }
    catalog
        .operations
        .iter()
        .find(|operation| operation.name == name)
        .ok_or_else(|| anyhow::anyhow!("unknown operation {name:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const MANIFEST: &str = r#"
schema = 1

[spore]
id = "dev.test.operations"
name = "operations-test"
version = "0.1.0"
license = "MIT"
summary = "operation registry fixture"

[engine]
soil = ">=0.1"
target = "wasm32-wasip2"

[module]
path = "module.wasm"

[launch]
default = "native"
surfaces = ["native"]

[grants]
"soil:records" = "read the marbles book"

[[commands]]
name = "mb"
summary = "Marbles issue tracker"
module = "module.wasm"

[[actions]]
id = "marbles.ready"
title = "List ready issues"
input = "marbles/ready@1"
requires = ["soil:records"]
expose = ["mcp"]

[[operations]]
name = "marbles.ready"
summary = "List ready issues"
input = "marbles/ready@1"
effect = "read"
risk = "low"
requires = ["soil:records"]
resource = "records:marbles"
expose = ["cli", "mcp"]
command = "mb"
action = "marbles.ready"
"#;

    fn write_install(root: &Path, version: &str, operation_name: &str) {
        let package = root.join("dev.test.operations");
        let generation = root.join(".loam/generations/dev.test.operations/gen");
        fs::create_dir_all(&generation).unwrap();
        fs::create_dir_all(root.join(".loam")).unwrap();
        let manifest = MANIFEST
            .replace("version = \"0.1.0\"", &format!("version = \"{version}\""))
            .replace("marbles.ready", operation_name);
        fs::write(generation.join("spore.toml"), manifest).unwrap();
        if !package.exists() {
            #[cfg(unix)]
            std::os::unix::fs::symlink(".loam/generations/dev.test.operations/gen", &package)
                .unwrap();
        }
        let state = serde_json::json!({
            "installs": {
                "dev.test.operations": {
                    "id": "dev.test.operations",
                    "root": root,
                    "version": version,
                    "package": "dev.test.operations",
                    "package_digest": "digest",
                    "current": "gen",
                    "previous": null,
                    "composition_key": null,
                    "warm": false,
                    "dev": true,
                    "installed_at": 1
                }
            }
        });
        fs::write(
            root.join(".loam/state.json"),
            serde_json::to_vec(&state).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn projects_the_active_generation_manifest() {
        let temp = tempfile::tempdir().unwrap();
        write_install(temp.path(), "0.1.0", "marbles.ready");
        let catalog = list(temp.path()).unwrap();
        assert!(catalog.conflicts.is_empty(), "{:?}", catalog.conflicts);
        assert!(catalog.skipped.is_empty(), "{:?}", catalog.skipped);
        assert_eq!(catalog.operations.len(), 1);
        let operation = &catalog.operations[0];
        assert_eq!(operation.name, "marbles.ready");
        assert_eq!(operation.package, "dev.test.operations");
        assert_eq!(operation.effect, OperationEffect::Read);
        assert_eq!(operation.risk, OperationRisk::Low);
        assert_eq!(operation.generation, "gen");
        assert_eq!(
            resolve(&catalog, "marbles.ready").unwrap().name,
            "marbles.ready"
        );
    }

    #[test]
    fn drifted_generation_is_not_projected() {
        let temp = tempfile::tempdir().unwrap();
        write_install(temp.path(), "0.1.0", "marbles.ready");
        fs::remove_dir_all(temp.path().join(".loam/generations")).unwrap();
        let catalog = list(temp.path()).unwrap();
        assert!(catalog.operations.is_empty());
        assert_eq!(catalog.skipped.len(), 1);
        assert!(resolve(&catalog, "marbles.ready").is_err());
    }
}
