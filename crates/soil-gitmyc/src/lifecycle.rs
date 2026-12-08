//! Narrow production policy for retiring merged gitmyc feature refs.
//!
//! This module is deliberately pure: it performs no Git, filesystem, network,
//! Marbles, or VFS I/O and it deletes nothing. The host adapter supplies
//! evidence from the existing project/Marbles/VFS/ACL records and executes a
//! `RetirementPlan` only after every gate passes.
//!
//! The Python `tools/gitmyc-lifecycle` tree is a reference fixture, not this
//! production authority.

use std::collections::BTreeSet;

/// Exact protected refs. These are never feature-retirement candidates.
pub const PROTECTED_EXACT: &[&str] = &[
    "refs/heads/main",
    "refs/heads/master",
    "refs/heads/develop",
    "refs/heads/trunk",
    "refs/heads/HEAD",
];

/// Explicit protected namespaces. Ordinary feature refs are not matched by
/// broad substring rules.
pub const PROTECTED_NAMESPACES: &[&str] = &[
    "refs/heads/release/",
    "refs/heads/protected/",
    "refs/heads/recovery/",
    "refs/heads/archive/",
    "refs/tags/",
    "refs/remotes/",
    "refs/notes/",
];

pub fn is_protected_ref(name: &str) -> bool {
    PROTECTED_EXACT.contains(&name) || PROTECTED_NAMESPACES.iter().any(|ns| name.starts_with(ns))
}

/// A canonical target is an exact main/master branch, local or remote-tracking.
/// This is deliberately not a general ref validator: the policy must not treat
/// an arbitrary feature/release ref as the merge destination.
pub fn is_canonical_target_ref(name: &str) -> bool {
    if name.is_empty()
        || name.contains('*')
        || name.contains("..")
        || name.contains('\\')
        || name.chars().any(char::is_whitespace)
    {
        return false;
    }
    if name == "refs/heads/main" || name == "refs/heads/master" {
        return true;
    }
    let Some(rest) = name.strip_prefix("refs/remotes/") else {
        return false;
    };
    let mut parts = rest.split('/');
    let remote = parts.next().unwrap_or("");
    let branch = parts.next().unwrap_or("");
    let extra = parts.next();
    !remote.is_empty() && extra.is_none() && matches!(branch, "main" | "master")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeStrategy {
    Merge,
    Squash,
    Rebase,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoIdentity {
    pub remote: String,
    pub root_commit: String,
    pub digest: String,
}

/// Original-to-result evidence. Merge uses identity mappings; squash uses one
/// range mapping with a combined-diff proof; rebase uses one patch-id mapping
/// per original commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mapping {
    pub originals: Vec<String>,
    pub result: String,
    pub method: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeEvidence {
    pub strategy: MergeStrategy,
    pub target_commit: String,
    pub canonical_commits: Vec<String>,
    pub original_commits: Vec<String>,
    /// True only for a real merge where original history is an ancestor.
    pub ancestry_proof: bool,
    /// True only when a squash source/result content proof was independently
    /// computed. Never inferred from ancestry.
    pub content_equal: bool,
    pub mappings: Vec<Mapping>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetentionEvidence {
    pub policy: String,
    pub bundle_cid: String,
    /// At least two independent verified replicas.
    pub replicas: Vec<String>,
    /// The original head recovered from the retained bundle.
    pub recovered_head: String,
}

/// Supplied by the host adapter from actual git, lease, VFS and ACL evidence.
/// The pure policy checks consistency; it does not perform I/O or prove the
/// host's booleans. A `RetirementPlan` is not a deletion receipt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostEvidence {
    pub node_id: String,
    pub repo_remote: String,
    pub worktree: String,
    pub ref_name: String,
    pub base: String,
    pub head: String,
    pub task_id: String,
    pub project: String,
    pub owner: String,
    pub active_lease: bool,
    pub dirty: bool,
    pub untracked: bool,
    pub dependent_refs: Vec<String>,
    pub owner_approved: bool,
    pub canonical_remote_ref: String,
    pub canonical_commit: String,
    pub merge_receipt_id: String,
    pub merge_verified: bool,
    pub retention_verified: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetirementRequest {
    pub repo: RepoIdentity,
    pub task_id: String,
    pub project: String,
    pub owner: String,
    pub authorized: bool,
    pub ref_name: String,
    pub base: String,
    pub head: String,
    pub commits: Vec<String>,
    pub pr_url: String,
    pub pr_id: String,
    pub review_sha: String,
    pub ci_sha: String,
    pub merge: MergeEvidence,
    pub retention: RetentionEvidence,
    pub active_lease: bool,
    pub dirty: bool,
    pub worktree_clean: bool,
    pub dependent_refs: Vec<String>,
    pub host: HostEvidence,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetirementReceipt {
    pub repo: RepoIdentity,
    pub task_id: String,
    pub project: String,
    pub owner: String,
    pub original_ref: String,
    pub base: String,
    pub head: String,
    pub original_commits: Vec<String>,
    pub pr_url: String,
    pub pr_id: String,
    pub review_sha: String,
    pub ci_sha: String,
    pub strategy: MergeStrategy,
    pub canonical_commits: Vec<String>,
    pub mappings: Vec<Mapping>,
    pub source_artifact_cid: String,
    pub retention_policy: String,
    pub retention_replicas: Vec<String>,
    pub ancestry_proof: bool,
    pub squash_proof: bool,
    pub rebase_proof: bool,
    pub no_remote_delete: bool,
    pub no_force: bool,
    pub host: HostEvidence,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetirementPlan {
    pub receipt: RetirementReceipt,
    pub delete_local_ref: bool,
    pub remove_worktree: bool,
}

fn non_empty(value: &str) -> bool {
    !value.trim().is_empty()
}

fn push(errors: &mut Vec<String>, condition: bool, message: &str) {
    if !condition {
        errors.push(message.to_string());
    }
}

/// Validate all retirement gates and return a host-executable plan.
///
/// This function is the production policy. It does not mutate refs, worktrees,
/// retention, Marbles, VFS, or ACL state. The caller must execute the plan with
/// its own authorized host primitives and record the returned receipt.
pub fn plan_retirement(req: &RetirementRequest) -> Result<RetirementPlan, Vec<String>> {
    let mut errors = Vec::new();

    push(&mut errors, non_empty(&req.repo.remote), "repo.remote is required");
    push(&mut errors, non_empty(&req.repo.root_commit), "repo.root_commit is required");
    push(&mut errors, non_empty(&req.repo.digest), "repo.digest is required");
    push(&mut errors, non_empty(&req.task_id), "task_id is required");
    push(&mut errors, non_empty(&req.project), "project is required");
    push(&mut errors, non_empty(&req.owner), "owner is required");
    push(&mut errors, req.authorized, "authorized ownership is required");
    push(&mut errors, non_empty(&req.base), "base is required");
    push(&mut errors, non_empty(&req.head), "head is required");
    push(&mut errors, !req.commits.is_empty(), "ordered original commits are required");
    push(&mut errors, req.commits == req.merge.original_commits, "commits must equal merge.original_commits");
    push(&mut errors, req.commits.last() == Some(&req.head), "head must be the last ordered original commit");
    push(&mut errors, non_empty(&req.pr_url), "PR URL is required");
    push(&mut errors, non_empty(&req.pr_id), "PR id is required");
    push(&mut errors, non_empty(&req.review_sha), "review SHA is required");
    push(&mut errors, non_empty(&req.ci_sha), "CI SHA is required");
    push(&mut errors, req.ref_name.starts_with("refs/heads/"), "ref must be a local branch");
    push(&mut errors, !is_protected_ref(&req.ref_name), "protected/default ref refused");
    push(&mut errors, !req.active_lease, "active lease blocks retirement");
    push(&mut errors, !req.dirty, "dirty/untracked worktree blocks retirement");
    push(&mut errors, req.worktree_clean, "worktree must be clean before dehydration");
    push(&mut errors, req.dependent_refs.is_empty(), "dependent refs block retirement");

    push(&mut errors, non_empty(&req.host.node_id), "host node_id is required");
    push(&mut errors, non_empty(&req.host.repo_remote), "host repo_remote is required");
    push(&mut errors, non_empty(&req.host.worktree), "host worktree is required");
    push(&mut errors, non_empty(&req.host.canonical_remote_ref), "host canonical remote ref is required");
    push(
        &mut errors,
        is_canonical_target_ref(&req.host.canonical_remote_ref),
        "host canonical remote ref must be exact refs/heads/main|master or refs/remotes/<remote>/main|master",
    );
    push(&mut errors, non_empty(&req.host.canonical_commit), "host canonical commit is required");
    push(&mut errors, non_empty(&req.host.merge_receipt_id), "host merge receipt id is required");
    push(&mut errors, req.host.repo_remote == req.repo.remote, "host repo_remote must join repo.remote");
    push(&mut errors, req.host.ref_name == req.ref_name, "host ref_name must join request ref");
    push(&mut errors, req.host.base == req.base, "host base must join request base");
    push(&mut errors, req.host.head == req.head, "host head must join request head");
    push(&mut errors, req.host.task_id == req.task_id, "host task_id must join request task");
    push(&mut errors, req.host.project == req.project, "host project must join request project");
    push(&mut errors, req.host.owner == req.owner, "host owner must join request owner");
    push(&mut errors, req.host.active_lease == req.active_lease, "host active_lease must join request");
    push(&mut errors, req.host.dirty == req.dirty, "host dirty must join request");
    push(&mut errors, !req.host.untracked, "host untracked worktree blocks retirement");
    push(&mut errors, req.host.dependent_refs == req.dependent_refs, "host dependent_refs must join request");
    push(&mut errors, req.host.owner_approved, "owner approval is required");
    push(&mut errors, req.host.merge_verified, "host merge verification is required");
    push(&mut errors, req.host.retention_verified, "host retention verification is required");
    push(&mut errors, req.host.canonical_commit == req.merge.target_commit, "host canonical commit must join merge target");
    push(&mut errors, req.merge.canonical_commits.contains(&req.host.canonical_commit), "host canonical commit must be in canonical commits");

    push(&mut errors, non_empty(&req.retention.policy), "retention policy is required");
    push(&mut errors, non_empty(&req.retention.bundle_cid), "retention bundle CID is required");
    let replicas: BTreeSet<&String> = req.retention.replicas.iter().collect();
    push(&mut errors, replicas.len() >= 2, "at least two independent retention replicas are required");
    push(
        &mut errors,
        req.retention.recovered_head == req.head,
        "retention recovery head must match original head",
    );

    push(&mut errors, !req.merge.canonical_commits.is_empty(), "canonical commits are required");
    push(&mut errors, req.merge.canonical_commits.contains(&req.merge.target_commit), "target must be in canonical commits");
    push(&mut errors, !req.merge.original_commits.is_empty(), "non-empty original commit range is required");

    let mut ancestry_proof = false;
    let mut squash_proof = false;
    let mut rebase_proof = false;
    match req.merge.strategy {
        MergeStrategy::Merge => {
            push(&mut errors, req.merge.ancestry_proof, "merge requires canonical ancestry proof");
            push(
                &mut errors,
                req.merge.canonical_commits.contains(&req.merge.target_commit),
                "merge target must be in canonical commits",
            );
            push(&mut errors, !req.merge.original_commits.is_empty(), "merge original commits are required");
            let mut expected = Vec::new();
            for original in &req.merge.original_commits {
                expected.push(Mapping {
                    originals: vec![original.clone()],
                    result: original.clone(),
                    method: "ancestry".to_string(),
                });
            }
            push(&mut errors, req.merge.mappings == expected, "merge mapping must be identity/ancestry");
            ancestry_proof = req.merge.ancestry_proof;
        }
        MergeStrategy::Squash => {
            // Never use ancestry as squash proof.
            push(&mut errors, !req.merge.ancestry_proof, "squash must not claim ancestry proof");
            push(&mut errors, req.merge.content_equal, "squash requires combined-diff content proof");
            push(
                &mut errors,
                req.merge.canonical_commits.contains(&req.merge.target_commit),
                "squash target must be in canonical commits",
            );
            let expected = Mapping {
                originals: req.merge.original_commits.clone(),
                result: req.merge.target_commit.clone(),
                method: "combined-diff".to_string(),
            };
            push(&mut errors, !req.merge.original_commits.is_empty(), "squash original range must be non-empty");
            push(&mut errors, expected.originals == req.commits, "squash mapping must cover the bound commits");
            push(&mut errors, req.merge.mappings == vec![expected], "squash requires one full-range mapping");
            squash_proof = req.merge.content_equal;
        }
        MergeStrategy::Rebase => {
            push(&mut errors, !req.merge.ancestry_proof, "rebase must not claim ancestry proof");
            push(
                &mut errors,
                req.merge.mappings.len() == req.merge.original_commits.len(),
                "rebase requires one mapping per original commit",
            );
            push(&mut errors, !req.merge.original_commits.is_empty(), "rebase original range must be non-empty");
            for (index, mapping) in req.merge.mappings.iter().enumerate() {
                push(&mut errors, mapping.method == "patch-id", "rebase mappings must use patch-id");
                push(&mut errors, mapping.originals.len() == 1, "rebase mapping must be per-commit");
                push(
                    &mut errors,
                    mapping.originals.first() == req.merge.original_commits.get(index),
                    "rebase mapping must cover the bound commits in order",
                );
                push(&mut errors, non_empty(&mapping.result), "rebase mapping result is required");
                push(
                    &mut errors,
                    req.merge.canonical_commits.contains(&mapping.result),
                    "rebase mapping result must be in canonical commits",
                );
            }
            rebase_proof = true;
        }
    }

    if !errors.is_empty() {
        return Err(errors);
    }

    let receipt = RetirementReceipt {
        repo: req.repo.clone(),
        task_id: req.task_id.clone(),
        project: req.project.clone(),
        owner: req.owner.clone(),
        original_ref: req.ref_name.clone(),
        base: req.base.clone(),
        head: req.head.clone(),
        original_commits: req.commits.clone(),
        pr_url: req.pr_url.clone(),
        pr_id: req.pr_id.clone(),
        review_sha: req.review_sha.clone(),
        ci_sha: req.ci_sha.clone(),
        strategy: req.merge.strategy,
        canonical_commits: req.merge.canonical_commits.clone(),
        mappings: req.merge.mappings.clone(),
        source_artifact_cid: req.retention.bundle_cid.clone(),
        retention_policy: req.retention.policy.clone(),
        retention_replicas: req.retention.replicas.clone(),
        ancestry_proof,
        squash_proof,
        rebase_proof,
        no_remote_delete: true,
        no_force: true,
        host: req.host.clone(),
    };

    Ok(RetirementPlan {
        receipt,
        delete_local_ref: true,
        // The host may remove only a clean worktree; this policy never forces it.
        remove_worktree: req.worktree_clean,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo() -> RepoIdentity {
        RepoIdentity {
            remote: "git@example.invalid:org/repo.git".into(),
            root_commit: "root".into(),
            digest: "digest".into(),
        }
    }

    fn retention() -> RetentionEvidence {
        RetentionEvidence {
            policy: "vfs+independent-replica".into(),
            bundle_cid: "blake3:source".into(),
            replicas: vec!["replica-a".into(), "replica-b".into()],
            recovered_head: "c2".into(),
        }
    }

    fn request(strategy: MergeStrategy) -> RetirementRequest {
        let originals = vec!["c1".to_string(), "c2".to_string()];
        let (ancestry, content, mappings) = match strategy {
            MergeStrategy::Merge => (
                true,
                false,
                vec![
                    Mapping { originals: vec!["c1".into()], result: "c1".into(), method: "ancestry".into() },
                    Mapping { originals: vec!["c2".into()], result: "c2".into(), method: "ancestry".into() },
                ],
            ),
            MergeStrategy::Squash => (
                false,
                true,
                vec![Mapping { originals: originals.clone(), result: "target".into(), method: "combined-diff".into() }],
            ),
            MergeStrategy::Rebase => (
                false,
                false,
                vec![
                    Mapping { originals: vec!["c1".into()], result: "r1".into(), method: "patch-id".into() },
                    Mapping { originals: vec!["c2".into()], result: "r2".into(), method: "patch-id".into() },
                ],
            ),
        };
        let canonical = match strategy {
            MergeStrategy::Rebase => vec!["target".to_string(), "r1".to_string(), "r2".to_string()],
            _ => vec!["target".to_string()],
        };
        RetirementRequest {
            repo: repo(),
            task_id: "task-1".into(),
            project: "mycelium".into(),
            owner: "ajmwagar".into(),
            authorized: true,
            ref_name: "refs/heads/feature/x".into(),
            base: "base".into(),
            head: "c2".into(),
            commits: originals.clone(),
            pr_url: "https://example.invalid/pr/1".into(),
            pr_id: "1".into(),
            review_sha: "review".into(),
            ci_sha: "ci".into(),
            merge: MergeEvidence {
                strategy,
                target_commit: "target".into(),
                canonical_commits: canonical,
                original_commits: originals,
                ancestry_proof: ancestry,
                content_equal: content,
                mappings,
            },
            retention: retention(),
            active_lease: false,
            dirty: false,
            worktree_clean: true,
            dependent_refs: vec![],
            host: HostEvidence {
                node_id: "node-1".into(),
                repo_remote: "git@example.invalid:org/repo.git".into(),
                worktree: "/work/feature".into(),
                ref_name: "refs/heads/feature/x".into(),
                base: "base".into(),
                head: "c2".into(),
                task_id: "task-1".into(),
                project: "mycelium".into(),
                owner: "ajmwagar".into(),
                active_lease: false,
                dirty: false,
                untracked: false,
                dependent_refs: vec![],
                owner_approved: true,
                canonical_remote_ref: "refs/heads/main".into(),
                canonical_commit: "target".into(),
                merge_receipt_id: "pr-1".into(),
                merge_verified: true,
                retention_verified: true,
            },
        }
    }

    #[test]
    fn merge_plan_is_valid() {
        let plan = plan_retirement(&request(MergeStrategy::Merge)).expect("valid merge");
        assert!(plan.receipt.ancestry_proof);
        assert!(!plan.receipt.squash_proof);
        assert!(!plan.receipt.rebase_proof);
        assert!(plan.receipt.no_remote_delete);
        assert!(plan.receipt.no_force);
        assert!(plan.remove_worktree);
    }

    #[test]
    fn squash_plan_does_not_use_ancestry() {
        let plan = plan_retirement(&request(MergeStrategy::Squash)).expect("valid squash");
        assert!(!plan.receipt.ancestry_proof);
        assert!(plan.receipt.squash_proof);
        assert_eq!(plan.receipt.mappings[0].method, "combined-diff");
    }

    #[test]
    fn squash_ancestry_is_not_accepted_as_proof() {
        let mut req = request(MergeStrategy::Squash);
        req.merge.ancestry_proof = true;
        assert!(plan_retirement(&req).is_err());
    }

    #[test]
    fn rebase_plan_requires_complete_mapping() {
        let plan = plan_retirement(&request(MergeStrategy::Rebase)).expect("valid rebase");
        assert!(!plan.receipt.ancestry_proof);
        assert!(plan.receipt.rebase_proof);
        let mut req = request(MergeStrategy::Rebase);
        req.merge.mappings.pop();
        assert!(plan_retirement(&req).is_err());
    }

    #[test]
    fn protected_refs_and_namespaces_are_refused() {
        for ref_name in [
            "refs/heads/main",
            "refs/heads/master",
            "refs/heads/release/x",
            "refs/heads/recovery/x",
            "refs/heads/archive/x",
            "refs/tags/v1",
            "refs/remotes/origin/x",
            "refs/notes/x",
        ] {
            let mut req = request(MergeStrategy::Merge);
            req.ref_name = ref_name.into();
            assert!(plan_retirement(&req).is_err(), "{ref_name}");
        }
    }

    #[test]
    fn active_dirty_dependent_lease_and_sole_copy_block() {
        for mutate in [
            |r: &mut RetirementRequest| r.active_lease = true,
            |r: &mut RetirementRequest| r.dirty = true,
            |r: &mut RetirementRequest| r.worktree_clean = false,
            |r: &mut RetirementRequest| r.dependent_refs = vec!["refs/heads/dependent".into()],
            |r: &mut RetirementRequest| r.retention.replicas = vec!["only".into()],
            |r: &mut RetirementRequest| r.authorized = false,
            |r: &mut RetirementRequest| r.task_id.clear(),
        ] {
            let mut req = request(MergeStrategy::Merge);
            mutate(&mut req);
            assert!(plan_retirement(&req).is_err());
        }
    }

    #[test]
    fn retention_recovery_head_must_match() {
        let mut req = request(MergeStrategy::Merge);
        req.retention.recovered_head = "other".into();
        assert!(plan_retirement(&req).is_err());
    }
    #[test]
    fn commits_must_bind_to_original_commits_and_head() {
        let mut req = request(MergeStrategy::Merge);
        req.commits = vec!["c1".into()];
        assert!(plan_retirement(&req).is_err());
        let mut req = request(MergeStrategy::Merge);
        req.head = "other".into();
        assert!(plan_retirement(&req).is_err());
    }

    #[test]
    fn empty_squash_and_rebase_ranges_are_rejected() {
        let mut req = request(MergeStrategy::Squash);
        req.commits.clear();
        req.merge.original_commits.clear();
        req.merge.mappings.clear();
        assert!(plan_retirement(&req).is_err());

        let mut req = request(MergeStrategy::Rebase);
        req.commits.clear();
        req.merge.original_commits.clear();
        req.merge.mappings.clear();
        assert!(plan_retirement(&req).is_err());
    }

    #[test]
    fn canonical_merge_result_must_join() {
        let mut req = request(MergeStrategy::Merge);
        req.merge.canonical_commits = vec!["different".into()];
        assert!(plan_retirement(&req).is_err());
        let mut req = request(MergeStrategy::Rebase);
        req.merge.mappings[0].result = "not-canonical".into();
        assert!(plan_retirement(&req).is_err());
    }

    #[test]
    fn host_identity_and_approval_must_join() {
        let mut req = request(MergeStrategy::Merge);
        req.host.repo_remote = "git@elsewhere/repo.git".into();
        assert!(plan_retirement(&req).is_err());
        let mut req = request(MergeStrategy::Merge);
        req.host.owner_approved = false;
        assert!(plan_retirement(&req).is_err());
        let mut req = request(MergeStrategy::Merge);
        req.host.merge_verified = false;
        assert!(plan_retirement(&req).is_err());
        let mut req = request(MergeStrategy::Merge);
        req.host.canonical_commit = "other".into();
        assert!(plan_retirement(&req).is_err());
    }

    #[test]
    fn host_untracked_or_dependent_state_blocks() {
        let mut req = request(MergeStrategy::Merge);
        req.host.untracked = true;
        assert!(plan_retirement(&req).is_err());
        let mut req = request(MergeStrategy::Merge);
        req.host.dependent_refs = vec!["refs/heads/dependent".into()];
        assert!(plan_retirement(&req).is_err());
    }

    #[test]
    fn canonical_target_ref_is_exact_main_or_master() {
        for bad in [
            "refs/heads/feature/x",
            "refs/heads/main/../evil",
            "refs/heads/main*",
            "refs/remotes/origin/feature",
            "refs/remotes/origin/main/extra",
        ] {
            assert!(!is_canonical_target_ref(bad), "{bad}");
        }
        assert!(is_canonical_target_ref("refs/heads/main"));
        assert!(is_canonical_target_ref("refs/heads/master"));
        assert!(is_canonical_target_ref("refs/remotes/origin/main"));
        let mut req = request(MergeStrategy::Merge);
        req.host.canonical_remote_ref = "refs/heads/feature/x".into();
        assert!(plan_retirement(&req).is_err());
    }

}
