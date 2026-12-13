//! Bounded NVENC adapter and the direct MPEG-TS media plane.
//!
//! The sidecar builds a compiled argument vector. No request field becomes a
//! GStreamer element name, property name, shell fragment, or environment
//! assignment. The direct path is a same-site UDP MPEG-TS stream described by
//! the existing `unibus-media` `media.video_stream.v1` contract.

use std::{
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
};

use crate::protocol::{ErrorCode, LiveMediaError, StartRequest};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaSource {
    Synthetic,
    File(PathBuf),
}

impl MediaSource {
    pub fn from_config(value: &str) -> Result<Self, LiveMediaError> {
        if value == "synthetic" {
            return Ok(Self::Synthetic);
        }
        let Some(path) = value.strip_prefix("file:") else {
            return Err(LiveMediaError::new(
                ErrorCode::Unsupported,
                "source must be `synthetic` or `file:<absolute-path>`",
            ));
        };
        let path = PathBuf::from(path);
        if !path.is_absolute() || !path.is_file() {
            return Err(LiveMediaError::invalid(
                "file source must name an existing absolute file",
            ));
        }
        Ok(Self::File(path))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaSpec {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
}

impl MediaSpec {
    pub fn from_start(request: &StartRequest) -> Result<Self, LiveMediaError> {
        request.validate()?;
        Ok(Self {
            width: request.width,
            height: request.height,
            fps: request.fps,
            bitrate_kbps: request.bitrate_kbps,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaTarget {
    pub host: String,
    pub port: u16,
}

impl MediaTarget {
    pub fn parse(value: &str) -> Result<Self, LiveMediaError> {
        let Some((host, port)) = value.rsplit_once(':') else {
            return Err(LiveMediaError::invalid("media target must be host:port"));
        };
        let port = port
            .parse::<u16>()
            .ok()
            .filter(|port| *port != 0)
            .ok_or_else(|| LiveMediaError::invalid("media target port is invalid"))?;
        if host.is_empty()
            || host.len() > 253
            || !host.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_' | b':')
            })
            || host.contains("::")
        {
            return Err(LiveMediaError::invalid("media target host is invalid"));
        }
        Ok(Self {
            host: host.to_owned(),
            port,
        })
    }

    pub fn endpoint(&self) -> String {
        format!("udp://{}:{}", self.host, self.port)
    }
}

/// Build the compiled GStreamer graph for one direct NVENC session.
///
/// `synthetic` is the authorized local source used by tests and qualification.
/// A host may map a source id to a local file in its own config; a request
/// never supplies a path.
pub fn nvenc_args(
    source: &MediaSource,
    spec: &MediaSpec,
    target: &MediaTarget,
) -> Result<Vec<String>, LiveMediaError> {
    if !(320..=3840).contains(&spec.width)
        || !(180..=2160).contains(&spec.height)
        || !(1..=60).contains(&spec.fps)
        || !(250..=200_000).contains(&spec.bitrate_kbps)
    {
        return Err(LiveMediaError::invalid("media geometry is out of bounds"));
    }
    let raw = format!(
        "video/x-raw,format=NV12,width={},height={},framerate={}/1",
        spec.width, spec.height, spec.fps
    );
    let mut args = vec!["-q".to_string()];
    match source {
        MediaSource::Synthetic => {
            args.extend([
                "videotestsrc".into(),
                "is-live=true".into(),
                "!".into(),
                raw,
            ]);
        }
        MediaSource::File(path) => {
            if !path.is_absolute() || !path.is_file() {
                return Err(LiveMediaError::invalid("file source is not available"));
            }
            args.extend([
                "filesrc".into(),
                format!("location={}", path.display()),
                "!".into(),
                "decodebin".into(),
                "!".into(),
                "videoconvert".into(),
                "!".into(),
                "videoscale".into(),
                "!".into(),
                "videorate".into(),
                "!".into(),
                raw,
            ]);
        }
    }
    args.extend([
        "!".into(),
        "nvh264enc".into(),
        "zerolatency=true".into(),
        "bframes=0".into(),
        "rc-lookahead=0".into(),
        format!("gop-size={}", spec.fps.max(1)),
        format!("bitrate={}", spec.bitrate_kbps),
        "repeat-sequence-header=true".into(),
        "!".into(),
        "h264parse".into(),
        "config-interval=-1".into(),
        "!".into(),
        "mpegtsmux".into(),
        "alignment=7".into(),
        "!".into(),
        "udpsink".into(),
        format!("host={}", target.host),
        format!("port={}", target.port),
        "sync=false".into(),
        "async=false".into(),
    ]);
    Ok(args)
}

pub trait MediaProcess: Send {
    fn exited(&mut self) -> Result<Option<i32>, LiveMediaError>;
    fn stop(&mut self) -> Result<(), LiveMediaError>;
}

pub trait MediaBackend: Send + Sync {
    fn spawn(
        &self,
        source: &MediaSource,
        spec: &MediaSpec,
        target: &MediaTarget,
    ) -> Result<Box<dyn MediaProcess>, LiveMediaError>;
}

#[derive(Debug, Clone)]
pub struct GstBackend {
    pub gst_launch: PathBuf,
}

impl MediaBackend for GstBackend {
    fn spawn(
        &self,
        source: &MediaSource,
        spec: &MediaSpec,
        target: &MediaTarget,
    ) -> Result<Box<dyn MediaProcess>, LiveMediaError> {
        let args = nvenc_args(source, spec, target)?;
        let child = Command::new(&self.gst_launch)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|error| {
                LiveMediaError::unavailable(format!(
                    "spawn NVENC media process {}: {error}",
                    self.gst_launch.display()
                ))
            })?;
        Ok(Box::new(RealProcess { child }))
    }
}

struct RealProcess {
    child: Child,
}

impl MediaProcess for RealProcess {
    fn exited(&mut self) -> Result<Option<i32>, LiveMediaError> {
        Ok(self
            .child
            .try_wait()?
            .map(|status| status.code().unwrap_or(-1)))
    }

    fn stop(&mut self) -> Result<(), LiveMediaError> {
        let _ = self.child.kill();
        let _ = self.child.wait();
        Ok(())
    }
}

/// A bounded local measurement using the same encoder element family as the
/// session graph. It does not use a live display or an external stream.
pub fn measurement_args(spec: &MediaSpec, frames: u32) -> Result<Vec<String>, LiveMediaError> {
    if !(1..=600).contains(&frames) {
        return Err(LiveMediaError::invalid("probe frames must be 1..=600"));
    }
    let raw = format!(
        "video/x-raw,format=NV12,width={},height={},framerate={}/1",
        spec.width, spec.height, spec.fps
    );
    Ok(vec![
        "-q".into(),
        "videotestsrc".into(),
        "is-live=true".into(),
        format!("num-buffers={frames}"),
        "!".into(),
        raw,
        "!".into(),
        "nvh264enc".into(),
        "zerolatency=true".into(),
        "bframes=0".into(),
        "rc-lookahead=0".into(),
        format!("gop-size={}", spec.fps.max(1)),
        format!("bitrate={}", spec.bitrate_kbps),
        "!".into(),
        "h264parse".into(),
        "!".into(),
        "nvh264dec".into(),
        "!".into(),
        "fakesink".into(),
        "sync=false".into(),
    ])
}

pub fn gst_binary_available(path: &Path) -> bool {
    path.is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> MediaSpec {
        MediaSpec {
            width: 1280,
            height: 720,
            fps: 30,
            bitrate_kbps: 6000,
        }
    }

    #[test]
    fn nvenc_graph_is_compiled_and_direct() {
        let target = MediaTarget::parse("127.0.0.1:5603").unwrap();
        let args = nvenc_args(&MediaSource::Synthetic, &spec(), &target).unwrap();
        let joined = args.join(" ");
        assert!(joined.contains("videotestsrc"));
        assert!(joined.contains("nvh264enc zerolatency=true bframes=0"));
        assert!(joined.contains("mpegtsmux alignment=7"));
        assert!(joined.contains("udpsink host=127.0.0.1 port=5603"));
        assert!(!joined.contains(';'));
        assert!(!joined.contains("sh -c"));
        assert_eq!(target.endpoint(), "udp://127.0.0.1:5603");
    }

    #[test]
    fn target_and_source_validation_fail_closed() {
        for bad in ["", "host", "host:0", "bad host:123", "::1:123"] {
            assert!(MediaTarget::parse(bad).is_err(), "{bad:?}");
        }
        assert!(matches!(
            MediaSource::from_config("synthetic"),
            Ok(MediaSource::Synthetic)
        ));
        assert!(MediaSource::from_config("file:/nope/missing.mp4").is_err());
        assert!(MediaSource::from_config("http://example.test/a").is_err());
    }

    #[test]
    fn measurement_graph_uses_the_same_encoder_family() {
        let args = measurement_args(&spec(), 90).unwrap();
        let joined = args.join(" ");
        assert!(joined.contains("nvh264enc"));
        assert!(joined.contains("nvh264dec"));
        assert!(joined.contains("fakesink"));
    }
}
