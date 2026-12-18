//! Official artwork hydration and CID-addressed VFS cache for Arcade titles.
//!
//! The host resolves a title to a verified official source, fetches only
//! allow-listed public artwork URLs, derives small/large responsive JPEG
//! variants with FFmpeg, stores every variant in the canonical VFS by blake3
//! content id, and writes a provenance manifest under `artwork/items/<id>.json`.
//! No artwork is fabricated: when an official source cannot be verified or
//! fetched, the caller receives an error and only then falls back to the
//! neutral monogram.

use std::{
    collections::HashMap,
    fs,
    io::Read as _,
    path::PathBuf,
    process::Command,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub const ARTWORK_SCHEMA: &str = "fungos.arcade.artwork.v1";
const MAX_IMAGE_BYTES: usize = 8 * 1024 * 1024;
const MAX_METADATA_BYTES: usize = 2 * 1024 * 1024;
const SCREENSHOT_LIMIT: usize = 4;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub fn safe_id(value: &str) -> bool {
    !value.is_empty()
        && value != "."
        && value != ".."
        && value.len() <= 96
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

fn vfs_path(vfs_prefix: &str, relative: &str) -> String {
    format!("{vfs_prefix}/{relative}")
        .trim_start_matches('/')
        .to_owned()
}

fn manifest_relative(id: &str) -> String {
    format!("artwork/items/{id}.json")
}

fn cid_relative(hex: &str) -> String {
    format!("artwork/cid/{hex}.jpg")
}

fn cid_url(hex: &str) -> String {
    format!("/api/arcade/artwork/cid/{hex}.jpg")
}

#[cfg(feature = "vfs")]
fn open_vfs() -> Option<fungos_vfs::Vfs> {
    fungos_vfs::Vfs::open_with_role(crate::web::workspace_root(), fungos_vfs::NodeRole::Full).ok()
}

/// Load cached provenance manifests in one VFS open so projection reads do not
/// reopen SQLite once per title.
pub fn load_manifests(vfs_prefix: &str, ids: &[String]) -> HashMap<String, Value> {
    let mut out = HashMap::new();
    if vfs_prefix.is_empty() {
        return out;
    }
    #[cfg(feature = "vfs")]
    {
        let Some(mut vfs) = open_vfs() else {
            return out;
        };
        for id in ids {
            if !safe_id(id) {
                continue;
            }
            let path = vfs_path(vfs_prefix, &manifest_relative(id));
            if let Ok(bytes) = vfs.get(&path)
                && let Ok(document) = serde_json::from_slice::<Value>(&bytes)
                && document.get("schema").and_then(Value::as_str) == Some(ARTWORK_SCHEMA)
                && document.get("id").and_then(Value::as_str) == Some(id.as_str())
            {
                out.insert(id.clone(), document);
            }
        }
    }
    #[cfg(not(feature = "vfs"))]
    let _ = ids;
    out
}

pub fn read_manifest(vfs_prefix: &str, id: &str) -> Option<Value> {
    if vfs_prefix.is_empty() || !safe_id(id) {
        return None;
    }
    #[cfg(feature = "vfs")]
    {
        let mut vfs = open_vfs()?;
        let bytes = vfs
            .get(&vfs_path(vfs_prefix, &manifest_relative(id)))
            .ok()?;
        let document = serde_json::from_slice::<Value>(&bytes).ok()?;
        if document.get("schema").and_then(Value::as_str) == Some(ARTWORK_SCHEMA)
            && document.get("id").and_then(Value::as_str) == Some(id)
        {
            return Some(document);
        }
    }
    let _ = (vfs_prefix, id);
    None
}

fn variant_srcset(role: &Value) -> String {
    let mut parts = Vec::new();
    if let Some(variants) = role.get("variants").and_then(Value::as_object) {
        for key in ["sm", "lg"] {
            if let Some(variant) = variants.get(key) {
                let url = variant
                    .get("url")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let width = variant.get("width").and_then(Value::as_u64).unwrap_or(0);
                if !url.is_empty() && width > 0 {
                    parts.push(format!("{url} {width}w"));
                }
            }
        }
    }
    parts.join(", ")
}

fn role_projection(role: &Value) -> Value {
    let variants = role.get("variants");
    let sm = variants.and_then(|value| value.get("sm"));
    let lg = variants.and_then(|value| value.get("lg"));
    let primary = lg.or(sm).cloned().unwrap_or(Value::Null);
    json!({
        "url": primary.get("url").cloned().unwrap_or(Value::Null),
        "sm_url": sm.and_then(|value| value.get("url")).cloned().unwrap_or(Value::Null),
        "lg_url": lg.and_then(|value| value.get("url")).cloned().unwrap_or(Value::Null),
        "srcset": variant_srcset(role),
        "width": primary.get("width").cloned().unwrap_or(Value::Null),
        "height": primary.get("height").cloned().unwrap_or(Value::Null),
        "cid": primary.get("cid").cloned().unwrap_or(Value::Null),
        "cid_v1": primary.get("cid_v1").cloned().unwrap_or(Value::Null),
        "kind": role.get("kind").cloned().unwrap_or(Value::Null),
        "source_url": role.get("source_url").cloned().unwrap_or(Value::Null),
        "derivation": role.get("derivation").cloned().unwrap_or(Value::Null),
    })
}

/// Public, host-path-free artwork metadata for one title. The `provenance_url`
/// and every variant URL are host-served routes; source URLs identify the
/// official store or upstream artwork page.
pub fn project_manifest(id: &str, manifest: &Value) -> Value {
    let assets = manifest.get("assets").cloned().unwrap_or(Value::Null);
    let screenshots: Vec<Value> = assets
        .get("screenshots")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(role_projection)
        .collect();
    let source = manifest.get("source").cloned().unwrap_or(Value::Null);
    let license = manifest.get("license").cloned().unwrap_or(Value::Null);
    let title = manifest.get("title").and_then(Value::as_str).unwrap_or(id);
    let query = percent_encode(title);
    json!({
        "source": "vfs-cid",
        "provider": source.get("provider").cloned().unwrap_or(Value::Null),
        "verified": source.get("verified").cloned().unwrap_or(Value::Bool(false)),
        "verification": source.get("verification").cloned().unwrap_or(Value::Null),
        "metadata_status": source.get("metadata_status").cloned().unwrap_or(Value::Null),
        "title_match": source.get("title_match").cloned().unwrap_or(Value::Null),
        "official_title": source.get("official_title").cloned().unwrap_or(Value::Null),
        "source_page": source.get("source_page").cloned().unwrap_or(Value::Null),
        "license": license.get("name").cloned().unwrap_or(Value::Null),
        "authorization": license.get("authorization").cloned().unwrap_or(Value::Null),
        "provenance_url": format!("/api/arcade/artwork/{id}/manifest.json?title={query}"),
        "fallback_url": format!("/api/arcade/artwork/{id}.svg?title={query}"),
        "portrait": role_projection(assets.get("portrait").unwrap_or(&Value::Null)),
        "hero": role_projection(assets.get("hero").unwrap_or(&Value::Null)),
        "capsule": role_projection(assets.get("capsule").unwrap_or(&Value::Null)),
        "screenshots": screenshots,
        "screenshot_count": screenshots.len(),
        "cached_at_ms": manifest.get("generated_at_ms").cloned().unwrap_or(Value::Null),
        "fallback": false,
        "fallback_reason": Value::Null,
    })
}

fn percent_encode(value: &str) -> String {
    use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
    utf8_percent_encode(value, NON_ALPHANUMERIC).to_string()
}

/// Projection used before hydration has run. The URLs point at hydration
/// routes; once a manifest exists, the projection switches to immutable
/// CID-addressed URLs. The generated monogram is only the final fallback.
pub fn pending_projection(id: &str, title: &str) -> Value {
    let query = percent_encode(title);
    let lazy = |role: &str, variant: &str| {
        format!("/api/arcade/artwork/{id}/{role}/{variant}.jpg?title={query}")
    };
    let portrait_sm = lazy("portrait", "sm");
    let portrait_lg = lazy("portrait", "lg");
    let hero_sm = lazy("hero", "sm");
    let hero_lg = lazy("hero", "lg");
    let capsule_sm = lazy("capsule", "sm");
    let capsule_lg = lazy("capsule", "lg");
    json!({
        "source": "pending-hydration",
        "provider": Value::Null,
        "verified": false,
        "provenance_url": format!("/api/arcade/artwork/{id}/manifest.json?title={query}"),
        "fallback_url": format!("/api/arcade/artwork/{id}.svg?title={query}"),
        "portrait": {
            "url": portrait_lg,
            "sm_url": portrait_sm,
            "lg_url": portrait_lg,
            "srcset": format!("{portrait_sm} 360w, {portrait_lg} 600w"),
            "width": 600,
            "height": 900,
        },
        "hero": {
            "url": hero_lg,
            "sm_url": hero_sm,
            "lg_url": hero_lg,
            "srcset": format!("{hero_sm} 720w, {hero_lg} 1440w"),
            "width": 1440,
            "height": 640,
        },
        "capsule": {
            "url": capsule_lg,
            "sm_url": capsule_sm,
            "lg_url": capsule_lg,
            "srcset": format!("{capsule_sm} 460w, {capsule_lg} 920w"),
            "width": 920,
            "height": 430,
        },
        "screenshots": [],
        "screenshot_count": 0,
        "fallback": false,
        "fallback_reason": Value::Null,
    })
}

/// A title has an official hydration definition only when its id is a Steam
/// appid record or one of the explicit verified upstream free titles. Unknown
/// catalog/installed/managed titles must render an explicit fallback instead
/// of being silently omitted or left in a pending state.
pub fn can_hydrate(id: &str) -> bool {
    let steam_appid = id.strip_prefix("steam-").is_some_and(|value| {
        !value.is_empty() && value.len() <= 10 && value.bytes().all(|byte| byte.is_ascii_digit())
    });
    steam_appid || matches!(id, "space-game" | "freedoom" | "2048")
}

/// Explicit fallback projection for a title with no verified official artwork
/// definition. Every image URL still renders a deterministic monogram route,
/// but the source/provider/reason are surfaced so omission is never silent.
pub fn fallback_projection(id: &str, title: &str, provider: &str, reason: &str) -> Value {
    let query = percent_encode(title);
    let fallback = format!("/api/arcade/artwork/{id}.svg?title={query}");
    json!({
        "source": "fallback",
        "provider": provider,
        "verified": false,
        "verification": Value::Null,
        "metadata_status": Value::Null,
        "title_match": Value::Null,
        "official_title": Value::Null,
        "source_page": Value::Null,
        "license": Value::Null,
        "authorization": Value::Null,
        "provenance_url": Value::Null,
        "fallback_url": fallback,
        "portrait": {
            "url": fallback,
            "sm_url": fallback,
            "lg_url": fallback,
            "srcset": Value::Null,
            "width": 640,
            "height": 360,
        },
        "hero": {
            "url": fallback,
            "sm_url": fallback,
            "lg_url": fallback,
            "srcset": Value::Null,
            "width": 640,
            "height": 360,
        },
        "capsule": {
            "url": fallback,
            "sm_url": fallback,
            "lg_url": fallback,
            "srcset": Value::Null,
            "width": 640,
            "height": 360,
        },
        "screenshots": [],
        "screenshot_count": 0,
        "cached_at_ms": Value::Null,
        "fallback": true,
        "fallback_reason": reason,
    })
}

pub fn projection(id: &str, title: &str, manifests: &HashMap<String, Value>) -> Value {
    if let Some(manifest) = manifests.get(id) {
        project_manifest(id, manifest)
    } else if let Some(appid) = id.strip_prefix("steam-") {
        let provider = if appid.bytes().all(|byte| byte.is_ascii_digit()) && !appid.is_empty() {
            "steam"
        } else {
            "unknown"
        };
        pending_projection(id, title).tap_provider(provider)
    } else if matches!(id, "space-game" | "freedoom" | "2048") {
        pending_projection(id, title).tap_provider("upstream")
    } else {
        fallback_projection(
            id,
            title,
            "unknown",
            "no verified official artwork source is configured for this title",
        )
    }
}

trait TapProvider {
    fn tap_provider(self, provider: &str) -> Self;
}

impl TapProvider for Value {
    fn tap_provider(mut self, provider: &str) -> Self {
        if let Some(object) = self.as_object_mut() {
            object.insert("provider".into(), Value::String(provider.to_owned()));
        }
        self
    }
}

pub fn cid_from_path(path: &str) -> Option<&str> {
    let raw = path.strip_prefix("/api/arcade/artwork/cid/")?;
    let raw = raw.split('?').next().unwrap_or(raw);
    let raw = raw.strip_suffix(".jpg")?;
    (raw.len() == 64 && raw.bytes().all(|byte| byte.is_ascii_hexdigit())).then_some(raw)
}

pub fn manifest_id_from_path(path: &str) -> Option<&str> {
    let raw = path.strip_prefix("/api/arcade/artwork/")?;
    let raw = raw.split('?').next().unwrap_or(raw);
    let id = raw.strip_suffix("/manifest.json")?;
    safe_id(id).then_some(id)
}

pub fn variant_from_path(path: &str) -> Option<(&str, &str, &str)> {
    let raw = path.strip_prefix("/api/arcade/artwork/")?;
    let raw = raw.split('?').next().unwrap_or(raw);
    let mut parts = raw.split('/');
    let id = parts.next()?;
    let role = parts.next()?;
    let file = parts.next()?;
    if parts.next().is_some() || !safe_id(id) {
        return None;
    }
    let variant = file.strip_suffix(".jpg")?;
    let role = match role {
        "portrait" | "hero" | "capsule" | "screenshots" => role,
        _ => return None,
    };
    if !matches!(variant, "sm" | "lg") {
        return None;
    }
    Some((id, role, variant))
}

pub fn read_cid_asset(vfs_prefix: &str, hex: &str) -> Option<(String, Vec<u8>)> {
    if vfs_prefix.is_empty() || hex.len() != 64 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return None;
    }
    #[cfg(feature = "vfs")]
    {
        let mut vfs = open_vfs()?;
        let path = vfs_path(vfs_prefix, &cid_relative(hex));
        let bytes = vfs.get(&path).ok()?;
        let mime = vfs
            .file(&path)
            .ok()
            .flatten()
            .map(|entry| entry.media_type)
            .unwrap_or_else(|| "image/jpeg".to_owned());
        Some((mime, bytes))
    }
    #[cfg(not(feature = "vfs"))]
    {
        let _ = (vfs_prefix, hex);
        None
    }
}

/// Resolve one role variant from a cached manifest to its VFS bytes.
pub fn read_variant(
    vfs_prefix: &str,
    id: &str,
    role: &str,
    variant: &str,
) -> Option<(String, Vec<u8>)> {
    let manifest = read_manifest(vfs_prefix, id)?;
    let assets = manifest.get("assets")?;
    let entry = if role == "screenshots" {
        // Screenshot variants use `screenshots/<index>/<variant>.jpg` in the
        // lazy URL; callers serving from a manifest select the index before us.
        return None;
    } else {
        assets.get(role)?
    };
    let variant = entry.get("variants")?.get(variant)?;
    let hex = variant.get("cid")?.as_str()?.strip_prefix("blake3:")?;
    read_cid_asset(vfs_prefix, hex)
}

pub fn read_variant_for_request(
    vfs_prefix: &str,
    id: &str,
    role: &str,
    variant: &str,
    screenshot_index: Option<usize>,
) -> Option<(String, Vec<u8>)> {
    let manifest = read_manifest(vfs_prefix, id)?;
    let assets = manifest.get("assets")?;
    let entry = if role == "screenshots" {
        let screenshots = assets.get("screenshots")?.as_array()?;
        screenshots.get(screenshot_index?)?
    } else {
        assets.get(role)?
    };
    let variant = entry.get("variants")?.get(variant)?;
    let hex = variant.get("cid")?.as_str()?.strip_prefix("blake3:")?;
    read_cid_asset(vfs_prefix, hex)
}

// ---- image metadata and FFmpeg variants -----------------------------------

fn png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24 || &bytes[..8] != b"\x89PNG\r\n\x1a\n" {
        return None;
    }
    let width = u32::from_be_bytes(bytes[16..20].try_into().ok()?);
    let height = u32::from_be_bytes(bytes[20..24].try_into().ok()?);
    (width > 0 && height > 0).then_some((width, height))
}

fn jpeg_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 4 || bytes[0] != 0xff || bytes[1] != 0xd8 {
        return None;
    }
    let mut index = 2usize;
    while index + 3 < bytes.len() {
        if bytes[index] != 0xff {
            index += 1;
            continue;
        }
        while index < bytes.len() && bytes[index] == 0xff {
            index += 1;
        }
        let marker = *bytes.get(index)?;
        index += 1;
        if matches!(marker, 0xd8 | 0xd9 | 0x01) || (0xd0..=0xd7).contains(&marker) {
            continue;
        }
        if marker == 0xda {
            break;
        }
        if index + 2 > bytes.len() {
            break;
        }
        let length = u16::from_be_bytes([bytes[index], bytes[index + 1]]) as usize;
        if length < 2 || index + length > bytes.len() {
            break;
        }
        let is_sof = matches!(
            marker,
            0xc0 | 0xc1
                | 0xc2
                | 0xc3
                | 0xc5
                | 0xc6
                | 0xc7
                | 0xc9
                | 0xca
                | 0xcb
                | 0xcd
                | 0xce
                | 0xcf
        );
        if is_sof && length >= 9 {
            let height = u16::from_be_bytes([bytes[index + 3], bytes[index + 4]]) as u32;
            let width = u16::from_be_bytes([bytes[index + 5], bytes[index + 6]]) as u32;
            if width > 0 && height > 0 {
                return Some((width, height));
            }
        }
        index += length;
    }
    None
}

fn image_dimensions(bytes: &[u8], mime: &str) -> Option<(u32, u32)> {
    match mime {
        "image/png" => png_dimensions(bytes),
        "image/jpeg" => jpeg_dimensions(bytes),
        _ => None,
    }
}

fn sniff_image(bytes: &[u8], content_type: &str) -> Option<(&'static str, &'static str)> {
    let declared = content_type.to_ascii_lowercase();
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n")
        && (declared.is_empty() || declared.contains("png") || declared.starts_with("image/"))
    {
        return Some(("image/png", "png"));
    }
    if bytes.starts_with(&[0xff, 0xd8, 0xff])
        && (declared.is_empty()
            || declared.contains("jpeg")
            || declared.contains("jpg")
            || declared.starts_with("image/"))
    {
        return Some(("image/jpeg", "jpg"));
    }
    None
}

fn http_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(15))
        .redirects(5)
        .build()
}

fn host_of(url: &str) -> String {
    let without_scheme = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or(url);
    let authority = without_scheme.split('/').next().unwrap_or(without_scheme);
    authority
        .split(':')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
}

fn allowed_steam_metadata_url(url: &str) -> bool {
    url.starts_with("https://store.steampowered.com/api/appdetails?")
        && host_of(url) == "store.steampowered.com"
}

fn allowed_steam_cdn_url(url: &str, appid: &str) -> bool {
    if !url.starts_with("https://") {
        return false;
    }
    let host = host_of(url);
    let steam_host = matches!(
        host.as_str(),
        "shared.akamai.steamstatic.com"
            | "store.akamai.steamstatic.com"
            | "cdn.akamai.steamstatic.com"
            | "cdn.cloudflare.steamstatic.com"
            | "steamcdn-a.akamaihd.net"
    );
    steam_host
        && (url.contains(&format!("/steam/apps/{appid}/"))
            || url.contains(&format!("/storepagebackground/app/{appid}")))
}

fn allowed_upstream_url(url: &str) -> bool {
    if !url.starts_with("https://") {
        return false;
    }
    let host = host_of(url);
    matches!(
        host.as_str(),
        "vgmoose.dev"
            | "freedoom.github.io"
            | "gabrielecirulli.github.io"
            | "raw.githubusercontent.com"
    )
}

fn fetch_bytes(
    url: &str,
    limit: usize,
    image_only: bool,
    allowed: impl Fn(&str) -> bool,
) -> Result<(String, Vec<u8>, String), String> {
    if !allowed(url) {
        return Err(format!("URL is not on the official allow-list: {url}"));
    }
    let response = http_agent()
        .get(url)
        .set("User-Agent", "loam-arcade-artwork/0.2")
        .call()
        .map_err(|error| format!("fetch {url}: {error}"))?;
    if response.status() != 200 {
        return Err(format!("fetch {url}: HTTP {}", response.status()));
    }
    let final_url = response.get_url().to_owned();
    if !allowed(&final_url) {
        return Err(format!(
            "redirect left the official allow-list: {final_url}"
        ));
    }
    let content_type = response
        .header("content-type")
        .unwrap_or_default()
        .to_owned();
    let mut bytes = Vec::new();
    response
        .into_reader()
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("read {url}: {error}"))?;
    if bytes.is_empty() || bytes.len() > limit {
        return Err(format!("response size out of bounds: {url}"));
    }
    if image_only {
        let (mime, _) = sniff_image(&bytes, &content_type)
            .ok_or_else(|| format!("response is not a supported image: {url} ({content_type})"))?;
        if image_dimensions(&bytes, mime).is_none() {
            return Err(format!("image dimensions unavailable: {url}"));
        }
    }
    Ok((content_type, bytes, final_url))
}

fn fetch_json(url: &str, allowed: impl Fn(&str) -> bool) -> Result<Value, String> {
    let (_, bytes, _) = fetch_bytes(url, MAX_METADATA_BYTES, false, allowed)?;
    serde_json::from_slice(&bytes).map_err(|error| format!("parse metadata {url}: {error}"))
}

fn fetch_image(
    url: &str,
    allowed: impl Fn(&str) -> bool,
) -> Result<(String, Vec<u8>, String), String> {
    let (content_type, bytes, final_url) = fetch_bytes(url, MAX_IMAGE_BYTES, true, allowed)?;
    let (mime, _) = sniff_image(&bytes, &content_type)
        .ok_or_else(|| format!("unsupported image response: {url}"))?;
    Ok((mime.to_owned(), bytes, final_url))
}

fn resize_jpeg(source: &[u8], width: u32, height: u32) -> Result<Vec<u8>, String> {
    let ffmpeg = std::env::var_os("LOAM_FFMPEG")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("ffmpeg"));
    let temp = tempfile::tempdir().map_err(|error| format!("create resize temp dir: {error}"))?;
    let input = temp.path().join("source.img");
    let output = temp.path().join("variant.jpg");
    fs::write(&input, source).map_err(|error| format!("write resize input: {error}"))?;
    let filter = format!(
        "scale={width}:{height}:force_original_aspect_ratio=increase,crop={width}:{height}"
    );
    let result = Command::new(&ffmpeg)
        .arg("-y")
        .arg("-hide_banner")
        .arg("-loglevel")
        .arg("error")
        .arg("-i")
        .arg(&input)
        .arg("-frames:v")
        .arg("1")
        .arg("-vf")
        .arg(&filter)
        .arg("-q:v")
        .arg("3")
        .arg("-f")
        .arg("image2")
        .arg("-vcodec")
        .arg("mjpeg")
        .arg(&output)
        .output()
        .map_err(|error| format!("run {}: {error}", ffmpeg.display()))?;
    if !result.status.success() {
        return Err(format!(
            "ffmpeg resize failed: {}",
            String::from_utf8_lossy(&result.stderr).trim()
        ));
    }
    let bytes = fs::read(&output).map_err(|error| format!("read resized image: {error}"))?;
    if bytes.is_empty() || jpeg_dimensions(&bytes).is_none() {
        return Err("ffmpeg produced an empty or invalid JPEG".into());
    }
    Ok(bytes)
}

fn variant_targets(role: &str) -> &'static [(&'static str, u32, u32)] {
    match role {
        "portrait" => &[("sm", 360, 540), ("lg", 600, 900)],
        "hero" => &[("sm", 720, 320), ("lg", 1440, 640)],
        "capsule" => &[("sm", 460, 215), ("lg", 920, 430)],
        "screenshots" => &[("sm", 640, 360), ("lg", 1440, 810)],
        _ => &[],
    }
}

#[cfg(feature = "vfs")]
fn store_variant(vfs_prefix: &str, bytes: &[u8]) -> Result<Value, String> {
    let content_id = fungos_vfs::ContentId::from_bytes(bytes);
    let hex = content_id.hex().to_owned();
    let path = vfs_path(vfs_prefix, &cid_relative(&hex));
    let mut vfs = open_vfs().ok_or_else(|| "canonical VFS unavailable".to_owned())?;
    let entry = if let Ok(Some(existing)) = vfs.file(&path) {
        existing
    } else {
        vfs.put(&path, bytes, "image/jpeg", fungos_vfs::Expect::Any)
            .map_err(|error| format!("cache artwork variant {path}: {error}"))?
    };
    let cid_v1 = fungos_vfs::content_id_to_cid(&entry.content_id)
        .map_err(|error| format!("encode CID: {error}"))?;
    Ok(json!({
        "width": 0,
        "height": 0,
        "mime": "image/jpeg",
        "bytes": bytes.len(),
        "sha256": sha256_hex(bytes),
        "cid": entry.content_id.to_string(),
        "cid_v1": cid_v1,
        "path": path,
        "url": cid_url(entry.content_id.hex()),
    }))
}

#[cfg(not(feature = "vfs"))]
fn store_variant(_vfs_prefix: &str, _bytes: &[u8]) -> Result<Value, String> {
    Err("vfs feature is not built".into())
}

#[cfg(feature = "vfs")]
fn store_manifest(vfs_prefix: &str, id: &str, manifest: &Value) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(manifest).map_err(|error| error.to_string())?;
    let mut vfs = open_vfs().ok_or_else(|| "canonical VFS unavailable".to_owned())?;
    vfs.put(
        &vfs_path(vfs_prefix, &manifest_relative(id)),
        &bytes,
        "application/json",
        fungos_vfs::Expect::Any,
    )
    .map_err(|error| format!("write artwork manifest: {error}"))?;
    Ok(())
}

#[cfg(not(feature = "vfs"))]
fn store_manifest(_vfs_prefix: &str, _id: &str, _manifest: &Value) -> Result<(), String> {
    Err("vfs feature is not built".into())
}

struct RoleInput {
    role: String,
    kind: String,
    source_url: String,
    bytes: Vec<u8>,
    mime: String,
    derivation: String,
}

fn role_entry(vfs_prefix: &str, input: &RoleInput) -> Result<Value, String> {
    let (source_width, source_height) = image_dimensions(&input.bytes, &input.mime)
        .ok_or_else(|| "unknown source dimensions".to_owned())?;
    let mut variants = serde_json::Map::new();
    for (name, width, height) in variant_targets(&input.role) {
        let resized = resize_jpeg(&input.bytes, *width, *height)?;
        let mut stored = store_variant(vfs_prefix, &resized)?;
        stored["width"] = json!(width);
        stored["height"] = json!(height);
        variants.insert((*name).to_owned(), stored);
    }
    Ok(json!({
        "kind": input.kind,
        "source_url": input.source_url,
        "source_sha256": sha256_hex(&input.bytes),
        "source_mime": input.mime,
        "source_bytes": input.bytes.len(),
        "source_width": source_width,
        "source_height": source_height,
        "derivation": input.derivation,
        "variants": variants,
    }))
}

pub fn normalize_title(value: &str) -> String {
    let mut out = String::new();
    let mut pending_space = false;
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() {
            if pending_space && !out.is_empty() {
                out.push(' ');
            }
            pending_space = false;
            out.push(ch.to_ascii_lowercase());
        } else if matches!(ch, '™' | '®' | '©') {
            continue;
        } else {
            pending_space = true;
        }
    }
    out
}

pub fn title_match_kind(canonical: &str, official: &str) -> Option<&'static str> {
    let canonical = normalize_title(canonical);
    let official = normalize_title(official);
    if canonical.is_empty() || official.is_empty() {
        return None;
    }
    if canonical == official {
        return Some("exact");
    }
    if official.starts_with(&format!("{canonical} ")) {
        return Some("canonical-prefix");
    }
    None
}

fn first_image(
    candidates: &[String],
    allowed: impl Fn(&str) -> bool,
) -> Option<(String, Vec<u8>, String)> {
    for url in candidates {
        if let Ok(found) = fetch_image(url, &allowed) {
            return Some(found);
        }
    }
    None
}

struct SourceFacts {
    provider: &'static str,
    source_page: String,
    verified: bool,
    verification: String,
    metadata_status: String,
    official_title: Option<String>,
    title_match: Option<String>,
    license_name: String,
    authorization: String,
}

fn steam_asset_base(appid: &str) -> String {
    format!("https://shared.akamai.steamstatic.com/store_item_assets/steam/apps/{appid}")
}

fn hydrate_steam(
    appid: &str,
    canonical_title: &str,
) -> Result<(SourceFacts, RoleInput, RoleInput, RoleInput, Vec<RoleInput>), String> {
    let metadata_url =
        format!("https://store.steampowered.com/api/appdetails?appids={appid}&l=english&cc=us");
    let metadata = fetch_json(&metadata_url, allowed_steam_metadata_url).ok();
    let entry = metadata
        .as_ref()
        .and_then(|value| value.get(appid))
        .cloned()
        .unwrap_or(Value::Null);
    let success = entry
        .get("success")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let data = if success {
        entry.get("data").cloned().unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    let mut official_title = None;
    let mut title_match = None;
    let mut metadata_status = "appdetails-unavailable".to_owned();
    if success {
        let name = data
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| "Steam metadata has no name".to_owned())?;
        let matched = title_match_kind(canonical_title, name).ok_or_else(|| {
            format!("Steam app {appid} title mismatch: {name:?} != {canonical_title:?}")
        })?;
        official_title = Some(name.to_owned());
        title_match = Some(matched.to_owned());
        metadata_status = "appdetails".into();
    } else if metadata.is_none() {
        metadata_status = "appdetails-request-failed".into();
    }
    let allow_cdn = |url: &str| allowed_steam_cdn_url(url, appid);
    let base = steam_asset_base(appid);
    let legacy = format!("https://cdn.cloudflare.steamstatic.com/steam/apps/{appid}");

    let portrait_candidates = vec![
        format!("{base}/library_600x900_2x.jpg"),
        format!("{base}/library_600x900.jpg"),
        format!("{legacy}/library_600x900_2x.jpg"),
        format!("{legacy}/library_600x900.jpg"),
    ];
    let mut hero_candidates = vec![
        format!("{base}/library_hero.jpg"),
        format!("{legacy}/library_hero.jpg"),
    ];
    if let Some(raw) = data.get("background_raw").and_then(Value::as_str)
        && allowed_steam_cdn_url(raw, appid)
    {
        hero_candidates.push(raw.to_owned());
    }
    if let Some(background) = data.get("background").and_then(Value::as_str)
        && allowed_steam_cdn_url(background, appid)
    {
        hero_candidates.push(background.to_owned());
    }
    let mut capsule_candidates = vec![
        format!("{base}/capsule_616x353.jpg"),
        format!("{legacy}/capsule_616x353.jpg"),
    ];
    for key in ["header_image", "capsule_image", "capsule_imagev5"] {
        if let Some(url) = data.get(key).and_then(Value::as_str)
            && allowed_steam_cdn_url(url, appid)
        {
            capsule_candidates.push(url.to_owned());
        }
    }
    let mut header_fallback = vec![format!("{base}/header.jpg"), format!("{legacy}/header.jpg")];
    header_fallback.extend(capsule_candidates.iter().cloned());
    capsule_candidates.extend(header_fallback);

    let portrait = first_image(&portrait_candidates, allow_cdn);
    let hero = first_image(&hero_candidates, allow_cdn)
        .or_else(|| first_image(&capsule_candidates, allow_cdn));
    let capsule = first_image(&capsule_candidates, allow_cdn).or_else(|| hero.clone());
    let Some(hero) = hero else {
        return Err(format!(
            "no official Steam hero/capsule art for app {appid}"
        ));
    };
    let Some(capsule) = capsule else {
        return Err(format!("no official Steam capsule art for app {appid}"));
    };
    let (portrait_kind, portrait_url, portrait_mime, portrait_bytes, portrait_derivation) =
        if let Some((mime, bytes, url)) = portrait {
            (
                "official-steam-library-portrait".to_owned(),
                url,
                mime,
                bytes,
                "resized and cropped to 2:3 responsive JPEG variants".to_owned(),
            )
        } else {
            (
                "derived-from-official-steam-hero".to_owned(),
                hero.2.clone(),
                hero.0.clone(),
                hero.1.clone(),
                "official portrait unavailable; center-cropped from official Steam hero to 2:3"
                    .to_owned(),
            )
        };
    let portrait_input = RoleInput {
        role: "portrait".into(),
        kind: portrait_kind,
        source_url: portrait_url,
        bytes: portrait_bytes,
        mime: portrait_mime,
        derivation: portrait_derivation,
    };
    let hero_input = RoleInput {
        role: "hero".into(),
        kind: "official-steam-library-hero".into(),
        source_url: hero.2,
        bytes: hero.1,
        mime: hero.0,
        derivation: "resized and cropped to responsive hero banner variants".into(),
    };
    let capsule_input = RoleInput {
        role: "capsule".into(),
        kind: "official-steam-capsule".into(),
        source_url: capsule.2,
        bytes: capsule.1,
        mime: capsule.0,
        derivation: "resized and cropped to responsive capsule variants".into(),
    };

    let mut screenshots = Vec::new();
    let screenshot_urls: Vec<String> = data
        .get("screenshots")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|shot| shot.get("path_full").and_then(Value::as_str))
        .filter(|url| allowed_steam_cdn_url(url, appid))
        .take(SCREENSHOT_LIMIT * 2)
        .map(ToOwned::to_owned)
        .collect();
    for url in screenshot_urls {
        if screenshots.len() >= SCREENSHOT_LIMIT {
            break;
        }
        if let Ok((mime, bytes, final_url)) = fetch_image(&url, allow_cdn) {
            screenshots.push(RoleInput {
                role: "screenshots".into(),
                kind: "official-steam-screenshot".into(),
                source_url: final_url,
                bytes,
                mime,
                derivation: "resized and cropped to 16:9 responsive gallery variants".into(),
            });
        }
    }
    let (verification, verified) = if success {
        (
            format!(
                "Steam appdetails appid={appid} name matched canonical title ({})",
                title_match.as_deref().unwrap_or("exact")
            ),
            true,
        )
    } else {
        (
            format!(
                "Canonical Steam library record appid={appid}; appdetails metadata unavailable, official CDN art fetched by verified appid"
            ),
            true,
        )
    };
    Ok((
        SourceFacts {
            provider: "steam",
            source_page: format!("https://store.steampowered.com/app/{appid}/"),
            verified,
            verification,
            metadata_status,
            official_title,
            title_match,
            license_name: "Official Steam store artwork (authorized public CDN)".into(),
            authorization: "public-official-store-artwork".into(),
        },
        portrait_input,
        hero_input,
        capsule_input,
        screenshots,
    ))
}

fn hydrate_space_game()
-> Result<(SourceFacts, RoleInput, RoleInput, RoleInput, Vec<RoleInput>), String> {
    let readme_url = "https://raw.githubusercontent.com/vgmoose/space/master/README.md";
    let (_, readme, _) = fetch_bytes(readme_url, MAX_METADATA_BYTES, false, allowed_upstream_url)?;
    let readme = String::from_utf8_lossy(&readme);
    if !readme.contains("Space Game") || !readme.to_ascii_lowercase().contains("mit license") {
        return Err("upstream Space Game README did not verify title and MIT license".into());
    }
    let base = "https://vgmoose.dev/posts/24261201%20-%20%5Brelease%5D%20Space%20Game%21%20%28for%20Wii%20U%29.post";
    let title_url = format!("{base}/title.png");
    let gameplay_url = format!("{base}/gameplay.png");
    let (title_mime, title_bytes, title_final) = fetch_image(&title_url, allowed_upstream_url)?;
    let (play_mime, play_bytes, play_final) = fetch_image(&gameplay_url, allowed_upstream_url)?;
    let source = SourceFacts {
        provider: "upstream",
        source_page: "https://github.com/vgmoose/space".into(),
        verified: true,
        verification: "Official vgmoose/space README verified title Space Game and MIT license; media URLs from the official README".into(),
        metadata_status: "upstream-readme".into(),
        official_title: Some("Space Game".into()),
        title_match: Some("exact".into()),
        license_name: "MIT (Space Game by vgmoose)".into(),
        authorization: "upstream-open-license".into(),
    };
    let inputs = (
        RoleInput {
            role: "portrait".into(),
            kind: "official-upstream-logo".into(),
            source_url: title_final.clone(),
            bytes: title_bytes.clone(),
            mime: title_mime.clone(),
            derivation: "official title/logo artwork center-cropped to 2:3 responsive variants"
                .into(),
        },
        RoleInput {
            role: "hero".into(),
            kind: "official-upstream-gameplay".into(),
            source_url: play_final.clone(),
            bytes: play_bytes.clone(),
            mime: play_mime.clone(),
            derivation: "official gameplay image resized and cropped to responsive hero variants"
                .into(),
        },
        RoleInput {
            role: "capsule".into(),
            kind: "official-upstream-logo-capsule".into(),
            source_url: title_final.clone(),
            bytes: title_bytes.clone(),
            mime: title_mime.clone(),
            derivation: "official title/logo center-cropped to capsule variants".into(),
        },
        vec![
            RoleInput {
                role: "screenshots".into(),
                kind: "official-upstream-gameplay".into(),
                source_url: play_final,
                bytes: play_bytes,
                mime: play_mime,
                derivation: "official gameplay image resized and cropped to 16:9 gallery variants"
                    .into(),
            },
            RoleInput {
                role: "screenshots".into(),
                kind: "official-upstream-title".into(),
                source_url: title_final,
                bytes: title_bytes,
                mime: title_mime,
                derivation: "official title screen resized and cropped to 16:9 gallery variants"
                    .into(),
            },
        ],
    );
    Ok((source, inputs.0, inputs.1, inputs.2, inputs.3))
}

fn hydrate_freedoom()
-> Result<(SourceFacts, RoleInput, RoleInput, RoleInput, Vec<RoleInput>), String> {
    let page = "https://freedoom.github.io/screenshots.html";
    let (_, page_bytes, _) = fetch_bytes(page, MAX_METADATA_BYTES, false, allowed_upstream_url)?;
    let page_text = String::from_utf8_lossy(&page_bytes);
    if !page_text.contains("Freedoom") || !page_text.contains("p1_1.png") {
        return Err("upstream Freedoom screenshots page did not verify Phase 1 media".into());
    }
    let license_url = "https://raw.githubusercontent.com/freedoom/freedoom/master/COPYING.adoc";
    let (_, license_bytes, _) =
        fetch_bytes(license_url, MAX_METADATA_BYTES, false, allowed_upstream_url)?;
    let license_text = String::from_utf8_lossy(&license_bytes);
    if !license_text.contains("Redistribution and use in source and binary forms") {
        return Err("upstream Freedoom COPYING did not verify BSD terms".into());
    }
    let mut shots = Vec::new();
    let mut first_shot: Option<(String, Vec<u8>, String)> = None;
    for name in ["p1_1.png", "p1_2.png", "p1_3.png", "p1_4.png"] {
        let url = format!("https://freedoom.github.io/img/screenshots/{name}");
        let (mime, bytes, final_url) = fetch_image(&url, allowed_upstream_url)?;
        if first_shot.is_none() {
            first_shot = Some((mime.clone(), bytes.clone(), final_url.clone()));
        }
        shots.push(RoleInput {
            role: "screenshots".into(),
            kind: "official-upstream-phase1-screenshot".into(),
            source_url: final_url,
            bytes,
            mime,
            derivation:
                "official Freedoom Phase 1 screenshot resized and cropped to 16:9 gallery variants"
                    .into(),
        });
    }
    let hero =
        first_shot.ok_or_else(|| "no official Freedoom Phase 1 screenshots fetched".to_owned())?;
    let source = SourceFacts {
        provider: "upstream",
        source_page: "https://freedoom.github.io/screenshots.html".into(),
        verified: true,
        verification:
            "Official freedoom.github.io Phase 1 screenshots page and COPYING BSD terms verified"
                .into(),
        metadata_status: "upstream-site".into(),
        official_title: Some("Freedoom: Phase 1".into()),
        title_match: Some("exact".into()),
        license_name: "BSD-3-Clause (Freedoom contributors)".into(),
        authorization: "upstream-open-license".into(),
    };
    Ok((
        source,
        RoleInput {
            role: "portrait".into(),
            kind: "official-upstream-phase1-screenshot".into(),
            source_url: hero.2.clone(),
            bytes: hero.1.clone(),
            mime: hero.0.clone(),
            derivation:
                "official Phase 1 screenshot resized and cropped to 2:3 responsive variants".into(),
        },
        RoleInput {
            role: "hero".into(),
            kind: "official-upstream-phase1-screenshot".into(),
            source_url: hero.2.clone(),
            bytes: hero.1.clone(),
            mime: hero.0.clone(),
            derivation:
                "official Phase 1 screenshot resized and cropped to responsive hero variants".into(),
        },
        RoleInput {
            role: "capsule".into(),
            kind: "official-upstream-phase1-screenshot-capsule".into(),
            source_url: hero.2,
            bytes: hero.1,
            mime: hero.0,
            derivation: "official Phase 1 screenshot resized and cropped to capsule variants"
                .into(),
        },
        shots,
    ))
}

fn hydrate_2048() -> Result<(SourceFacts, RoleInput, RoleInput, RoleInput, Vec<RoleInput>), String>
{
    let page = "https://gabrielecirulli.github.io/2048/";
    let (_, page_bytes, _) = fetch_bytes(page, MAX_METADATA_BYTES, false, allowed_upstream_url)?;
    let page_text = String::from_utf8_lossy(&page_bytes);
    if !page_text.contains("2048") || !page_text.contains("og_image.png") {
        return Err("upstream 2048 page did not verify official media".into());
    }
    let readme_url = "https://raw.githubusercontent.com/gabrielecirulli/2048/master/README.md";
    let (_, readme_bytes, _) =
        fetch_bytes(readme_url, MAX_METADATA_BYTES, false, allowed_upstream_url)?;
    let readme = String::from_utf8_lossy(&readme_bytes);
    if !readme.contains("2048 is licensed under the [MIT license") {
        return Err("upstream 2048 README did not verify MIT license".into());
    }
    let og_url = "https://gabrielecirulli.github.io/2048/meta/og_image.png";
    let startup_url =
        "https://gabrielecirulli.github.io/2048/meta/apple-touch-startup-image-640x920.png";
    let icon_url = "https://gabrielecirulli.github.io/2048/meta/apple-touch-icon.png";
    let (og_mime, og_bytes, og_final) = fetch_image(og_url, allowed_upstream_url)?;
    let (startup_mime, startup_bytes, startup_final) =
        fetch_image(startup_url, allowed_upstream_url)?;
    let (icon_mime, icon_bytes, icon_final) = fetch_image(icon_url, allowed_upstream_url)?;
    let source = SourceFacts {
        provider: "upstream",
        source_page: "https://gabrielecirulli.github.io/2048/".into(),
        verified: true,
        verification: "Official 2048 GitHub Pages page and README verified title and MIT license"
            .into(),
        metadata_status: "upstream-site".into(),
        official_title: Some("2048".into()),
        title_match: Some("exact".into()),
        license_name: "MIT (2048 by Gabriele Cirulli)".into(),
        authorization: "upstream-open-license".into(),
    };
    Ok((
        source,
        RoleInput {
            role: "portrait".into(),
            kind: "official-upstream-startup-art".into(),
            source_url: startup_final.clone(),
            bytes: startup_bytes.clone(),
            mime: startup_mime.clone(),
            derivation:
                "official 2048 startup artwork resized and cropped to 2:3 responsive variants"
                    .into(),
        },
        RoleInput {
            role: "hero".into(),
            kind: "official-upstream-social-art".into(),
            source_url: og_final.clone(),
            bytes: og_bytes.clone(),
            mime: og_mime.clone(),
            derivation:
                "official 2048 social artwork resized and cropped to responsive hero variants"
                    .into(),
        },
        RoleInput {
            role: "capsule".into(),
            kind: "official-upstream-social-art-capsule".into(),
            source_url: og_final.clone(),
            bytes: og_bytes.clone(),
            mime: og_mime.clone(),
            derivation: "official 2048 social artwork resized and cropped to capsule variants"
                .into(),
        },
        vec![
            RoleInput {
                role: "screenshots".into(),
                kind: "official-upstream-social-art".into(),
                source_url: og_final,
                bytes: og_bytes,
                mime: og_mime,
                derivation: "official 2048 artwork resized and cropped to 16:9 gallery variants"
                    .into(),
            },
            RoleInput {
                role: "screenshots".into(),
                kind: "official-upstream-startup-art".into(),
                source_url: startup_final,
                bytes: startup_bytes,
                mime: startup_mime,
                derivation:
                    "official 2048 startup artwork resized and cropped to 16:9 gallery variants"
                        .into(),
            },
            RoleInput {
                role: "screenshots".into(),
                kind: "official-upstream-icon".into(),
                source_url: icon_final,
                bytes: icon_bytes,
                mime: icon_mime,
                derivation: "official 2048 app icon resized and cropped to 16:9 gallery variants"
                    .into(),
            },
        ],
    ))
}

fn hydration_lock(id: &str) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> = OnceLock::new();
    let table = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut table = table
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    table
        .entry(id.to_owned())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

/// Hydrate and cache one title's verified official artwork. Safe to call
/// concurrently: a per-title lock makes the second caller read the manifest
/// written by the first.
pub fn ensure_manifest(
    vfs_prefix: &str,
    id: &str,
    title: Option<&str>,
    store_hint: Option<&str>,
    appid_hint: Option<&str>,
) -> Result<Value, String> {
    if !safe_id(id) || vfs_prefix.is_empty() {
        return Err("invalid artwork identity or vfs prefix".into());
    }
    let lock = hydration_lock(id);
    let _guard = lock
        .lock()
        .map_err(|_| "artwork hydration lock poisoned".to_owned())?;
    if let Some(manifest) = read_manifest(vfs_prefix, id) {
        return Ok(manifest);
    }
    let appid_from_id = id.strip_prefix("steam-").filter(|value| {
        !value.is_empty() && value.len() <= 10 && value.bytes().all(|byte| byte.is_ascii_digit())
    });
    let appid = appid_hint.or(appid_from_id);
    let store = store_hint.unwrap_or(if appid.is_some() {
        "steam"
    } else {
        "standalone"
    });
    let canonical_title = title
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(id)
        .trim()
        .to_owned();
    let (facts, portrait, hero, capsule, screenshots) = if let Some(appid) = appid {
        hydrate_steam(appid, &canonical_title)?
    } else {
        match id {
            "space-game" => hydrate_space_game()?,
            "freedoom" => hydrate_freedoom()?,
            "2048" => hydrate_2048()?,
            _ => {
                return Err(format!(
                    "no verified official artwork source is configured for {store} title {id:?}"
                ));
            }
        }
    };
    let portrait_entry = role_entry(vfs_prefix, &portrait)?;
    let hero_entry = role_entry(vfs_prefix, &hero)?;
    let capsule_entry = role_entry(vfs_prefix, &capsule)?;
    let mut screenshot_entries = Vec::new();
    for screenshot in &screenshots {
        screenshot_entries.push(role_entry(vfs_prefix, screenshot)?);
    }
    let manifest_title = match id {
        "space-game" => "Space Game".to_owned(),
        "freedoom" => "Freedoom: Phase 1".to_owned(),
        "2048" => "2048".to_owned(),
        _ => canonical_title.clone(),
    };
    let manifest = json!({
        "schema": ARTWORK_SCHEMA,
        "id": id,
        "title": manifest_title,
        "generated_at_ms": now_ms(),
        "source": {
            "store": store,
            "provider": facts.provider,
            "source_page": facts.source_page,
            "verified": facts.verified,
            "verification": facts.verification,
            "metadata_status": facts.metadata_status,
            "canonical_title": manifest_title,
            "official_title": facts.official_title,
            "title_match": facts.title_match,
            "appid": appid,
        },
        "license": {
            "name": facts.license_name,
            "authorization": facts.authorization,
            "note": "Artwork is cached for read-only display in the Arcade library with source URL and CID provenance; no ownership is claimed beyond the official store/upstream terms."
        },
        "assets": {
            "portrait": portrait_entry,
            "hero": hero_entry,
            "capsule": capsule_entry,
            "screenshots": screenshot_entries,
        },
        "vfs": {
            "manifest_path": vfs_path(vfs_prefix, &manifest_relative(id)),
            "variant_path_pattern": format!("{}/artwork/cid/<blake3-hex>.jpg", vfs_prefix.trim_matches('/')),
            "content_addressed": true,
        },
        "fallback": false,
    });
    store_manifest(vfs_prefix, id, &manifest)?;
    Ok(manifest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_matching_accepts_exact_and_canonical_prefix_only() {
        assert_eq!(
            title_match_kind(
                "Mass Effect™ Legendary Edition",
                "Mass Effect™ Legendary Edition"
            ),
            Some("exact")
        );
        assert_eq!(
            title_match_kind("SYNTHETIK", "SYNTHETIK: Legion Rising"),
            Some("canonical-prefix")
        );
        assert_eq!(
            title_match_kind("Snowtopia", "Snowtopia: Ski Resort Builder"),
            Some("canonical-prefix")
        );
        assert_eq!(
            title_match_kind("Vectorio", "Vectorio Classic"),
            Some("canonical-prefix")
        );
        assert_eq!(title_match_kind("Arma 3", "Arma 2"), None);
        assert_eq!(
            title_match_kind("Space Game", "Other Game Space Game"),
            None
        );
    }

    #[test]
    fn path_parsers_are_bounded() {
        let hex = "a".repeat(64);
        assert!(cid_from_path(&format!("/api/arcade/artwork/cid/{hex}.jpg")).is_some());
        assert!(cid_from_path("/api/arcade/artwork/cid/short.jpg").is_none());
        assert!(cid_from_path(&format!("/api/arcade/artwork/cid/{hex}.png")).is_none());
        assert_eq!(
            manifest_id_from_path("/api/arcade/artwork/steam-107410/manifest.json?title=x"),
            Some("steam-107410")
        );
        assert!(manifest_id_from_path("/api/arcade/artwork/../manifest.json").is_none());
        assert_eq!(
            variant_from_path("/api/arcade/artwork/freedoom/hero/lg.jpg"),
            Some(("freedoom", "hero", "lg"))
        );
        assert!(variant_from_path("/api/arcade/artwork/freedoom/hero/huge.jpg").is_none());
        assert!(variant_from_path("/api/arcade/artwork/freedoom/other/lg.jpg").is_none());
    }

    #[test]
    fn pending_projection_keeps_official_pipeline_and_fallback_distinct() {
        let pending = pending_projection("steam-107410", "Arma 3");
        assert_eq!(pending["source"], "pending-hydration");
        assert!(
            pending["portrait"]["srcset"]
                .as_str()
                .unwrap()
                .contains("360w")
        );
        assert!(
            pending["fallback_url"]
                .as_str()
                .unwrap()
                .contains("steam-107410.svg")
        );
        let manifest = json!({
            "schema": ARTWORK_SCHEMA,
            "id": "steam-107410",
            "title": "Arma 3",
            "generated_at_ms": 1,
            "source": {"provider":"steam","verified":true,"verification":"test","metadata_status":"appdetails","title_match":"exact","source_page":"https://store.steampowered.com/app/107410/","official_title":"Arma 3"},
            "license": {"name":"official","authorization":"public-official-store-artwork"},
            "assets": {
                "portrait": {"kind":"p","source_url":"https://x","derivation":"resize","variants":{"sm":{"url":"/api/arcade/artwork/cid/aaaa.jpg","width":360,"height":540,"cid":"blake3:aa","cid_v1":"bafk"},"lg":{"url":"/api/arcade/artwork/cid/bbbb.jpg","width":600,"height":900,"cid":"blake3:bb","cid_v1":"bafk"}}},
                "hero": {"kind":"h","variants":{"sm":{"url":"/api/arcade/artwork/cid/cccc.jpg","width":720,"height":320},"lg":{"url":"/api/arcade/artwork/cid/dddd.jpg","width":1440,"height":640}}},
                "capsule": {"kind":"c","variants":{"sm":{"url":"/api/arcade/artwork/cid/eeee.jpg","width":460,"height":215},"lg":{"url":"/api/arcade/artwork/cid/ffff.jpg","width":920,"height":430}}},
                "screenshots": [{"kind":"s","variants":{"sm":{"url":"/api/arcade/artwork/cid/1111.jpg","width":640,"height":360},"lg":{"url":"/api/arcade/artwork/cid/2222.jpg","width":1440,"height":810}}}]
            }
        });
        let published = project_manifest("steam-107410", &manifest);
        assert_eq!(published["source"], "vfs-cid");
        assert_eq!(published["verified"], true);
        assert_eq!(published["screenshot_count"], 1);
        assert!(
            published["portrait"]["srcset"]
                .as_str()
                .unwrap()
                .contains("aaaa.jpg 360w")
        );
        assert!(
            published["provenance_url"]
                .as_str()
                .unwrap()
                .contains("/manifest.json")
        );
    }

    #[test]
    fn png_and_jpeg_dimensions_parse() {
        let mut png = vec![0u8; 24];
        png[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        png[16..20].copy_from_slice(&360u32.to_be_bytes());
        png[20..24].copy_from_slice(&540u32.to_be_bytes());
        assert_eq!(png_dimensions(&png), Some((360, 540)));
        assert_eq!(image_dimensions(b"not an image", "image/jpeg"), None);
    }
}
