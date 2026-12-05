//! Native `wasi:audio` playback provider.
//!
//! This crate is deliberately separate from `loam-media`'s portable codec
//! implementation. It is the desktop/native side of the audio provider: CPAL
//! owns the output device, Isochrone owns the media-plane sink, and the guest
//! sees only the draft `wasi:audio@0.1.0` PCM ABI.
//!
//! A headless or musl Loam build does not link this crate, so it does not pull
//! ALSA/CPAL into the core runtime. A desktop host composes this provider in
//! the same way it composes any other native capability.

pub mod audio;
