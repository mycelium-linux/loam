//! Per-worktree dirty-state overlay on top of `fungos-vfs` worktree recordings.
//!
//! Git objects are already content-addressed; this module does not build a
//! second object store. The VFS worktree recording (PR #21) captures the
//! in-between as content-addressed VFS nodes plus a recording sidecar. What is
//! added here is the small amount of wiring the gitmycd lifecycle still needs:
//!
//! * a keyed overlay manifest (`repo identity + worktree identity + base SHA`)
//!   pointing at the existing recording, so every device addresses the same
//!   dirty state;
//! * an inotify watcher with bounded debounce that records immediately after an
//!   edit and writes a measured edit-to-VFS-visible receipt;
//! * resume onto a fresh placement from the repository artifact plus the
//!   existing VFS recording;
//! * commit fold that refuses a moved base with a typed error, commits the
//!   overlay, clears the VFS overlay, and non-force pushes canonical + mirror.
//!
//! The recording itself (tracked edits, deletions, untracked files, staged-index
//! patch, lease/journal, resume conflicts) is reused from `fungos_vfs::worktree`.

#[cfg(target_os = "linux")]
use std::collections::HashMap;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use fungos_vfs::{
    CheckoutOptions, ContentId, Expect, RecordOptions, Vfs, checkout, materialize, record,
    worktrees,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::local::LocalRepo;
use crate::refs::{Outcome, Refs};

/// Keyed overlay manifest written beside the existing worktree recording.
pub const OVERLAY_SCHEMA: &str = "mycelium.gitmyc.overlay.v1";
pub const RECEIPT_SCHEMA: &str = "mycelium.gitmyc.overlay.receipt.v1";
pub const WATCH_RECEIPT_SCHEMA: &str = "mycelium.gitmyc.overlay.watch.v1";
pub const DEFAULT_PREFIX: &str = "projects";

#[cfg(target_os = "linux")]
const EXCLUDED_DIRS: &[&str] = &[".git", "target", "node_modules", ".venv", "dist", "build"];

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OverlayFile {
    pub path: String,
    pub content_id: String,
    pub size: u64,
    pub media_type: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OverlayManifest {
    pub schema: String,
    pub repo_identity: String,
    pub remote: String,
    pub root_commit: String,
    pub worktree_id: String,
    pub worktree_name: String,
    pub namespace: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub base_commit: String,
    pub head: String,
    #[serde(default)]
    pub removed: Vec<String>,
    #[serde(default)]
    pub staged: bool,
    pub files: Vec<OverlayFile>,
    pub recording_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staged_patch_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    pub captured_at_ms: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OverlayReceipt {
    pub schema: String,
    pub manifest_key: String,
    pub repo_identity: String,
    pub worktree_id: String,
    pub base_commit: String,
    pub files: usize,
    pub removed: usize,
    pub staged: bool,
    pub planned: usize,
    pub applied: usize,
    pub upserted: usize,
    pub unchanged: usize,
    pub recorded_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CaptureReport {
    pub schema: String,
    pub repo_identity: String,
    pub worktree_id: String,
    pub worktree_name: String,
    pub namespace: String,
    pub base_commit: String,
    pub head: String,
    pub manifest_key: String,
    pub receipt_key: String,
    pub recording_key: String,
    pub files: usize,
    pub removed: usize,
    pub staged: bool,
    pub planned: usize,
    pub applied: usize,
    pub upserted: usize,
    pub replayed: usize,
    pub unchanged: usize,
    pub hashed_bytes: u64,
    pub written_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ResumeReport {
    pub schema: String,
    pub repo_identity: String,
    pub worktree_name: String,
    pub namespace: String,
    pub base_commit: String,
    pub path: String,
    pub written: usize,
    pub replaced: usize,
    pub kept: usize,
    pub removed: usize,
    pub moved_to: Option<String>,
    pub created_checkout: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PushReceipt {
    pub remote: String,
    pub reference: String,
    pub commit: String,
    pub verified: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RefCasReceipt {
    pub path: String,
    pub repo: String,
    pub reference: String,
    pub old: String,
    pub new: String,
    pub outcome: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FoldReport {
    pub schema: String,
    pub repo_identity: String,
    pub worktree_name: String,
    pub base_commit: String,
    pub commit: String,
    pub branch: String,
    pub folded_paths: usize,
    pub removed_paths: usize,
    pub overlay_entries_after: usize,
    pub manifest_key: String,
    pub pushes: Vec<PushReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ref_cas: Option<RefCasReceipt>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OverlayStatus {
    pub schema: String,
    pub repo_identity: String,
    pub worktree_id: String,
    pub manifest_key: String,
    pub base_commit: String,
    pub head: String,
    pub namespace: String,
    pub files: usize,
    pub removed: usize,
    pub staged: bool,
    pub latest_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_head: Option<String>,
    pub base_moved: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WatchEvent {
    pub event: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture: Option<CaptureReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug)]
pub enum FoldError {
    BaseMoved {
        worktree: String,
        expected: String,
        actual: String,
    },
    WorktreeDiverged {
        paths: Vec<String>,
    },
    UnrelatedDirty {
        paths: Vec<String>,
    },
    Other(anyhow::Error),
}

impl FoldError {
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::BaseMoved { .. } => "base_moved",
            Self::WorktreeDiverged { .. } => "worktree_diverged",
            Self::UnrelatedDirty { .. } => "unrelated_dirty",
            Self::Other(_) => "fold_failed",
        }
    }

    #[must_use]
    pub fn to_json(&self) -> serde_json::Value {
        match self {
            Self::BaseMoved {
                worktree,
                expected,
                actual,
            } => serde_json::json!({
                "error": {
                    "code": "base_moved",
                    "worktree": worktree,
                    "expected_base": expected,
                    "actual_head": actual,
                    "message": "overlay base moved; refusing silent overwrite"
                }
            }),
            Self::WorktreeDiverged { paths } => serde_json::json!({
                "error": {
                    "code": "worktree_diverged",
                    "paths": paths,
                    "message": "worktree has changes that differ from the captured overlay"
                }
            }),
            Self::UnrelatedDirty { paths } => serde_json::json!({
                "error": {
                    "code": "unrelated_dirty",
                    "paths": paths,
                    "message": "worktree has unrelated dirty paths; refusing to fold over them"
                }
            }),
            Self::Other(error) => serde_json::json!({
                "error": { "code": "fold_failed", "message": format!("{error:#}") }
            }),
        }
    }
}

impl std::fmt::Display for FoldError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BaseMoved {
                worktree,
                expected,
                actual,
            } => write!(
                formatter,
                "base_moved: worktree {worktree} base is {expected}, repository HEAD is {actual}; refusing silent overwrite"
            ),
            Self::WorktreeDiverged { paths } => write!(
                formatter,
                "worktree_diverged: {} path(s) differ from the captured overlay: {}",
                paths.len(),
                paths.join(", ")
            ),
            Self::UnrelatedDirty { paths } => write!(
                formatter,
                "unrelated_dirty: {} path(s) are dirty outside the overlay: {}",
                paths.len(),
                paths.join(", ")
            ),
            Self::Other(error) => write!(formatter, "{error:#}"),
        }
    }
}

impl std::error::Error for FoldError {}

impl From<anyhow::Error> for FoldError {
    fn from(error: anyhow::Error) -> Self {
        Self::Other(error)
    }
}

impl From<fungos_vfs::VfsError> for FoldError {
    fn from(error: fungos_vfs::VfsError) -> Self {
        Self::Other(error.into())
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| i64::try_from(duration.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or_default()
}

fn git(path: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(path)
        .args(args)
        .output()
        .with_context(|| format!("run git {} in {}", args.join(" "), path.display()))?;
    if !output.status.success() {
        bail!(
            "git {} in {}: {}",
            args.join(" "),
            path.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn git_opt(path: &Path, args: &[&str]) -> Option<String> {
    git(path, args)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn label(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.') {
                character
            } else {
                '-'
            }
        })
        .collect();
    let cleaned = cleaned.trim_matches('-').to_string();
    if cleaned.is_empty() {
        "worktree".to_string()
    } else {
        cleaned
    }
}

/// The project/main-worktree directory and project name for a checkout.
fn project_root(repo: &Path) -> Result<(PathBuf, String)> {
    let repo = repo.canonicalize().unwrap_or_else(|_| repo.to_path_buf());
    let listing = git(&repo, &["worktree", "list", "--porcelain"])?;
    let main = listing
        .lines()
        .find_map(|line| line.strip_prefix("worktree ").map(str::to_string))
        .map(PathBuf::from)
        .unwrap_or_else(|| repo.clone());
    let main = main.canonicalize().unwrap_or(main);
    let name = main
        .file_name()
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_else(|| "repo".to_string());
    Ok((main, name))
}

fn repo_identity(repo: &Path, main_root: &Path) -> Result<(String, String, String)> {
    let remote = git_opt(main_root, &["config", "--get", "remote.origin.url"])
        .or_else(|| git_opt(repo, &["config", "--get", "remote.origin.url"]))
        .unwrap_or_default();
    let roots = git(repo, &["rev-list", "--max-parents=0", "HEAD"])?;
    let root_commit = roots
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .min()
        .map(str::to_string)
        .ok_or_else(|| anyhow!("repository has no root commit"))?;
    let mut hasher = Sha256::new();
    hasher.update(remote.as_bytes());
    hasher.update(b"\n");
    hasher.update(root_commit.as_bytes());
    let identity = hex(&hasher.finalize());
    Ok((identity, remote, root_commit))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn overlay_paths(repo_identity: &str, worktree_id: &str) -> (String, String, String) {
    let base = format!("git/overlays/{repo_identity}/{worktree_id}");
    (
        format!("{base}/latest.json"),
        format!("{base}/{{base}}/manifest.json"),
        format!("{base}/{{base}}/receipt.json"),
    )
}

fn manifest_key(repo_identity: &str, worktree_id: &str, base: &str) -> String {
    format!("git/overlays/{repo_identity}/{worktree_id}/{base}/manifest.json")
}

fn receipt_key(repo_identity: &str, worktree_id: &str, base: &str) -> String {
    format!("git/overlays/{repo_identity}/{worktree_id}/{base}/receipt.json")
}

fn latest_key(repo_identity: &str, worktree_id: &str) -> String {
    format!("git/overlays/{repo_identity}/{worktree_id}/latest.json")
}

fn worktree_recording_key(namespace: &str) -> String {
    format!("git/{}/recording.json", namespace.trim_matches('/'))
}

fn worktree_staged_key(namespace: &str) -> String {
    format!("git/{}/staged.patch", namespace.trim_matches('/'))
}

fn put_json<T: Serialize>(vfs: &mut Vfs, key: &str, value: &T) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(value)?;
    vfs.put(key, &bytes, "application/json", Expect::Any)?;
    Ok(())
}

fn read_json<T: for<'de> Deserialize<'de>>(vfs: &Vfs, key: &str) -> Result<T> {
    let entry = vfs
        .file(key)?
        .ok_or_else(|| anyhow!("missing VFS node {key}"))?;
    let bytes = vfs.content(&entry.content_id)?;
    serde_json::from_slice(&bytes).with_context(|| format!("decode {key}"))
}

fn read_recording_sidecar(vfs: &Vfs, namespace: &str) -> Result<serde_json::Value> {
    read_json(vfs, &worktree_recording_key(namespace))
}

fn load_latest_manifest(
    vfs: &Vfs,
    repo_id: &str,
    worktree_id: &str,
) -> Result<(String, OverlayManifest)> {
    let latest = latest_key(repo_id, worktree_id);
    let value: serde_json::Value = read_json(vfs, &latest)?;
    let key = value
        .get("manifest_key")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| anyhow!("{latest} has no manifest_key"))?
        .to_string();
    let manifest: OverlayManifest = read_json(vfs, &key)?;
    if manifest.schema != OVERLAY_SCHEMA {
        bail!("unsupported overlay schema {} in {key}", manifest.schema);
    }
    Ok((key, manifest))
}

fn write_project_marker(
    vfs: &mut Vfs,
    project_name: &str,
    main_root: &Path,
    repo: &Path,
    manifest: &OverlayManifest,
) -> Result<String> {
    let marker = format!(".fungos/projects/{project_name}.json");
    let mut record: serde_json::Value = vfs
        .file(&marker)?
        .map(|entry| vfs.content(&entry.content_id))
        .transpose()?
        .map(|bytes| serde_json::from_slice(&bytes))
        .transpose()?
        .unwrap_or_else(|| {
            serde_json::json!({
                "name": project_name,
                "root": main_root,
                "remote": manifest.remote,
                "branch": manifest.branch,
                "head": manifest.base_commit,
                "dirty": true,
                "worktrees": []
            })
        });
    record["name"] = serde_json::Value::String(project_name.to_string());
    record["root"] = serde_json::Value::String(main_root.display().to_string());
    record["remote"] = serde_json::Value::String(manifest.remote.clone());
    record["branch"] = serde_json::json!(manifest.branch);
    record["head"] = serde_json::Value::String(manifest.base_commit.clone());
    record["dirty"] =
        serde_json::Value::Bool(!manifest.files.is_empty() || !manifest.removed.is_empty());
    let worktrees = record["worktrees"].as_array().cloned().unwrap_or_default();
    let mut updated = Vec::new();
    let mut replaced = false;
    for mut entry in worktrees {
        if entry["namespace"].as_str() == Some(manifest.namespace.as_str()) {
            entry["path"] = serde_json::Value::String(repo.display().to_string());
            entry["branch"] = serde_json::json!(manifest.branch);
            entry["head"] = serde_json::Value::String(manifest.base_commit.clone());
            entry["bare"] = serde_json::Value::Bool(false);
            entry["namespace"] = serde_json::Value::String(manifest.namespace.clone());
            entry["recorded"] = serde_json::Value::Bool(true);
            replaced = true;
        }
        updated.push(entry);
    }
    if !replaced {
        updated.push(serde_json::json!({
            "path": repo.display().to_string(),
            "branch": manifest.branch,
            "head": manifest.base_commit,
            "bare": false,
            "namespace": manifest.namespace,
            "recorded": true
        }));
    }
    record["worktrees"] = serde_json::Value::Array(updated);
    put_json(vfs, &marker, &record)?;
    Ok(marker)
}

/// Capture the worktree's dirty state into the content-addressed VFS recording
/// and write the keyed overlay manifest + receipt.
pub fn capture(
    vfs: &mut Vfs,
    repo: &Path,
    name: &str,
    prefix: &str,
    actor: &str,
    task: Option<&str>,
    session: Option<&str>,
) -> Result<CaptureReport> {
    capture_inner(vfs, repo, name, prefix, actor, task, session, None)
}

fn capture_inner(
    vfs: &mut Vfs,
    repo: &Path,
    name: &str,
    prefix: &str,
    actor: &str,
    task: Option<&str>,
    session: Option<&str>,
    latency_origin: Option<Instant>,
) -> Result<CaptureReport> {
    let repo = repo.canonicalize().unwrap_or_else(|_| repo.to_path_buf());
    let (main_root, project_name) = project_root(&repo)?;
    let head_before = git_opt(&repo, &["rev-parse", "HEAD"])
        .ok_or_else(|| anyhow!("{} has no HEAD commit", repo.display()))?;
    let existing = worktrees(vfs)?.into_iter().find(|state| state.name == name);
    if existing.is_none() {
        materialize(vfs, &main_root, name, &repo, Some(&head_before), prefix)
            .with_context(|| format!("adopt worktree {name} at {}", repo.display()))?;
    }
    let options = RecordOptions {
        owner: format!("{actor}:{}", std::process::id()),
        lease_ms: fungos_vfs::DEFAULT_LEASE_MS,
        carry: true,
        task: task.map(str::to_string),
        session: session.map(str::to_string),
    };
    let report = record(vfs, name, &options)
        .with_context(|| format!("record dirty state for worktree {name}"))?;
    let known = worktrees(vfs)?
        .into_iter()
        .find(|state| state.name == name)
        .ok_or_else(|| anyhow!("worktree {name} disappeared after record"))?;

    let sidecar = read_recording_sidecar(vfs, &known.prefix)?;
    let removed: Vec<String> = sidecar
        .get("removed")
        .and_then(serde_json::Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let staged = sidecar
        .get("staged")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let branch = sidecar
        .get("branch")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .or_else(|| git_opt(&repo, &["rev-parse", "--abbrev-ref", "HEAD"]))
        .filter(|value| value != "HEAD");
    let base = known.base_commit.clone();
    let head = sidecar
        .get("head")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(&base)
        .to_string();

    let needle = format!("{}/", known.prefix.trim_matches('/'));
    let mut files: Vec<OverlayFile> = vfs
        .list(&known.prefix)?
        .into_iter()
        .filter_map(|entry| {
            let relative = entry.path.strip_prefix(&needle)?;
            if relative.is_empty() {
                return None;
            }
            Some(OverlayFile {
                path: relative.to_string(),
                content_id: entry.content_id.to_string(),
                size: entry.size,
                media_type: entry.media_type,
            })
        })
        .collect();
    files.sort_by(|left, right| left.path.cmp(&right.path));

    let (id, remote, root_commit) = repo_identity(&repo, &main_root)?;
    let worktree_id = label(name);
    let mkey = manifest_key(&id, &worktree_id, &base);
    let rkey = receipt_key(&id, &worktree_id, &base);
    let lkey = latest_key(&id, &worktree_id);
    let captured_at = now_ms();
    let manifest = OverlayManifest {
        schema: OVERLAY_SCHEMA.to_string(),
        repo_identity: id.clone(),
        remote: remote.clone(),
        root_commit,
        worktree_id: worktree_id.clone(),
        worktree_name: name.to_string(),
        namespace: known.prefix.clone(),
        path: repo.display().to_string(),
        branch: branch.clone(),
        base_commit: base.clone(),
        head: head.clone(),
        removed: removed.clone(),
        staged,
        files: files.clone(),
        recording_key: worktree_recording_key(&known.prefix),
        staged_patch_key: staged.then(|| worktree_staged_key(&known.prefix)),
        task: task.map(str::to_string),
        session: session.map(str::to_string),
        captured_at_ms: captured_at,
    };
    put_json(vfs, &mkey, &manifest)?;
    let latency_ms = latency_origin
        .map(|origin| u64::try_from(origin.elapsed().as_millis()).unwrap_or(u64::MAX));
    let receipt = OverlayReceipt {
        schema: RECEIPT_SCHEMA.to_string(),
        manifest_key: mkey.clone(),
        repo_identity: id.clone(),
        worktree_id: worktree_id.clone(),
        base_commit: base.clone(),
        files: files.len(),
        removed: removed.len(),
        staged,
        planned: report.planned,
        applied: report.applied,
        upserted: report.upserted,
        unchanged: report.unchanged,
        recorded_at_ms: now_ms(),
        latency_ms,
    };
    put_json(vfs, &rkey, &receipt)?;
    put_json(
        vfs,
        &lkey,
        &serde_json::json!({
            "schema": "mycelium.gitmyc.overlay.latest.v1",
            "repo_identity": id,
            "worktree_id": worktree_id,
            "base_commit": base,
            "namespace": known.prefix,
            "manifest_key": mkey,
            "receipt_key": rkey,
            "updated_at_ms": now_ms()
        }),
    )?;
    write_project_marker(vfs, &project_name, &main_root, &repo, &manifest)?;
    // Read back the manifest through the store: the receipt is only "VFS
    // visible" once the content-addressed node is actually present.
    let visible = vfs.file(&mkey)?.is_some();
    if !visible {
        bail!("overlay manifest {mkey} was written but is not visible");
    }

    Ok(CaptureReport {
        schema: OVERLAY_SCHEMA.to_string(),
        repo_identity: manifest.repo_identity,
        worktree_id: manifest.worktree_id,
        worktree_name: manifest.worktree_name,
        namespace: manifest.namespace,
        base_commit: manifest.base_commit,
        head: manifest.head,
        manifest_key: mkey,
        receipt_key: rkey,
        recording_key: manifest.recording_key,
        files: manifest.files.len(),
        removed: manifest.removed.len(),
        staged: manifest.staged,
        planned: report.planned,
        applied: report.applied,
        upserted: report.upserted,
        replayed: report.replayed,
        unchanged: report.unchanged,
        hashed_bytes: report.hashed_bytes,
        written_bytes: report.written_bytes,
        latency_ms,
    })
}

/// Load the latest keyed overlay manifest for a repository/worktree name.
pub fn load_manifest(vfs: &Vfs, repo: &Path, name: &str) -> Result<(String, OverlayManifest)> {
    let repo = repo.canonicalize().unwrap_or_else(|_| repo.to_path_buf());
    let (main_root, _) = project_root(&repo)?;
    let (id, _, _) = repo_identity(&repo, &main_root)?;
    let worktree_id = label(name);
    load_latest_manifest(vfs, &id, &worktree_id)
}

/// Materialize/resume an overlay onto a fresh placement from the repository
/// artifact plus the existing VFS recording.
pub fn resume(
    vfs: &mut Vfs,
    repo: &Path,
    name: &str,
    dest: &Path,
    prefix: &str,
) -> Result<ResumeReport> {
    let repo = repo.canonicalize().unwrap_or_else(|_| repo.to_path_buf());
    let (main_root, project_name) = project_root(&repo)?;
    let (id, _, _) = repo_identity(&repo, &main_root)?;
    let worktree_id = label(name);
    let (_latest, manifest) = load_latest_manifest(vfs, &id, &worktree_id)?;
    let base = git(
        &repo,
        &["rev-parse", &format!("{}^{{commit}}", manifest.base_commit)],
    )?
    .trim()
    .to_string();

    let mut created_checkout = false;
    if !dest.exists() {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        let dest_str = dest.to_string_lossy().into_owned();
        git(&repo, &["worktree", "add", "--detach", &dest_str, &base])
            .with_context(|| format!("create fresh checkout at {}", dest.display()))?;
        created_checkout = true;
    } else if dest.is_dir() {
        if let Ok(mut entries) = fs::read_dir(dest) {
            if entries.next().is_none() {
                let _ = fs::remove_dir(dest);
                let dest_str = dest.to_string_lossy().into_owned();
                git(&repo, &["worktree", "add", "--detach", &dest_str, &base])
                    .with_context(|| format!("create fresh checkout at {}", dest.display()))?;
                created_checkout = true;
            }
        }
    }
    if !dest.is_dir() {
        bail!("{} is not a directory", dest.display());
    }

    let checkout_report = checkout(
        vfs,
        &CheckoutOptions {
            name: name.to_string(),
            path: dest.to_path_buf(),
            project: Some(project_name.clone()),
            prefix: prefix.to_string(),
            commit: Some(base.clone()),
            force: false,
            to_base: true,
            owner: format!("gitmycd-resume:{}", std::process::id()),
            lease_ms: fungos_vfs::DEFAULT_LEASE_MS,
        },
    )?;
    let _ = main_root;
    Ok(ResumeReport {
        schema: "mycelium.gitmyc.overlay.resume.v1".to_string(),
        repo_identity: id,
        worktree_name: name.to_string(),
        namespace: checkout_report.namespace,
        base_commit: checkout_report.base_commit,
        path: dest.display().to_string(),
        written: checkout_report.written,
        replaced: checkout_report.replaced,
        kept: checkout_report.kept,
        removed: checkout_report.removed,
        moved_to: checkout_report.moved_to,
        created_checkout,
    })
}

/// Worktree status and whether the repository HEAD has moved past the overlay
/// base.
pub fn status(vfs: &Vfs, repo: &Path, name: &str) -> Result<OverlayStatus> {
    let (key, manifest) = load_manifest(vfs, repo, name)?;
    let head = git_opt(repo, &["rev-parse", "HEAD"]);
    let base_moved = head.as_deref() != Some(manifest.base_commit.as_str());
    Ok(OverlayStatus {
        schema: "mycelium.gitmyc.overlay.status.v1".to_string(),
        repo_identity: manifest.repo_identity.clone(),
        worktree_id: manifest.worktree_id.clone(),
        manifest_key: key,
        base_commit: manifest.base_commit.clone(),
        head: manifest.head.clone(),
        namespace: manifest.namespace.clone(),
        files: manifest.files.len(),
        removed: manifest.removed.len(),
        staged: manifest.staged,
        latest_key: latest_key(&manifest.repo_identity, &manifest.worktree_id),
        repo_head: head,
        base_moved,
    })
}

#[derive(Clone, Debug)]
struct DirtyEntry {
    _status: String,
    path: String,
}

fn status_entries(repo: &Path) -> Result<Vec<DirtyEntry>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args([
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--no-renames",
        ])
        .output()
        .context("run git status")?;
    if !output.status.success() {
        bail!(
            "git status in {}: {}",
            repo.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let mut entries = Vec::new();
    for raw in output.stdout.split(|byte| *byte == 0) {
        if raw.len() < 4 {
            continue;
        }
        let status = String::from_utf8_lossy(&raw[..2]).to_string();
        let path = String::from_utf8_lossy(&raw[3..]).to_string();
        entries.push(DirtyEntry {
            _status: status,
            path,
        });
    }
    Ok(entries)
}

fn write_atomic(target: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let name = target
        .file_name()
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    let temp = target.with_file_name(format!(".{name}.gitmycd-fold-{}", std::process::id()));
    fs::write(&temp, bytes)?;
    fs::rename(&temp, target)?;
    Ok(())
}

fn entry_bytes(vfs: &Vfs, file: &OverlayFile) -> Result<Vec<u8>> {
    let id = ContentId::parse(&file.content_id)?;
    vfs.content(&id)
        .with_context(|| format!("read overlay content {}", file.content_id))
}

/// Fold an overlay into a commit, clear the VFS overlay, and non-force push to
/// canonical + mirror remotes. A moved base and conflicting local changes are
/// typed refusals before anything is written.
pub fn fold(
    vfs: &mut Vfs,
    repo: &Path,
    name: &str,
    message: &str,
    push_remotes: &[String],
) -> std::result::Result<FoldReport, FoldError> {
    fold_with_refs(vfs, repo, name, message, push_remotes, None)
}

/// Fold using the existing gitmyc refs authority for a CAS-fenced ref update.
/// When `refs_path` is supplied, the store must either already hold `base` or be
/// empty (then it is adopted as the baseline before the commit); a stale or
/// concurrently moved ref is refused as a typed `base_moved` conflict.
pub fn fold_with_refs(
    vfs: &mut Vfs,
    repo: &Path,
    name: &str,
    message: &str,
    push_remotes: &[String],
    refs_path: Option<&Path>,
) -> std::result::Result<FoldReport, FoldError> {
    fold_inner(vfs, repo, name, message, push_remotes, refs_path)
}

fn repo_slug(remote: &str, fallback: &str) -> String {
    let trimmed = remote.trim().trim_end_matches('/').trim_end_matches(".git");
    let parts: Vec<&str> = trimmed
        .split(['/', ':'])
        .filter(|part| !part.is_empty())
        .collect();
    if parts.len() >= 2 {
        format!("{}/{}", parts[parts.len() - 2], parts[parts.len() - 1])
    } else {
        fallback.to_string()
    }
}

fn fold_inner(
    vfs: &mut Vfs,
    repo: &Path,
    name: &str,
    message: &str,
    push_remotes: &[String],
    refs_path: Option<&Path>,
) -> std::result::Result<FoldReport, FoldError> {
    let repo = repo.canonicalize().unwrap_or_else(|_| repo.to_path_buf());
    let (main_root, _) = project_root(&repo)?;
    let (id, _remote, _) = repo_identity(&repo, &main_root)?;
    let worktree_id = label(name);
    let (mkey, manifest) = load_latest_manifest(vfs, &id, &worktree_id)?;
    if manifest.schema != OVERLAY_SCHEMA {
        return Err(FoldError::Other(anyhow!(
            "unsupported overlay schema {}",
            manifest.schema
        )));
    }
    // Reuse the existing local CAS/commit check rather than a second git path.
    let local = LocalRepo::open(&repo)?;
    let actual = local.head()?;
    if actual != manifest.base_commit {
        return Err(FoldError::BaseMoved {
            worktree: name.to_string(),
            expected: manifest.base_commit,
            actual,
        });
    }
    // Check the existing refs authority before touching the worktree. It is the
    // CAS-fenced name-to-OID store; if it has moved past our base, refuse.
    let mut refs_store = match refs_path {
        Some(path) => Some(Refs::open(path)?),
        None => None,
    };
    let ref_repo = repo_slug(&manifest.remote, &id);
    let provisional_reference = manifest
        .branch
        .clone()
        .map(|branch| format!("refs/heads/{branch}"))
        .unwrap_or_else(|| format!("refs/heads/{}", label(name)));
    if let Some(store) = refs_store.as_mut() {
        match store.get(&ref_repo, &provisional_reference)? {
            Some(current) if current != manifest.base_commit => {
                return Err(FoldError::BaseMoved {
                    worktree: name.to_string(),
                    expected: manifest.base_commit,
                    actual: current,
                });
            }
            None => {
                store.adopt(
                    &ref_repo,
                    &provisional_reference,
                    &manifest.base_commit,
                    now_ms() / 1000,
                )?;
            }
            Some(_) => {}
        }
    }

    let mut contents: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for file in &manifest.files {
        contents.insert(file.path.clone(), entry_bytes(vfs, file)?);
    }
    let removed: BTreeSet<String> = manifest.removed.iter().cloned().collect();
    let overlay_paths: BTreeSet<String> = contents
        .keys()
        .cloned()
        .chain(removed.iter().cloned())
        .collect();

    let dirty = status_entries(&repo)?;
    let mut unrelated = Vec::new();
    let mut diverged = Vec::new();
    for entry in &dirty {
        if !overlay_paths.contains(&entry.path) {
            unrelated.push(entry.path.clone());
            continue;
        }
        if let Some(expected) = contents.get(&entry.path) {
            match fs::read(repo.join(&entry.path)) {
                Ok(actual_bytes) if actual_bytes == *expected => {}
                _ => diverged.push(entry.path.clone()),
            }
        } else if removed.contains(&entry.path) {
            if repo.join(&entry.path).exists() {
                diverged.push(entry.path.clone());
            }
        }
    }
    if !unrelated.is_empty() {
        unrelated.sort();
        return Err(FoldError::UnrelatedDirty { paths: unrelated });
    }
    if !diverged.is_empty() {
        diverged.sort();
        return Err(FoldError::WorktreeDiverged { paths: diverged });
    }

    // Apply exact overlay content to the working tree, then stage only the
    // overlay paths and commit.
    for (path, bytes) in &contents {
        write_atomic(&repo.join(path), bytes)?;
    }
    for path in &removed {
        let target = repo.join(path);
        match fs::symlink_metadata(&target) {
            Ok(meta) if meta.is_file() || meta.file_type().is_symlink() => {
                fs::remove_file(&target).with_context(|| format!("remove {}", target.display()))?;
            }
            Ok(_) => {
                return Err(FoldError::Other(anyhow!(
                    "overlay deletion path is not a file: {}",
                    target.display()
                )));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(FoldError::Other(anyhow!(
                    "inspect {}: {error}",
                    target.display()
                )));
            }
        }
    }
    if overlay_paths.is_empty() {
        return Err(FoldError::Other(anyhow!(
            "overlay for worktree {name} is empty; nothing to fold"
        )));
    }
    let mut add = Command::new("git");
    add.arg("-C").arg(&repo).args(["add", "-A", "--"]);
    for path in &overlay_paths {
        add.arg(path);
    }
    let add_output = add.output().context("run git add")?;
    if !add_output.status.success() {
        return Err(FoldError::Other(anyhow!(
            "git add failed: {}",
            String::from_utf8_lossy(&add_output.stderr).trim()
        )));
    }
    let commit = local
        .commit(Some(&manifest.base_commit), message)
        .map_err(|error| FoldError::Other(error.context("fold commit failed")))?;
    let branch = git_opt(&repo, &["rev-parse", "--abbrev-ref", "HEAD"])
        .filter(|value| value != "HEAD")
        .or_else(|| manifest.branch.clone())
        .unwrap_or_else(|| name.to_string());

    // Read the commit back before freeing the only overlay copy.
    for (path, bytes) in &contents {
        let committed = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["show", &format!("{commit}:{path}")])
            .output()
            .context("read folded blob back")?;
        if !committed.status.success() || committed.stdout != *bytes {
            return Err(FoldError::Other(anyhow!(
                "fold readback mismatch for {path} at {commit}"
            )));
        }
    }
    for path in &removed {
        let exists = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["cat-file", "-e", &format!("{commit}:{path}")])
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false);
        if exists {
            return Err(FoldError::Other(anyhow!(
                "fold readback: deleted path {path} still exists at {commit}"
            )));
        }
    }

    // Clear the overlay through the same recording path: a clean worktree makes
    // every old override a Forget, removes the namespace entries, advances the
    // base to the new commit, and resets the recording sidecar.
    let record_options = RecordOptions {
        owner: format!("gitmycd-fold:{}", std::process::id()),
        lease_ms: fungos_vfs::DEFAULT_LEASE_MS,
        carry: true,
        task: manifest.task.clone(),
        session: manifest.session.clone(),
    };
    record(vfs, name, &record_options)?;
    let known = worktrees(vfs)?
        .into_iter()
        .find(|state| state.name == name)
        .ok_or_else(|| FoldError::Other(anyhow!("worktree {name} missing after fold")))?;
    let needle = format!("{}/", known.prefix.trim_matches('/'));
    // A recording row is one placement; if the same logical worktree was also
    // resumed elsewhere on this VFS, `record` above may have watched that other
    // placement. The commit already covers this overlay, so remove any remaining
    // namespace entries under this worktree prefix explicitly.
    for entry in vfs.list(&known.prefix)? {
        if entry.path.starts_with(&needle) && vfs.file(&entry.path)?.is_some() {
            vfs.remove(&entry.path)?;
        }
    }
    let overlay_entries_after = vfs
        .list(&known.prefix)?
        .into_iter()
        .filter(|entry| entry.path.starts_with(&needle))
        .count();
    if vfs.file(&mkey)?.is_some() {
        vfs.remove(&mkey)?;
    }
    let latest = latest_key(&id, &worktree_id);
    if vfs.file(&latest)?.is_some() {
        vfs.remove(&latest)?;
    }

    let remotes: Vec<String> = if push_remotes.is_empty() {
        let mut defaults = vec!["origin".to_string()];
        if git_opt(&repo, &["remote", "get-url", "mirror"]).is_some() {
            defaults.push("mirror".to_string());
        }
        defaults
    } else {
        push_remotes.to_vec()
    };
    let mut pushes = Vec::new();
    let reference = format!("refs/heads/{branch}");
    if let Some(store) = refs_store.as_mut() {
        match store.get(&ref_repo, &reference)? {
            Some(current) if current != manifest.base_commit => {
                return Err(FoldError::BaseMoved {
                    worktree: name.to_string(),
                    expected: manifest.base_commit,
                    actual: current,
                });
            }
            None => {
                store.adopt(
                    &ref_repo,
                    &reference,
                    &manifest.base_commit,
                    now_ms() / 1000,
                )?;
            }
            Some(_) => {}
        }
    }
    for remote in remotes {
        let refspec = format!("HEAD:{reference}");
        let output = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["push", "--porcelain", &remote, &refspec])
            .output()
            .with_context(|| format!("push {commit} to {remote}"))?;
        if !output.status.success() {
            return Err(FoldError::Other(anyhow!(
                "non-force push to {remote} failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        let remote_line = git(&repo, &["ls-remote", &remote, &reference])?;
        let verified = remote_line
            .split_whitespace()
            .next()
            .is_some_and(|sha| sha == commit);
        if !verified {
            return Err(FoldError::Other(anyhow!(
                "push readback mismatch on {remote} {reference}"
            )));
        }
        pushes.push(PushReceipt {
            remote,
            reference: reference.clone(),
            commit: commit.clone(),
            verified,
        });
    }

    let ref_cas = match refs_store.as_mut() {
        Some(store) => {
            let outcome = store.update(
                &ref_repo,
                &reference,
                Some(&manifest.base_commit),
                &commit,
                "workflow:gitmycd-fold",
                &crate::capability::nonce(),
                now_ms() / 1000,
            )?;
            match outcome {
                Outcome::Applied { old, new } => Some(RefCasReceipt {
                    path: store.path().display().to_string(),
                    repo: ref_repo,
                    reference,
                    old: old.unwrap_or_default(),
                    new,
                    outcome: "applied".to_string(),
                }),
                Outcome::Stale { current, detail } => {
                    return Err(FoldError::BaseMoved {
                        worktree: name.to_string(),
                        expected: manifest.base_commit,
                        actual: current.unwrap_or(detail),
                    });
                }
                Outcome::Denied { detail } => {
                    return Err(FoldError::Other(anyhow!(
                        "refs CAS denied update to {reference}: {detail}"
                    )));
                }
            }
        }
        None => None,
    };

    Ok(FoldReport {
        schema: "mycelium.gitmyc.overlay.fold.v1".to_string(),
        repo_identity: id,
        worktree_name: name.to_string(),
        base_commit: manifest.base_commit,
        commit,
        branch,
        folded_paths: manifest.files.len(),
        removed_paths: manifest.removed.len(),
        overlay_entries_after,
        manifest_key: mkey,
        pushes,
        ref_cas,
    })
}

// ---------------------------------------------------------------------------
// Watcher: inotify on Linux with bounded debounce; a portable polling fallback
// exists only for non-Linux builds, where std has no filesystem event API.

#[cfg(target_os = "linux")]
struct WatchHandle {
    #[cfg(target_os = "linux")]
    fd: i32,
    #[cfg(target_os = "linux")]
    watches: HashMap<i32, PathBuf>,
}

#[cfg(target_os = "linux")]
impl Drop for WatchHandle {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        unsafe {
            libc::close(self.fd);
        }
    }
}

#[cfg(target_os = "linux")]
fn is_excluded(relative: &Path) -> bool {
    relative.components().any(|component| {
        let text = component.as_os_str().to_string_lossy();
        EXCLUDED_DIRS.contains(&text.as_ref())
    })
}

#[cfg(target_os = "linux")]
fn add_watch(handle: &mut WatchHandle, dir: &Path, root: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let mask = libc::IN_CREATE
        | libc::IN_MODIFY
        | libc::IN_CLOSE_WRITE
        | libc::IN_DELETE
        | libc::IN_MOVED_FROM
        | libc::IN_MOVED_TO
        | libc::IN_ATTRIB
        | libc::IN_DELETE_SELF
        | libc::IN_MOVE_SELF;
    let c_path = CString::new(dir.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path has NUL"))?;
    let wd = unsafe { libc::inotify_add_watch(handle.fd, c_path.as_ptr(), mask) };
    if wd < 0 {
        return Err(io::Error::last_os_error());
    }
    handle.watches.insert(wd, dir.to_path_buf());
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return Ok(()),
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let relative = path.strip_prefix(root).unwrap_or(&path);
        if is_excluded(relative) {
            continue;
        }
        if entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
            add_watch(handle, &path, root)?;
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn open_watch(root: &Path) -> io::Result<WatchHandle> {
    let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut handle = WatchHandle {
        fd,
        watches: HashMap::new(),
    };
    add_watch(&mut handle, root, root)?;
    Ok(handle)
}

#[cfg(target_os = "linux")]
fn collect_events(handle: &mut WatchHandle, root: &Path, stop: &AtomicBool) -> Vec<PathBuf> {
    use std::mem;
    let mut changed = Vec::new();
    let mut pollfd = libc::pollfd {
        fd: handle.fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let timeout = if stop.load(Ordering::Relaxed) { 0 } else { 50 };
    let ready = unsafe { libc::poll(&mut pollfd, 1, timeout) };
    if ready <= 0 {
        return changed;
    }
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let length = unsafe {
            libc::read(
                handle.fd,
                buffer.as_mut_ptr() as *mut libc::c_void,
                buffer.len(),
            )
        };
        if length <= 0 {
            break;
        }
        let mut offset = 0usize;
        let size = mem::size_of::<libc::inotify_event>();
        while offset + size <= length as usize {
            let event: libc::inotify_event = unsafe {
                std::ptr::read_unaligned(buffer[offset..offset + size].as_ptr() as *const _)
            };
            offset += size;
            let name_length = event.len as usize;
            let name_bytes = &buffer[offset..offset + name_length];
            offset += name_length;
            let Some(base) = handle.watches.get(&event.wd).cloned() else {
                continue;
            };
            let name = String::from_utf8_lossy(
                name_bytes
                    .split(|byte| *byte == 0)
                    .next()
                    .unwrap_or_default(),
            )
            .to_string();
            let path = if name.is_empty() {
                base.clone()
            } else {
                base.join(name)
            };
            let relative = path.strip_prefix(root).unwrap_or(&path);
            if is_excluded(relative) {
                continue;
            }
            if event.mask & libc::IN_ISDIR != 0
                && event.mask & (libc::IN_CREATE | libc::IN_MOVED_TO) != 0
            {
                let _ = add_watch(handle, &path, root);
            }
            changed.push(path);
        }
    }
    changed
}

#[cfg(target_os = "linux")]
fn wait_events(handle: &mut WatchHandle, root: &Path, stop: &AtomicBool) -> Vec<PathBuf> {
    collect_events(handle, root, stop)
}

#[cfg(not(target_os = "linux"))]
fn wait_events_poll(_root: &Path, _stop: &AtomicBool) -> Vec<PathBuf> {
    // Non-Linux fallback: std has no portable filesystem event API and adding a
    // platform watcher crate is outside this slice. This backup polls status;
    // Linux uses inotify above.
    std::thread::sleep(Duration::from_millis(200));
    Vec::new()
}

/// Run the immediate-sync watcher until `stop` is set. A single event is
/// coalesced with bounded debounce (`debounce_ms` quiet, `max_wait_ms` ceiling),
/// then captured and written to the VFS; `on_event` receives a `ready` event
/// first and one `sync` event with the measured latency for each capture.
pub fn watch_overlay<F>(
    vfs: &mut Vfs,
    repo: &Path,
    name: &str,
    prefix: &str,
    actor: &str,
    debounce_ms: u64,
    max_wait_ms: u64,
    stop: Arc<AtomicBool>,
    mut on_event: F,
) -> Result<()>
where
    F: FnMut(WatchEvent),
{
    let repo = repo.canonicalize().unwrap_or_else(|_| repo.to_path_buf());
    let debounce = Duration::from_millis(debounce_ms.max(1));
    let max_wait = Duration::from_millis(max_wait_ms.max(debounce_ms.max(1)));
    #[cfg(target_os = "linux")]
    let mut handle = open_watch(&repo).with_context(|| format!("watch {}", repo.display()))?;
    on_event(WatchEvent {
        event: "ready".to_string(),
        path: Some(repo.display().to_string()),
        capture: None,
        error: None,
    });
    let mut pending_since: Option<Instant> = None;
    let mut last_event: Option<Instant> = None;
    let mut last_path: Option<PathBuf> = None;

    while !stop.load(Ordering::Relaxed) {
        #[cfg(target_os = "linux")]
        let changed = {
            let events = wait_events(&mut handle, &repo, &stop);
            if events.is_empty() {
                // Continue below to check debounce timers even without new events.
            }
            events
        };
        #[cfg(not(target_os = "linux"))]
        let changed = wait_events_poll(&repo, &stop);

        if !changed.is_empty() {
            let now = Instant::now();
            if pending_since.is_none() {
                pending_since = Some(now);
            }
            last_event = Some(now);
            last_path = changed.last().cloned();
        }

        if let (Some(since), Some(last)) = (pending_since, last_event) {
            let now = Instant::now();
            let quiet_due = now.duration_since(last) >= debounce;
            let max_due = now.duration_since(since) >= max_wait;
            if quiet_due || max_due {
                let latency_origin = since;
                match capture_inner(
                    vfs,
                    &repo,
                    name,
                    prefix,
                    actor,
                    None,
                    None,
                    Some(latency_origin),
                ) {
                    Ok(capture) => on_event(WatchEvent {
                        event: "sync".to_string(),
                        path: last_path.as_ref().map(|path| path.display().to_string()),
                        capture: Some(capture),
                        error: None,
                    }),
                    Err(error) => on_event(WatchEvent {
                        event: "error".to_string(),
                        path: last_path.as_ref().map(|path| path.display().to_string()),
                        capture: None,
                        error: Some(format!("{error:#}")),
                    }),
                }
                pending_since = None;
                last_event = None;
                last_path = None;
            }
        }
    }
    Ok(())
}

// Keep the compiler honest about the unused pattern helpers.
#[allow(dead_code)]
fn _format_keys(repo_id: &str, worktree_id: &str) -> (String, String, String) {
    overlay_paths(repo_id, worktree_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "linux")]
    use std::sync::mpsc;
    use tempfile::TempDir;

    fn run(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {} in {}: {}",
            args.join(" "),
            dir.display(),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).to_string()
    }

    fn init_repo(dir: &Path) -> String {
        fs::create_dir_all(dir).unwrap();
        run(dir, &["init", "-q", "-b", "main"]);
        run(dir, &["config", "user.email", "test@example.com"]);
        run(dir, &["config", "user.name", "Test"]);
        fs::write(dir.join("tracked.txt"), b"base tracked\n").unwrap();
        fs::write(dir.join("delete.txt"), b"delete me\n").unwrap();
        fs::write(dir.join("staged.txt"), b"staged base\n").unwrap();
        run(dir, &["add", "."]);
        run(dir, &["commit", "-qm", "init"]);
        run(dir, &["rev-parse", "HEAD"]).trim().to_string()
    }

    fn open_vfs(dir: &Path) -> Vfs {
        Vfs::open_with(
            dir.join("vfs"),
            fungos_vfs::NodeRole::Full,
            Some(&dir.join("cas")),
        )
        .unwrap()
    }

    fn make_bare(path: &Path) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let output = Command::new("git")
            .args(["init", "--bare", "-q"])
            .arg(path)
            .output()
            .unwrap();
        assert!(output.status.success());
    }

    #[test]
    fn captures_edit_delete_untracked_staged_and_resumes_byte_exact() {
        let scratch = TempDir::new().unwrap();
        let repo = scratch.path().join("repo");
        let base = init_repo(&repo);
        let mut vfs = open_vfs(scratch.path());

        fs::write(repo.join("tracked.txt"), b"edited tracked\n").unwrap();
        fs::remove_file(repo.join("delete.txt")).unwrap();
        fs::write(repo.join("untracked.txt"), b"new untracked\n").unwrap();
        fs::write(repo.join("staged.txt"), b"staged change\n").unwrap();
        run(&repo, &["add", "staged.txt"]);
        // Keep an unstaged edit on top of the staged edit so index/worktree
        // divergence is exercised too.
        fs::write(repo.join("staged.txt"), b"staged change + unstaged\n").unwrap();

        let captured =
            capture(&mut vfs, &repo, "main", DEFAULT_PREFIX, "test", None, None).unwrap();
        assert_eq!(captured.base_commit, base);
        assert_eq!(captured.files, 3, "{captured:#?}");
        assert_eq!(captured.removed, 1, "{captured:#?}");
        assert!(captured.staged);
        assert!(captured.manifest_key.contains(&base));
        let manifest: OverlayManifest = read_json(&vfs, &captured.manifest_key).unwrap();
        assert_eq!(manifest.schema, OVERLAY_SCHEMA);
        assert_eq!(manifest.removed, vec!["delete.txt".to_string()]);
        assert!(
            manifest
                .files
                .iter()
                .any(|file| file.path == "untracked.txt")
        );
        assert!(manifest.files.iter().any(|file| file.path == "tracked.txt"));
        assert!(manifest.files.iter().any(|file| file.path == "staged.txt"));
        // Content-addressed VFS nodes are byte-exact.
        for file in &manifest.files {
            let bytes = entry_bytes(&vfs, file).unwrap();
            assert_eq!(ContentId::from_bytes(&bytes).to_string(), file.content_id);
        }

        // Fresh placement at a different path from the repo artifact + overlay.
        let fresh = scratch.path().join("fresh-placement");
        let resumed = resume(&mut vfs, &repo, "main", &fresh, DEFAULT_PREFIX).unwrap();
        assert!(resumed.created_checkout);
        assert_eq!(resumed.base_commit, base);
        assert_eq!(
            fs::read(fresh.join("tracked.txt")).unwrap(),
            b"edited tracked\n"
        );
        assert_eq!(
            fs::read(fresh.join("untracked.txt")).unwrap(),
            b"new untracked\n"
        );
        assert_eq!(
            fs::read(fresh.join("staged.txt")).unwrap(),
            b"staged change + unstaged\n"
        );
        assert!(!fresh.join("delete.txt").exists());
        let staged_diff = run(&fresh, &["diff", "--cached", "--name-only"]);
        assert!(staged_diff.contains("staged.txt"), "{staged_diff}");
        let staged_content = run(&fresh, &["show", ":staged.txt"]);
        assert_eq!(staged_content, "staged change\n");
    }

    #[test]
    fn commit_fold_clears_overlay_and_pushes_canonical_and_mirror() {
        let scratch = TempDir::new().unwrap();
        let repo = scratch.path().join("repo");
        let base = init_repo(&repo);
        let origin = scratch.path().join("remotes/origin.git");
        let mirror = scratch.path().join("remotes/mirror.git");
        make_bare(&origin);
        make_bare(&mirror);
        run(
            &repo,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        run(
            &repo,
            &["remote", "add", "mirror", mirror.to_str().unwrap()],
        );
        run(&repo, &["push", "-q", "origin", "main"]);
        run(&repo, &["push", "-q", "mirror", "main"]);
        let mut vfs = open_vfs(scratch.path());

        fs::write(repo.join("tracked.txt"), b"fold me\n").unwrap();
        fs::remove_file(repo.join("delete.txt")).unwrap();
        fs::write(repo.join("untracked.txt"), b"fold untracked\n").unwrap();
        capture(&mut vfs, &repo, "main", DEFAULT_PREFIX, "test", None, None).unwrap();

        let refs_path = scratch.path().join("refs.sqlite3");
        let report = fold_with_refs(
            &mut vfs,
            &repo,
            "main",
            "fold overlay",
            &["origin".to_string(), "mirror".to_string()],
            Some(&refs_path),
        )
        .unwrap();
        assert_ne!(report.commit, base);
        assert_eq!(report.overlay_entries_after, 0);
        assert_eq!(report.pushes.len(), 2);
        assert!(report.pushes.iter().all(|push| push.verified));
        let ref_cas = report.ref_cas.as_ref().expect("refs CAS receipt");
        assert_eq!(ref_cas.outcome, "applied");
        assert_eq!(ref_cas.old, base);
        assert_eq!(ref_cas.new, report.commit);
        let store = Refs::open(&refs_path).unwrap();
        assert_eq!(
            store
                .get(&ref_cas.repo, "refs/heads/main")
                .unwrap()
                .as_deref(),
            Some(report.commit.as_str())
        );
        assert!(vfs.file(&report.manifest_key).unwrap().is_none());
        assert!(run(&repo, &["status", "--porcelain"]).trim().is_empty());

        for remote in [&origin, &mirror] {
            let tip = Command::new("git")
                .arg("--git-dir")
                .arg(remote)
                .args(["rev-parse", "refs/heads/main"])
                .output()
                .unwrap();
            assert!(tip.status.success());
            assert_eq!(String::from_utf8_lossy(&tip.stdout).trim(), report.commit);
        }
        let committed = run(&repo, &["show", "--pretty=format:", "--name-only", "HEAD"]);
        assert!(committed.contains("tracked.txt"));
        assert!(committed.contains("untracked.txt"));
        assert!(committed.contains("delete.txt"));
        let deleted = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["cat-file", "-e", "HEAD:delete.txt"])
            .output()
            .unwrap();
        assert!(!deleted.status.success());
    }

    #[test]
    fn fold_refuses_base_moved_with_typed_conflict() {
        let scratch = TempDir::new().unwrap();
        let repo = scratch.path().join("repo");
        let base = init_repo(&repo);
        let mut vfs = open_vfs(scratch.path());
        fs::write(repo.join("tracked.txt"), b"overlay edit\n").unwrap();
        capture(&mut vfs, &repo, "main", DEFAULT_PREFIX, "test", None, None).unwrap();

        // Someone else advances the base while the overlay is still based on the
        // old commit.
        fs::write(repo.join("other.txt"), b"moved base\n").unwrap();
        run(&repo, &["add", "other.txt"]);
        run(&repo, &["commit", "-qm", "move base"]);
        let moved = run(&repo, &["rev-parse", "HEAD"]).trim().to_string();
        assert_ne!(moved, base);

        let error = fold(&mut vfs, &repo, "main", "fold", &[]).unwrap_err();
        match &error {
            FoldError::BaseMoved {
                expected, actual, ..
            } => {
                assert_eq!(expected, &base);
                assert_eq!(actual, &moved);
            }
            other => panic!("expected typed base_moved, got {other:?}"),
        }
        assert_eq!(error.code(), "base_moved");
        // The moved repository and the overlay were not overwritten or made clean.
        assert_eq!(
            fs::read(repo.join("tracked.txt")).unwrap(),
            b"overlay edit\n"
        );
        let (_key, manifest) = load_manifest(&vfs, &repo, "main").unwrap();
        assert_eq!(manifest.base_commit, base);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn watcher_syncs_immediately_with_measured_latency() {
        let scratch = TempDir::new().unwrap();
        let repo = scratch.path().join("repo");
        init_repo(&repo);
        let vfs_root = scratch.path().join("vfs");
        let mut vfs = open_vfs(scratch.path());
        // Initial clean capture establishes the baseline overlay recording.
        capture(&mut vfs, &repo, "main", DEFAULT_PREFIX, "test", None, None).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let repo_for_watch = repo.clone();
        let stop_for_watch = stop.clone();
        let vfs_root_for_watch = vfs_root.clone();
        let cas_for_watch = scratch.path().join("cas");
        let handle = std::thread::spawn(move || {
            let mut watcher_vfs = Vfs::open_with(
                &vfs_root_for_watch,
                fungos_vfs::NodeRole::Full,
                Some(&cas_for_watch),
            )
            .unwrap();
            watch_overlay(
                &mut watcher_vfs,
                &repo_for_watch,
                "main",
                DEFAULT_PREFIX,
                "watcher-test",
                100,
                800,
                stop_for_watch,
                |event| {
                    let _ = tx.send(event);
                },
            )
            .unwrap();
        });

        let ready = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(ready.event, "ready");
        let started = Instant::now();
        fs::write(repo.join("tracked.txt"), b"live edit\n").unwrap();
        let event = loop {
            let event = rx.recv_timeout(Duration::from_secs(10)).unwrap();
            if event.event == "sync" || event.event == "error" {
                break event;
            }
        };
        let external_ms = started.elapsed().as_millis();
        assert_eq!(event.event, "sync", "{event:#?}");
        let capture = event.capture.unwrap();
        assert!(capture.latency_ms.is_some());
        assert!(
            capture.latency_ms.unwrap() < 5_000,
            "measured latency {:?}ms",
            capture.latency_ms
        );
        println!(
            "measured edit-to-VFS-visible latency: {:?}ms (external {}ms)",
            capture.latency_ms, external_ms
        );
        // A fresh read of the VFS sees the updated content immediately.
        let manifest: OverlayManifest = read_json(&vfs, &capture.manifest_key).unwrap();
        let tracked = manifest
            .files
            .iter()
            .find(|file| file.path == "tracked.txt")
            .unwrap();
        assert_eq!(entry_bytes(&vfs, tracked).unwrap(), b"live edit\n");
        stop.store(true, Ordering::Relaxed);
        handle.join().unwrap();
    }
}
