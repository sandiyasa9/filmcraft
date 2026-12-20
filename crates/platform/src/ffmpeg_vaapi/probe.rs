//! Hardware device and FFmpeg VA-API encoder probing.
//!
//! Checks whether a DRM render node can be opened read/write and whether the configured `ffmpeg`
//! binary advertises `h264_vaapi`, `hevc_vaapi`, and/or `av1_vaapi` in `ffmpeg -hide_banner
//! -encoders`. The default device probe is cached once in a [`OnceLock`]; custom per-export
//! `vaapi_device` overrides are probed on demand without mutating that cache.

use std::fs::OpenOptions;
use std::process::Command;
use std::sync::OnceLock;

use super::VaapiCodec;

/// Default Linux DRM render node used for VA-API encoding.
pub const DEFAULT_VAAPI_DEVICE: &str = "/dev/dri/renderD128";

/// Default FFmpeg binary name resolved via `PATH`.
pub const DEFAULT_FFMPEG_BIN: &str = "ffmpeg";

/// Environment variable overriding the default DRM render node path.
pub const ENV_VAAPI_DEVICE: &str = "FILMCRAFT_VAAPI_DEVICE";

/// Environment variable overriding the `ffmpeg` binary path.
pub const ENV_FFMPEG_BIN: &str = "FILMCRAFT_FFMPEG";

/// Detected FFmpeg VA-API capabilities for a DRM render node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VaapiCapabilities {
    pub device: String,
    pub h264: bool,
    pub hevc: bool,
    pub av1: bool,
    pub reason: Option<String>,
}

impl VaapiCapabilities {
    fn unavailable(device: String, reason: String) -> Self {
        Self { device, h264: false, hevc: false, av1: false, reason: Some(reason) }
    }

    /// Whether the probed FFmpeg binary and render node support `codec`.
    pub fn supports(&self, codec: VaapiCodec) -> bool {
        match codec {
            VaapiCodec::H264 => self.h264,
            VaapiCodec::Hevc => self.hevc,
            VaapiCodec::Av1 => self.av1,
        }
    }

    /// Human-readable reason why `codec` is unavailable, if it is not supported.
    pub fn unavailable_reason(&self, codec: VaapiCodec) -> Option<String> {
        if self.supports(codec) {
            return None;
        }
        Some(self.reason.clone().unwrap_or_else(|| format!("ffmpeg build does not include {}", codec.ffmpeg_encoder())))
    }
}

static DEFAULT_PROBE: OnceLock<VaapiCapabilities> = OnceLock::new();

/// Resolve the VA-API DRM render node path:
/// `override_device` (non-empty) → `FILMCRAFT_VAAPI_DEVICE` (non-empty) → `/dev/dri/renderD128`.
pub fn resolve_device(override_device: Option<&str>) -> String {
    if let Some(dev) = override_device.map(str::trim).filter(|s| !s.is_empty()) {
        return dev.to_string();
    }
    if let Ok(dev) = std::env::var(ENV_VAAPI_DEVICE) {
        let trimmed = dev.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    DEFAULT_VAAPI_DEVICE.to_string()
}

/// Resolve the `ffmpeg` executable: `FILMCRAFT_FFMPEG` (non-empty) → `"ffmpeg"`.
pub fn resolve_ffmpeg_bin() -> String {
    if let Ok(bin) = std::env::var(ENV_FFMPEG_BIN) {
        let trimmed = bin.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    DEFAULT_FFMPEG_BIN.to_string()
}

/// Return the cached FFmpeg VA-API probe result for the default device.
pub fn probe() -> &'static VaapiCapabilities {
    DEFAULT_PROBE.get_or_init(|| probe_device(&resolve_device(None), &resolve_ffmpeg_bin()))
}

/// Probe capabilities for an optional custom `vaapi_device` override.
///
/// Reuses the cached default probe when `override_device` is empty or matches the default device;
/// otherwise probes the requested render node on demand without mutating the cache.
pub(crate) fn probe_for_device(override_device: Option<&str>) -> VaapiCapabilities {
    let requested = resolve_device(override_device);
    let default_caps = probe();
    if requested == default_caps.device {
        return default_caps.clone();
    }
    probe_device(&requested, &resolve_ffmpeg_bin())
}

/// Whether `h264_vaapi` is available on the default DRM render node.
pub fn h264_available() -> bool {
    probe().h264
}

/// Whether `hevc_vaapi` is available on the default DRM render node.
pub fn hevc_available() -> bool {
    probe().hevc
}

/// Whether `av1_vaapi` is available on the default DRM render node.
pub fn av1_available() -> bool {
    probe().av1
}

/// Check that a DRM render node exists and can be opened read+write.
pub(crate) fn check_render_node(device: &str) -> Result<(), String> {
    OpenOptions::new().read(true).write(true).open(device).map(|_| ()).map_err(|e| format!("{device}: {e}"))
}

/// Parse the stdout of `ffmpeg -hide_banner -encoders` for VA-API video encoders.
///
/// Returns `(h264_vaapi, hevc_vaapi, av1_vaapi)`.
pub(crate) fn parse_encoders_output(stdout: &str) -> (bool, bool, bool) {
    let mut h264 = false;
    let mut hevc = false;
    let mut av1 = false;
    for line in stdout.lines() {
        let mut tokens = line.split_whitespace();
        let _flags = tokens.next();
        match tokens.next() {
            Some("h264_vaapi") => h264 = true,
            Some("hevc_vaapi") => hevc = true,
            Some("av1_vaapi") => av1 = true,
            _ => {}
        }
    }
    (h264, hevc, av1)
}

/// Run the full two-step probe (render node openability + `ffmpeg -hide_banner -encoders`).
pub(crate) fn probe_device(device: &str, ffmpeg_bin: &str) -> VaapiCapabilities {
    if let Err(why) = check_render_node(device) {
        log::info!("FFmpeg VA-API unavailable: {why}");
        return VaapiCapabilities::unavailable(device.to_string(), why);
    }

    let output = match Command::new(ffmpeg_bin).args(["-hide_banner", "-encoders"]).output() {
        Ok(out) => out,
        Err(e) => {
            let why = format!("ffmpeg not runnable ({ffmpeg_bin}): {e}");
            log::info!("FFmpeg VA-API unavailable: {why}");
            return VaapiCapabilities::unavailable(device.to_string(), why);
        }
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        let why = if detail.is_empty() {
            format!("ffmpeg -encoders exited with {}", output.status)
        } else {
            format!("ffmpeg -encoders exited with {}: {detail}", output.status)
        };
        log::info!("FFmpeg VA-API unavailable: {why}");
        return VaapiCapabilities::unavailable(device.to_string(), why);
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let (h264, hevc, av1) = parse_encoders_output(&stdout);
    let reason = if h264 || hevc || av1 {
        None
    } else {
        let why = format!("ffmpeg ({ffmpeg_bin}) has no h264_vaapi, hevc_vaapi, or av1_vaapi encoder");
        log::info!("FFmpeg VA-API unavailable: {why}");
        Some(why)
    };
    VaapiCapabilities { device: device.to_string(), h264, hevc, av1, reason }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MOCK_ENCODERS_ALL: &str = "\
Encoders:
 V..... = Video
 A..... = Audio
 ------
 V..... libx264              libx264 H.264 / AVC / MPEG-4 AVC / MPEG-4 part 10 (codec h264)
 V..... h264_vaapi           H.264/AVC (VAAPI) (codec h264)
 V..... hevc_vaapi           H.265/HEVC (VAAPI) (codec hevc)
 V..... av1_vaapi            AV1 (VAAPI) (codec av1)
 V..... vp9_vaapi            VP9 (VAAPI) (codec vp9)
";

    const MOCK_ENCODERS_PARTIAL: &str = "\
Encoders:
 V....D h264_vaapi           H.264/AVC (VAAPI) (codec h264)
 V..... h264_vaapi_extra     Should not match partial token
";

    const MOCK_ENCODERS_NONE: &str = "\
Encoders:
 V..... libx264              libx264 H.264
 V..... libx265              libx265 H.265
 A..... aac                  AAC
";

    #[test]
    fn parse_encoders_detects_all_three_vaapi_encoders() {
        assert_eq!(parse_encoders_output(MOCK_ENCODERS_ALL), (true, true, true));
    }

    #[test]
    fn parse_encoders_requires_exact_second_token() {
        assert_eq!(parse_encoders_output(MOCK_ENCODERS_PARTIAL), (true, false, false));
        assert_eq!(parse_encoders_output(MOCK_ENCODERS_NONE), (false, false, false));
        assert_eq!(parse_encoders_output("h264_vaapi\n"), (false, false, false));
    }

    #[test]
    fn probe_device_handles_nonexistent_render_node_gracefully() {
        let missing = "/dev/dri/renderD255_nonexistent_filmcraft_test";
        let caps = probe_device(missing, DEFAULT_FFMPEG_BIN);
        assert_eq!(caps.device, missing);
        assert!(!caps.h264);
        assert!(!caps.hevc);
        assert!(!caps.av1);
        let reason = caps.reason.as_deref().unwrap_or("");
        assert!(reason.contains(missing), "reason should name missing device: {reason}");
    }

    #[test]
    fn probe_device_handles_unrunnable_ffmpeg_gracefully() {
        let dir = tempfile::tempdir().unwrap();
        let fake_node = dir.path().join("renderD128");
        std::fs::write(&fake_node, b"").unwrap();
        let caps = probe_device(fake_node.to_str().unwrap(), "/nonexistent/filmcraft-ffmpeg-binary");
        assert!(!caps.h264 && !caps.hevc && !caps.av1);
        let reason = caps.reason.as_deref().unwrap_or("");
        assert!(reason.contains("ffmpeg not runnable"), "unexpected reason: {reason}");
    }

    #[test]
    fn resolve_device_prefers_explicit_override() {
        assert_eq!(resolve_device(Some("  /dev/dri/renderD129  ")), "/dev/dri/renderD129");
    }

    #[test]
    fn capabilities_unavailable_reason_reports_missing_codec() {
        let caps = VaapiCapabilities { device: DEFAULT_VAAPI_DEVICE.into(), h264: true, hevc: false, av1: false, reason: None };
        assert!(caps.supports(VaapiCodec::H264));
        assert_eq!(caps.unavailable_reason(VaapiCodec::H264), None);
        assert!(!caps.supports(VaapiCodec::Av1));
        assert!(caps.unavailable_reason(VaapiCodec::Av1).unwrap().contains("av1_vaapi"));
    }
}
