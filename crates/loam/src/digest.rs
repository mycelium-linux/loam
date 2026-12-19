//! `soil:digest` — host-computed content digests.
//!
//! The guest names the digest; it never implements a hash language builtin or
//! copies every byte through a guest loop. BLAKE3 is the canonical content id
//! (`blake3:<64 lowercase hex>`), the same identity `soil:vfs` publishes.
//! SHA-256 is kept for the existing Spore v0 package lock only.

use wasmtime::component::{HasSelf, Linker};

wasmtime::component::bindgen!({
    path: "../../wit/soil-digest.wit",
    world: "host",
});

pub use self::soil::digest::digest as api;

/// Canonical BLAKE3 content id over the UTF-8 bytes of `text`.
pub fn blake3_id(text: &str) -> String {
    format!("blake3:{}", blake3::hash(text.as_bytes()).to_hex())
}

/// Lowercase SHA-256 hex over the UTF-8 bytes of `text`.
pub fn sha256_hex(text: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

/// Standalone digest host for native adapters that need no VFS or store.
#[derive(Clone, Copy, Debug, Default)]
pub struct DigestHost;

impl api::Host for DigestHost {
    fn blake3(&mut self, text: String) -> String {
        blake3_id(&text)
    }

    fn sha256(&mut self, text: String) -> String {
        sha256_hex(&text)
    }
}

#[cfg(feature = "wasi")]
impl api::Host for crate::host::WasiHost {
    fn blake3(&mut self, text: String) -> String {
        blake3_id(&text)
    }

    fn sha256(&mut self, text: String) -> String {
        sha256_hex(&text)
    }
}

pub fn add_to_linker<T>(linker: &mut Linker<T>) -> anyhow::Result<()>
where
    T: api::Host + 'static,
{
    api::add_to_linker::<T, HasSelf<T>>(linker, |state| state)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standard_vectors_and_canonical_prefix() {
        assert_eq!(
            blake3_id(""),
            "blake3:af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262"
        );
        assert_eq!(
            blake3_id("abc"),
            "blake3:6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85"
        );
        assert_eq!(
            sha256_hex("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let mut host = DigestHost;
        assert_eq!(host.blake3("abc".into()), blake3_id("abc"));
        assert_eq!(host.sha256("abc".into()), sha256_hex("abc"));
    }
}
