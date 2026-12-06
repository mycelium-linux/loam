//! Portable native media primitives: Opus codec state and WAV framing.
//!
//! `loam-media` deliberately has no CPAL or output-device dependency. The
//! `wasi:audio` playback provider lives in `loam-audio`; the core/headless
//! runtime can link the codec without linking ALSA.

pub mod codec;
