//! JNI bridge: run the Soil Canvas guest and hand RGBA frames to the Canvas
//! Android view. Platform pixels stay in the host; the guest only calls the
//! granted `soil:canvas` surface.
//!
//! All native calls for one session are expected from the same Java executor
//! thread. The Java view enforces that so the wasmtime store is never used
//! concurrently.

use std::panic::{AssertUnwindSafe, catch_unwind};

use anyhow::{Context, Result};
use jni::JNIEnv;
use jni::objects::{JClass, JIntArray};
use jni::sys::{jboolean, jint, jintArray, jlong};
use soil_runtime::{
    DEFAULT_FUEL, GuestScene, Key,
    canvas::{CANVAS_GUEST, OwnerSurface, SurfaceSize},
    surface::SurfaceScene,
};

const INNER_WIDTH: u32 = 480;
const INNER_HEIGHT: u32 = 640;

enum Guest {
    Canvas(GuestScene),
    Surface(SurfaceScene),
}

struct Session {
    guest: Guest,
    width: u32,
    height: u32,
    generation: u64,
}

fn key_from_java(value: jint) -> Option<Key> {
    Some(match value {
        1 => Key::Up,
        2 => Key::Down,
        3 => Key::Left,
        4 => Key::Right,
        5 => Key::Select,
        6 => Key::Back,
        7 => Key::Home,
        _ => return None,
    })
}

fn create_session(width: jint, height: jint) -> Result<Box<Session>> {
    let (width, height, size) = if (1..=160).contains(&width) && (1..=160).contains(&height) {
        (128, 128, SurfaceSize::Outer)
    } else {
        (INNER_WIDTH, INNER_HEIGHT, SurfaceSize::Inner)
    };
    let surface = OwnerSurface::with_size(size).context("create Canvas owner surface")?;
    let guest = GuestScene::with_canvas(CANVAS_GUEST, DEFAULT_FUEL, Some(Box::new(surface)))
        .context("instantiate Soil Canvas guest")?;
    Ok(Box::new(Session {
        guest: Guest::Canvas(guest),
        width,
        height,
        generation: 0,
    }))
}

/// Activate a dynamic Spore image from an app-private file. The module is the
/// guest's own `soil:surface` producer; the host still owns extent, generation
/// and the normalized key queue.
fn create_surface(width: jint, height: jint, path: &str) -> Result<Box<Session>> {
    let width = u32::try_from(width).context("surface width must be positive")?;
    let height = u32::try_from(height).context("surface height must be positive")?;
    let path = std::path::Path::new(path);
    if !path.is_absolute() {
        anyhow::bail!("surface image path must be absolute");
    }
    let bytes =
        std::fs::read(path).with_context(|| format!("read surface image {}", path.display()))?;
    let surface = SurfaceScene::new(&bytes, width, height, 1.0)
        .with_context(|| format!("activate surface image {}", path.display()))?;
    Ok(Box::new(Session {
        guest: Guest::Surface(surface),
        width,
        height,
        generation: 0,
    }))
}

fn throw(env: &mut JNIEnv<'_>, message: impl Into<String>) {
    let _ = env.throw_new("java/lang/IllegalStateException", message.into());
}

/// Java: `SoilSurface.nativeCreate(width, height) -> long handle`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_fpl_canvas_SoilSurface_nativeCreate(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    width: jint,
    height: jint,
) -> jlong {
    match catch_unwind(AssertUnwindSafe(|| create_session(width, height))) {
        Ok(Ok(session)) => Box::into_raw(session) as jlong,
        Ok(Err(error)) => {
            throw(&mut env, format!("Soil Canvas init failed: {error:#}"));
            0
        }
        Err(_) => {
            throw(&mut env, "Soil Canvas init panicked");
            0
        }
    }
}

/// Java: `SoilSurface.nativeCreateSurface(width, height, imagePath) -> long handle`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_fpl_canvas_SoilSurface_nativeCreateSurface(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    width: jint,
    height: jint,
    path: jni::objects::JString<'_>,
) -> jlong {
    let result = (|| -> Result<Box<Session>> {
        let path: String = env
            .get_string(&path)
            .map_err(|error| anyhow::anyhow!("surface image path: {error}"))?
            .into();
        create_surface(width, height, &path)
    })();
    match catch_unwind(AssertUnwindSafe(|| result)) {
        Ok(Ok(session)) => Box::into_raw(session) as jlong,
        Ok(Err(error)) => {
            throw(&mut env, format!("Soil surface init failed: {error:#}"));
            0
        }
        Err(_) => {
            throw(&mut env, "Soil surface init panicked");
            0
        }
    }
}

/// Java: `SoilSurface.nativePresent(handle) -> int[] ARGB`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_fpl_canvas_SoilSurface_nativePresent(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
) -> jintArray {
    if handle == 0 {
        return std::ptr::null_mut();
    }
    // SAFETY: Java owns the handle and serializes calls onto one executor.
    let session = unsafe { &mut *(handle as *mut Session) };
    let (width, height, pixels) = match &mut session.guest {
        Guest::Canvas(guest) => {
            let rendered = catch_unwind(AssertUnwindSafe(|| guest.render_canvas()));
            let frame = match rendered {
                Ok(Ok(frame)) => frame,
                Ok(Err(error)) => {
                    throw(&mut env, format!("Soil Canvas present failed: {error:#}"));
                    return std::ptr::null_mut();
                }
                Err(_) => {
                    throw(&mut env, "Soil Canvas present panicked");
                    return std::ptr::null_mut();
                }
            };
            session.generation = session.generation.saturating_add(1);
            (frame.width, frame.height, frame.pixels)
        }
        Guest::Surface(surface) => {
            let rendered = catch_unwind(AssertUnwindSafe(|| surface.present()));
            let frame = match rendered {
                Ok(Ok(frame)) => frame,
                Ok(Err(error)) => {
                    throw(&mut env, format!("Soil surface present failed: {error:#}"));
                    return std::ptr::null_mut();
                }
                Err(_) => {
                    throw(&mut env, "Soil surface present panicked");
                    return std::ptr::null_mut();
                }
            };
            session.generation = frame.generation;
            (frame.width, frame.height, frame.pixels)
        }
    };
    if width != session.width
        || height != session.height
        || pixels.len() != (width as usize * height as usize * 4)
    {
        throw(&mut env, "Soil Canvas returned an invalid owner frame");
        return std::ptr::null_mut();
    }
    let mut argb = Vec::with_capacity(width as usize * height as usize);
    for pixel in pixels.as_chunks::<4>().0 {
        let value = (u32::from(pixel[3]) << 24)
            | (u32::from(pixel[0]) << 16)
            | (u32::from(pixel[1]) << 8)
            | u32::from(pixel[2]);
        argb.push(value as jint);
    }
    let array: JIntArray<'_> = match env.new_int_array(argb.len() as i32) {
        Ok(array) => array,
        Err(error) => {
            throw(&mut env, format!("Soil Canvas alloc failed: {error}"));
            return std::ptr::null_mut();
        }
    };
    if let Err(error) = env.set_int_array_region(&array, 0, &argb) {
        throw(&mut env, format!("Soil Canvas copy failed: {error}"));
        return std::ptr::null_mut();
    }
    array.into_raw()
}

/// Java: `SoilSurface.nativeInput(handle, key)`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_fpl_canvas_SoilSurface_nativeInput(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    key: jint,
) {
    if handle == 0 {
        return;
    }
    let Some(key) = key_from_java(key) else {
        return;
    };
    // SAFETY: same contract as nativePresent.
    let session = unsafe { &mut *(handle as *mut Session) };
    let generation = session.generation;
    let result = match &mut session.guest {
        Guest::Canvas(guest) => guest.key(key),
        Guest::Surface(surface) => surface.input(generation, key).map(|_| ()),
    };
    if let Err(error) = result {
        throw(&mut env, format!("Soil Canvas input failed: {error:#}"));
    }
}

/// Java: `SoilSurface.nativeInputGeneration(handle, key, generation) -> boolean`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_fpl_canvas_SoilSurface_nativeInputGeneration(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    key: jint,
    generation: jlong,
) -> jboolean {
    if handle == 0 {
        return 0;
    }
    let Some(key) = key_from_java(key) else {
        return 0;
    };
    let generation = generation.max(0) as u64;
    // SAFETY: same contract as nativePresent.
    let session = unsafe { &mut *(handle as *mut Session) };
    let result = match &mut session.guest {
        Guest::Canvas(guest) => {
            if generation != session.generation {
                Err(anyhow::anyhow!("stale surface generation"))
            } else {
                guest.key(key)
            }
        }
        Guest::Surface(surface) => surface.input(generation, key).map(|_| ()),
    };
    match result {
        Ok(()) => 1,
        Err(error) => {
            throw(&mut env, format!("Soil Canvas input failed: {error:#}"));
            0
        }
    }
}

/// Java: `SoilSurface.nativeGeneration(handle) -> long`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_fpl_canvas_SoilSurface_nativeGeneration(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
) -> jlong {
    if handle == 0 {
        return 0;
    }
    // SAFETY: same contract as nativePresent.
    let session = unsafe { &*(handle as *const Session) };
    let generation = match &session.guest {
        Guest::Canvas(_) => session.generation,
        Guest::Surface(surface) => surface.generation(),
    };
    generation as jlong
}

/// Java: `SoilSurface.nativeDebug(handle) -> JSON`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_fpl_canvas_SoilSurface_nativeDebug(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
) -> jni::sys::jstring {
    if handle == 0 {
        return std::ptr::null_mut();
    }
    // SAFETY: same contract as nativePresent.
    let session = unsafe { &mut *(handle as *mut Session) };
    let value = match &mut session.guest {
        Guest::Canvas(_) => format!(
            "{{\"kind\":\"canvas\",\"generation\":{},\"pending_input\":0}}",
            session.generation
        ),
        Guest::Surface(surface) => format!(
            "{{\"kind\":\"surface\",{}}}",
            surface
                .debug_json()
                .trim_start_matches('{')
                .trim_end_matches('}')
        ),
    };
    string(&mut env, value)
}

fn string(env: &mut JNIEnv<'_>, value: String) -> jni::sys::jstring {
    match env.new_string(value) {
        Ok(value) => value.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

/// Java: `SoilSurface.nativeDestroy(handle)`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_fpl_canvas_SoilSurface_nativeDestroy(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
) {
    if handle == 0 {
        return;
    }
    // SAFETY: Java calls this exactly once, from the serialized executor.
    drop(unsafe { Box::from_raw(handle as *mut Session) });
}

/// Java: `SoilSurface.nativeFrameSize() -> int[] {width, height}`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_fpl_canvas_SoilSurface_nativeFrameSize(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
) -> jintArray {
    let values = [INNER_WIDTH as jint, INNER_HEIGHT as jint];
    match env.new_int_array(values.len() as i32) {
        Ok(array) => {
            if env.set_int_array_region(&array, 0, &values).is_err() {
                return std::ptr::null_mut();
            }
            array.into_raw()
        }
        Err(_) => std::ptr::null_mut(),
    }
}
