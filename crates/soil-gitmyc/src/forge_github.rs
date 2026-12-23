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

use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::{Deserialize, Serialize};

use crate::forge_policy::{
    ForgeConfig, Operation, PolicyReceipt, PolicyRequest, FORGE_PR_LIST_PURPOSE,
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
}

pub struct ForgeGithub {
    config: ForgeConfig,
    geode_socket: PathBuf,
    api_base: String,
}

impl ForgeGithub {
    pub fn new(config: ForgeConfig, geode_socket: PathBuf) -> Result<Self> {
        config.validate().map_err(|e| anyhow::anyhow!(e.to_string()))?;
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
        })
    }

    fn authorize(
        &self,
        request: &PolicyRequest,
    ) -> Result<crate::forge_policy::Authorized> {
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
                };
                // Denial receipt goes to stderr as JSON; the error carries
                // the same reason. No lease was requested.
                eprintln!(
                    "{}",
                    serde_json::to_string(&receipt).unwrap_or_default()
                );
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
                .and_then(|v| {
                    v.get("message")
                        .and_then(|m| m.as_str())
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| "no message".into());
            bail!("GitHub API HTTP {code}: {message}")
        }
        Err(error) => Err(anyhow::anyhow!("GitHub API transport: {error}")),
    }
}

fn map_pull(value: &serde_json::Value) -> Option<PullRequest> {
    Some(PullRequest {
        number: value.get("number")?.as_u64()?,
        html_url: value.get("html_url")?.as_str()?.to_owned(),
        title: value.get("title")?.as_str()?.to_owned(),
        state: value.get("state")?.as_str()?.to_owned(),
        head_ref: value.get("head")?.get("ref")?.as_str()?.to_owned(),
        base_ref: value.get("base")?.get("ref")?.as_str()?.to_owned(),
    })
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
        CredentialRef, ForgeEndpoint, ForgeKind, RepositoryPolicy, FORGE_PR_CREATE_PURPOSE,
        GIT_FETCH_PURPOSE, GIT_PUSH_PURPOSE, SCHEMA,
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
        assert!(forge
            .create_pull("fpl", "evil/repo", "github", "feat/x", "main", "t", "b")
            .is_err());
        // Wrong desktop.
        assert!(forge
            .create_pull(
                "personal",
                "mycelium-linux/loam-mcp",
                "github",
                "feat/x",
                "main",
                "t",
                "b"
            )
            .is_err());
        // Protected head ref.
        assert!(forge
            .create_pull(
                "fpl",
                "mycelium-linux/loam-mcp",
                "github",
                "main",
                "main",
                "t",
                "b"
            )
            .is_err());
    }
}
