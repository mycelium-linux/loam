//! Local git -> VFS projection.
//!
//! This is the no-forge path: read a commit or the working tree from a local
//! checkout with the `git` CLI, then materialize it as content-addressed VFS
//! nodes. It uses no network and no forge credential.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use fungos_vfs::{ContentId, Vfs};

use crate::project::media_type;

pub struct LocalRepo {
    root: PathBuf,
}

#[derive(Debug, Clone)]
pub struct LocalEntry {
    pub path: String,
    pub oid: String,
    pub size: u64,
}

impl LocalRepo {
    pub fn open(root: impl AsRef<Path>) -> Result<Self> {
        let root = root
            .as_ref()
            .canonicalize()
            .with_context(|| format!("open local repo {}", root.as_ref().display()))?;
        if !root.join(".git").exists() {
            bail!("{} is not a git checkout", root.display());
        }
        Ok(Self { root })
    }

    pub fn head(&self) -> Result<String> {
        self.resolve("HEAD")
    }

    pub fn resolve(&self, reference: &str) -> Result<String> {
        let output = Command::new("git")
            .args(["-C", self.root.to_str().unwrap(), "rev-parse", "--verify"])
            .arg(format!("{reference}^{{commit}}"))
            .output()
            .context("run git rev-parse")?;
        if !output.status.success() {
            bail!(
                "git rev-parse {reference}: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    pub fn tree(&self, commit: &str) -> Result<Vec<LocalEntry>> {
        let output = Command::new("git")
            .args([
                "-C",
                self.root.to_str().unwrap(),
                "ls-tree",
                "-r",
                "-z",
                "--long",
                commit,
            ])
            .output()
            .context("run git ls-tree")?;
        if !output.status.success() {
            bail!(
                "git ls-tree: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        let mut entries = Vec::new();
        for record in output.stdout.split(|byte| *byte == 0) {
            if record.is_empty() {
                continue;
            }
            let record = String::from_utf8_lossy(record);
            let Some((meta, path)) = record.split_once('\t') else {
                continue;
            };
            let fields: Vec<_> = meta.split_whitespace().collect();
            if fields.len() != 4 || fields[1] != "blob" {
                continue;
            }
            entries.push(LocalEntry {
                path: path.to_string(),
                oid: fields[2].to_string(),
                size: fields[3].parse().unwrap_or(0),
            });
        }
        Ok(entries)
    }

    pub fn working_tree(&self) -> Result<Vec<(String, Vec<u8>)>> {
        let output = Command::new("git")
            .args(["-C", self.root.to_str().unwrap(), "ls-files", "-z"])
            .output()
            .context("run git ls-files")?;
        if !output.status.success() {
            bail!(
                "git ls-files: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        let mut files = Vec::new();
        for record in output.stdout.split(|byte| *byte == 0) {
            if record.is_empty() {
                continue;
            }
            let path = String::from_utf8_lossy(record).to_string();
            let full = self.root.join(&path);
            if full.is_file() {
                files.push((path, std::fs::read(full)?));
            }
        }
        Ok(files)
    }

    /// Build a patch from a VFS prefix against a git commit, without touching
    /// the worktree. The base commit is the index starting point; changed and
    /// deleted VFS paths are written into a temporary index and diffed.
    pub fn diff_vfs(&self, vfs: &Vfs, prefix: &str, base: &str) -> Result<String> {
        use std::io::Write;
        use std::process::Stdio;

        let base_commit = self.resolve(base)?;
        let base_entries = self.tree(&base_commit)?;
        let mut base_oids = std::collections::BTreeMap::new();
        for entry in &base_entries {
            base_oids.insert(entry.path.clone(), entry.oid.clone());
        }

        let prefix = prefix.trim_end_matches('/').to_string();
        let prefix_slash = format!("{prefix}/");
        let mut vfs_files = std::collections::BTreeMap::new();
        for entry in vfs.list(&prefix)? {
            let Some(path) = entry.path.strip_prefix(&prefix_slash) else {
                continue;
            };
            if path.is_empty() {
                continue;
            }
            let bytes = vfs.content(&entry.content_id)?;
            vfs_files.insert(path.to_string(), bytes);
        }

        let index = std::env::temp_dir().join(format!(
            "gitmyc-index-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        let env = [("GIT_INDEX_FILE", index.to_str().unwrap())];

        run_git(&self.root, &env, &["read-tree", &base_commit])?;
        for (path, bytes) in &vfs_files {
            let mut child = Command::new("git")
                .args([
                    "-C",
                    self.root.to_str().unwrap(),
                    "hash-object",
                    "-w",
                    "--stdin",
                ])
                .envs(env)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .context("spawn git hash-object")?;
            child
                .stdin
                .as_mut()
                .context("git hash-object stdin")?
                .write_all(bytes)?;
            let output = child.wait_with_output()?;
            if !output.status.success() {
                bail!(
                    "git hash-object: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                );
            }
            let oid = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if base_oids.get(path).map(String::as_str) == Some(oid.as_str()) {
                continue;
            }
            run_git(
                &self.root,
                &env,
                &[
                    "update-index",
                    "--add",
                    "--cacheinfo",
                    &format!("100644,{oid},{path}"),
                ],
            )?;
        }

        for path in base_oids.keys() {
            if !vfs_files.contains_key(path) {
                run_git(&self.root, &env, &["update-index", "--force-remove", path])?;
            }
        }

        let output = Command::new("git")
            .args([
                "-C",
                self.root.to_str().unwrap(),
                "diff-index",
                "--cached",
                "--binary",
                "--full-index",
                &base_commit,
            ])
            .envs(env)
            .output()
            .context("run git diff-index")?;
        let _ = std::fs::remove_file(&index);
        if !output.status.success() {
            bail!(
                "git diff-index: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    }

    pub fn status(&self) -> Result<String> {
        let output = Command::new("git")
            .args([
                "-C",
                self.root.to_str().unwrap(),
                "status",
                "--short",
                "--branch",
            ])
            .output()
            .context("run git status")?;
        if !output.status.success() {
            bail!(
                "git status: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    }

    pub fn diff(&self) -> Result<String> {
        let output = Command::new("git")
            .args(["-C", self.root.to_str().unwrap(), "diff", "HEAD"])
            .output()
            .context("run git diff")?;
        if !output.status.success() {
            bail!(
                "git diff: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    }

    /// Reset to `target`, but only if `HEAD` matches `expected` when supplied.
    pub fn reset(&self, target: &str, expected: Option<&str>, hard: bool) -> Result<String> {
        let head = self.head()?;
        if let Some(expected) = expected {
            if head != expected {
                bail!("CAS mismatch: expected {expected}, HEAD is {head}");
            }
        }
        let mut command = Command::new("git");
        command.args(["-C", self.root.to_str().unwrap(), "reset"]);
        if hard {
            command.arg("--hard");
        }
        command.arg(target);
        let status = command.status().context("run git reset")?;
        if !status.success() {
            bail!("git reset failed");
        }
        self.head()
    }

    pub fn blob(&self, oid: &str) -> Result<Vec<u8>> {
        let output = Command::new("git")
            .args(["-C", self.root.to_str().unwrap(), "cat-file", "blob", oid])
            .output()
            .context("run git cat-file")?;
        if !output.status.success() {
            bail!(
                "git cat-file {oid}: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(output.stdout)
    }

    pub fn mount_commit(&self, vfs: &mut Vfs, prefix: &str, commit: &str) -> Result<usize> {
        let entries = self.tree(commit)?;
        for entry in &entries {
            let bytes = self.blob(&entry.oid)?;
            let path = format!("{prefix}/{}", entry.path);
            let id = ContentId::from_bytes(&bytes);
            vfs.register_placeholder(
                &path,
                id.clone(),
                bytes.len() as u64,
                media_type(&entry.path),
            )
            .with_context(|| format!("register {path}"))?;
            vfs.hydrate(&path, &bytes)
                .with_context(|| format!("hydrate {path}"))?;
        }
        Ok(entries.len())
    }

    pub fn mount_working_tree(&self, vfs: &mut Vfs, prefix: &str) -> Result<usize> {
        let files = self.working_tree()?;
        for (path, bytes) in &files {
            let full = format!("{prefix}/{path}");
            let id = ContentId::from_bytes(bytes);
            vfs.register_placeholder(&full, id.clone(), bytes.len() as u64, media_type(path))
                .with_context(|| format!("register {full}"))?;
            vfs.hydrate(&full, bytes)
                .with_context(|| format!("hydrate {full}"))?;
        }
        Ok(files.len())
    }

    /// Apply a patch and stage it, without committing.
    pub fn apply_staged(&self, patch: &Path, expected: Option<&str>) -> Result<String> {
        let head = self.head()?;
        if let Some(expected) = expected {
            if head != expected {
                bail!("CAS mismatch: expected {expected}, HEAD is {head}");
            }
        }
        let output = Command::new("git")
            .args([
                "-C",
                self.root.to_str().unwrap(),
                "apply",
                "--whitespace=nowarn",
            ])
            .arg(patch)
            .output()
            .context("run git apply")?;
        if !output.status.success() {
            bail!(
                "git apply: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        let add = Command::new("git")
            .args(["-C", self.root.to_str().unwrap(), "add", "-A"])
            .status()
            .context("run git add")?;
        if !add.success() {
            bail!("git add failed");
        }
        Ok(head)
    }

    /// Commit the staged worktree after a CAS check.
    pub fn commit(&self, expected: Option<&str>, message: &str) -> Result<String> {
        let head = self.head()?;
        if let Some(expected) = expected {
            if head != expected {
                bail!("CAS mismatch: expected {expected}, HEAD is {head}");
            }
        }
        let status = Command::new("git")
            .args(["-C", self.root.to_str().unwrap(), "commit", "-m", message])
            .status()
            .context("run git commit")?;
        if !status.success() {
            bail!("git commit failed");
        }
        self.head()
    }

    /// Join exact accepted predecessor commits into an isolated integration
    /// checkout. The caller owns the worktree choice; this method refuses a
    /// dirty checkout, checks the target HEAD CAS, and aborts on conflict so a
    /// partial merge never becomes the integration commit.
    pub fn join(
        &self,
        commits: &[String],
        expected: Option<&str>,
        message: &str,
    ) -> Result<String> {
        let head = self.head()?;
        if let Some(expected) = expected {
            if head != expected {
                bail!("CAS mismatch: expected {expected}, HEAD is {head}");
            }
        }
        let status = self.status()?;
        if status.lines().any(|line| !line.starts_with("##")) {
            bail!("integration worktree is dirty: {status}");
        }
        let target = head.clone();
        for commit in commits {
            let resolved = self.resolve(commit)?;
            let output = Command::new("git")
                .args([
                    "-C",
                    self.root.to_str().unwrap(),
                    "merge",
                    "--no-ff",
                    "--no-edit",
                    "--no-gpg-sign",
                    &resolved,
                ])
                .output()
                .context("run git merge")?;
            if !output.status.success() {
                let conflicts = Command::new("git")
                    .args([
                        "-C",
                        self.root.to_str().unwrap(),
                        "diff",
                        "--name-only",
                        "--diff-filter=U",
                    ])
                    .output()
                    .ok()
                    .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
                    .unwrap_or_default();
                let _ = Command::new("git")
                    .args(["-C", self.root.to_str().unwrap(), "merge", "--abort"])
                    .status();
                let _ = Command::new("git")
                    .args([
                        "-C",
                        self.root.to_str().unwrap(),
                        "reset",
                        "--hard",
                        &target,
                    ])
                    .status();
                bail!(
                    "join conflict at {resolved}: {}{}{}",
                    String::from_utf8_lossy(&output.stderr).trim(),
                    if conflicts.is_empty() {
                        ""
                    } else {
                        "; conflicts="
                    },
                    conflicts
                );
            }
        }
        let joined = self.head()?;
        if !message.trim().is_empty() {
            // The merge commits are already made; the message is the caller's
            // intent and is retained by the Director attempt record. Do not
            // rewrite a merge commit just to echo it.
        }
        Ok(joined)
    }

    /// Apply a patch, commit it, and check the expected HEAD first.
    pub fn apply(
        &self,
        patch: &Path,
        expected: Option<&str>,
        message: &str,
        dry_run: bool,
    ) -> Result<String> {
        let head = self.head()?;
        if let Some(expected) = expected {
            if head != expected {
                bail!("CAS mismatch: expected {expected}, HEAD is {head}");
            }
        }
        if dry_run {
            return Ok(head);
        }
        let output = Command::new("git")
            .args([
                "-C",
                self.root.to_str().unwrap(),
                "apply",
                "--whitespace=nowarn",
            ])
            .arg(patch)
            .output()
            .context("run git apply")?;
        if !output.status.success() {
            bail!(
                "git apply: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        let add = Command::new("git")
            .args(["-C", self.root.to_str().unwrap(), "add", "-A"])
            .status()
            .context("run git add")?;
        if !add.success() {
            bail!("git add failed");
        }
        let commit = Command::new("git")
            .args(["-C", self.root.to_str().unwrap(), "commit", "-m", message])
            .status()
            .context("run git commit")?;
        if !commit.success() {
            bail!("git commit failed");
        }
        self.head()
    }
}

fn run_git(root: &Path, env: &[(&str, &str)], args: &[&str]) -> Result<()> {
    let output = Command::new("git")
        .args(["-C", root.to_str().unwrap()])
        .args(args)
        .envs(env.iter().copied())
        .output()
        .with_context(|| format!("run git {args:?}"))?;
    if !output.status.success() {
        bail!(
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use fungos_vfs::NodeRole;

    fn repo() -> (tempfile::TempDir, LocalRepo) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for args in [
            vec!["init", "-q"],
            vec!["config", "user.email", "test@example.com"],
            vec!["config", "user.name", "Test"],
        ] {
            assert!(
                Command::new("git")
                    .current_dir(root)
                    .args(args)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        std::fs::write(root.join("hello.txt"), b"hello from local git\n").unwrap();
        assert!(
            Command::new("git")
                .current_dir(root)
                .args(["add", "."])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .current_dir(root)
                .args(["commit", "-qm", "init"])
                .status()
                .unwrap()
                .success()
        );
        let local = LocalRepo::open(root).unwrap();
        (dir, local)
    }

    #[test]
    fn mounts_a_local_commit() {
        let (dir, local) = repo();
        let head = local.head().unwrap();
        let vfs_root = dir.path().join("vfs");
        let mut vfs = Vfs::open_with_role(&vfs_root, NodeRole::Full).unwrap();
        let prefix = format!("local@{}", &head[..12]);
        assert_eq!(local.mount_commit(&mut vfs, &prefix, &head).unwrap(), 1);
        assert!(vfs.file(&format!("{prefix}/hello.txt")).unwrap().is_some());
    }

    #[test]
    fn status_diff_and_reset() {
        let (dir, local) = repo();
        std::fs::write(dir.path().join("hello.txt"), b"dirty\n").unwrap();
        let status = local.status().unwrap();
        assert!(status.contains("hello.txt"));
        let diff = local.diff().unwrap();
        assert!(diff.contains("-hello from local git"));
        assert!(diff.contains("+dirty"));
        let head = local.head().unwrap();
        let reset = local.reset("HEAD", Some(&head), true).unwrap();
        assert_eq!(reset, head);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("hello.txt")).unwrap(),
            "hello from local git\n"
        );
    }

    fn git(root: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .current_dir(root)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    #[test]
    fn joins_exact_predecessors_with_target_cas_and_reports_conflict() {
        let (dir, local) = repo();
        let root = dir.path();
        let base = local.head().unwrap();

        git(root, &["checkout", "-qb", "a", &base]);
        std::fs::write(root.join("a.txt"), b"a\n").unwrap();
        git(root, &["add", "a.txt"]);
        git(root, &["commit", "-qm", "a"]);
        let a = local.head().unwrap();

        git(root, &["checkout", "-qb", "b", &base]);
        std::fs::write(root.join("b.txt"), b"b\n").unwrap();
        git(root, &["add", "b.txt"]);
        git(root, &["commit", "-qm", "b"]);
        let b = local.head().unwrap();

        git(root, &["checkout", "-qB", "integration", &base]);
        let joined = local
            .join(&[a.clone(), b.clone()], Some(&base), "join A+B")
            .unwrap();
        assert_ne!(joined, base);
        assert_eq!(std::fs::read_to_string(root.join("a.txt")).unwrap(), "a\n");
        assert_eq!(std::fs::read_to_string(root.join("b.txt")).unwrap(), "b\n");

        git(root, &["reset", "-q", "--hard", &base]);
        let failed = local.join(
            &[a, b],
            Some("0000000000000000000000000000000000000000"),
            "join",
        );
        assert!(failed.unwrap_err().to_string().contains("CAS mismatch"));
    }

    #[test]
    fn a_join_conflict_aborts_without_leaving_a_merge() {
        let (dir, local) = repo();
        let root = dir.path();
        let base = local.head().unwrap();
        git(root, &["checkout", "-qb", "a", &base]);
        std::fs::write(root.join("hello.txt"), b"from a\n").unwrap();
        git(root, &["commit", "-qam", "a"]);
        let a = local.head().unwrap();
        git(root, &["checkout", "-qB", "b", &base]);
        std::fs::write(root.join("hello.txt"), b"from b\n").unwrap();
        git(root, &["commit", "-qam", "b"]);
        let b = local.head().unwrap();
        git(root, &["checkout", "-qB", "integration", &base]);
        let failed = local.join(&[a, b], Some(&base), "join conflict");
        let error = failed.unwrap_err().to_string();
        assert!(error.contains("join conflict"));
        assert!(error.contains("hello.txt"));
        assert_eq!(local.head().unwrap(), base);
        assert!(!local.status().unwrap().contains("hello.txt"));
    }

    #[test]
    fn applies_a_patch_with_cas() {
        let (dir, local) = repo();
        let head = local.head().unwrap();
        std::fs::write(dir.path().join("hello.txt"), b"changed\n").unwrap();
        let patch = dir.path().join("change.patch");
        let output = Command::new("git")
            .current_dir(dir.path())
            .args(["diff"])
            .output()
            .unwrap();
        std::fs::write(&patch, output.stdout).unwrap();
        assert!(
            Command::new("git")
                .current_dir(dir.path())
                .args(["checkout", "--", "hello.txt"])
                .status()
                .unwrap()
                .success()
        );
        let next = local.apply(&patch, Some(&head), "apply", false).unwrap();
        assert_ne!(next, head);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("hello.txt")).unwrap(),
            "changed\n"
        );
        assert!(local.apply(&patch, Some(&head), "stale", false).is_err());
    }
}
