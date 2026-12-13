//! Native live-media sessions behind the `soil:live-media` plugin adapter.
//!
//! The adapter is a wasm Spore. This crate is the trusted native sidecar: it
//! owns the bounded session state machine, the NVENC-backed media process, the
//! Mycelium anycast lease, and the optional TCP control listener. The adapter
//! never sees a child process, a pipeline string, a lease file, or a socket.

pub mod control;
pub mod discovery;
pub mod manager;
pub mod media;
pub mod protocol;

pub use manager::{LiveMedia, ManagerConfig};
pub use protocol::{Attachment, Discovery, ErrorCode, LiveMediaError, SessionView, StartRequest};
