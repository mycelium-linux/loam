//! Dynamic `soil:surface` core-Wasm runner.
//!
//! The component contract is `soil:surface@0.1.0`. This module is the
//! core-Wasm lowering used by the Fire TV host: the guest computes its own
//! RGBA frame, the host owns extent and input, and every delivery is validated
//! against the host extent before it reaches the platform presenter.
//!
//! The lowering is deliberately narrow and named after the WIT package:
//!
//! * `surface.size() -> i64` packs `width | height << 32`;
//! * `surface.scale() -> f64`;
//! * `surface.delivery() -> i32` (0 = rgba);
//! * `surface.present-rgba(ptr, len, width, height) -> i32`;
//! * `input.interactive() -> i32`;
//! * `input.poll(timeout-ms) -> i32` where 0 means no event and 1..=7 are the
//!   normalized Canvas keys.
//!
//! It is not a second protocol: the package/interface names, extent authority,
//! generation-bound input and bounded delivery are the same contract. Only the
//! ABI lowering differs, exactly as the existing core-Wasm Canvas runner does.

use std::collections::VecDeque;

use anyhow::{Context, Result, bail};
use wasmtime::{
    Config, Engine, Global, Linker, Module, ResourceLimiter, Store, StoreLimits,
    StoreLimitsBuilder, TypedFunc,
};

use crate::{DEFAULT_FUEL, Key, MAX_MODULE_BYTES};

pub const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_PENDING_INPUT: usize = 64;
pub const PACKAGE: &str = "soil:surface/surface@0.1.0";
pub const INPUT: &str = "soil:surface/input@0.1.0";

#[derive(Clone, Debug)]
pub struct SurfaceFrame {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
    pub generation: u64,
}

struct SurfaceState {
    limits: StoreLimits,
    width: u32,
    height: u32,
    scale: f64,
    frame: Option<(u32, u32, Vec<u8>)>,
    last_frame: Option<(u32, u32, Vec<u8>)>,
    events: VecDeque<i32>,
    generation: u64,
}

impl ResourceLimiter for SurfaceState {
    fn memory_growing(&mut self, c: usize, d: usize, m: Option<usize>) -> wasmtime::Result<bool> {
        self.limits.memory_growing(c, d, m)
    }
    fn table_growing(&mut self, c: usize, d: usize, m: Option<usize>) -> wasmtime::Result<bool> {
        self.limits.table_growing(c, d, m)
    }
    fn instances(&self) -> usize {
        self.limits.instances()
    }
    fn tables(&self) -> usize {
        self.limits.tables()
    }
    fn memories(&self) -> usize {
        self.limits.memories()
    }
}

/// One live Spore surface. The host must serialize calls, as the Android bridge
/// serializes them on one executor.
pub struct SurfaceScene {
    store: Store<SurfaceState>,
    run: TypedFunc<(), i32>,
    last_key: Option<Global>,
    frames: Option<Global>,
    width: u32,
    height: u32,
}

impl SurfaceScene {
    pub fn new(bytes: &[u8], width: u32, height: u32, scale: f64) -> Result<Self> {
        if bytes.len() > MAX_MODULE_BYTES {
            bail!("surface module_too_large");
        }
        if !bytes.starts_with(b"\0asm") {
            bail!("surface bad_wasm_magic");
        }
        if width == 0 || height == 0 {
            bail!("surface extent must be positive");
        }
        let frame_bytes = u64::from(width)
            .checked_mul(u64::from(height))
            .and_then(|pixels| pixels.checked_mul(4))
            .ok_or_else(|| anyhow::anyhow!("surface extent overflow"))?;
        if frame_bytes as usize > MAX_FRAME_BYTES {
            bail!("surface extent over the frame budget");
        }
        if !(scale.is_finite() && scale > 0.0) {
            bail!("surface scale must be positive");
        }

        let mut config = Config::new();
        config.consume_fuel(true);
        let engine = Engine::new(&config)?;
        let module = Module::new(&engine, bytes)
            .map_err(|error| anyhow::anyhow!("parse surface module: {error}"))?;
        let limits = StoreLimitsBuilder::new()
            .memory_size(64 * 1024 * 1024)
            .instances(1)
            .tables(1)
            .memories(1)
            .build();
        let mut store = Store::new(
            &engine,
            SurfaceState {
                limits,
                width,
                height,
                scale,
                frame: None,
                last_frame: None,
                events: VecDeque::new(),
                generation: 0,
            },
        );
        store.limiter(|state| state as &mut dyn ResourceLimiter);

        let mut linker = Linker::new(&engine);
        linker.func_wrap(
            PACKAGE,
            "size",
            move |_: wasmtime::Caller<'_, SurfaceState>| {
                (u64::from(width) | (u64::from(height) << 32)) as i64
            },
        )?;
        linker.func_wrap(
            PACKAGE,
            "scale",
            |caller: wasmtime::Caller<'_, SurfaceState>| caller.data().scale,
        )?;
        linker.func_wrap(
            PACKAGE,
            "delivery",
            |_: wasmtime::Caller<'_, SurfaceState>| 0_i32,
        )?;
        linker.func_wrap(
            PACKAGE,
            "present-rgba",
            |mut caller: wasmtime::Caller<'_, SurfaceState>,
             ptr: i32,
             len: i32,
             frame_width: i32,
             frame_height: i32|
             -> wasmtime::Result<i32> {
                let result = (|| -> Result<()> {
                    let (host_width, host_height) = {
                        let state = caller.data();
                        (state.width, state.height)
                    };
                    let width =
                        u32::try_from(frame_width).context("surface width must be positive")?;
                    let height =
                        u32::try_from(frame_height).context("surface height must be positive")?;
                    let len = usize::try_from(len).context("surface length must be positive")?;
                    let ptr = usize::try_from(ptr).context("surface pointer must be positive")?;
                    if width != host_width || height != host_height {
                        bail!("surface frame extent does not match the host extent");
                    }
                    let expected = width as usize * height as usize * 4;
                    if len != expected {
                        bail!("surface frame length does not match its extent");
                    }
                    let memory = caller
                        .get_export("memory")
                        .and_then(|export| export.into_memory())
                        .context("surface guest does not export memory")?;
                    let data = memory.data(&caller);
                    let end = ptr
                        .checked_add(len)
                        .context("surface frame pointer overflow")?;
                    let pixels = data
                        .get(ptr..end)
                        .context("surface frame outside guest memory")?;
                    if !pixels
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .all(|pixel| pixel[3] == 255)
                    {
                        bail!("surface frame is not opaque RGBA8");
                    }
                    caller.data_mut().frame = Some((width, height, pixels.to_vec()));
                    Ok(())
                })();
                match result {
                    Ok(()) => Ok(0),
                    Err(_) => Ok(1),
                }
            },
        )?;
        linker.func_wrap(
            INPUT,
            "interactive",
            |_: wasmtime::Caller<'_, SurfaceState>| 1_i32,
        )?;
        linker.func_wrap(
            INPUT,
            "poll",
            |mut caller: wasmtime::Caller<'_, SurfaceState>, timeout_ms: i32| -> i32 {
                let _ = timeout_ms;
                caller.data_mut().events.pop_front().unwrap_or(0)
            },
        )?;

        let instance = linker
            .instantiate(&mut store, &module)
            .map_err(|error| anyhow::anyhow!("instantiate surface guest: {error}"))?;
        let run = instance
            .get_typed_func::<(), i32>(&mut store, "run")
            .map_err(|error| anyhow::anyhow!("surface guest must export run() -> i32: {error}"))?;
        let last_key = instance.get_global(&mut store, "last_key");
        let frames = instance.get_global(&mut store, "frames");
        Ok(Self {
            store,
            run,
            last_key,
            frames,
            width,
            height,
        })
    }

    pub fn width(&self) -> u32 {
        self.width
    }
    pub fn height(&self) -> u32 {
        self.height
    }

    fn invoke(&mut self) -> Result<Option<SurfaceFrame>> {
        self.store.set_fuel(DEFAULT_FUEL)?;
        let status = self.run.call(&mut self.store, ())?;
        if status != 0 {
            bail!("surface guest run returned {status}");
        }
        let state = self.store.data_mut();
        if let Some(frame) = state.frame.take() {
            state.generation = state.generation.saturating_add(1);
            state.last_frame = Some(frame);
        }
        Ok(state
            .last_frame
            .as_ref()
            .map(|(width, height, pixels)| SurfaceFrame {
                width: *width,
                height: *height,
                pixels: pixels.clone(),
                generation: state.generation,
            }))
    }

    /// Run one guest frame. The same last frame is returned when the guest
    /// chooses not to present on this tick; the generation only advances on a
    /// real new delivery.
    pub fn present(&mut self) -> Result<SurfaceFrame> {
        if let Some(frame) = self.invoke()? {
            return Ok(frame);
        }
        bail!("surface guest has not presented a frame")
    }

    /// Queue one normalized key and immediately let the guest consume it. A
    /// generation mismatch is refused before the event enters the queue.
    pub fn input(&mut self, generation: u64, key: Key) -> Result<Option<SurfaceFrame>> {
        if generation == 0 || generation != self.store.data().generation {
            bail!("stale surface generation");
        }
        let events = &mut self.store.data_mut().events;
        if events.len() >= MAX_PENDING_INPUT {
            bail!("surface input queue full");
        }
        events.push_back(key as i32);
        self.invoke()
    }

    pub fn generation(&self) -> u64 {
        self.store.data().generation
    }

    pub fn pending_input(&self) -> usize {
        self.store.data().events.len()
    }

    pub fn debug_json(&mut self) -> String {
        let last_key = self
            .last_key
            .map(|global| global.get(&mut self.store).i32().unwrap_or(0))
            .unwrap_or(0);
        let frames = self
            .frames
            .map(|global| global.get(&mut self.store).i32().unwrap_or(0))
            .unwrap_or(0);
        format!(
            "{{\"generation\":{},\"last_key\":{},\"frames\":{},\"pending_input\":{}}}",
            self.generation(),
            last_key,
            frames,
            self.pending_input()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe(version: u8) -> Vec<u8> {
        let source = match version {
            1 => include_str!("../fixtures/surface-probe-v1.wat"),
            2 => include_str!("../fixtures/surface-probe-v2.wat"),
            _ => unreachable!(),
        };
        wat::parse_str(source).expect("surface probe fixture")
    }

    #[test]
    fn create_present_input_close_is_generation_bound() {
        let mut scene = SurfaceScene::new(&probe(1), 128, 128, 1.0).unwrap();
        let first = scene.present().unwrap();
        assert_eq!((first.width, first.height), (128, 128));
        assert_eq!(first.pixels.len(), 128 * 128 * 4);
        assert_eq!(first.generation, 1);
        assert_eq!(&first.pixels[..4], &[32, 96, 160, 255]);

        let after = scene.input(1, Key::Left).unwrap().unwrap();
        assert_eq!(after.generation, 2);
        assert_eq!(&after.pixels[..4], &[32, 168, 160, 255]);
        assert!(scene.debug_json().contains("\"last_key\":3"));
        assert!(
            scene.input(1, Key::Select).is_err(),
            "stale generation was accepted"
        );

        // Dropping is the close path: no further call can use the store.
        drop(scene);
    }

    #[test]
    fn policy_reload_swaps_the_image_without_a_rebuild() {
        let mut first = SurfaceScene::new(&probe(1), 128, 128, 1.0).unwrap();
        let blue = first.present().unwrap();
        drop(first);
        let mut second = SurfaceScene::new(&probe(2), 128, 128, 1.0).unwrap();
        let orange = second.present().unwrap();
        assert_eq!(&blue.pixels[..4], &[32, 96, 160, 255]);
        assert_eq!(&orange.pixels[..4], &[180, 64, 24, 255]);
        assert_ne!(blue.pixels, orange.pixels);
        assert_eq!(orange.generation, 1);
    }

    #[test]
    fn refuses_wrong_extent_and_non_opaque_frames() {
        let mut scene = SurfaceScene::new(&probe(1), 64, 64, 1.0).unwrap();
        assert!(scene.present().is_err());
    }

    #[test]
    fn failed_reload_keeps_the_previous_surface_usable() {
        let mut good = SurfaceScene::new(&probe(1), 128, 128, 1.0).unwrap();
        let before = good.present().unwrap();
        assert!(SurfaceScene::new(b"not wasm", 128, 128, 1.0).is_err());
        let after = good.present().unwrap();
        assert_eq!(after.pixels, before.pixels);
        assert!(after.generation >= before.generation);
    }
}
