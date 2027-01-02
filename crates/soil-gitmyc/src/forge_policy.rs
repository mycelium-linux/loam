//! Desktop-scoped forge configuration and Git credential policy.
//!
//! This is the policy half of the native forge surface. It deliberately does not
//! open a network connection, resolve a credential, or run Git: it validates the
//! non-secret configuration a Desktop owns, decides whether one repository
//! operation is allowed, and emits an audit receipt with the opaque Geode
//! reference and purpose that an operator can reconcile against `geoded`.
//!
//! The record model follows the existing Desktop/Records split:
//!
//! * endpoints and repositories are a Desktop-scoped records document;
//! * credentials are references (`geode://realm/account/slot`), never values;
//! * the host resolves a reference through the existing Geode lease broker;
//! * a push is a topic-branch push, never a protected-ref landing or a merge.
//!
//! GitHub is the first provider. `Gitea` covers Forgejo/git.fpl.dev and `GitLab`
//! is the explicit second adapter seam; all three share the same policy types.
//! Adding a host is a policy decision, not a new registry.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

pub const SCHEMA: &str = "soil.git.forge-config.v1";
pub const RECEIPT_SCHEMA: &str = "soil.git.forge-policy-receipt.v1";
pub const GIT_FETCH_PURPOSE: &str = "git.fetch";
pub const GIT_PUSH_PURPOSE: &str = "git.push";
pub const FORGE_PR_CREATE_PURPOSE: &str = "forge.pr.create";
pub const FORGE_PR_LIST_PURPOSE: &str = "forge.pr.list";
pub const FORGE_REPO_CREATE_PURPOSE: &str = "forge.repo.create";
pub const FORGE_PR_MERGE_PURPOSE: &str = "forge.pr.merge";
pub const MAX_FETCH_LEASE_MS: u64 = 60 * 60 * 1000;
pub const MAX_PUSH_LEASE_MS: u64 = 15 * 60 * 1000;
pub const PROTECTED_REFS: &[&str] = &["refs/heads/main", "refs/heads/master"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForgeConfig {
    pub schema: String,
    /// Desktop id that owns this record. The same id must be supplied on use.
    pub desktop: String,
    pub endpoints: Vec<ForgeEndpoint>,
    pub repositories: Vec<RepositoryPolicy>,
    /// Lazy-fork mirror enrollment hook. Absent (default) = off; enabling is
    /// a per-host config decision (pris forge seat), never code default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lazy_fork_enroll: Option<LazyForkEnroll>,
    /// Sync-on-forge-push hook: after a forge operation that follows a push
    /// (PR create, or the explicit `forge-mirror-sync` verb a push script
    /// runs), invoke `command + [owner/repo]` to trigger the downstream
    /// pull-mirror sync immediately instead of waiting out its interval
    /// (8h on pris). Same argv/timeout shape as `lazy_fork_enroll`, but no
    /// dedupe: every push syncs. Absent = off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mirror_sync: Option<LazyForkEnroll>,
}

/// First-access mirror enrollment for allowlisted repos (forks especially):
/// on first forge access gitmycd invokes `command + [owner/repo]` bounded by
/// `timeout_ms`, deduped via markers in `state_dir`. Hook failure is a
/// warning receipt, never a forge failure. Command is argv, never a shell.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LazyForkEnroll {
    pub command: Vec<String>,
    #[serde(default = "default_lazy_fork_timeout_ms")]
    pub timeout_ms: u64,
    /// Dedupe marker directory (absolute). Absent = dedupe only in-process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_dir: Option<String>,
}

fn default_lazy_fork_timeout_ms() -> u64 {
    30_000
}
pub const MAX_LAZY_FORK_TIMEOUT_MS: u64 = 120_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForgeEndpoint {
    pub id: String,
    pub kind: ForgeKind,
    pub web_url: String,
    pub api_url: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ForgeKind {
    GitHub,
    Gitea,
    GitLab,
}

impl ForgeKind {
    pub fn web_host(self) -> &'static str {
        match self {
            Self::GitHub => "github.com",
            Self::Gitea => "git.fpl.dev",
            Self::GitLab => "gitlab.com",
        }
    }

    fn api_host(self) -> &'static str {
        match self {
            Self::GitHub => "api.github.com",
            Self::Gitea => "git.fpl.dev",
            Self::GitLab => "gitlab.com",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepositoryPolicy {
    /// Canonical `owner/repo` (or the provider's equivalent) identity, or an
    /// owner wildcard `owner/*` allowlisting every repo under that owner.
    /// Owner matching is ASCII case-insensitive (GitHub semantics); the repo
    /// component of a request must still be a valid single component.
    pub project: String,
    /// Endpoint id from `ForgeConfig::endpoints`.
    pub endpoint: String,
    /// HTTPS clone URL. It must agree with `project` and the endpoint host.
    pub clone_url: String,
    pub fetch_credential: CredentialRef,
    pub push_credential: CredentialRef,
    /// Credential for forge API operations (PR create/list), leased through
    /// the FPL-auth Geode bridge. Optional: absent means forge API denied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forge_credential: Option<CredentialRef>,
    /// Exact protected refs. Defaults are supplied by the caller/record owner;
    /// `main` and `master` are always protected in addition to this list.
    #[serde(default)]
    pub protected_refs: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CredentialRef {
    /// Non-secret Geode address, e.g. `geode://github/work/theseus-push`.
    pub reference: String,
    /// Exact Geode purpose allowlisted on the entry.
    pub purpose: String,
    /// Shortest useful lease, in milliseconds. The host may request less.
    pub max_lease_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Operation {
    Clone,
    Fetch,
    PushTopic,
    PullRequestCreate,
    PullRequestList,
    PullRequestMerge,
    RepoCreate,
    PushInitial,
    ForcePush,
    Merge,
    DeleteBranch,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyRequest {
    pub desktop: String,
    pub project: String,
    pub endpoint: String,
    pub operation: Operation,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Authorized {
    pub project: String,
    pub endpoint: String,
    pub operation: Operation,
    pub reference: Option<String>,
    pub credential: CredentialRef,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyReceipt {
    pub schema: String,
    pub desktop: String,
    pub project: String,
    pub endpoint: String,
    pub operation: Operation,
    pub reference: Option<String>,
    pub force: bool,
    pub decision: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_reference: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_purpose: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_ms: Option<u64>,
    pub protected: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Denied {
    InvalidConfig(String),
    CrossDesktop {
        config: String,
        request: String,
    },
    UnknownEndpoint(String),
    UnauthorizedRepository(String),
    EndpointMismatch {
        configured: String,
        requested: String,
    },
    ProtectedRef(String),
    ForcePush,
    Merge,
    Delete,
    InvalidRef(String),
    WrongCredentialPurpose(String),
    LeaseTooLong {
        purpose: String,
        requested: u64,
        max: u64,
    },
}

impl std::fmt::Display for Denied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidConfig(detail) => write!(f, "invalid forge config: {detail}"),
            Self::CrossDesktop { config, request } => {
                write!(
                    f,
                    "desktop {request:?} cannot use config owned by {config:?}"
                )
            }
            Self::UnknownEndpoint(id) => write!(f, "endpoint {id:?} is not configured"),
            Self::UnauthorizedRepository(project) => {
                write!(
                    f,
                    "repository {project:?} is not authorized for this Desktop"
                )
            }
            Self::EndpointMismatch {
                configured,
                requested,
            } => {
                write!(
                    f,
                    "repository uses endpoint {configured:?}, request named {requested:?}"
                )
            }
            Self::ProtectedRef(reference) => {
                write!(f, "protected ref {reference:?} cannot be moved by an agent")
            }
            Self::ForcePush => write!(f, "force push is denied by policy"),
            Self::Merge => write!(f, "merge is denied by policy; open a reviewable change"),
            Self::Delete => write!(f, "branch deletion is denied by policy"),
            Self::InvalidRef(reference) => write!(f, "invalid topic ref {reference:?}"),
            Self::WrongCredentialPurpose(purpose) => {
                write!(
                    f,
                    "credential purpose {purpose:?} is not allowed for this operation"
                )
            }
            Self::LeaseTooLong {
                purpose,
                requested,
                max,
            } => write!(
                f,
                "lease for {purpose:?} is {requested}ms, above the {max}ms policy bound"
            ),
        }
    }
}

impl std::error::Error for Denied {}

impl ForgeConfig {
    /// Validate the non-secret record before any operation is considered.
    pub fn validate(&self) -> Result<(), Denied> {
        if self.schema != SCHEMA {
            return Err(Denied::InvalidConfig(format!(
                "schema must be {SCHEMA:?}, got {:?}",
                self.schema
            )));
        }
        if !valid_component(&self.desktop) {
            return Err(Denied::InvalidConfig("desktop id is invalid".into()));
        }
        let mut endpoint_ids = BTreeSet::new();
        for endpoint in &self.endpoints {
            if !valid_component(&endpoint.id) || !endpoint_ids.insert(endpoint.id.clone()) {
                return Err(Denied::InvalidConfig(format!(
                    "endpoint id {:?} is invalid or duplicated",
                    endpoint.id
                )));
            }
            validate_https(&endpoint.web_url, endpoint.kind.web_host(), "web_url")?;
            validate_https(&endpoint.api_url, endpoint.kind.api_host(), "api_url")?;
            reject_secret_material(&endpoint.id)?;
            reject_secret_material(&endpoint.web_url)?;
            reject_secret_material(&endpoint.api_url)?;
        }

        for (field, hook) in [
            ("lazy_fork_enroll", &self.lazy_fork_enroll),
            ("mirror_sync", &self.mirror_sync),
        ] {
            let Some(hook) = hook else { continue };
            if hook.command.is_empty()
                || !hook.command[0].starts_with('/')
                || hook
                    .command
                    .iter()
                    .any(|a| a.is_empty() || a.contains('\0'))
            {
                return Err(Denied::InvalidConfig(format!(
                    "{field}.command must be non-empty argv with absolute program path"
                )));
            }
            if hook.timeout_ms == 0 || hook.timeout_ms > MAX_LAZY_FORK_TIMEOUT_MS {
                return Err(Denied::InvalidConfig(format!(
                    "{field}.timeout_ms must be 1..={MAX_LAZY_FORK_TIMEOUT_MS}"
                )));
            }
            if let Some(dir) = &hook.state_dir {
                if !dir.starts_with('/') {
                    return Err(Denied::InvalidConfig(format!(
                        "{field}.state_dir must be absolute"
                    )));
                }
                reject_secret_material(dir)?;
            }
            for arg in &hook.command {
                reject_secret_material(arg)?;
            }
        }
        let mut projects = BTreeSet::new();
        for repo in &self.repositories {
            if !valid_repo_pattern(&repo.project) || !projects.insert(repo.project.clone()) {
                return Err(Denied::InvalidConfig(format!(
                    "project {:?} is invalid or duplicated",
                    repo.project
                )));
            }
            let endpoint = self
                .endpoints
                .iter()
                .find(|endpoint| endpoint.id == repo.endpoint)
                .ok_or_else(|| Denied::UnknownEndpoint(repo.endpoint.clone()))?;
            validate_clone_url(&repo.clone_url, endpoint, &repo.project)?;
            validate_credential(
                &repo.fetch_credential,
                GIT_FETCH_PURPOSE,
                MAX_FETCH_LEASE_MS,
            )?;
            validate_credential(&repo.push_credential, GIT_PUSH_PURPOSE, MAX_PUSH_LEASE_MS)?;
            if let Some(forge) = &repo.forge_credential {
                validate_credential(forge, FORGE_PR_CREATE_PURPOSE, MAX_PUSH_LEASE_MS)?;
            }
            for reference in &repo.protected_refs {
                if !valid_ref(reference) {
                    return Err(Denied::InvalidConfig(format!(
                        "protected ref {reference:?} is invalid"
                    )));
                }
            }
            reject_secret_material(&repo.project)?;
            reject_secret_material(&repo.endpoint)?;
            reject_secret_material(&repo.clone_url)?;
        }
        Ok(())
    }

    /// Decide one operation and return the opaque credential to lease.
    pub fn authorize(&self, request: &PolicyRequest) -> Result<Authorized, Denied> {
        self.validate()?;
        if request.desktop != self.desktop {
            return Err(Denied::CrossDesktop {
                config: self.desktop.clone(),
                request: request.desktop.clone(),
            });
        }
        if !valid_repo(&request.project) {
            return Err(Denied::UnauthorizedRepository(request.project.clone()));
        }
        // Exact entry wins over an owner wildcard so a single repo can carry
        // narrower credentials/protected refs than its owner rule.
        let repo = self
            .repositories
            .iter()
            .find(|repo| repo.project == request.project)
            .or_else(|| {
                self.repositories
                    .iter()
                    .find(|repo| project_matches(&repo.project, &request.project))
            })
            .ok_or_else(|| Denied::UnauthorizedRepository(request.project.clone()))?;
        if repo.endpoint != request.endpoint {
            return Err(Denied::EndpointMismatch {
                configured: repo.endpoint.clone(),
                requested: request.endpoint.clone(),
            });
        }
        if request.force {
            return Err(Denied::ForcePush);
        }
        if matches!(request.operation, Operation::Merge) {
            return Err(Denied::Merge);
        }
        if matches!(request.operation, Operation::DeleteBranch) {
            return Err(Denied::Delete);
        }
        if matches!(request.operation, Operation::ForcePush) {
            return Err(Denied::ForcePush);
        }

        let (credential, reference) = match request.operation {
            Operation::Clone | Operation::Fetch => {
                (&repo.fetch_credential, request.reference.clone())
            }
            Operation::PushTopic => {
                let reference = request
                    .reference
                    .clone()
                    .ok_or_else(|| Denied::InvalidRef("push requires a ref".into()))?;
                if !valid_ref(&reference) || !reference.starts_with("refs/heads/") {
                    return Err(Denied::InvalidRef(reference));
                }
                if is_protected(&repo.protected_refs, &reference) {
                    return Err(Denied::ProtectedRef(reference));
                }
                (&repo.push_credential, Some(reference))
            }
            Operation::PullRequestCreate | Operation::PullRequestList => {
                let credential = repo.forge_credential.as_ref().ok_or_else(|| {
                    Denied::WrongCredentialPurpose(
                        "repository has no forge credential configured".into(),
                    )
                })?;
                // Head ref (when named) must be a topic branch: a PR whose
                // head is a protected ref is a landing attempt, not a review.
                if let Some(reference) = &request.reference {
                    if !valid_ref(reference) || !reference.starts_with("refs/heads/") {
                        return Err(Denied::InvalidRef(reference.clone()));
                    }
                    if is_protected(&repo.protected_refs, reference) {
                        return Err(Denied::ProtectedRef(reference.clone()));
                    }
                } else if matches!(request.operation, Operation::PullRequestCreate) {
                    return Err(Denied::InvalidRef(
                        "pull request create requires a head ref".into(),
                    ));
                }
                (credential, request.reference.clone())
            }
            Operation::RepoCreate => {
                let credential = repo.forge_credential.as_ref().ok_or_else(|| {
                    Denied::WrongCredentialPurpose(
                        "repository has no forge credential configured".into(),
                    )
                })?;
                (credential, None)
            }
            Operation::PullRequestMerge => {
                // The ONLY path that may land on a protected base: merging
                // an existing, reviewable PR through the forge API. The
                // reference is the PR base ref; protected bases are allowed
                // here and nowhere else. Direct Operation::Merge (no PR)
                // stays denied above. Caller must verify the PR is open
                // and head/base tips match expectations before leasing
                // (forge_github does, under the list purpose).
                let credential = repo.forge_credential.as_ref().ok_or_else(|| {
                    Denied::WrongCredentialPurpose(
                        "repository has no forge credential configured".into(),
                    )
                })?;
                let reference = request
                    .reference
                    .clone()
                    .ok_or_else(|| Denied::InvalidRef("pr merge requires a base ref".into()))?;
                if !valid_ref(&reference) || !reference.starts_with("refs/heads/") {
                    return Err(Denied::InvalidRef(reference));
                }
                (credential, Some(reference))
            }
            Operation::PushInitial => {
                // Initial push into a just-created empty repo: only the
                // default branch, and the caller must verify emptiness
                // against the forge before leasing (forge_github does).
                let reference = request
                    .reference
                    .clone()
                    .ok_or_else(|| Denied::InvalidRef("push requires a ref".into()))?;
                if !PROTECTED_REFS.contains(&reference.as_str()) {
                    return Err(Denied::InvalidRef(reference));
                }
                (&repo.push_credential, Some(reference))
            }
            Operation::ForcePush | Operation::Merge | Operation::DeleteBranch => unreachable!(),
        };
        if credential.purpose != expected_purpose(request.operation) {
            return Err(Denied::WrongCredentialPurpose(credential.purpose.clone()));
        }
        let max = max_lease(request.operation);
        if credential.max_lease_ms > max {
            return Err(Denied::LeaseTooLong {
                purpose: credential.purpose.clone(),
                requested: credential.max_lease_ms,
                max,
            });
        }
        Ok(Authorized {
            // The concrete requested repo, never the wildcard pattern.
            project: request.project.clone(),
            endpoint: repo.endpoint.clone(),
            operation: request.operation,
            reference,
            credential: credential.clone(),
        })
    }

    /// Audit receipt for an allowed or denied operation. It carries references and
    /// purposes, never secret bytes.
    pub fn receipt(
        &self,
        request: &PolicyRequest,
        result: &Result<Authorized, Denied>,
    ) -> PolicyReceipt {
        let protected = request.reference.as_deref().is_some_and(|reference| {
            is_protected(&self.protected_for(&request.project), reference)
        });
        match result {
            Ok(authorized) => PolicyReceipt {
                schema: RECEIPT_SCHEMA.into(),
                desktop: request.desktop.clone(),
                project: request.project.clone(),
                endpoint: request.endpoint.clone(),
                operation: request.operation,
                reference: authorized.reference.clone(),
                force: request.force,
                decision: "allowed".into(),
                reason: "desktop, repository, ref and credential purpose accepted".into(),
                credential_reference: Some(authorized.credential.reference.clone()),
                credential_purpose: Some(authorized.credential.purpose.clone()),
                lease_ms: Some(authorized.credential.max_lease_ms),
                protected,
            },
            Err(denied) => PolicyReceipt {
                schema: RECEIPT_SCHEMA.into(),
                desktop: request.desktop.clone(),
                project: request.project.clone(),
                endpoint: request.endpoint.clone(),
                operation: request.operation,
                reference: request.reference.clone(),
                force: request.force,
                decision: "denied".into(),
                reason: denied.to_string(),
                credential_reference: None,
                credential_purpose: None,
                lease_ms: None,
                protected,
            },
        }
    }

    fn protected_for(&self, project: &str) -> Vec<String> {
        self.repositories
            .iter()
            .find(|repo| repo.project == project)
            .or_else(|| {
                self.repositories
                    .iter()
                    .find(|repo| project_matches(&repo.project, project))
            })
            .map(|repo| repo.protected_refs.clone())
            .unwrap_or_default()
    }
}

fn expected_purpose(operation: Operation) -> &'static str {
    match operation {
        Operation::Clone | Operation::Fetch => GIT_FETCH_PURPOSE,
        Operation::PushTopic => GIT_PUSH_PURPOSE,
        Operation::PullRequestCreate => FORGE_PR_CREATE_PURPOSE,
        // List leases the same bridge credential; purpose checked at lease.
        Operation::PullRequestList => FORGE_PR_CREATE_PURPOSE,
        // Repo-create leases the same bridge credential under its own
        // purpose; purpose checked at lease time against the bridge map.
        Operation::RepoCreate => FORGE_PR_CREATE_PURPOSE,
        // PR merge leases the same bridge credential under its own
        // purpose; purpose checked at lease time against the bridge map.
        Operation::PullRequestMerge => FORGE_PR_CREATE_PURPOSE,
        Operation::PushInitial => GIT_PUSH_PURPOSE,
        Operation::ForcePush | Operation::Merge | Operation::DeleteBranch => "",
    }
}

fn max_lease(operation: Operation) -> u64 {
    match operation {
        Operation::PushTopic
        | Operation::PushInitial
        | Operation::RepoCreate
        | Operation::PullRequestCreate
        | Operation::PullRequestList
        | Operation::PullRequestMerge
        | Operation::ForcePush
        | Operation::Merge
        | Operation::DeleteBranch => MAX_PUSH_LEASE_MS,
        Operation::Clone | Operation::Fetch => MAX_FETCH_LEASE_MS,
    }
}

fn is_protected(configured: &[String], reference: &str) -> bool {
    PROTECTED_REFS.contains(&reference) || configured.iter().any(|item| item == reference)
}

fn validate_credential(policy: &CredentialRef, purpose: &str, max: u64) -> Result<(), Denied> {
    if !policy.reference.starts_with("geode://") || !valid_geode_reference(&policy.reference) {
        return Err(Denied::InvalidConfig(format!(
            "credential reference {:?} must be a bounded geode:// reference",
            policy.reference
        )));
    }
    reject_secret_material(&policy.reference)?;
    if policy.purpose != purpose {
        return Err(Denied::InvalidConfig(format!(
            "credential purpose must be {purpose:?}, got {:?}",
            policy.purpose
        )));
    }
    if policy.max_lease_ms == 0 || policy.max_lease_ms > max {
        return Err(Denied::InvalidConfig(format!(
            "credential lease must be 1..={max}ms"
        )));
    }
    Ok(())
}

fn validate_clone_url(url: &str, endpoint: &ForgeEndpoint, project: &str) -> Result<(), Denied> {
    let (host, path) = https_parts(url)?;
    if host != endpoint.kind.web_host() {
        return Err(Denied::InvalidConfig(format!(
            "clone_url host {host:?} does not match {:?}",
            endpoint.kind.web_host()
        )));
    }
    let path = path.trim_start_matches('/').trim_end_matches(".git");
    if path != project {
        return Err(Denied::InvalidConfig(format!(
            "clone_url path {path:?} does not match project {project:?}"
        )));
    }
    if url.contains('@') || url.contains('?') || url.contains('#') {
        return Err(Denied::InvalidConfig(
            "clone_url must not contain userinfo, query, or fragment".into(),
        ));
    }
    Ok(())
}

fn validate_https(url: &str, expected_host: &str, field: &str) -> Result<(), Denied> {
    let (host, _) = https_parts(url)?;
    if host != expected_host {
        return Err(Denied::InvalidConfig(format!(
            "{field} host {host:?} does not match {expected_host:?}"
        )));
    }
    if url.contains('@') || url.contains('?') || url.contains('#') {
        return Err(Denied::InvalidConfig(format!(
            "{field} must not contain userinfo, query, or fragment"
        )));
    }
    Ok(())
}

fn https_parts(url: &str) -> Result<(&str, &str), Denied> {
    let rest = url
        .strip_prefix("https://")
        .ok_or_else(|| Denied::InvalidConfig("URL must use https://".into()))?;
    if rest.is_empty() || rest.contains(char::is_whitespace) || rest.contains('\\') {
        return Err(Denied::InvalidConfig("URL is malformed".into()));
    }
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    if host.is_empty() || host.contains(':') || host.contains('@') {
        return Err(Denied::InvalidConfig("URL host is malformed".into()));
    }
    Ok((host, path))
}

fn valid_component(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-')
        })
}

fn valid_repo(value: &str) -> bool {
    let mut parts = value.split('/');
    let (Some(owner), Some(repo), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    valid_component(owner) && valid_component(repo)
}

/// Config-side project: exact `owner/repo` or owner wildcard `owner/*`.
/// A wildcard anywhere else (`*/repo`, `own*/repo`, `owner/re*`) is invalid.
fn valid_repo_pattern(value: &str) -> bool {
    let mut parts = value.split('/');
    let (Some(owner), Some(repo), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    valid_component(owner) && (repo == "*" || valid_component(repo))
}

/// Does a config project (exact or `owner/*`) allowlist a concrete request
/// project? Owner compare is exact up to ASCII case, so `ajmwagar-evil/x`
/// and `evil/ajmwagar` never match `ajmwagar/*`.
fn project_matches(pattern: &str, project: &str) -> bool {
    if pattern == project {
        return true;
    }
    let Some(owner) = pattern.strip_suffix("/*") else {
        return false;
    };
    if !valid_component(owner) || !valid_repo(project) {
        return false;
    }
    let request_owner = project.split('/').next().unwrap_or_default();
    owner.eq_ignore_ascii_case(request_owner)
}

fn valid_ref(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 255
        && !value.contains("..")
        && !value.starts_with('/')
        && !value.ends_with('/')
        && !value.ends_with(".lock")
        && value
            .chars()
            .all(|character| character.is_ascii_graphic() && character != '\\' && character != ' ')
}

fn valid_geode_reference(value: &str) -> bool {
    let Some(rest) = value.strip_prefix("geode://") else {
        return false;
    };
    if rest.contains(['@', '?', '#']) {
        return false;
    }
    let parts: Vec<_> = rest.split('/').collect();
    parts.len() == 3 && parts.iter().all(|part| valid_component(part))
}

fn reject_secret_material(value: &str) -> Result<(), Denied> {
    let lower = value.to_ascii_lowercase();
    let markers = [
        "ghp_",
        "github_pat_",
        "glpat-",
        "bearer ",
        "private-key",
        "-----begin",
        "password=",
        "token=",
        "secret=",
    ];
    if markers.iter().any(|marker| lower.contains(marker)) {
        return Err(Denied::InvalidConfig(
            "configuration contains secret-shaped material; use a geode:// reference".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn credential(reference: &str, purpose: &str, lease: u64) -> CredentialRef {
        CredentialRef {
            reference: reference.into(),
            purpose: purpose.into(),
            max_lease_ms: lease,
        }
    }

    fn make_config(kind: ForgeKind, project: &str, host: &str) -> ForgeConfig {
        ForgeConfig {
            schema: SCHEMA.into(),
            desktop: "fpl".into(),
            endpoints: vec![ForgeEndpoint {
                id: "main".into(),
                kind,
                web_url: format!("https://{host}"),
                api_url: match kind {
                    ForgeKind::GitHub => "https://api.github.com".into(),
                    _ => format!("https://{host}/api/v1"),
                },
            }],
            lazy_fork_enroll: None,
            mirror_sync: None,
            repositories: vec![RepositoryPolicy {
                project: project.into(),
                endpoint: "main".into(),
                clone_url: format!("https://{host}/{project}.git"),
                fetch_credential: credential("geode://git/fpl/fetch", GIT_FETCH_PURPOSE, 600_000),
                push_credential: credential("geode://git/fpl/push", GIT_PUSH_PURPOSE, 300_000),
                forge_credential: Some(credential(
                    "geode://git/fpl/forge",
                    FORGE_PR_CREATE_PURPOSE,
                    300_000,
                )),
                protected_refs: vec![],
            }],
        }
    }

    fn request(operation: Operation) -> PolicyRequest {
        PolicyRequest {
            desktop: "fpl".into(),
            project: "ajmwagar/theseus".into(),
            endpoint: "main".into(),
            operation,
            reference: None,
            force: false,
        }
    }

    #[test]
    fn actual_boat_topic_branch_is_allowed_on_github() {
        let config = make_config(ForgeKind::GitHub, "ajmwagar/theseus", "github.com");
        let mut push = request(Operation::PushTopic);
        push.reference = Some("refs/heads/boat/ubuntu-runbook-20261208T053406Z".into());
        let authorized = config
            .authorize(&push)
            .expect("boat topic branch is allowed");
        let receipt = config.receipt(&push, &Ok(authorized));
        assert_eq!(receipt.decision, "allowed");
        assert_eq!(receipt.project, "ajmwagar/theseus");
        assert_eq!(
            receipt.credential_purpose.as_deref(),
            Some(GIT_PUSH_PURPOSE)
        );
        assert!(!receipt.protected);
    }

    #[test]
    fn github_clone_fetch_and_topic_push_use_purpose_bound_refs() {
        let config = make_config(ForgeKind::GitHub, "ajmwagar/theseus", "github.com");
        config.validate().unwrap();
        let clone = config.authorize(&request(Operation::Clone)).unwrap();
        assert_eq!(clone.credential.reference, "geode://git/fpl/fetch");
        assert_eq!(clone.credential.purpose, GIT_FETCH_PURPOSE);

        let mut push = request(Operation::PushTopic);
        push.reference = Some("refs/heads/boat/ubuntu-runbook".into());
        let push = config.authorize(&push).unwrap();
        assert_eq!(push.credential.reference, "geode://git/fpl/push");
        assert_eq!(push.credential.purpose, GIT_PUSH_PURPOSE);
    }

    #[test]
    fn gitlab_and_gitea_are_adapter_seams_not_new_registries() {
        let gitlab = make_config(ForgeKind::GitLab, "group/repo", "gitlab.com");
        assert!(gitlab.validate().is_ok());
        let gitea = make_config(ForgeKind::Gitea, "fpl/repo", "git.fpl.dev");
        assert!(gitea.validate().is_ok());
    }

    #[test]
    fn cross_desktop_and_unknown_repository_are_denied() {
        let config = make_config(ForgeKind::GitHub, "ajmwagar/theseus", "github.com");
        let mut wrong_desktop = request(Operation::Clone);
        wrong_desktop.desktop = "other".into();
        assert!(matches!(
            config.authorize(&wrong_desktop),
            Err(Denied::CrossDesktop { .. })
        ));
        let mut unknown = request(Operation::Clone);
        unknown.project = "ajmwagar/other".into();
        assert!(matches!(
            config.authorize(&unknown),
            Err(Denied::UnauthorizedRepository(_))
        ));
        let receipt = config.receipt(&unknown, &config.authorize(&unknown));
        assert_eq!(receipt.decision, "denied");
        assert!(receipt.credential_reference.is_none());
    }

    #[test]
    fn protected_force_merge_and_delete_are_denied() {
        let config = make_config(ForgeKind::GitHub, "ajmwagar/theseus", "github.com");
        for reference in ["refs/heads/main", "refs/heads/master"] {
            let mut push = request(Operation::PushTopic);
            push.reference = Some(reference.into());
            assert!(matches!(
                config.authorize(&push),
                Err(Denied::ProtectedRef(_))
            ));
        }
        let mut force = request(Operation::PushTopic);
        force.reference = Some("refs/heads/boat/x".into());
        force.force = true;
        assert!(matches!(config.authorize(&force), Err(Denied::ForcePush)));
        assert!(matches!(
            config.authorize(&request(Operation::Merge)),
            Err(Denied::Merge)
        ));
        assert!(matches!(
            config.authorize(&request(Operation::DeleteBranch)),
            Err(Denied::Delete)
        ));
    }

    #[test]
    fn raw_secret_shapes_and_bad_urls_are_rejected() {
        let mut config = make_config(ForgeKind::GitHub, "ajmwagar/theseus", "github.com");
        config.repositories[0].push_credential.reference = "ghp_notallowed".into();
        assert!(matches!(config.validate(), Err(Denied::InvalidConfig(_))));

        let mut config = make_config(ForgeKind::GitHub, "ajmwagar/theseus", "github.com");
        config.repositories[0].clone_url =
            "https://github.com/ajmwagar/theseus.git?token=bad".into();
        assert!(matches!(config.validate(), Err(Denied::InvalidConfig(_))));

        let mut config = make_config(ForgeKind::GitHub, "ajmwagar/theseus", "github.com");
        config.endpoints[0].web_url = "http://github.com".into();
        assert!(matches!(config.validate(), Err(Denied::InvalidConfig(_))));
    }

    #[test]
    fn wrong_credential_purpose_and_long_lease_are_denied() {
        let mut config = make_config(ForgeKind::GitHub, "ajmwagar/theseus", "github.com");
        config.repositories[0].push_credential.purpose = GIT_FETCH_PURPOSE.into();
        assert!(matches!(config.validate(), Err(Denied::InvalidConfig(_))));

        let mut config = make_config(ForgeKind::GitHub, "ajmwagar/theseus", "github.com");
        config.repositories[0].push_credential.max_lease_ms = MAX_PUSH_LEASE_MS + 1;
        assert!(matches!(config.validate(), Err(Denied::InvalidConfig(_))));
    }

    #[test]
    fn receipts_are_secret_free_and_name_the_geode_purpose() {
        let config = make_config(ForgeKind::GitHub, "ajmwagar/theseus", "github.com");
        let mut push = request(Operation::PushTopic);
        push.reference = Some("refs/heads/boat/ubuntu-runbook".into());
        let allowed = config.authorize(&push);
        let receipt = config.receipt(&push, &allowed);
        let json = serde_json::to_string(&receipt).unwrap();
        assert_eq!(receipt.decision, "allowed");
        assert_eq!(
            receipt.credential_purpose.as_deref(),
            Some(GIT_PUSH_PURPOSE)
        );
        assert!(
            receipt
                .credential_reference
                .as_deref()
                .unwrap()
                .starts_with("geode://")
        );
        assert!(!json.contains("ghp_"));
        assert!(!json.contains("secret"));
    }

    #[test]
    fn owner_wildcard_allows_any_repo_under_owner_only() {
        let config = make_config(ForgeKind::GitHub, "ajmwagar/*", "github.com");
        config.validate().unwrap();
        for project in ["ajmwagar/tetanus", "ajmwagar/theseus", "AJMWAGAR/tetanus"] {
            let mut req = request(Operation::PullRequestList);
            req.project = project.into();
            let authorized = config.authorize(&req).unwrap();
            assert_eq!(authorized.project, project);
        }
        // Owner spoofs and outside owners are denied.
        for project in [
            "ajmwagar-evil/tetanus",
            "evil/ajmwagar",
            "ajmwagarx/tetanus",
            "someone/tetanus",
            "ajmwagar/*",
            "ajmwagar/a/b",
            "ajmwagar/",
        ] {
            let mut req = request(Operation::PullRequestList);
            req.project = project.into();
            assert!(
                matches!(
                    config.authorize(&req),
                    Err(Denied::UnauthorizedRepository(_))
                ),
                "{project} must be denied"
            );
        }
    }

    #[test]
    fn wildcard_keeps_protected_head_and_desktop_denials() {
        let config = make_config(ForgeKind::GitHub, "FuturePresentLabs/*", "github.com");
        let mut req = request(Operation::PullRequestCreate);
        req.project = "futurepresentlabs/paperboy".into();
        req.reference = Some("refs/heads/main".into());
        assert!(matches!(
            config.authorize(&req),
            Err(Denied::ProtectedRef(_))
        ));
        req.reference = Some("refs/heads/feat/x".into());
        req.desktop = "personal".into();
        assert!(matches!(
            config.authorize(&req),
            Err(Denied::CrossDesktop { .. })
        ));
    }

    #[test]
    fn malformed_wildcard_patterns_are_invalid_config() {
        for project in ["*/repo", "own*/repo", "owner/re*", "owner/**"] {
            let config = make_config(ForgeKind::GitHub, project, "github.com");
            assert!(
                matches!(config.validate(), Err(Denied::InvalidConfig(_))),
                "{project} must be invalid"
            );
        }
    }

    #[test]
    fn repo_create_and_push_initial_scoped() {
        let config = make_config(ForgeKind::GitHub, "ajmwagar/*", "github.com");
        let created = config.authorize(&request(Operation::RepoCreate)).unwrap();
        assert_eq!(created.credential.purpose, FORGE_PR_CREATE_PURPOSE);
        let mut initial = request(Operation::PushInitial);
        initial.reference = Some("refs/heads/main".into());
        let auth = config.authorize(&initial).unwrap();
        assert_eq!(auth.credential.purpose, GIT_PUSH_PURPOSE);
        // Topic ref via PushInitial denied; main via PushTopic still denied.
        let mut bad = request(Operation::PushInitial);
        bad.reference = Some("refs/heads/topic".into());
        assert!(config.authorize(&bad).is_err());
        let mut main_topic = request(Operation::PushTopic);
        main_topic.reference = Some("refs/heads/main".into());
        assert!(matches!(
            config.authorize(&main_topic),
            Err(Denied::ProtectedRef(_))
        ));
        // Outside allowlist denied for repo create.
        let mut outside = request(Operation::RepoCreate);
        outside.project = "evil/repo".into();
        assert!(config.authorize(&outside).is_err());
    }

    #[test]
    fn pr_merge_scoped_to_allowlist_and_protected_base_only_via_pr() {
        let config = make_config(ForgeKind::GitHub, "ajmwagar/*", "github.com");
        let mut merge = request(Operation::PullRequestMerge);
        merge.reference = Some("refs/heads/main".into());
        let auth = config.authorize(&merge).unwrap();
        assert_eq!(auth.credential.purpose, FORGE_PR_CREATE_PURPOSE);
        assert_eq!(auth.reference.as_deref(), Some("refs/heads/main"));
        // Receipt marks the protected base honestly.
        let receipt = config.receipt(&merge, &Ok(auth));
        assert!(receipt.protected);
        // Outside allowlist denied.
        let mut outside = merge.clone();
        outside.project = "evil/repo".into();
        assert!(matches!(
            config.authorize(&outside),
            Err(Denied::UnauthorizedRepository(_))
        ));
        // Wrong desktop denied.
        let mut wrong = merge.clone();
        wrong.desktop = "personal".into();
        assert!(matches!(
            config.authorize(&wrong),
            Err(Denied::CrossDesktop { .. })
        ));
        // Force denied even via PR merge; missing/invalid base ref denied.
        let mut forced = merge.clone();
        forced.force = true;
        assert!(matches!(config.authorize(&forced), Err(Denied::ForcePush)));
        let mut no_ref = merge.clone();
        no_ref.reference = None;
        assert!(config.authorize(&no_ref).is_err());
        let mut bad_ref = merge;
        bad_ref.reference = Some("refs/tags/v1".into());
        assert!(config.authorize(&bad_ref).is_err());
        // Direct merge (no PR) and main via topic push stay denied.
        assert!(matches!(
            config.authorize(&request(Operation::Merge)),
            Err(Denied::Merge)
        ));
    }
}
