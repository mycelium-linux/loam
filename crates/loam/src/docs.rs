//! A minimal document ACL formula and CRDT editor adapter over `fungos-vfs`.
//!
//! This is the host-side seam for an internal Docs surface. It deliberately
//! does not invent a document store: the VFS owns content, versions and CRDT
//! ops; this module answers *who may act* and exposes one document through the
//! existing `DocFile` merge path.
//!
//! The ACL is a formula over the host-attested [`Principal`], not a second
//! identity system. A document names an owner and optional editors/readers; the
//! owner may do anything, editors may read/write, readers may only read, and
//! everyone else is denied. The later web route must verify the principal before
//! constructing this value.
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use fungos_vfs::{DocFile, NodeRole, Vfs};
use serde::{Deserialize, Serialize};

use crate::principal_host::{Principal, PrincipalKind, VerifiedOidc};

/// Convert the existing verified OIDC projection into the principal this ACL
/// evaluates. The host must call `OidcVerifier` first; this function never
/// accepts a token or a claim set.
#[must_use]
pub fn principal_from_verified(verified: &VerifiedOidc) -> Principal {
    Principal {
        actor: verified.principal.clone(),
        kind: PrincipalKind::Human,
        display_name: verified.email.clone(),
        device: None,
        teams: verified.groups.clone(),
        roles: Vec::new(),
        generation: verified.expires_at,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DocAction {
    Read,
    Edit,
    Manage,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AclFormula {
    owner: String,
    editors: BTreeSet<String>,
    readers: BTreeSet<String>,
}

impl AclFormula {
    pub fn from_json(bytes: &[u8]) -> Result<Self> {
        serde_json::from_slice(bytes).context("document ACL JSON")
    }

    pub fn to_json(&self) -> Result<Vec<u8>> {
        serde_json::to_vec_pretty(self).context("document ACL JSON")
    }

    #[must_use]
    pub fn new(owner: impl Into<String>) -> Self {
        Self {
            owner: owner.into(),
            editors: BTreeSet::new(),
            readers: BTreeSet::new(),
        }
    }

    #[must_use]
    pub fn editor(mut self, actor: impl Into<String>) -> Self {
        self.editors.insert(actor.into());
        self
    }

    #[must_use]
    pub fn reader(mut self, actor: impl Into<String>) -> Self {
        self.readers.insert(actor.into());
        self
    }

    #[must_use]
    pub fn owner(&self) -> &str {
        &self.owner
    }

    /// The formula is intentionally small and total: no default allow.
    #[must_use]
    pub fn permits(&self, principal: &Principal, action: DocAction) -> bool {
        if principal.actor == self.owner {
            return true;
        }
        match action {
            DocAction::Manage => false,
            DocAction::Edit => self.editors.contains(&principal.actor),
            DocAction::Read => {
                self.editors.contains(&principal.actor) || self.readers.contains(&principal.actor)
            }
        }
    }
}

/// One document opened as one principal.
///
/// `view` is the markdown file `DocFile` reconciles from. The durable CRDT ops
/// and snapshots live in the VFS; the file is a local projection, exactly as in
/// `doc-shell`. A host must keep that view in a private per-principal directory;
/// sharing it would turn two editors into one local buffer.
pub struct DocumentEditor {
    principal: Principal,
    acl: AclFormula,
    vfs: Vfs,
    id: String,
    view: PathBuf,
    file: DocFile,
}

impl DocumentEditor {
    pub fn open(
        root: impl AsRef<Path>,
        principal: Principal,
        id: impl Into<String>,
        view: impl Into<PathBuf>,
        acl: AclFormula,
        cas: Option<&Path>,
    ) -> Result<Self> {
        if !acl.permits(&principal, DocAction::Read) {
            bail!("principal {} may not read this document", principal.actor);
        }
        let root = root.as_ref();
        let mut vfs = Vfs::open_with(root, NodeRole::Full, cas)
            .map_err(|error| anyhow::anyhow!("open vfs: {error}"))?;
        vfs.set_actor(principal.actor.clone());
        let id = id.into();
        let view = view.into();
        let file = DocFile::open(&vfs, &id, &principal.actor, &view)?;
        Ok(Self {
            principal,
            acl,
            vfs,
            id,
            view,
            file,
        })
    }

    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    #[must_use]
    pub fn principal(&self) -> &Principal {
        &self.principal
    }

    #[must_use]
    pub fn render(&self) -> String {
        self.file.render()
    }

    /// Write the current merged view to this principal's local file and absorb
    /// any ops already in the VFS. This is the read/reopen path for a fresh
    /// replica.
    pub fn materialize(&mut self) -> Result<String> {
        let text = self.render();
        if let Some(parent) = self.view.parent() {
            fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        }
        fs::write(&self.view, &text).with_context(|| format!("writing {}", self.view.display()))?;
        // A new replica has no local base. The first reconcile establishes it
        // without interpreting the freshly materialized file as an edit.
        self.file.reconcile(&mut self.vfs)?;
        Ok(self.render())
    }

    /// Save a local markdown view as this principal. The ACL is checked before
    /// the bytes are read or written.
    pub fn save(&mut self, markdown: &str) -> Result<String> {
        if !self.acl.permits(&self.principal, DocAction::Edit) {
            bail!(
                "principal {} may not edit this document",
                self.principal.actor
            );
        }
        if let Some(parent) = self.view.parent() {
            fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        }
        fs::write(&self.view, markdown)
            .with_context(|| format!("writing {}", self.view.display()))?;
        let report = self.file.reconcile(&mut self.vfs)?;
        if report.deferred > 0 {
            bail!(
                "document has {} deferred op(s); refusing to claim a clean save",
                report.deferred
            );
        }
        Ok(self.render())
    }

    pub fn acl(&self) -> &AclFormula {
        &self.acl
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::principal_host::{PrincipalKind, PrincipalProvider, StaticPrincipalProvider};

    fn principal(actor: &str) -> Principal {
        Principal {
            actor: actor.into(),
            kind: PrincipalKind::Human,
            display_name: None,
            device: Some("test".into()),
            teams: Vec::new(),
            roles: Vec::new(),
            generation: 1,
        }
    }

    #[test]
    fn acl_formula_is_total_and_denies_by_default() {
        let alice = principal("oidc:sso#alice");
        let bob = principal("oidc:sso#bob");
        let acl = AclFormula::new("oidc:sso#alice");
        assert!(acl.permits(&alice, DocAction::Read));
        assert!(acl.permits(&alice, DocAction::Edit));
        assert!(acl.permits(&alice, DocAction::Manage));
        assert!(!acl.permits(&bob, DocAction::Read));
        let acl = acl.reader("oidc:sso#bob");
        assert!(acl.permits(&bob, DocAction::Read));
        assert!(!acl.permits(&bob, DocAction::Edit));
        assert!(!acl.permits(&principal("oidc:sso#mallory"), DocAction::Read));
    }

    #[cfg(unix)]
    #[test]
    fn mycelium_oidc_verifier_is_the_sso_seam() {
        use crate::principal_host::{MyceliumCliVerifier, OidcVerifier};
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let bin = temp.path().join("mycelium");
        std::fs::write(
            &bin,
            format!(
                "#!/bin/sh\ncat <<'JSON'\n{{\"principal\":\"oidc:https://sso.fpl.dev#alice\",\"issuer\":\"https://sso.fpl.dev\",\"subject\":\"alice\",\"groups\":[\"fpl\"],\"expires_at\":{}}}\nJSON\n",
                4_000_000_000u64
            ),
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let verifier = MyceliumCliVerifier::new(&bin);
        let verified = verifier
            .verify("opaque-token", "https://sso.fpl.dev", "fleet")
            .unwrap();
        let principal = principal_from_verified(&verified);
        assert_eq!(principal.actor, "oidc:https://sso.fpl.dev#alice");
        assert!(AclFormula::new(&principal.actor).permits(&principal, DocAction::Edit));
    }

    #[test]
    fn verified_oidc_projection_is_the_acl_input() {
        let verified = crate::principal_host::VerifiedOidc {
            principal: "oidc:https://sso.fpl.dev#alice".into(),
            issuer: "https://sso.fpl.dev".into(),
            subject: "alice".into(),
            email: Some("alice@fpl.dev".into()),
            groups: vec!["fpl".into()],
            expires_at: 4_000_000_000,
        };
        let principal = principal_from_verified(&verified);
        assert_eq!(principal.actor, verified.principal);
        assert_eq!(principal.teams, vec!["fpl".to_string()]);
        assert!(AclFormula::new(&verified.principal).permits(&principal, DocAction::Manage));
    }

    #[test]
    fn two_principals_converge_through_the_vfs_crdt() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("vfs");
        let cas = temp.path().join("cas");
        let alice_principal = principal("oidc:sso#alice");
        let bob_principal = principal("oidc:sso#bob");
        let acl = AclFormula::new("oidc:sso#alice").editor("oidc:sso#bob");
        let mut alice = DocumentEditor::open(
            &root,
            alice_principal,
            "program-notes",
            temp.path().join("alice.md"),
            acl.clone(),
            Some(&cas),
        )
        .unwrap();
        let initial = alice
            .save("# Program notes\n\nAlice starts the page.")
            .unwrap();
        assert!(initial.contains("Alice starts"));

        let mut bob = DocumentEditor::open(
            &root,
            bob_principal,
            "program-notes",
            temp.path().join("bob.md"),
            acl.clone(),
            Some(&cas),
        )
        .unwrap();
        bob.materialize().unwrap();
        let bob_text = bob
            .save("# Program notes\n\nAlice starts the page.\n\nBob adds the budget.")
            .unwrap();
        assert!(bob_text.contains("Bob adds the budget"));

        alice.materialize().unwrap();
        let alice_text = alice.save("# Program notes\n\nAlice starts the page.\n\nBob adds the budget.\n\nAlice adds the owner.").unwrap();
        assert!(alice_text.contains("Bob adds the budget"));
        assert!(alice_text.contains("Alice adds the owner"));

        bob.materialize().unwrap();
        let merged = bob.render();
        assert!(merged.contains("Alice adds the owner"));
        assert!(merged.contains("Bob adds the budget"));
    }

    #[test]
    fn denied_principal_cannot_open_or_save() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("vfs");
        let cas = temp.path().join("cas");
        let acl = AclFormula::new("oidc:sso#alice");
        let result = DocumentEditor::open(
            &root,
            principal("oidc:sso#bob"),
            "private",
            temp.path().join("bob.md"),
            acl,
            Some(&cas),
        );
        assert!(result.is_err());
    }

    #[test]
    fn static_provider_is_the_existing_principal_contract() {
        let provider = StaticPrincipalProvider::new(principal("oidc:sso#alice"));
        assert_eq!(provider.current().unwrap().actor, "oidc:sso#alice");
    }
}
