//! Host-owned state for the generic live-image dispatch seam.
//!
//! A component may import `loam:image/handler` when it wants its exported
//! implementation to be selectable at a safe point. The state lives in the
//! image instance's `WasiHost`, not in a second service or evaluator. Updating
//! it changes the next call in the same store; it does not replace compiled
//! code and it cannot widen the component's grants.

use std::sync::{Arc, Mutex};

use wasmtime::component::{HasSelf, Linker};

use crate::host::WasiHost;

wasmtime::component::bindgen!({
    path: "../../wit/loam-image.wit",
    world: "handler-host",
});

pub use self::loam::image::handler;

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct ImageHandlerState {
    /// `None` means the component's built-in implementation is active.
    pub override_value: Option<u32>,
    pub calls: u64,
    pub last_patch_actor: Option<String>,
}

impl ImageHandlerState {
    pub fn cleared(&self) -> bool {
        self.override_value.is_none()
    }
}

/// A per-image handler handle. Every store built for one image shares it.
pub type ImageHandler = Arc<Mutex<ImageHandlerState>>;

pub fn add_to_linker<T>(linker: &mut Linker<T>) -> anyhow::Result<()>
where
    T: handler::Host + 'static,
{
    handler::add_to_linker::<T, HasSelf<T>>(linker, |state| state)?;
    Ok(())
}

impl handler::Host for WasiHost {
    fn override_(&mut self) -> i32 {
        let Some(handler) = self.image_handler.as_ref() else {
            return -1;
        };
        let Ok(state) = handler.lock() else {
            return -1;
        };
        if state.override_value.is_some() {
            1
        } else {
            -1
        }
    }

    fn value(&mut self) -> u32 {
        let Some(handler) = self.image_handler.as_ref() else {
            return 0;
        };
        let Ok(mut state) = handler.lock() else {
            return 0;
        };
        state.calls = state.calls.saturating_add(1);
        state.override_value.unwrap_or(0)
    }

    fn calls(&mut self) -> u64 {
        let Some(handler) = self.image_handler.as_ref() else {
            return 0;
        };
        let Ok(state) = handler.lock() else {
            return 0;
        };
        state.calls
    }
}
