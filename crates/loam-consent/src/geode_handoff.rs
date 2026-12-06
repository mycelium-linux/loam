//! First-pass native Geode credential handoff state machine.
//!
//! The browser and the host API are deliberately separate: this module owns the
//! durable, non-secret request metadata, recipient-bound ciphertext, atomic
//! single-use redemption and the sanitized audit receipt. It never accepts or
//! persists a session token, and it never logs or serializes plaintext.
//!
//! Crypto is the already-reviewed `geode::replica` envelope: X25519 recipient
//! binding, ChaCha20-Poly1305, HKDF over the exact reference/metadata/expiry AAD.
//! No custom cipher is introduced here.

use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
};

use geode::{
    CredentialKind, GeodeRef, Purpose, RecipientKey, ReplicaEnvelope, SecretBytes, SecretMeta,
    StoredRecord,
};
use rand_core::{OsRng, RngCore};
use serde::{Deserialize, Serialize};

const REQUEST_VERSION: u32 = 1;
const MAX_LIFETIME_MS: u64 = 15 * 60 * 1000;
const MAX_SECRET_BYTES: usize = 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandoffRequest {
    pub version: u32,
    pub request_id: String,
    /// SHA-256 fingerprint of the recipient X25519 public key. Non-secret.
    pub recipient: String,
    pub recipient_public: String,
    pub principal: String,
    pub audience: String,
    pub created_at_ms: u64,
    pub expires_at_ms: u64,
    /// Nonsecret replay binding for the browser form.
    pub nonce: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandoffStatus {
    pub request_id: String,
    pub state: String,
    pub principal: String,
    pub audience: String,
    pub recipient: String,
    pub expires_at_ms: u64,
    pub nonce: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandoffReceipt {
    pub request_id: String,
    pub principal: String,
    pub recipient: String,
    pub outcome: String,
    pub at_ms: u64,
    /// Opaque, nonredeemable completion reference.
    pub reference: String,
}

pub struct HandoffStore {
    root: PathBuf,
}

impl HandoffStore {
    pub fn open(root: impl Into<PathBuf>) -> Result<Self, String> {
        let root = root.into();
        for dir in ["pending", "sealed", "consumed", "receipts", "locks"] {
            let path = root.join(dir);
            fs::create_dir_all(&path)
                .map_err(|error| format!("create handoff {}: {error}", path.display()))?;
            private_directory(&path)?;
        }
        Ok(Self { root })
    }

    /// Create a short-lived, recipient-bound request. `recipient_public` is the
    /// recipient's X25519 public key, not a bearer token.
    pub fn create(
        &self,
        recipient_public: [u8; 32],
        principal: &str,
        audience: &str,
        lifetime_ms: u64,
        now_ms: u64,
    ) -> Result<HandoffRequest, String> {
        if principal.trim().is_empty() || audience.trim().is_empty() {
            return Err("principal and audience are required".into());
        }
        if lifetime_ms == 0 || lifetime_ms > MAX_LIFETIME_MS {
            return Err("handoff lifetime is out of bounds".into());
        }
        let mut nonce = [0u8; 16];
        let mut id = [0u8; 16];
        OsRng.fill_bytes(&mut nonce);
        OsRng.fill_bytes(&mut id);
        let request = HandoffRequest {
            version: REQUEST_VERSION,
            request_id: hex(&id),
            recipient: public_fingerprint(&recipient_public),
            recipient_public: hex(&recipient_public),
            principal: principal.into(),
            audience: audience.into(),
            created_at_ms: now_ms,
            expires_at_ms: now_ms.saturating_add(lifetime_ms),
            nonce: hex(&nonce),
        };
        let path = self.pending(&request.request_id);
        let temp = self.pending_temp(&request.request_id);
        let _ = fs::remove_file(&temp);
        write_new(
            &temp,
            &serde_json::to_vec(&request).map_err(|e| e.to_string())?,
        )?;
        fs::rename(&temp, &path).map_err(|error| {
            let _ = fs::remove_file(&temp);
            format!("publish handoff request: {error}")
        })?;
        sync_dir(path.parent().ok_or("missing pending directory")?)?;
        Ok(request)
    }

    pub fn status(&self, request_id: &str, now_ms: u64) -> Result<HandoffStatus, String> {
        if !safe_id(request_id) {
            return Err("invalid request id".into());
        }
        let (request, state) = self.load(request_id)?;
        let state = if now_ms >= request.expires_at_ms {
            "expired".into()
        } else if state == "consumed" {
            self.receipt_state(request_id)
                .unwrap_or_else(|| "consumed".into())
        } else {
            state.into()
        };
        Ok(HandoffStatus {
            request_id: request.request_id,
            state,
            principal: request.principal,
            audience: request.audience,
            recipient: request.recipient,
            expires_at_ms: request.expires_at_ms,
            nonce: request.nonce,
        })
    }

    fn receipt_state(&self, request_id: &str) -> Option<String> {
        let bytes = fs::read(self.receipt(request_id)).ok()?;
        let receipt: HandoffReceipt = serde_json::from_slice(&bytes).ok()?;
        Some(receipt.outcome)
    }

    /// Explicit approval + seal. The caller must be the request principal and
    /// the request must still be pending. Only one caller can seal a request.
    pub fn seal(
        &self,
        request_id: &str,
        approved_by: &str,
        nonce: &str,
        secret: &[u8],
        label: &str,
        now_ms: u64,
    ) -> Result<String, String> {
        if !safe_id(request_id) {
            return Err("invalid request id".into());
        }
        if secret.is_empty() || secret.len() > MAX_SECRET_BYTES {
            return Err("secret size is out of bounds".into());
        }
        let _lock = self.lock(request_id)?;
        let sealed_request = self.sealed_request(request_id);
        let sealed_envelope = self.sealed_envelope(request_id);
        if self.consumed_envelope(request_id).is_file() {
            return Err("handoff was already redeemed".into());
        }
        let request = if self.pending(request_id).is_file() {
            self.read_pending(request_id)?
        } else if sealed_request.is_file() {
            self.read_sealed_request(request_id)?
        } else {
            return Err("handoff request is not pending".into());
        };
        if now_ms >= request.expires_at_ms {
            return Err("handoff request expired".into());
        }
        // The host must supply the principal from the authenticated session,
        // never from a browser body field. The UI does not submit this value.
        if approved_by != request.principal {
            return Err("approval principal does not match the request".into());
        }
        if nonce != request.nonce {
            return Err("handoff nonce does not match the request".into());
        }
        if sealed_request.is_file() && sealed_envelope.is_file() {
            let _ = fs::remove_file(self.pending(request_id));
            return Err("handoff was already sealed".into());
        }
        let reference = GeodeRef::parse(&format!("geode://handoff/{request_id}/secret"))
            .map_err(|error| error.to_string())?;
        let meta = SecretMeta {
            kind: CredentialKind::Opaque,
            label: Some(label.into()),
            created_at: request.created_at_ms / 1000,
            rotated_at: now_ms / 1000,
            last_used_at: None,
            expires_at: Some(ceil_secs(request.expires_at_ms)),
            purposes: [Purpose::parse("handoff.consume").map_err(|e| e.to_string())?]
                .into_iter()
                .collect(),
        };
        let record = StoredRecord::new(SecretBytes::new(secret.to_vec()), meta);
        let public = parse_public(&request.recipient_public)?;
        if public_fingerprint(&public) != request.recipient {
            return Err("recipient public key does not match the request fingerprint".into());
        }
        let envelope = ReplicaEnvelope::seal(
            &public,
            &reference,
            &record,
            now_ms / 1000,
            ceil_secs(request.expires_at_ms),
        )
        .map_err(|error| error.to_string())?;
        let bytes = serde_json::to_vec(&envelope).map_err(|e| e.to_string())?;
        if sealed_request.is_file() && !sealed_envelope.is_file() {
            // Recover a crash from an older publish order.
            let _ = fs::remove_file(&sealed_request);
        }
        let temp = self.sealed_temp(request_id);
        let _ = fs::remove_file(&temp);
        let _ = fs::remove_file(&sealed_envelope);
        write_new(&temp, &bytes)?;
        // Install ciphertext first with create-new semantics. A crash before the
        // request link leaves the pending request intact and a retry cleans up
        // the orphan envelope under the same per-request lock.
        if let Err(error) = fs::hard_link(&temp, &sealed_envelope) {
            let _ = fs::remove_file(&temp);
            return Err(format!("install sealed envelope: {error}"));
        }
        let _ = fs::remove_file(&temp);
        sync_dir(sealed_envelope.parent().ok_or("missing sealed directory")?)?;
        if let Err(error) = fs::hard_link(self.pending(request_id), &sealed_request) {
            if sealed_request.is_file() {
                return Err("handoff was already sealed".into());
            }
            let _ = fs::remove_file(&sealed_envelope);
            return Err(format!("publish sealed request: {error}"));
        }
        sync_dir(sealed_request.parent().ok_or("missing sealed directory")?)?;
        let _ = fs::remove_file(self.pending(request_id));
        sync_dir(self.root.join("pending").as_path())?;
        Ok(format!("handoff:{request_id}"))
    }

    /// Atomic single-use redemption. The ciphertext is claimed before decrypt or
    /// write, so a crash/failed write loses the secret rather than allowing a
    /// second redemption. The receipt contains no plaintext.
    pub fn redeem<F>(
        &self,
        request_id: &str,
        recipient: &RecipientKey,
        now_ms: u64,
        mut write: F,
    ) -> Result<HandoffReceipt, String>
    where
        F: FnMut(&[u8]) -> Result<(), String>,
    {
        if !safe_id(request_id) {
            return Err("invalid request id".into());
        }
        let _lock = self.lock(request_id)?;
        let request = self.read_sealed_request(request_id)?;
        if request.request_id != request_id || !safe_id(&request.request_id) {
            return Err("handoff request id does not match its metadata".into());
        }
        if now_ms >= request.expires_at_ms {
            return Err("handoff request expired".into());
        }
        if recipient.fingerprint() != request.recipient {
            return Err("recipient does not match the request".into());
        }
        let sealed = self.sealed_envelope(request_id);
        let consumed = self.consumed_envelope(request_id);
        if let Err(error) = fs::hard_link(&sealed, &consumed) {
            if consumed.is_file() {
                return Err("handoff was already redeemed".into());
            }
            if !sealed.is_file() {
                return Err("handoff is not sealed".into());
            }
            return Err(format!("claim handoff envelope: {error}"));
        }
        let _ = fs::remove_file(&sealed);
        sync_dir(consumed.parent().ok_or("missing consumed directory")?)?;
        let bytes =
            fs::read(&consumed).map_err(|error| format!("read claimed envelope: {error}"))?;
        let envelope: ReplicaEnvelope = match serde_json::from_slice(&bytes) {
            Ok(envelope) => envelope,
            Err(error) => {
                self.failed_receipt(&request, now_ms, "failed-open");
                return Err(format!("decode envelope: {error}"));
            }
        };
        let record = match envelope.open(recipient, now_ms / 1000) {
            Ok(record) => record,
            Err(error) => {
                self.failed_receipt(&request, now_ms, "failed-open");
                return Err(error.to_string());
            }
        };
        let write_error = write(record.secret.expose()).err();
        let outcome = if write_error.is_some() {
            "failed-write"
        } else {
            "redeemed"
        };
        let receipt = HandoffReceipt {
            request_id: request.request_id,
            principal: request.principal,
            recipient: request.recipient,
            outcome: outcome.into(),
            at_ms: now_ms,
            reference: format!("handoff-receipt:{}", request_id),
        };
        // The secret is already consumed at this point. A receipt write failure
        // must not make a successful delivery look retryable.
        let _ = write_new(
            &self.receipt(request_id),
            &serde_json::to_vec(&receipt).map_err(|e| e.to_string())?,
        );
        if let Some(error) = write_error {
            return Err(format!("handoff write failed after redemption: {error}"));
        }
        Ok(receipt)
    }

    fn failed_receipt(&self, request: &HandoffRequest, now_ms: u64, outcome: &str) {
        let receipt = HandoffReceipt {
            request_id: request.request_id.clone(),
            principal: request.principal.clone(),
            recipient: request.recipient.clone(),
            outcome: outcome.into(),
            at_ms: now_ms,
            reference: format!("handoff-receipt:{}", request.request_id),
        };
        if let Ok(bytes) = serde_json::to_vec(&receipt) {
            let _ = write_new(&self.receipt(&request.request_id), &bytes);
        }
    }

    fn load(&self, request_id: &str) -> Result<(HandoffRequest, &'static str), String> {
        if !safe_id(request_id) {
            return Err("invalid request id".into());
        }
        if self.consumed_envelope(request_id).is_file() {
            return Ok((self.read_sealed_request(request_id)?, "consumed"));
        }
        if self.sealed_request(request_id).is_file() {
            return Ok((self.read_sealed_request(request_id)?, "sealed"));
        }
        if self.pending(request_id).is_file() {
            return Ok((self.read_pending(request_id)?, "pending"));
        }
        Err("handoff request not found".into())
    }

    /// Remove expired request and ciphertext state. Sanitized receipts are retained.
    pub fn prune(&self, now_ms: u64) -> Result<usize, String> {
        let mut ids: BTreeMap<String, u64> = BTreeMap::new();
        for dir in ["pending", "sealed"] {
            let path = self.root.join(dir);
            for entry in fs::read_dir(&path).map_err(|e| e.to_string())?.flatten() {
                let file = entry.path();
                let Some(id) = file
                    .file_name()
                    .and_then(|name| name.to_str())
                    .and_then(|name| name.split('.').next())
                else {
                    continue;
                };
                if !safe_id(id) {
                    continue;
                }
                let request = if dir == "pending" {
                    self.read_pending(id)
                } else {
                    self.read_sealed_request(id)
                };
                if let Ok(request) = request {
                    ids.entry(id.to_owned()).or_insert(request.expires_at_ms);
                }
            }
        }
        let mut removed = 0;
        for (id, expires_at_ms) in ids {
            if now_ms < expires_at_ms {
                continue;
            }
            for dir in ["pending", "sealed", "consumed"] {
                let path = self.root.join(dir);
                for entry in fs::read_dir(&path).map_err(|e| e.to_string())?.flatten() {
                    let file = entry.path();
                    let Some(name) = file.file_name().and_then(|name| name.to_str()) else {
                        continue;
                    };
                    if name.starts_with(&format!("{id}.")) && fs::remove_file(&file).is_ok() {
                        removed += 1;
                    }
                }
            }
        }
        Ok(removed)
    }

    fn read_pending(&self, request_id: &str) -> Result<HandoffRequest, String> {
        if !safe_id(request_id) {
            return Err("invalid request id".into());
        }
        let bytes = fs::read(self.pending(request_id))
            .map_err(|_| "handoff request is not pending".to_string())?;
        let request: HandoffRequest =
            serde_json::from_slice(&bytes).map_err(|error| format!("decode request: {error}"))?;
        if request.version != REQUEST_VERSION {
            return Err("unsupported handoff request version".into());
        }
        Ok(request)
    }

    fn read_sealed_request(&self, request_id: &str) -> Result<HandoffRequest, String> {
        if !safe_id(request_id) {
            return Err("invalid request id".into());
        }
        let bytes = fs::read(self.sealed_request(request_id))
            .map_err(|_| "handoff request is not sealed".to_string())?;
        let request: HandoffRequest =
            serde_json::from_slice(&bytes).map_err(|error| format!("decode request: {error}"))?;
        if request.version != REQUEST_VERSION {
            return Err("unsupported handoff request version".into());
        }
        Ok(request)
    }

    fn lock(&self, id: &str) -> Result<fs::File, String> {
        if !safe_id(id) {
            return Err("invalid request id".into());
        }
        let path = self.root.join("locks").join(format!("{id}.lock"));
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|error| format!("open handoff lock: {error}"))?;
        file.try_lock()
            .map_err(|error| format!("another handoff action is in progress: {error}"))?;
        Ok(file)
    }

    fn pending(&self, id: &str) -> PathBuf {
        self.root.join("pending").join(format!("{id}.json"))
    }
    fn pending_temp(&self, id: &str) -> PathBuf {
        self.root.join("pending").join(format!("{id}.tmp"))
    }
    fn sealed_temp(&self, id: &str) -> PathBuf {
        self.root.join("sealed").join(format!("{id}.tmp"))
    }
    fn sealed_request(&self, id: &str) -> PathBuf {
        self.root.join("sealed").join(format!("{id}.request.json"))
    }
    fn sealed_envelope(&self, id: &str) -> PathBuf {
        self.root.join("sealed").join(format!("{id}.envelope.json"))
    }
    fn consumed_envelope(&self, id: &str) -> PathBuf {
        self.root
            .join("consumed")
            .join(format!("{id}.envelope.json"))
    }
    fn receipt(&self, id: &str) -> PathBuf {
        self.root.join("receipts").join(format!("{id}.json"))
    }
}

fn ceil_secs(ms: u64) -> u64 {
    ms.saturating_add(999) / 1000
}

fn public_fingerprint(public: &[u8; 32]) -> String {
    use sha2::{Digest, Sha256};
    hex(&Sha256::digest(public))
}

fn parse_public(value: &str) -> Result<[u8; 32], String> {
    if value.len() != 64 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("recipient public key must be 32-byte hex".into());
    }
    let mut bytes = [0u8; 32];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&value[index * 2..index * 2 + 2], 16)
            .map_err(|_| "recipient public key is not valid hex")?;
    }
    Ok(bytes)
}

fn safe_id(value: &str) -> bool {
    value.len() == 32 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn private_directory(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .map_err(|error| format!("chmod {}: {error}", path.display()))?;
    }
    Ok(())
}

fn sync_dir(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        fs::File::open(path)
            .and_then(|file| file.sync_all())
            .map_err(|error| format!("sync {}: {error}", path.display()))?;
    }
    Ok(())
}

fn write_new(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path.parent().ok_or("missing handoff parent")?;
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .map_err(|error| format!("create {}: {error}", path.display()))?;
    if let Err(error) = file.write_all(bytes).and_then(|_| file.sync_all()) {
        let _ = fs::remove_file(path);
        return Err(format!("write {}: {error}", path.display()));
    }
    drop(file);
    private_directory(parent)?;
    Ok(())
}

#[cfg(test)]
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Fixed browser component. It contains no third-party scripts and never
/// interpolates a secret. Metadata placeholders are escaped here, so a caller
/// cannot inject markup through principal/audience.
pub fn render_ui(request: &HandoffRequest) -> String {
    let request_id = if safe_id(&request.request_id) {
        request.request_id.as_str()
    } else {
        "invalid"
    };
    include_str!("../ui/geode-handoff.html")
        .replace("__REQUEST_ID__", &escape_html(request_id))
        .replace("__PRINCIPAL__", &escape_html(&request.principal))
        .replace("__AUDIENCE__", &escape_html(&request.audience))
        .replace("__RECIPIENT__", &escape_html(&request.recipient))
        .replace(
            "__EXPIRES__",
            &escape_html(&request.expires_at_ms.to_string()),
        )
        .replace("__NONCE__", &escape_html(&request.nonce))
}

fn escape_html(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
        .replace('_', "&#95;")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};

    fn setup() -> (tempfile::TempDir, HandoffStore, RecipientKey) {
        let dir = tempfile::tempdir().unwrap();
        let store = HandoffStore::open(dir.path().join("handoff")).unwrap();
        let recipient = RecipientKey::from_bytes([7u8; 32]);
        (dir, store, recipient)
    }

    fn request(store: &HandoffStore, recipient: &RecipientKey) -> HandoffRequest {
        store
            .create(
                recipient.public_bytes(),
                "principal:avery",
                "theseusai_bot",
                60_000,
                now_ms(),
            )
            .unwrap()
    }

    #[test]
    fn synthetic_secret_is_recipient_bound_and_leaves_no_plaintext() {
        let (dir, store, recipient) = setup();
        let req = request(&store, &recipient);
        let secret = b"SYNTHETIC-GEODE-HANDOFF-1206";
        assert!(
            store
                .seal(
                    &req.request_id,
                    "principal:avery",
                    &req.nonce,
                    secret,
                    "telegram",
                    now_ms()
                )
                .is_ok()
        );
        for entry in walk(dir.path()) {
            let bytes = fs::read(&entry).unwrap();
            assert!(!bytes.windows(secret.len()).any(|window| window == secret));
        }
        let mut written = Vec::new();
        let receipt = store
            .redeem(&req.request_id, &recipient, now_ms(), |bytes| {
                written.extend_from_slice(bytes);
                Ok(())
            })
            .unwrap();
        assert_eq!(written, secret);
        assert_eq!(receipt.outcome, "redeemed");
        assert!(
            !serde_json::to_string(&receipt)
                .unwrap()
                .contains("SYNTHETIC")
        );
    }

    #[test]
    fn wrong_recipient_and_replay_are_denied() {
        let (_dir, store, recipient) = setup();
        let req = request(&store, &recipient);
        store
            .seal(
                &req.request_id,
                "principal:avery",
                &req.nonce,
                b"synthetic",
                "telegram",
                now_ms(),
            )
            .unwrap();
        assert!(
            store
                .redeem(
                    &req.request_id,
                    &RecipientKey::generate(),
                    now_ms(),
                    |_| Ok(())
                )
                .is_err()
        );
        store
            .redeem(&req.request_id, &recipient, now_ms(), |_| Ok(()))
            .unwrap();
        assert!(
            store
                .redeem(&req.request_id, &recipient, now_ms(), |_| Ok(()))
                .is_err()
        );
    }

    #[test]
    fn expiry_and_approval_mismatch_are_denied() {
        let (_dir, store, recipient) = setup();
        let req = store
            .create(
                recipient.public_bytes(),
                "principal:avery",
                "bot",
                1_000,
                now_ms(),
            )
            .unwrap();
        assert!(
            store
                .seal(
                    &req.request_id,
                    "principal:other",
                    &req.nonce,
                    b"synthetic",
                    "x",
                    now_ms()
                )
                .is_err()
        );
        assert!(
            store
                .seal(
                    &req.request_id,
                    "principal:avery",
                    &req.nonce,
                    b"synthetic",
                    "x",
                    req.expires_at_ms
                )
                .is_err()
        );
    }

    #[test]
    fn racing_redemptions_have_one_winner() {
        let (_dir, store, recipient) = setup();
        let req = request(&store, &recipient);
        store
            .seal(
                &req.request_id,
                "principal:avery",
                &req.nonce,
                b"synthetic",
                "telegram",
                now_ms(),
            )
            .unwrap();
        let store = Arc::new(store);
        let barrier = Arc::new(Barrier::new(2));
        let mut handles = Vec::new();
        for _ in 0..2 {
            let store = Arc::clone(&store);
            let recipient = RecipientKey::from_bytes([7u8; 32]);
            let barrier = Arc::clone(&barrier);
            let id = req.request_id.clone();
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                store.redeem(&id, &recipient, now_ms(), |_| Ok(())).is_ok()
            }));
        }
        let wins = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .filter(|won| *won)
            .count();
        assert_eq!(wins, 1);
    }

    #[test]
    fn failed_write_consumes_the_one_shot() {
        let (_dir, store, recipient) = setup();
        let req = request(&store, &recipient);
        store
            .seal(
                &req.request_id,
                "principal:avery",
                &req.nonce,
                b"synthetic",
                "telegram",
                now_ms(),
            )
            .unwrap();
        assert!(
            store
                .redeem(&req.request_id, &recipient, now_ms(), |_| Err(
                    "disk full".into()
                ))
                .is_err()
        );
        assert!(
            store
                .redeem(&req.request_id, &recipient, now_ms(), |_| Ok(()))
                .is_err()
        );
    }

    #[test]
    fn ui_is_fixed_and_third_party_free() {
        let (_dir, store, recipient) = setup();
        let req = request(&store, &recipient);
        let html = render_ui(&req);
        assert!(html.contains("id=\"secret\""));
        assert!(!html.contains("<script src=\"http"));
        assert!(!html.contains("https://"));
        assert!(!html.contains("__REQUEST_ID__"));
        assert!(!html.contains("__PRINCIPAL__"));
    }

    #[test]
    fn status_walks_pending_sealed_consumed_then_expired() {
        let (_dir, store, recipient) = setup();
        let req = request(&store, &recipient);
        assert_eq!(
            store.status(&req.request_id, now_ms()).unwrap().state,
            "pending"
        );
        store
            .seal(
                &req.request_id,
                "principal:avery",
                &req.nonce,
                b"synthetic",
                "telegram",
                now_ms(),
            )
            .unwrap();
        assert_eq!(
            store.status(&req.request_id, now_ms()).unwrap().state,
            "sealed"
        );
        store
            .redeem(&req.request_id, &recipient, now_ms(), |_| Ok(()))
            .unwrap();
        assert_eq!(
            store.status(&req.request_id, now_ms()).unwrap().state,
            "redeemed"
        );
        assert_eq!(
            store
                .status(&req.request_id, req.expires_at_ms)
                .unwrap()
                .state,
            "expired"
        );
    }

    #[test]
    fn prune_removes_expired_ciphertext() {
        let (_dir, store, recipient) = setup();
        let req = request(&store, &recipient);
        store
            .seal(
                &req.request_id,
                "principal:avery",
                &req.nonce,
                b"synthetic",
                "telegram",
                now_ms(),
            )
            .unwrap();
        assert!(store.prune(req.expires_at_ms + 1).unwrap() >= 1);
        assert!(
            store
                .status(&req.request_id, req.expires_at_ms + 1)
                .is_err()
        );
    }

    #[test]
    fn escaped_metadata_cannot_inject_markup() {
        let (_dir, store, recipient) = setup();
        let req = store
            .create(recipient.public_bytes(), "a\"<b>", "b<>&", 60_000, now_ms())
            .unwrap();
        let html = render_ui(&req);
        assert!(!html.contains("<b>"));
        assert!(html.contains("&lt;"));
    }

    fn walk(path: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for entry in fs::read_dir(path).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                out.extend(walk(&path));
            } else {
                out.push(path);
            }
        }
        out
    }
}
