//! GitHub forge operations through the FPL-auth Geode bridge.
//!
//! This is the consuming half of the bridge: `gitmycd` authorizes one forge
//! operation against the desktop-scoped [`ForgeConfig`], leases the
//! purpose-bound credential from the host `geoded` socket (where the
//! FPL-auth bridge provider resolves the virtual reference), calls the
//! GitHub API with the leased material held only in this process's memory,
//! zeroizes it, and emits a secret-free receipt.
//!
//! The token never appears in argv, env, logs, receipts, or files. Callers
//! name a desktop, repository, and refs; policy decides whether a lease is
//! even requested.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};

use crate::forge_policy::{
    FORGE_PR_LIST_PURPOSE, FORGE_PR_MERGE_PURPOSE, FORGE_REPO_CREATE_PURPOSE, ForgeConfig,
    GIT_FETCH_PURPOSE, GIT_PUSH_PURPOSE, LazyForkEnroll, Operation, PolicyReceipt, PolicyRequest,
};

pub const RECEIPT_SCHEMA: &str = "soil.git.forge-github-receipt.v1";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PullRequest {
    pub number: u64,
    pub html_url: String,
    pub title: String,
    pub state: String,
    pub head_ref: String,
    pub base_ref: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_sha: Option<String>,
    #[serde(default)]
    pub merged: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_commit_sha: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForgeReceipt {
    pub schema: String,
    pub policy: PolicyReceipt,
    /// `created`, `existing`, `listed`, or `denied`.
    pub outcome: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pull_request: Option<PullRequest>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pull_requests: Vec<PullRequest>,
    pub credential_reference: Option<String>,
    pub lease_purpose: Option<String>,
    /// Lazy-fork mirror enrollment hook outcome, when configured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lazy_fork_enroll: Option<LazyForkReceipt>,
    /// Sync-on-forge-push hook outcome, when configured. `status` is
    /// `synced`, `already_mirrored`, or `warning` (hook failed; the forge
    /// operation proceeded and the pull mirror will catch up on interval).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mirror_sync: Option<LazyForkReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<RepositoryInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepositoryInfo {
    pub full_name: String,
    pub html_url: String,
    pub private: bool,
    pub default_branch: Option<String>,
}

/// Secret-free lazy-fork enroll hook receipt. `status` is one of
/// `already_mirrored`, `enrolled`, `deduped`, or `warning` (hook failed;
/// forge operation proceeded regardless).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LazyForkReceipt {
    pub status: String,
    pub project: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub detail: String,
}

pub struct ForgeGithub {
    config: ForgeConfig,
    geode_socket: PathBuf,
    api_base: String,
}

impl ForgeGithub {
    pub fn new(config: ForgeConfig, geode_socket: PathBuf) -> Result<Self> {
        config
            .validate()
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        Ok(Self {
            config,
            geode_socket,
            api_base: "https://api.github.com".into(),
        })
    }

    /// List open PRs for a head branch (duplicate guard + readback).
    pub fn list_pulls(
        &self,
        desktop: &str,
        project: &str,
        endpoint: &str,
        head_branch: &str,
    ) -> Result<ForgeReceipt> {
        let request = PolicyRequest {
            desktop: desktop.into(),
            project: project.into(),
            endpoint: endpoint.into(),
            operation: Operation::PullRequestList,
            reference: Some(format!("refs/heads/{head_branch}")),
            force: false,
        };
        let authorized = self.authorize(&request)?;
        let lazy = self.lazy_fork_enroll(project);
        let mut token = self.lease(
            &authorized.credential.reference,
            FORGE_PR_LIST_PURPOSE,
            authorized.credential.max_lease_ms,
        )?;
        let owner = project.split('/').next().unwrap_or_default();
        let url = format!(
            "{}/repos/{project}/pulls?state=open&head={owner}:{head_branch}",
            self.api_base
        );
        let result = self.api_get(&url, &token);
        zeroize(&mut token);
        let pulls: Vec<PullRequest> = result?
            .as_array()
            .map(|items| items.iter().filter_map(map_pull).collect())
            .unwrap_or_default();
        Ok(ForgeReceipt {
            schema: RECEIPT_SCHEMA.into(),
            policy: self.config.receipt(&request, &Ok(authorized.clone())),
            outcome: "listed".into(),
            pull_request: None,
            pull_requests: pulls,
            credential_reference: Some(authorized.credential.reference.clone()),
            lease_purpose: Some(FORGE_PR_LIST_PURPOSE.into()),
            lazy_fork_enroll: lazy,
            mirror_sync: None,
            repository: None,
            git_detail: None,
        })
    }

    /// Create a PR, or return the existing open PR for the head branch.
    /// Verifies by API readback before reporting `created`.
    pub fn create_pull(
        &self,
        desktop: &str,
        project: &str,
        endpoint: &str,
        head_branch: &str,
        base_branch: &str,
        title: &str,
        body: &str,
    ) -> Result<ForgeReceipt> {
        let request = PolicyRequest {
            desktop: desktop.into(),
            project: project.into(),
            endpoint: endpoint.into(),
            operation: Operation::PullRequestCreate,
            reference: Some(format!("refs/heads/{head_branch}")),
            force: false,
        };
        let authorized = self.authorize(&request)?;
        let lazy = self.lazy_fork_enroll(project);

        // Duplicate guard first, under the list purpose.
        let existing = self.list_pulls(desktop, project, endpoint, head_branch)?;
        if let Some(pull) = existing.pull_requests.into_iter().next() {
            return Ok(ForgeReceipt {
                schema: RECEIPT_SCHEMA.into(),
                policy: self.config.receipt(&request, &Ok(authorized.clone())),
                outcome: "existing".into(),
                pull_request: Some(pull),
                pull_requests: vec![],
                credential_reference: Some(authorized.credential.reference.clone()),
                lease_purpose: Some(authorized.credential.purpose.clone()),
                lazy_fork_enroll: lazy.clone(),
                mirror_sync: self.mirror_sync(project),
                repository: None,
                git_detail: None,
            });
        }

        let mut token = self.lease(
            &authorized.credential.reference,
            &authorized.credential.purpose,
            authorized.credential.max_lease_ms,
        )?;
        let url = format!("{}/repos/{project}/pulls", self.api_base);
        let payload = serde_json::json!({
            "title": title,
            "head": head_branch,
            "base": base_branch,
            "body": body,
        });
        let created = self.api_post(&url, &token, &payload);
        let pull = match created {
            Ok(value) => map_pull(&value),
            Err(error) => {
                zeroize(&mut token);
                return Err(error);
            }
        };
        let Some(pull) = pull else {
            zeroize(&mut token);
            bail!("GitHub create response did not contain a pull request");
        };
        // Readback verification under the same lease.
        let readback = self.api_get(
            &format!("{}/repos/{project}/pulls/{}", self.api_base, pull.number),
            &token,
        );
        zeroize(&mut token);
        let verified = readback.ok().and_then(|v| map_pull(&v)).unwrap_or(pull);
        Ok(ForgeReceipt {
            schema: RECEIPT_SCHEMA.into(),
            policy: self.config.receipt(&request, &Ok(authorized.clone())),
            outcome: "created".into(),
            pull_request: Some(verified),
            pull_requests: vec![],
            credential_reference: Some(authorized.credential.reference.clone()),
            lease_purpose: Some(authorized.credential.purpose.clone()),
            lazy_fork_enroll: lazy,
            mirror_sync: self.mirror_sync(project),
            repository: None,
            git_detail: None,
        })
    }

    /// Merge an existing PR — the only verb that may land on a protected
    /// base. Verification order is fail-closed: policy allowlist/desktop
    /// first (list purpose), fetch the PR, refuse closed-unmerged, return
    /// `already_merged` idempotently, check expected head/base tips when
    /// provided, then authorize PullRequestMerge against the actual base
    /// ref and lease under forge.pr.merge. The merge call pins `sha` to
    /// the verified head tip so a head that moved mid-flight is refused
    /// by the forge (409), never merged blind. No force, head branch is
    /// never deleted. Readback verifies merged state + base tip.
    #[allow(clippy::too_many_arguments)]
    pub fn merge_pull(
        &self,
        desktop: &str,
        project: &str,
        endpoint: &str,
        number: u64,
        method: &str,
        expected_head_sha: Option<&str>,
        expected_base_sha: Option<&str>,
    ) -> Result<ForgeReceipt> {
        if !matches!(method, "rebase" | "merge" | "squash") {
            bail!("merge method must be rebase|merge|squash, got {method:?}");
        }
        // Gate 1: allowlist + desktop, before any lease.
        let list_request = PolicyRequest {
            desktop: desktop.into(),
            project: project.into(),
            endpoint: endpoint.into(),
            operation: Operation::PullRequestList,
            reference: None,
            force: false,
        };
        let list_authorized = self.authorize(&list_request)?;
        let lazy = self.lazy_fork_enroll(project);
        let mut probe = self.lease(
            &list_authorized.credential.reference,
            FORGE_PR_LIST_PURPOSE,
            list_authorized.credential.max_lease_ms,
        )?;
        let fetched = self.api_get(
            &format!("{}/repos/{project}/pulls/{number}", self.api_base),
            &probe,
        );
        zeroize(&mut probe);
        let pull = fetched
            .ok()
            .and_then(|v| map_pull(&v))
            .with_context(|| format!("pull request #{number} not found in {project}"))?;
        // Gate 2: state + expected tips, still no merge lease requested.
        let verdict = check_mergeable(&pull, expected_head_sha, expected_base_sha)?;
        // Gate 3: merge policy against the actual base ref (protected
        // bases allowed only here).
        let request = PolicyRequest {
            desktop: desktop.into(),
            project: project.into(),
            endpoint: endpoint.into(),
            operation: Operation::PullRequestMerge,
            reference: Some(format!("refs/heads/{}", pull.base_ref)),
            force: false,
        };
        let authorized = self.authorize(&request)?;
        if verdict == MergeVerdict::AlreadyMerged {
            let receipt = ForgeReceipt {
                schema: RECEIPT_SCHEMA.into(),
                policy: self.config.receipt(&request, &Ok(authorized.clone())),
                outcome: "already_merged".into(),
                pull_request: Some(pull),
                pull_requests: vec![],
                credential_reference: Some(authorized.credential.reference.clone()),
                lease_purpose: Some(FORGE_PR_LIST_PURPOSE.into()),
                lazy_fork_enroll: lazy,
                mirror_sync: None,
                repository: None,
                git_detail: Some(format!("method={method}")),
            };
            audit(&receipt);
            return Ok(receipt);
        }
        let head_sha = pull
            .head_sha
            .clone()
            .context("pull request head sha missing; refusing to merge unpinned")?;
        let mut token = self.lease(
            &authorized.credential.reference,
            FORGE_PR_MERGE_PURPOSE,
            authorized.credential.max_lease_ms,
        )?;
        let payload = serde_json::json!({
            "sha": head_sha,
            "merge_method": method,
        });
        let merged = self.api_put(
            &format!("{}/repos/{project}/pulls/{number}/merge", self.api_base),
            &token,
            &payload,
        );
        let merge_sha = match merged {
            Ok(value) => value.get("sha").and_then(|v| v.as_str()).map(str::to_owned),
            Err(error) => {
                zeroize(&mut token);
                return Err(error);
            }
        };
        // Readback: PR merged state + base branch tip, same lease.
        let readback = self
            .api_get(
                &format!("{}/repos/{project}/pulls/{number}", self.api_base),
                &token,
            )
            .ok()
            .and_then(|v| map_pull(&v));
        let base_tip = self
            .api_get(
                &format!(
                    "{}/repos/{project}/git/ref/heads/{}",
                    self.api_base, pull.base_ref
                ),
                &token,
            )
            .ok()
            .and_then(|v| {
                v.get("object")
                    .and_then(|o| o.get("sha"))
                    .and_then(|s| s.as_str())
                    .map(str::to_owned)
            });
        zeroize(&mut token);
        let verified = readback.unwrap_or(pull);
        if !verified.merged {
            bail!("merge readback does not show PR #{number} merged; refusing to report success");
        }
        let receipt = ForgeReceipt {
            schema: RECEIPT_SCHEMA.into(),
            policy: self.config.receipt(&request, &Ok(authorized.clone())),
            outcome: "merged".into(),
            pull_request: Some(verified),
            pull_requests: vec![],
            credential_reference: Some(authorized.credential.reference.clone()),
            lease_purpose: Some(FORGE_PR_MERGE_PURPOSE.into()),
            lazy_fork_enroll: lazy,
            mirror_sync: self.mirror_sync(project),
            repository: None,
            git_detail: Some(format!(
                "method={method} merge_sha={} base_tip={}",
                merge_sha.as_deref().unwrap_or("unknown"),
                base_tip.as_deref().unwrap_or("unknown")
            )),
        };
        audit(&receipt);
        Ok(receipt)
    }

    /// Create a repository (private unless `public`), duplicate-guarded:
    /// an existing repo returns `existing` untouched. Owner must match the
    /// allowlist via policy; creation goes to /user/repos when the owner is
    /// the authenticated login, else /orgs/{owner}/repos.
    pub fn create_repo(
        &self,
        desktop: &str,
        project: &str,
        endpoint: &str,
        description: Option<&str>,
        public: bool,
    ) -> Result<ForgeReceipt> {
        let request = PolicyRequest {
            desktop: desktop.into(),
            project: project.into(),
            endpoint: endpoint.into(),
            operation: Operation::RepoCreate,
            reference: None,
            force: false,
        };
        let authorized = self.authorize(&request)?;
        let mut token = self.lease(
            &authorized.credential.reference,
            FORGE_REPO_CREATE_PURPOSE,
            authorized.credential.max_lease_ms,
        )?;
        let result = (|| -> Result<(String, RepositoryInfo)> {
            if let Ok(existing) =
                self.api_get(&format!("{}/repos/{project}", self.api_base), &token)
            {
                if let Some(info) = map_repo(&existing) {
                    return Ok(("existing".into(), info));
                }
            }
            let (owner, name) = project.split_once('/').context("repo must be owner/name")?;
            let me = self.api_get(&format!("{}/user", self.api_base), &token)?;
            let login = me.get("login").and_then(|v| v.as_str()).unwrap_or_default();
            let url = if login.eq_ignore_ascii_case(owner) {
                format!("{}/user/repos", self.api_base)
            } else {
                format!("{}/orgs/{owner}/repos", self.api_base)
            };
            let payload = serde_json::json!({
                "name": name,
                "private": !public,
                "description": description.unwrap_or_default(),
                "auto_init": false,
            });
            let created = self.api_post(&url, &token, &payload)?;
            let info = map_repo(&created).context("GitHub create response missing repository")?;
            // Readback verify.
            let readback = self.api_get(&format!("{}/repos/{project}", self.api_base), &token)?;
            let verified = map_repo(&readback).unwrap_or(info);
            if !public && !verified.private {
                bail!("created repository is not private; refusing to report success");
            }
            Ok(("created".into(), verified))
        })();
        zeroize(&mut token);
        let (outcome, info) = result?;
        let receipt = ForgeReceipt {
            schema: RECEIPT_SCHEMA.into(),
            policy: self.config.receipt(&request, &Ok(authorized.clone())),
            outcome,
            pull_request: None,
            pull_requests: vec![],
            credential_reference: Some(authorized.credential.reference.clone()),
            lease_purpose: Some(FORGE_REPO_CREATE_PURPOSE.into()),
            lazy_fork_enroll: self.lazy_fork_enroll(project),
            mirror_sync: None,
            repository: Some(info),
            git_detail: None,
        };
        audit(&receipt);
        Ok(receipt)
    }

    /// `git fetch` from the forge into a local checkout, credential leased
    /// under git.fetch and handed to git via an inherited pipe fd — never
    /// argv, env, or a file.
    pub fn git_fetch(
        &self,
        desktop: &str,
        project: &str,
        endpoint: &str,
        local: &Path,
        refspecs: &[String],
    ) -> Result<ForgeReceipt> {
        let request = PolicyRequest {
            desktop: desktop.into(),
            project: project.into(),
            endpoint: endpoint.into(),
            operation: Operation::Fetch,
            reference: None,
            force: false,
        };
        let authorized = self.authorize(&request)?;
        let mut token = self.lease(
            &authorized.credential.reference,
            GIT_FETCH_PURPOSE,
            authorized.credential.max_lease_ms,
        )?;
        let url = format!("https://github.com/{project}.git");
        let mut args = vec!["fetch".to_string(), url];
        args.extend(refspecs.iter().cloned());
        let result = run_git_with_lease(local, &args, &token);
        zeroize(&mut token);
        let detail = result?;
        let receipt = ForgeReceipt {
            schema: RECEIPT_SCHEMA.into(),
            policy: self.config.receipt(&request, &Ok(authorized.clone())),
            outcome: "fetched".into(),
            pull_request: None,
            pull_requests: vec![],
            credential_reference: Some(authorized.credential.reference.clone()),
            lease_purpose: Some(GIT_FETCH_PURPOSE.into()),
            lazy_fork_enroll: self.lazy_fork_enroll(project),
            mirror_sync: None,
            repository: None,
            git_detail: Some(detail),
        };
        audit(&receipt);
        Ok(receipt)
    }

    /// `git push` one branch. Topic branches go through PushTopic policy
    /// (protected refs denied). Pushing main/master is allowed only as
    /// PushInitial into a repo the forge reports as having zero refs —
    /// verified via API before the push lease is requested. Never force.
    pub fn git_push(
        &self,
        desktop: &str,
        project: &str,
        endpoint: &str,
        local: &Path,
        branch: &str,
    ) -> Result<ForgeReceipt> {
        let reference = format!("refs/heads/{branch}");
        let initial = branch == "main" || branch == "master";
        let request = PolicyRequest {
            desktop: desktop.into(),
            project: project.into(),
            endpoint: endpoint.into(),
            operation: if initial {
                Operation::PushInitial
            } else {
                Operation::PushTopic
            },
            reference: Some(reference.clone()),
            force: false,
        };
        let authorized = self.authorize(&request)?;
        if initial {
            // Emptiness proof under the list purpose before any push lease.
            let mut probe = self.lease(
                &authorized.credential.reference,
                FORGE_PR_LIST_PURPOSE,
                authorized.credential.max_lease_ms,
            )?;
            let refs = self.api_get(
                &format!("{}/repos/{project}/git/matching-refs/heads", self.api_base),
                &probe,
            );
            zeroize(&mut probe);
            // GitHub answers 409 "Git Repository is empty" for matching-refs
            // on a repo with zero refs: that is the emptiness proof.
            let count = match refs {
                Ok(v) => v.as_array().map(|a| a.len()).unwrap_or(0),
                Err(e) if e.to_string().contains("409") => 0,
                Err(e) => return Err(e),
            };
            if count > 0 {
                bail!(
                    "initial push refused: {project} already has {count} branch(es); land via topic branch + PR"
                );
            }
        }
        let mut token = self.lease(
            &authorized.credential.reference,
            GIT_PUSH_PURPOSE,
            authorized.credential.max_lease_ms,
        )?;
        let url = format!("https://github.com/{project}.git");
        let args = vec!["push".to_string(), url, format!("{reference}:{reference}")];
        let result = run_git_with_lease(local, &args, &token);
        zeroize(&mut token);
        let detail = result?;
        let receipt = ForgeReceipt {
            schema: RECEIPT_SCHEMA.into(),
            policy: self.config.receipt(&request, &Ok(authorized.clone())),
            outcome: if initial {
                "pushed_initial".into()
            } else {
                "pushed".into()
            },
            pull_request: None,
            pull_requests: vec![],
            credential_reference: Some(authorized.credential.reference.clone()),
            lease_purpose: Some(GIT_PUSH_PURPOSE.into()),
            lazy_fork_enroll: self.lazy_fork_enroll(project),
            mirror_sync: self.mirror_sync(project),
            repository: None,
            git_detail: Some(detail),
        };
        audit(&receipt);
        Ok(receipt)
    }

    /// Invoke the configured lazy-fork enroll hook for an authorized repo.
    /// Called only after policy authorization, so denied repos never reach
    /// the hook. Bounded wait; any failure is a `warning` receipt.
    fn lazy_fork_enroll(&self, project: &str) -> Option<LazyForkReceipt> {
        let hook = self.config.lazy_fork_enroll.as_ref()?;
        Some(run_hook(hook, project, "enrolled"))
    }

    /// Invoke the configured mirror-sync hook for an authorized repo.
    /// Called only after policy authorization and a successful forge
    /// operation that follows a push, so denied repos never reach it and
    /// the downstream pull mirror syncs now instead of on its interval.
    fn mirror_sync(&self, project: &str) -> Option<LazyForkReceipt> {
        let hook = self.config.mirror_sync.as_ref()?;
        Some(run_hook(hook, project, "synced"))
    }

    /// Explicit post-push trigger (`forge-mirror-sync` verb): authorize the
    /// repo against policy (allowlist + desktop; no credential is leased),
    /// then run the mirror-sync hook. Push scripts call this immediately
    /// after `git push` so the mirror lag is seconds, not the interval.
    pub fn sync_mirror(
        &self,
        desktop: &str,
        project: &str,
        endpoint: &str,
    ) -> Result<ForgeReceipt> {
        let request = PolicyRequest {
            desktop: desktop.into(),
            project: project.into(),
            endpoint: endpoint.into(),
            operation: Operation::PullRequestList,
            reference: None,
            force: false,
        };
        let authorized = self.authorize(&request)?;
        let lazy = self.lazy_fork_enroll(project);
        let sync = self.mirror_sync(project);
        Ok(ForgeReceipt {
            schema: RECEIPT_SCHEMA.into(),
            policy: self.config.receipt(&request, &Ok(authorized)),
            outcome: "mirror_synced".into(),
            pull_request: None,
            pull_requests: vec![],
            credential_reference: None,
            lease_purpose: None,
            lazy_fork_enroll: lazy,
            mirror_sync: sync,
            repository: None,
            git_detail: None,
        })
    }

    fn authorize(&self, request: &PolicyRequest) -> Result<crate::forge_policy::Authorized> {
        match self.config.authorize(request) {
            Ok(authorized) => Ok(authorized),
            Err(denied) => {
                let receipt = ForgeReceipt {
                    schema: RECEIPT_SCHEMA.into(),
                    policy: self.config.receipt(request, &Err(denied.clone())),
                    outcome: "denied".into(),
                    pull_request: None,
                    pull_requests: vec![],
                    credential_reference: None,
                    lease_purpose: None,
                    lazy_fork_enroll: None,
                    mirror_sync: None,
                    repository: None,
                    git_detail: None,
                };
                // Denial receipt goes to stderr as JSON; the error carries
                // the same reason. No lease was requested.
                eprintln!("{}", serde_json::to_string(&receipt).unwrap_or_default());
                bail!("forge policy denied: {denied}")
            }
        }
    }

    /// Lease through the host geoded socket. Material lives only in the
    /// returned buffer; callers zeroize after use.
    fn lease(&self, reference: &str, purpose: &str, ttl_ms: u64) -> Result<Vec<u8>> {
        lease_from_geoded(&self.geode_socket, reference, purpose, ttl_ms)
    }

    fn api_get(&self, url: &str, token: &[u8]) -> Result<serde_json::Value> {
        let response = ureq::get(url)
            .set("Authorization", &bearer(token)?)
            .set("Accept", "application/vnd.github+json")
            .set("X-GitHub-Api-Version", "2022-11-28")
            .set("User-Agent", "gitmycd")
            .call();
        read_response(response)
    }

    fn api_post(
        &self,
        url: &str,
        token: &[u8],
        payload: &serde_json::Value,
    ) -> Result<serde_json::Value> {
        let response = ureq::post(url)
            .set("Authorization", &bearer(token)?)
            .set("Accept", "application/vnd.github+json")
            .set("X-GitHub-Api-Version", "2022-11-28")
            .set("User-Agent", "gitmycd")
            .send_json(payload.clone());
        read_response(response)
    }

    fn api_put(
        &self,
        url: &str,
        token: &[u8],
        payload: &serde_json::Value,
    ) -> Result<serde_json::Value> {
        let response = ureq::put(url)
            .set("Authorization", &bearer(token)?)
            .set("Accept", "application/vnd.github+json")
            .set("X-GitHub-Api-Version", "2022-11-28")
            .set("User-Agent", "gitmycd")
            .send_json(payload.clone());
        read_response(response)
    }
}

/// Run `hook.command + [project]` with dedupe markers and a bounded wait.
/// The hook itself (pris `mirror-github.py --enroll-one`) is idempotent:
/// already-mirrored exits 0. Markers keep repeat forge access from
/// re-invoking it; a failed run removes its marker so the next access
/// retries. Output detail is first-line, truncated, printable-only.
pub fn run_lazy_fork_hook(hook: &LazyForkEnroll, project: &str) -> LazyForkReceipt {
    run_hook(hook, project, "enrolled")
}

/// Shared bounded hook runner. `success_status` distinguishes enroll
/// (`enrolled`) from mirror-sync (`synced`) receipts.
pub fn run_hook(hook: &LazyForkEnroll, project: &str, success_status: &str) -> LazyForkReceipt {
    let receipt = |status: &str, exit_code: Option<i32>, detail: String| LazyForkReceipt {
        status: status.into(),
        project: project.into(),
        exit_code,
        detail,
    };
    let marker = hook
        .state_dir
        .as_ref()
        .map(|dir| Path::new(dir).join(format!("{}.enrolled", project.replace('/', "--"))));
    if let Some(marker) = &marker {
        if let Some(parent) = marker.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                return receipt("warning", None, format!("state dir: {e}"));
            }
        }
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(marker)
        {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                return receipt(
                    "deduped",
                    None,
                    "enroll hook already ran for this repo".into(),
                );
            }
            Err(e) => return receipt("warning", None, format!("dedupe marker: {e}")),
        }
    }
    let clear_marker = |marker: &Option<PathBuf>| {
        if let Some(marker) = marker {
            let _ = std::fs::remove_file(marker);
        }
    };
    let mut child = match Command::new(&hook.command[0])
        .args(&hook.command[1..])
        .arg(project)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(e) => {
            clear_marker(&marker);
            return receipt("warning", None, format!("spawn enroll hook: {e}"));
        }
    };
    let deadline = Instant::now() + Duration::from_millis(hook.timeout_ms);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    clear_marker(&marker);
                    return receipt(
                        "warning",
                        None,
                        format!("enroll hook timed out after {}ms", hook.timeout_ms),
                    );
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                clear_marker(&marker);
                return receipt("warning", None, format!("wait enroll hook: {e}"));
            }
        }
    }
    match child.wait_with_output() {
        Ok(output) => {
            let detail = sanitize_detail(&output.stdout, &output.stderr);
            let code = output.status.code();
            if output.status.success() {
                let status = if detail.contains("already mirrored") {
                    "already_mirrored"
                } else {
                    success_status
                };
                receipt(status, code, detail)
            } else {
                clear_marker(&marker);
                receipt("warning", code, detail)
            }
        }
        Err(e) => {
            clear_marker(&marker);
            receipt("warning", None, format!("read enroll hook output: {e}"))
        }
    }
}

fn sanitize_detail(stdout: &[u8], stderr: &[u8]) -> String {
    let text = if stdout.iter().any(|b| !b.is_ascii_whitespace()) {
        stdout
    } else {
        stderr
    };
    let line = String::from_utf8_lossy(text);
    let first = line.lines().next().unwrap_or_default();
    first
        .chars()
        .filter(|c| !c.is_control())
        .take(200)
        .collect()
}

fn bearer(token: &[u8]) -> Result<String> {
    let text = std::str::from_utf8(token).context("leased credential is not UTF-8")?;
    Ok(format!("Bearer {}", text.trim()))
}

fn read_response(
    response: std::result::Result<ureq::Response, ureq::Error>,
) -> Result<serde_json::Value> {
    match response {
        Ok(resp) => resp
            .into_json::<serde_json::Value>()
            .context("parse GitHub API response"),
        Err(ureq::Error::Status(code, resp)) => {
            let body = resp.into_string().unwrap_or_default();
            // GitHub error bodies name scopes/messages, never the token.
            let message = serde_json::from_str::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| v.get("message").and_then(|m| m.as_str()).map(str::to_owned))
                .unwrap_or_else(|| "no message".into());
            bail!("GitHub API HTTP {code}: {message}")
        }
        Err(error) => Err(anyhow::anyhow!("GitHub API transport: {error}")),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MergeVerdict {
    Mergeable,
    AlreadyMerged,
}

/// Pure pre-merge gate: open PR, expected tips match (prefix match so a
/// short sha the operator verified is accepted, minimum 7 chars).
fn check_mergeable(
    pull: &PullRequest,
    expected_head_sha: Option<&str>,
    expected_base_sha: Option<&str>,
) -> Result<MergeVerdict> {
    if pull.merged {
        return Ok(MergeVerdict::AlreadyMerged);
    }
    if pull.state != "open" {
        bail!(
            "pull request #{} is {} and unmerged; refusing to merge",
            pull.number,
            pull.state
        );
    }
    for (label, expected, actual) in [
        ("head", expected_head_sha, pull.head_sha.as_deref()),
        ("base", expected_base_sha, pull.base_sha.as_deref()),
    ] {
        if let Some(expected) = expected {
            let actual = actual.with_context(|| format!("PR {label} sha missing"))?;
            if expected.len() < 7 || !actual.starts_with(expected) {
                bail!("{label} tip mismatch: expected {expected}, PR {label} is {actual}");
            }
        }
    }
    Ok(MergeVerdict::Mergeable)
}

fn map_pull(value: &serde_json::Value) -> Option<PullRequest> {
    Some(PullRequest {
        number: value.get("number")?.as_u64()?,
        html_url: value.get("html_url")?.as_str()?.to_owned(),
        title: value.get("title")?.as_str()?.to_owned(),
        state: value.get("state")?.as_str()?.to_owned(),
        head_ref: value.get("head")?.get("ref")?.as_str()?.to_owned(),
        base_ref: value.get("base")?.get("ref")?.as_str()?.to_owned(),
        head_sha: value
            .get("head")
            .and_then(|h| h.get("sha"))
            .and_then(|v| v.as_str())
            .map(str::to_owned),
        base_sha: value
            .get("base")
            .and_then(|b| b.get("sha"))
            .and_then(|v| v.as_str())
            .map(str::to_owned),
        merged: value
            .get("merged")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
            || value.get("merged_at").is_some_and(|v| !v.is_null()),
        merge_commit_sha: value
            .get("merge_commit_sha")
            .and_then(|v| v.as_str())
            .map(str::to_owned),
    })
}

fn map_repo(value: &serde_json::Value) -> Option<RepositoryInfo> {
    Some(RepositoryInfo {
        full_name: value.get("full_name")?.as_str()?.to_owned(),
        html_url: value.get("html_url")?.as_str()?.to_owned(),
        private: value.get("private")?.as_bool()?,
        default_branch: value
            .get("default_branch")
            .and_then(|v| v.as_str())
            .map(str::to_owned),
    })
}

/// Append the secret-free receipt to the forge audit log (best effort).
fn audit(receipt: &ForgeReceipt) {
    let Some(home) = std::env::var_os("HOME") else {
        return;
    };
    let dir = Path::new(&home).join(".local/state/gitmyc");
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("forge-audit.jsonl"))
    {
        let _ = writeln!(
            file,
            "{}",
            serde_json::to_string(receipt).unwrap_or_default()
        );
    }
}

/// Run git with the leased token delivered over an inherited pipe (fd 3)
/// to `gitmycd forge-cred-helper`. Token never touches argv/env/files.
fn run_git_with_lease(local: &Path, args: &[String], token: &[u8]) -> Result<String> {
    use std::os::unix::process::CommandExt;
    let mut fds = [0i32; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        bail!("pipe for credential handoff failed");
    }
    let (read_fd, write_fd) = (fds[0], fds[1]);
    let exe = std::env::current_exe().context("current exe for cred helper")?;
    let helper = format!("!{} forge-cred-helper", exe.display());
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(local)
        .arg("-c")
        .arg(format!("credential.helper={helper}"))
        .arg("-c")
        .arg("credential.useHttpPath=false")
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    unsafe {
        command.pre_exec(move || {
            if libc::dup2(read_fd, 3) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            libc::close(read_fd);
            libc::close(write_fd);
            Ok(())
        });
    }
    let child = command.spawn().context("spawn git")?;
    unsafe { libc::close(read_fd) };
    // Write token into pipe buffer, then close so helper sees EOF.
    let mut written = 0;
    while written < token.len() {
        let n = unsafe {
            libc::write(
                write_fd,
                token[written..].as_ptr() as *const libc::c_void,
                token.len() - written,
            )
        };
        if n <= 0 {
            break;
        }
        written += n as usize;
    }
    unsafe { libc::close(write_fd) };
    let output = child.wait_with_output().context("wait git")?;
    let detail = sanitize_detail(&output.stdout, &output.stderr);
    if output.status.success() {
        Ok(detail)
    } else {
        bail!(
            "git {} failed ({}): {}",
            args.first().cloned().unwrap_or_default(),
            output.status,
            detail
        )
    }
}

/// Credential-helper half: read the leased token from fd 3, answer git's
/// `get` with x-access-token. `store`/`erase` are no-ops.
pub fn cred_helper(action: &str) -> Result<()> {
    use std::io::Read;
    if action != "get" {
        return Ok(());
    }
    let mut token = String::new();
    std::fs::File::from_raw_fd_dup(3)?.read_to_string(&mut token)?;
    println!("username=x-access-token");
    println!("password={}", token.trim());
    Ok(())
}

trait FromRawFdDup {
    fn from_raw_fd_dup(fd: i32) -> Result<std::fs::File>;
}
impl FromRawFdDup for std::fs::File {
    fn from_raw_fd_dup(fd: i32) -> Result<std::fs::File> {
        use std::os::unix::io::FromRawFd;
        let dup = unsafe { libc::dup(fd) };
        if dup < 0 {
            bail!("dup credential fd");
        }
        Ok(unsafe { std::fs::File::from_raw_fd(dup) })
    }
}

pub fn lease_from_geoded(
    socket: &Path,
    reference: &str,
    purpose: &str,
    ttl_ms: u64,
) -> Result<Vec<u8>> {
    let mut stream = UnixStream::connect(socket)
        .with_context(|| format!("connect geoded socket {}", socket.display()))?;
    let request = serde_json::json!({
        "op": "lease",
        "reference": reference,
        "purpose": purpose,
        "ttl_ms": ttl_ms,
    });
    stream.write_all(request.to_string().as_bytes())?;
    stream.write_all(b"\n")?;
    let mut line = String::new();
    BufReader::new(&stream)
        .read_line(&mut line)
        .context("read geoded lease response")?;
    let response: serde_json::Value =
        serde_json::from_str(&line).context("parse geoded lease response")?;
    if response.get("ok").and_then(|v| v.as_bool()) != Some(true) {
        let error = response
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown geoded error");
        bail!("geoded lease denied for {reference} purpose {purpose}: {error}");
    }
    let encoded = response
        .get("secret_b64")
        .and_then(|v| v.as_str())
        .context("geoded response missing secret")?;
    STANDARD.decode(encoded).context("decode leased secret")
}

fn zeroize(buffer: &mut [u8]) {
    for byte in buffer.iter_mut() {
        *byte = 0;
    }
    std::hint::black_box(buffer);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forge_policy::{
        CredentialRef, FORGE_PR_CREATE_PURPOSE, ForgeEndpoint, ForgeKind, GIT_FETCH_PURPOSE,
        GIT_PUSH_PURPOSE, RepositoryPolicy, SCHEMA,
    };

    fn config() -> ForgeConfig {
        let cred = |reference: &str, purpose: &str| CredentialRef {
            reference: reference.into(),
            purpose: purpose.into(),
            max_lease_ms: 300_000,
        };
        ForgeConfig {
            schema: SCHEMA.into(),
            desktop: "fpl".into(),
            endpoints: vec![ForgeEndpoint {
                id: "github".into(),
                kind: ForgeKind::GitHub,
                web_url: "https://github.com".into(),
                api_url: "https://api.github.com".into(),
            }],
            lazy_fork_enroll: None,
            mirror_sync: None,
            repositories: vec![RepositoryPolicy {
                project: "mycelium-linux/loam-mcp".into(),
                endpoint: "github".into(),
                clone_url: "https://github.com/mycelium-linux/loam-mcp.git".into(),
                fetch_credential: cred("geode://git/fpl/fetch", GIT_FETCH_PURPOSE),
                push_credential: cred("geode://git/fpl/push", GIT_PUSH_PURPOSE),
                forge_credential: Some(cred(
                    "geode://git/fpl/loam-mcp-forge",
                    FORGE_PR_CREATE_PURPOSE,
                )),
                protected_refs: vec![],
            }],
        }
    }

    #[test]
    fn policy_denies_unallowlisted_wrong_desktop_and_protected_head() {
        let forge = ForgeGithub::new(config(), PathBuf::from("/nonexistent/geode.sock")).unwrap();
        // Unallowlisted repo: denied before any lease attempt.
        assert!(
            forge
                .create_pull("fpl", "evil/repo", "github", "feat/x", "main", "t", "b")
                .is_err()
        );
        // Wrong desktop.
        assert!(
            forge
                .create_pull(
                    "personal",
                    "mycelium-linux/loam-mcp",
                    "github",
                    "feat/x",
                    "main",
                    "t",
                    "b"
                )
                .is_err()
        );
        // Protected head ref.
        assert!(
            forge
                .create_pull(
                    "fpl",
                    "mycelium-linux/loam-mcp",
                    "github",
                    "main",
                    "main",
                    "t",
                    "b"
                )
                .is_err()
        );
    }
    fn hook(command: Vec<&str>, state_dir: &std::path::Path) -> LazyForkEnroll {
        LazyForkEnroll {
            command: command.into_iter().map(str::to_owned).collect(),
            timeout_ms: 5_000,
            state_dir: Some(state_dir.to_string_lossy().into_owned()),
        }
    }

    fn temp_state(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("gitmycd-lazy-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn lazy_hook_already_mirrored_then_deduped() {
        let state = temp_state("dedupe");
        let hook = hook(vec!["/bin/echo", "already mirrored"], &state);
        let first = run_lazy_fork_hook(&hook, "ajmwagar/somefork");
        assert_eq!(first.status, "already_mirrored");
        assert_eq!(first.exit_code, Some(0));
        let second = run_lazy_fork_hook(&hook, "ajmwagar/somefork");
        assert_eq!(second.status, "deduped");
        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn lazy_hook_failure_is_warning_and_retries() {
        let state = temp_state("warn");
        let hook = hook(vec!["/bin/false"], &state);
        let first = run_lazy_fork_hook(&hook, "ajmwagar/somefork");
        assert_eq!(first.status, "warning");
        // Marker cleared on failure: next access retries instead of deduping.
        let second = run_lazy_fork_hook(&hook, "ajmwagar/somefork");
        assert_eq!(second.status, "warning");
        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn denied_repo_never_reaches_lazy_hook() {
        let state = temp_state("denied");
        let mut cfg = config();
        cfg.lazy_fork_enroll = Some(hook(vec!["/bin/true"], &state));
        cfg.mirror_sync = None;
        let forge = ForgeGithub::new(cfg, PathBuf::from("/nonexistent/geode.sock")).unwrap();
        assert!(
            forge
                .list_pulls("fpl", "evil/repo", "github", "feat/x")
                .is_err()
        );
        assert!(!state.join("evil--repo.enrolled").exists());
        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn lazy_hook_config_must_be_absolute_and_bounded() {
        let mut cfg = config();
        cfg.lazy_fork_enroll = Some(LazyForkEnroll {
            command: vec!["relative-hook".into()],
            timeout_ms: 5_000,
            state_dir: None,
        });
        assert!(cfg.validate().is_err());
        cfg.lazy_fork_enroll = Some(LazyForkEnroll {
            command: vec!["/bin/true".into()],
            timeout_ms: 999_999,
            state_dir: None,
        });
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn mirror_sync_hook_fires_after_authorize_and_denied_never_reaches_it() {
        let mut cfg = config();
        cfg.mirror_sync = Some(LazyForkEnroll {
            command: vec!["/bin/echo".into(), "mirror-sync advanced".into()],
            timeout_ms: 5_000,
            state_dir: None,
        });
        let forge = ForgeGithub::new(cfg, PathBuf::from("/nonexistent/geode.sock")).unwrap();
        let receipt = forge
            .sync_mirror("fpl", "mycelium-linux/loam-mcp", "github")
            .unwrap();
        assert_eq!(receipt.outcome, "mirror_synced");
        assert_eq!(receipt.mirror_sync.unwrap().status, "synced");
        // No dedupe: a second push syncs again.
        let again = forge
            .sync_mirror("fpl", "mycelium-linux/loam-mcp", "github")
            .unwrap();
        assert_eq!(again.mirror_sync.unwrap().status, "synced");
        // Denied repo / wrong desktop never reach the hook.
        assert!(forge.sync_mirror("fpl", "evil/repo", "github").is_err());
        assert!(
            forge
                .sync_mirror("personal", "mycelium-linux/loam-mcp", "github")
                .is_err()
        );
    }

    fn pull(state: &str, merged: bool) -> PullRequest {
        PullRequest {
            number: 1,
            html_url: "https://github.com/ajmwagar/meta-muse-2way-chat/pull/1".into(),
            title: "strip".into(),
            state: state.into(),
            head_ref: "strip-approval-automation".into(),
            base_ref: "main".into(),
            head_sha: Some("6574525aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into()),
            base_sha: Some("478f4bb1111111111111111111111111111111111".into()),
            merged,
            merge_commit_sha: None,
        }
    }

    #[test]
    fn merge_gate_open_closed_merged_and_tip_mismatch() {
        assert_eq!(
            check_mergeable(&pull("open", false), Some("6574525"), Some("478f4bb")).unwrap(),
            MergeVerdict::Mergeable
        );
        assert_eq!(
            check_mergeable(&pull("closed", true), None, None).unwrap(),
            MergeVerdict::AlreadyMerged
        );
        // Closed-unmerged refused; head/base mismatch refused; short
        // expected sha refused.
        assert!(check_mergeable(&pull("closed", false), None, None).is_err());
        assert!(check_mergeable(&pull("open", false), Some("deadbee"), None).is_err());
        assert!(check_mergeable(&pull("open", false), None, Some("deadbee")).is_err());
        assert!(check_mergeable(&pull("open", false), Some("6574"), None).is_err());
    }

    #[test]
    fn merge_denied_before_lease_for_unallowlisted_and_wrong_desktop() {
        let forge = ForgeGithub::new(config(), PathBuf::from("/nonexistent/geode.sock")).unwrap();
        assert!(
            forge
                .merge_pull("fpl", "evil/repo", "github", 1, "rebase", None, None)
                .is_err()
        );
        assert!(
            forge
                .merge_pull(
                    "personal",
                    "mycelium-linux/loam-mcp",
                    "github",
                    1,
                    "rebase",
                    None,
                    None
                )
                .is_err()
        );
        // Bad method refused before policy/lease.
        assert!(
            forge
                .merge_pull(
                    "fpl",
                    "mycelium-linux/loam-mcp",
                    "github",
                    1,
                    "fast-forward",
                    None,
                    None
                )
                .is_err()
        );
    }
}
