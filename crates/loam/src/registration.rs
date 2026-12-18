//! Atomic registration receipt for manifest-declared CLI/MCP exports.
//!
//! Installing a Spore is the lifecycle contract: there is no second "enable"
//! step. A generation's active manifest declares its commands, actions,
//! operations and optional MCP provider descriptor; this module validates those
//! bindings before the generation is activated and records the result in the
//! managed install record. Update/rollback recompute the receipt for the
//! generation being activated; uninstall removes the record and therefore the
//! exports.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::spore::Manifest;

pub const REGISTRATION_SCHEMA: &str = "loam.install.registration.v1";
pub const PROVIDER_SCHEMA: &str = "mycelium.mcp.provider.v1";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RegisteredCommand {
    pub name: String,
    pub summary: String,
    pub module: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RegisteredAction {
    pub id: String,
    pub title: String,
    pub input: String,
    pub requires: Vec<String>,
    pub expose: Vec<String>,
    pub idempotent: bool,
    /// The manifest operation or provider tool that backs this action.
    pub backing: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RegisteredOperation {
    pub name: String,
    pub summary: String,
    pub input: String,
    pub effect: String,
    pub risk: String,
    pub requires: Vec<String>,
    pub expose: Vec<String>,
    pub idempotent: bool,
    pub command: Option<String>,
    pub action: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProviderOperationBinding {
    pub id: String,
    pub method: String,
    pub effect: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProviderToolBinding {
    pub name: String,
    pub operation: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProviderRegistration {
    pub asset: String,
    pub path: String,
    pub sha256: String,
    pub id: String,
    pub version: Option<String>,
    pub tenant: Option<String>,
    pub command: String,
    pub allow_unsigned_dev: bool,
    pub operations: Vec<ProviderOperationBinding>,
    pub mcp_tools: Vec<ProviderToolBinding>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RegistrationReceipt {
    pub schema: String,
    pub id: String,
    pub version: String,
    pub package_digest: String,
    pub generation: String,
    /// `signed` for a verified signed package, `unsigned-dev` for an explicit
    /// local dev install. Unsigned dev is never promoted to signed trust.
    pub trust: String,
    pub registered_at: u64,
    pub commands: Vec<RegisteredCommand>,
    pub actions: Vec<RegisteredAction>,
    pub operations: Vec<RegisteredOperation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<ProviderRegistration>,
    /// Actionable problems are only present when registration was refused; a
    /// successful receipt has none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct ProviderDescriptor {
    schema: String,
    id: String,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    tenant: Option<String>,
    #[serde(default)]
    command: String,
    #[serde(default)]
    spore: Option<ProviderSpore>,
    #[serde(default)]
    operations: Vec<ProviderOperation>,
    #[serde(default)]
    mcp: Option<ProviderMcp>,
}

#[derive(Debug, Deserialize)]
struct ProviderSpore {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    digest: Option<String>,
    #[serde(default)]
    allow_unsigned_dev: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct ProviderOperation {
    id: String,
    #[serde(default)]
    method: Option<String>,
    #[serde(default)]
    effect: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ProviderMcp {
    #[serde(default)]
    tools: Vec<ProviderTool>,
}

#[derive(Debug, Deserialize)]
struct ProviderTool {
    name: String,
    operation: String,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_millis() as u64)
        .unwrap_or(0)
}

fn safe_relative(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.contains('\\')
        && !path
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == ".." || part.contains('\0'))
}

fn sha256_file(path: &Path) -> Result<String> {
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    Ok(format!("{:x}", Sha256::digest(&bytes)))
}

fn operation_effect(effect: crate::spore::OperationEffect) -> String {
    match effect {
        crate::spore::OperationEffect::Read => "read",
        crate::spore::OperationEffect::Write => "write",
        crate::spore::OperationEffect::External => "external",
    }
    .into()
}

fn operation_risk(risk: crate::spore::OperationRisk) -> String {
    match risk {
        crate::spore::OperationRisk::Low => "low",
        crate::spore::OperationRisk::Medium => "medium",
        crate::spore::OperationRisk::High => "high",
    }
    .into()
}

fn action_suffix(action_id: &str) -> &str {
    action_id.rsplit('.').next().unwrap_or(action_id)
}

fn provider_backing(descriptor: &ProviderDescriptor, action_id: &str) -> Option<String> {
    let suffix = action_suffix(action_id);
    if let Some(tool) = descriptor.mcp.as_ref().and_then(|mcp| {
        mcp.tools
            .iter()
            .find(|tool| tool.name == action_id || tool.name.ends_with(&format!("_{suffix}")))
    }) {
        return Some(format!("provider:{}:{}", tool.name, tool.operation));
    }
    if let Some(operation) = descriptor
        .operations
        .iter()
        .find(|operation| operation.id == action_id || operation.id == suffix)
    {
        return Some(format!("provider:{}", operation.id));
    }
    None
}

fn manifest_operation_backing(
    manifest: &Manifest,
    action: &crate::spore::Action,
) -> Option<String> {
    manifest
        .operations
        .iter()
        .find(|operation| {
            operation.name == action.id
                || operation.action.as_deref() == Some(action.id.as_str())
                || action_suffix(&operation.name) == action_suffix(&action.id)
        })
        .map(|operation| format!("operation:{}", operation.name))
}

/// Validate and build the registration receipt for one generation directory.
pub fn build(
    package: &Path,
    id: &str,
    version: &str,
    package_digest: &str,
    generation: &str,
    dev: bool,
) -> Result<RegistrationReceipt> {
    let manifest = crate::spore::load_source(package)
        .with_context(|| format!("load manifest for registration from {}", package.display()))?;
    if manifest.spore.id != id {
        bail!(
            "registration identity mismatch: manifest id {} does not match install id {id}",
            manifest.spore.id
        );
    }

    let mut commands = Vec::new();
    let command_names: BTreeSet<&str> = manifest
        .commands
        .iter()
        .map(|command| command.name.as_str())
        .collect();
    for command in &manifest.commands {
        if !safe_relative(&command.module) || !package.join(&command.module).is_file() {
            bail!(
                "manifest command {:?} declares missing module {:?}",
                command.name,
                command.module
            );
        }
        commands.push(RegisteredCommand {
            name: command.name.clone(),
            summary: command.summary.clone(),
            module: command.module.clone(),
        });
    }

    let mut operations = Vec::new();
    let operation_names: BTreeSet<&str> = manifest
        .operations
        .iter()
        .map(|operation| operation.name.as_str())
        .collect();
    let action_ids: BTreeSet<&str> = manifest
        .actions
        .iter()
        .map(|action| action.id.as_str())
        .collect();
    for operation in &manifest.operations {
        let has_mcp = operation.expose.iter().any(|surface| surface == "mcp");
        if has_mcp {
            let command_ok = operation
                .command
                .as_deref()
                .is_some_and(|name| command_names.contains(name));
            let action_ok = operation
                .action
                .as_deref()
                .is_some_and(|id| action_ids.contains(id));
            if !command_ok && !action_ok {
                bail!(
                    "manifest operation {:?} exposes mcp but names neither a declared [[commands]] entry nor a declared [[actions]] entry",
                    operation.name
                );
            }
        }
        let _ = operation_names.contains(operation.name.as_str());
        operations.push(RegisteredOperation {
            name: operation.name.clone(),
            summary: operation.summary.clone(),
            input: operation.input.clone(),
            effect: operation_effect(operation.effect),
            risk: operation_risk(operation.risk),
            requires: operation.requires.clone(),
            expose: operation.expose.clone(),
            idempotent: operation.idempotent,
            command: operation.command.clone(),
            action: operation.action.clone(),
        });
    }

    let mut provider = None;
    let asset = manifest
        .assets
        .iter()
        .find(|(name, asset)| {
            name.as_str() == "mcp"
                || asset.path == "mcp/provider.json"
                || asset.path.ends_with("/provider.json") && asset.media_type == "application/json"
        })
        .or_else(|| {
            manifest
                .assets
                .iter()
                .find(|(_, asset)| asset.path.ends_with("mcp/provider.json"))
        });
    let provider_path = asset.map(|(name, asset)| (name.clone(), asset.path.clone()));
    let has_mcp_exposed_action = manifest
        .actions
        .iter()
        .any(|action| action.expose.iter().any(|surface| surface == "mcp"));
    if has_mcp_exposed_action && provider_path.is_none() && operations.is_empty() {
        bail!(
            "manifest declares MCP actions but no [assets.mcp] provider descriptor or [[operations]] binding"
        );
    }
    if let Some((asset_name, rel)) = provider_path {
        if !safe_relative(&rel) {
            bail!("publication provider asset {rel:?} is not a safe package-relative path");
        }
        let path = package.join(&rel);
        if !path.is_file() {
            bail!("manifest [assets.{asset_name}] points at missing provider descriptor {rel:?}");
        }
        let text = fs::read_to_string(&path)
            .with_context(|| format!("read provider descriptor {}", path.display()))?;
        let descriptor: ProviderDescriptor = serde_json::from_str(&text)
            .with_context(|| format!("parse provider descriptor {rel:?}"))?;
        if descriptor.schema != PROVIDER_SCHEMA {
            bail!(
                "provider descriptor {rel:?} has schema {:?}, expected {PROVIDER_SCHEMA:?}",
                descriptor.schema
            );
        }
        if descriptor.id.trim().is_empty() || !safe_relative(&descriptor.command) {
            bail!("provider descriptor {rel:?} needs a bounded id and package-relative command");
        }
        let provider_spore = descriptor.spore.as_ref();
        if let Some(declared_id) = provider_spore.and_then(|spore| spore.id.as_deref())
            && declared_id != id
        {
            bail!(
                "provider descriptor {rel:?} binds Spore {declared_id}, but installed package is {id}"
            );
        }
        if let Some(declared_digest) = provider_spore.and_then(|spore| spore.digest.as_deref())
            && declared_digest != package_digest
        {
            bail!(
                "provider descriptor {rel:?} binds digest {} but installed package is {package_digest}",
                declared_digest
            );
        }
        if let Some(declared_version) = descriptor.version.as_deref()
            && declared_version != version
        {
            bail!(
                "provider descriptor {rel:?} binds version {declared_version} but installed package is {version}"
            );
        }
        let allow_unsigned_dev = provider_spore
            .and_then(|spore| spore.allow_unsigned_dev)
            .unwrap_or(false);
        if dev && !allow_unsigned_dev {
            bail!(
                "unsigned dev install of {id} cannot register MCP exports without explicit allow_unsigned_dev in {rel:?}"
            );
        }
        let command_path = package.join(&descriptor.command);
        if !command_path.is_file() {
            bail!(
                "provider descriptor {rel:?} command {:?} is missing from the installed package",
                descriptor.command
            );
        }
        let mut provider_operations = Vec::new();
        for operation in &descriptor.operations {
            if operation.id.trim().is_empty() {
                bail!("provider descriptor {rel:?} has an operation with no id");
            }
            let effect = operation.effect.as_deref().unwrap_or("read");
            if !matches!(effect, "read" | "write" | "external") {
                bail!(
                    "provider descriptor {rel:?} operation {:?} has invalid effect {effect:?}",
                    operation.id
                );
            }
            provider_operations.push(ProviderOperationBinding {
                id: operation.id.clone(),
                method: operation
                    .method
                    .clone()
                    .unwrap_or_else(|| operation.id.clone()),
                effect: effect.to_string(),
            });
        }
        let mcp_tools = descriptor
            .mcp
            .as_ref()
            .map(|mcp| {
                mcp.tools
                    .iter()
                    .map(|tool| ProviderToolBinding {
                        name: tool.name.clone(),
                        operation: tool.operation.clone(),
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        // Every MCP-exposed manifest action must have a concrete backing in
        // the provider descriptor or manifest operations.
        for action in &manifest.actions {
            if !action.expose.iter().any(|surface| surface == "mcp") {
                continue;
            }
            if provider_backing(&descriptor, &action.id).is_none()
                && manifest_operation_backing(&manifest, action).is_none()
            {
                bail!(
                    "manifest action {:?} exposes mcp but the provider descriptor {rel:?} has no matching operation or tool",
                    action.id
                );
            }
        }
        provider = Some(ProviderRegistration {
            asset: asset_name,
            path: rel.clone(),
            sha256: sha256_file(&path)?,
            id: descriptor.id.clone(),
            version: descriptor.version.clone(),
            tenant: descriptor.tenant.clone(),
            command: descriptor.command.clone(),
            allow_unsigned_dev,
            operations: provider_operations,
            mcp_tools,
        });
    }

    let mut actions = Vec::new();
    for action in &manifest.actions {
        let backing = if let Some(provider) = &provider {
            provider_backing_for(&provider.path, &action.id, package)
                .or_else(|| manifest_operation_backing(&manifest, action))
        } else {
            manifest_operation_backing(&manifest, action)
        };
        let backing = match backing {
            Some(backing) => backing,
            None if action.expose.iter().any(|surface| surface == "mcp") => {
                bail!(
                    "manifest action {:?} exposes mcp but has no installed provider or operation binding",
                    action.id
                );
            }
            None => "manifest".to_string(),
        };
        actions.push(RegisteredAction {
            id: action.id.clone(),
            title: action.title.clone(),
            input: action.input.clone(),
            requires: action.requires.clone(),
            expose: action.expose.clone(),
            idempotent: action.idempotent,
            backing,
        });
    }

    Ok(RegistrationReceipt {
        schema: REGISTRATION_SCHEMA.into(),
        id: id.to_string(),
        version: version.to_string(),
        package_digest: package_digest.to_string(),
        generation: generation.to_string(),
        trust: if dev { "unsigned-dev" } else { "signed" }.into(),
        registered_at: now(),
        commands,
        actions,
        operations,
        provider,
        warnings: Vec::new(),
    })
}

fn provider_backing_for(path: &str, action_id: &str, package: &Path) -> Option<String> {
    let text = fs::read_to_string(package.join(path)).ok()?;
    let descriptor: ProviderDescriptor = serde_json::from_str(&text).ok()?;
    provider_backing(&descriptor, action_id)
}

/// True when the package declares anything that needs host registration.
pub fn declares_exports(package: &Path) -> bool {
    let Ok(manifest) = crate::spore::load_source(package) else {
        return false;
    };
    !manifest.commands.is_empty()
        || !manifest.actions.is_empty()
        || !manifest.operations.is_empty()
        || manifest.assets.contains_key("mcp")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn package(root: &Path, extra: &str) -> PathBuf {
        let dir = root.join("demo");
        fs::create_dir_all(dir.join("ipc")).unwrap();
        fs::write(dir.join("module.wasm"), b"\0asm\x0d\x00\x01\x00").unwrap();
        fs::write(dir.join("ipc/provider.py"), b"#!/usr/bin/env python3\n").unwrap();
        fs::write(
            dir.join("spore.toml"),
            format!(
                r#"schema = 1
[spore]
id = "dev.test.journals"
name = "journals"
version = "0.3.1"
license = "MIT"
summary = "registration fixture"
[engine]
soil = ">=0.1"
target = "wasm32-wasip2"
[ui]
entry = "ui/journal.lua"
[launch]
default = "canvas"
surfaces = ["canvas"]
[assets.mcp]
path = "mcp/provider.json"
media_type = "application/json"
[grants]
"soil:journals.control" = "read"
[[actions]]
id = "journals.list"
title = "List"
input = "soil:journals.control/list@0.3.1"
requires = ["soil:journals.control"]
expose = ["mcp"]
idempotent = true
{extra}"#
            ),
        )
        .unwrap();
        fs::create_dir_all(dir.join("ui")).unwrap();
        fs::write(dir.join("ui/journal.lua"), b"return {}\n").unwrap();
        fs::create_dir_all(dir.join("mcp")).unwrap();
        fs::write(
            dir.join("mcp/provider.json"),
            r#"{
  "schema": "mycelium.mcp.provider.v1",
  "id": "journals",
  "version": "0.3.1",
  "tenant": "fpl",
  "command": "ipc/provider.py",
  "spore": {"id": "dev.test.journals", "allow_unsigned_dev": true},
  "operations": [{"id": "list", "method": "list", "effect": "read"}],
  "mcp": {"tools": [{"name": "journals_list", "operation": "list"}]}
}"#,
        )
        .unwrap();
        dir
    }

    #[test]
    fn registers_manifest_actions_with_provider_backing() {
        let temp = tempfile::tempdir().unwrap();
        let pkg = package(temp.path(), "");
        let receipt = build(&pkg, "dev.test.journals", "0.3.1", "digest", "gen", true).unwrap();
        assert_eq!(receipt.actions.len(), 1);
        assert_eq!(receipt.actions[0].backing, "provider:journals_list:list");
        let provider = receipt.provider.unwrap();
        assert_eq!(provider.id, "journals");
        assert!(provider.allow_unsigned_dev);
    }

    #[test]
    fn refuses_mcp_action_without_a_backing_descriptor() {
        let temp = tempfile::tempdir().unwrap();
        let pkg = package(temp.path(), "");
        fs::remove_file(pkg.join("mcp/provider.json")).unwrap();
        let error = build(&pkg, "dev.test.journals", "0.3.1", "digest", "gen", true)
            .unwrap_err()
            .to_string();
        assert!(error.contains("missing provider descriptor"), "{error}");
    }

    #[test]
    fn refuses_unsigned_dev_without_explicit_descriptor_trust() {
        let temp = tempfile::tempdir().unwrap();
        let pkg = package(temp.path(), "");
        let path = pkg.join("mcp/provider.json");
        let text = fs::read_to_string(&path).unwrap().replace(
            "\"allow_unsigned_dev\": true",
            "\"allow_unsigned_dev\": false",
        );
        fs::write(path, text).unwrap();
        let error = build(&pkg, "dev.test.journals", "0.3.1", "digest", "gen", true)
            .unwrap_err()
            .to_string();
        assert!(error.contains("allow_unsigned_dev"), "{error}");
    }
}
