//! Pure configuration validation and FFmpeg CLI argument generation for Linux VA-API.

use filmcraft_export::{BitrateMode, ColorSignal, ExportSettings, FieldOrder, Format, H264Pass, H264Profile};
use filmcraft_time::FrameRate;

/// Video codecs supported by the FFmpeg VA-API encoder backend.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VaapiCodec {
    H264,
    Hevc,
    Av1,
}

impl VaapiCodec {
    /// Map a FilmCraft export [`Format`] to a VA-API codec, if supported.
    pub fn from_format(format: Format) -> Option<Self> {
        match format {
            Format::H264 => Some(Self::H264),
            Format::Hevc => Some(Self::Hevc),
            Format::Av1 => Some(Self::Av1),
            _ => None,
        }
    }

    /// FFmpeg `-c:v` encoder name for this codec.
    pub fn ffmpeg_encoder(self) -> &'static str {
        match self {
            Self::H264 => "h264_vaapi",
            Self::Hevc => "hevc_vaapi",
            Self::Av1 => "av1_vaapi",
        }
    }

    /// Human-readable codec label matching FilmCraft's export messages.
    pub fn label(self) -> &'static str {
        match self {
            Self::H264 => "H.264",
            Self::Hevc => "H.265",
            Self::Av1 => "AV1",
        }
    }
}

/// Rate-control parameters validated for FFmpeg VA-API encoders.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VaapiRateControl {
    Cbr { kbps: u32 },
    Vbr { kbps: u32, max_kbps: u32 },
    Cqp { qp: u32 },
}

/// Validated configuration for one FFmpeg VA-API encoding session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VaapiConfig {
    pub codec: VaapiCodec,
    pub device: String,
    pub width: u32,
    pub height: u32,
    pub rate: FrameRate,
    pub h264_profile: H264Profile,
    pub h264_level: Option<u8>,
    pub rate_control: VaapiRateControl,
    pub keyint: u32,
    pub signal: ColorSignal,
}

/// Validate export settings and build a [`VaapiConfig`], or return a human-readable decline reason.
pub fn config_for(format: Format, width: u32, height: u32, rate: FrameRate, settings: &ExportSettings, device: String) -> Result<VaapiConfig, String> {
    let Some(codec) = VaapiCodec::from_format(format) else {
        return Err("only MP4 / MOV / MKV H.264, H.265 and AV1 exports".into());
    };
    if settings.format.is_mxf() {
        return Err("only MP4 / MOV / MKV H.264, H.265 and AV1 exports".into());
    }
    if settings.signal.is_hdr() {
        return Err("HDR output (FFmpeg VA-API currently encodes 8-bit SDR BT.709)".into());
    }
    if !matches!(settings.h264_pass, H264Pass::Single) || settings.bitrate_mode == BitrateMode::Vbr2Pass {
        return Err("two-pass VBR".into());
    }
    if settings.bitrate_mode == BitrateMode::Crf {
        return Err("CRF (constant quality)".into());
    }
    validate_codec_and_geometry(codec, width, height, rate, settings)?;

    let rate_control = build_rate_control(settings)?;
    let keyint = settings.keyframe_distance.filter(|k| *k > 0).unwrap_or_else(|| ((rate.num as f64 / rate.den as f64) * 2.0).round().max(1.0) as u32);
    Ok(VaapiConfig {
        codec,
        device,
        width,
        height,
        rate,
        h264_profile: settings.h264_profile,
        h264_level: if codec == VaapiCodec::H264 { settings.h264_level } else { None },
        rate_control,
        keyint,
        signal: settings.signal,
    })
}

fn validate_codec_and_geometry(codec: VaapiCodec, width: u32, height: u32, rate: FrameRate, settings: &ExportSettings) -> Result<(), String> {
    if codec == VaapiCodec::H264 && settings.h264_profile == H264Profile::High10 {
        return Err("High 10 (10-bit H.264)".into());
    }
    if codec == VaapiCodec::H264 && settings.h264_intra_only {
        return Err("all-intra H.264".into());
    }
    if settings.field_order != FieldOrder::Progressive {
        return Err("interlaced output".into());
    }
    if settings.pixel_aspect.is_some_and(|(n, d)| n != d) {
        return Err("non-square pixels".into());
    }
    if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) || width > 8192 || height > 8192 {
        return Err(format!("FFmpeg VA-API needs nonzero even dimensions up to 8192x8192 (got {width}x{height})"));
    }
    if rate.num <= 0 || rate.den <= 0 || rate.num > i64::from(u32::MAX) || rate.den > i64::from(u32::MAX) {
        return Err("frame rate".into());
    }
    Ok(())
}

fn build_rate_control(settings: &ExportSettings) -> Result<VaapiRateControl, String> {
    let kbps = settings.bitrate_kbps.max(100);
    let max_kbps = settings.max_bitrate_kbps.filter(|m| *m >= kbps).unwrap_or_else(|| kbps.saturating_add(kbps / 2));
    match settings.bitrate_mode {
        BitrateMode::Cbr => Ok(VaapiRateControl::Cbr { kbps }),
        BitrateMode::Vbr1Pass => Ok(VaapiRateControl::Vbr { kbps, max_kbps }),
        BitrateMode::Cqp => Ok(VaapiRateControl::Cqp { qp: settings.qp.unwrap_or(23).min(51) }),
        BitrateMode::Vbr2Pass => Err("two-pass VBR".into()),
        BitrateMode::Crf => Err("CRF (constant quality)".into()),
    }
}

/// Build the exact `ffmpeg` argument list for [`VaapiConfig`].
///
/// Streams raw RGBA8 frames from `pipe:0` (`stdin`; `-nostdin` is intentionally omitted) into the
/// VA-API hardware encoder and emits per-frame fragmented MP4 to `pipe:1` (`stdout`).
pub fn build_args(cfg: &VaapiConfig) -> Vec<String> {
    let mut args = vec![
        "-hide_banner".to_string(),
        "-loglevel".to_string(),
        "error".to_string(),
        "-vaapi_device".to_string(),
        cfg.device.clone(),
        "-f".to_string(),
        "rawvideo".to_string(),
        "-pix_fmt".to_string(),
        "rgba".to_string(),
        "-s".to_string(),
        format!("{}x{}", cfg.width, cfg.height),
        "-r".to_string(),
        format!("{}/{}", cfg.rate.num, cfg.rate.den),
        "-i".to_string(),
        "pipe:0".to_string(),
        "-vf".to_string(),
        "scale=out_color_matrix=bt709:out_range=tv,format=nv12,hwupload".to_string(),
        "-color_primaries".to_string(),
        "bt709".to_string(),
        "-color_trc".to_string(),
        "bt709".to_string(),
        "-colorspace".to_string(),
        "bt709".to_string(),
        "-color_range".to_string(),
        "tv".to_string(),
        "-c:v".to_string(),
        cfg.codec.ffmpeg_encoder().to_string(),
    ];

    push_codec_flags(&mut args, cfg);
    push_rate_control_flags(&mut args, cfg.codec, cfg.rate_control);

    args.extend([
        "-bf".to_string(),
        "0".to_string(),
        "-g".to_string(),
        cfg.keyint.to_string(),
        "-an".to_string(),
        "-f".to_string(),
        "mp4".to_string(),
        "-movflags".to_string(),
        "frag_every_frame+empty_moov+default_base_moof".to_string(),
        "-flush_packets".to_string(),
        "1".to_string(),
        "pipe:1".to_string(),
    ]);
    args
}

fn push_codec_flags(args: &mut Vec<String>, cfg: &VaapiConfig) {
    match cfg.codec {
        VaapiCodec::H264 => {
            let profile = match cfg.h264_profile {
                H264Profile::Baseline => "constrained_baseline",
                H264Profile::Main => "main",
                H264Profile::High | H264Profile::High10 => "high",
            };
            args.push("-profile:v".to_string());
            args.push(profile.to_string());
            if let Some(level) = cfg.h264_level {
                args.push("-level".to_string());
                args.push(level.to_string());
            }
        }
        VaapiCodec::Hevc => {
            args.push("-profile:v".to_string());
            args.push("main".to_string());
            args.push("-tag:v".to_string());
            args.push("hvc1".to_string());
        }
        VaapiCodec::Av1 => {
            args.push("-profile:v".to_string());
            args.push("main".to_string());
        }
    }
}

fn push_rate_control_flags(args: &mut Vec<String>, codec: VaapiCodec, rc: VaapiRateControl) {
    match rc {
        VaapiRateControl::Cbr { kbps } => {
            let rate = format!("{kbps}k");
            args.extend([
                "-rc_mode".to_string(),
                "CBR".to_string(),
                "-b:v".to_string(),
                rate.clone(),
                "-maxrate".to_string(),
                rate.clone(),
                "-bufsize".to_string(),
                rate,
            ]);
        }
        VaapiRateControl::Vbr { kbps, max_kbps } => {
            let buf = max_kbps.saturating_mul(2);
            args.extend([
                "-rc_mode".to_string(),
                "VBR".to_string(),
                "-b:v".to_string(),
                format!("{kbps}k"),
                "-maxrate".to_string(),
                format!("{max_kbps}k"),
                "-bufsize".to_string(),
                format!("{buf}k"),
            ]);
        }
        VaapiRateControl::Cqp { qp } => {
            args.push("-rc_mode".to_string());
            args.push("CQP".to_string());
            match codec {
                VaapiCodec::H264 | VaapiCodec::Hevc => args.push("-qp".to_string()),
                VaapiCodec::Av1 => args.push("-global_quality".to_string()),
            }
            args.push(qp.to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_settings(format: Format) -> ExportSettings {
        ExportSettings {
            format,
            bitrate_kbps: 12_000,
            max_bitrate_kbps: Some(18_000),
            keyframe_distance: Some(48),
            bitrate_mode: BitrateMode::Vbr1Pass,
            ..Default::default()
        }
    }

    #[test]
    fn h264_vbr_args_match_verified_template() {
        let mut s = base_settings(Format::H264);
        s.h264_profile = H264Profile::High;
        s.h264_level = Some(41);
        let cfg = config_for(Format::H264, 1920, 1080, FrameRate::FPS_24, &s, "/dev/dri/renderD128".into()).unwrap();
        let args = build_args(&cfg);
        assert!(!args.iter().any(|a| a == "-nostdin"), "must never pass -nostdin");
        assert_eq!(
            args,
            vec![
                "-hide_banner",
                "-loglevel",
                "error",
                "-vaapi_device",
                "/dev/dri/renderD128",
                "-f",
                "rawvideo",
                "-pix_fmt",
                "rgba",
                "-s",
                "1920x1080",
                "-r",
                "24/1",
                "-i",
                "pipe:0",
                "-vf",
                "scale=out_color_matrix=bt709:out_range=tv,format=nv12,hwupload",
                "-color_primaries",
                "bt709",
                "-color_trc",
                "bt709",
                "-colorspace",
                "bt709",
                "-color_range",
                "tv",
                "-c:v",
                "h264_vaapi",
                "-profile:v",
                "high",
                "-level",
                "41",
                "-rc_mode",
                "VBR",
                "-b:v",
                "12000k",
                "-maxrate",
                "18000k",
                "-bufsize",
                "36000k",
                "-bf",
                "0",
                "-g",
                "48",
                "-an",
                "-f",
                "mp4",
                "-movflags",
                "frag_every_frame+empty_moov+default_base_moof",
                "-flush_packets",
                "1",
                "pipe:1",
            ]
        );
    }

    #[test]
    fn h264_profiles_baseline_and_main_map_correctly() {
        let mut s = base_settings(Format::H264);
        s.h264_profile = H264Profile::Baseline;
        let cfg = config_for(Format::H264, 1280, 720, FrameRate::FPS_30, &s, "/dev/dri/renderD128".into()).unwrap();
        let args = build_args(&cfg);
        assert!(args.windows(2).any(|w| w == ["-profile:v", "constrained_baseline"]));
        assert!(!args.iter().any(|a| a == "-level"));

        s.h264_profile = H264Profile::Main;
        let cfg = config_for(Format::H264, 1280, 720, FrameRate::FPS_30, &s, "/dev/dri/renderD128".into()).unwrap();
        let args = build_args(&cfg);
        assert!(args.windows(2).any(|w| w == ["-profile:v", "main"]));
    }

    #[test]
    fn hevc_cbr_and_cqp_args_include_hvc1_tag_and_qp() {
        let mut s = base_settings(Format::Hevc);
        s.bitrate_mode = BitrateMode::Cbr;
        s.bitrate_kbps = 20_000;
        s.h264_level = Some(51); // must be ignored for HEVC
        let cfg = config_for(Format::Hevc, 3840, 2160, FrameRate::FPS_29_97, &s, "/dev/dri/renderD129".into()).unwrap();
        let args = build_args(&cfg);
        assert!(args.windows(2).any(|w| w == ["-vaapi_device", "/dev/dri/renderD129"]));
        assert!(args.windows(2).any(|w| w == ["-r", "30000/1001"]));
        assert!(args.windows(2).any(|w| w == ["-c:v", "hevc_vaapi"]));
        assert!(args.windows(2).any(|w| w == ["-profile:v", "main"]));
        assert!(args.windows(2).any(|w| w == ["-tag:v", "hvc1"]));
        assert!(!args.iter().any(|a| a == "-level"));
        assert!(args.windows(8).any(|w| w == ["-rc_mode", "CBR", "-b:v", "20000k", "-maxrate", "20000k", "-bufsize", "20000k"]));

        s.bitrate_mode = BitrateMode::Cqp;
        s.qp = Some(26);
        let cfg = config_for(Format::Hevc, 1920, 1080, FrameRate::FPS_24, &s, "/dev/dri/renderD128".into()).unwrap();
        let args = build_args(&cfg);
        assert!(args.windows(4).any(|w| w == ["-rc_mode", "CQP", "-qp", "26"]));
    }

    #[test]
    fn av1_cqp_uses_global_quality_instead_of_qp() {
        let mut s = base_settings(Format::Av1);
        s.bitrate_mode = BitrateMode::Cqp;
        s.qp = Some(30);
        let cfg = config_for(Format::Av1, 1920, 1080, FrameRate::FPS_60, &s, "/dev/dri/renderD128".into()).unwrap();
        let args = build_args(&cfg);
        assert!(args.windows(2).any(|w| w == ["-c:v", "av1_vaapi"]));
        assert!(args.windows(2).any(|w| w == ["-profile:v", "main"]));
        assert!(!args.iter().any(|a| a == "-tag:v"));
        assert!(!args.iter().any(|a| a == "-qp"));
        assert!(args.windows(4).any(|w| w == ["-rc_mode", "CQP", "-global_quality", "30"]));
    }

    #[test]
    fn declines_unsupported_modes_profiles_and_geometry() {
        // Two-pass VBR
        let mut s = base_settings(Format::H264);
        s.bitrate_mode = BitrateMode::Vbr2Pass;
        assert!(config_for(Format::H264, 1920, 1080, FrameRate::FPS_24, &s, "/dev/dri/renderD128".into()).is_err());

        // Non-single H264Pass
        let mut s = base_settings(Format::H264);
        s.h264_pass = H264Pass::First;
        assert!(config_for(Format::H264, 1920, 1080, FrameRate::FPS_24, &s, "/dev/dri/renderD128".into()).is_err());

        // CRF
        let mut s = base_settings(Format::H264);
        s.bitrate_mode = BitrateMode::Crf;
        assert!(config_for(Format::H264, 1920, 1080, FrameRate::FPS_24, &s, "/dev/dri/renderD128".into()).is_err());

        // High 10
        let mut s = base_settings(Format::H264);
        s.h264_profile = H264Profile::High10;
        assert!(config_for(Format::H264, 1920, 1080, FrameRate::FPS_24, &s, "/dev/dri/renderD128".into()).is_err());

        // All-intra H.264
        let mut s = base_settings(Format::H264);
        s.h264_intra_only = true;
        assert!(config_for(Format::H264, 1920, 1080, FrameRate::FPS_24, &s, "/dev/dri/renderD128".into()).is_err());

        // HDR
        let mut s = base_settings(Format::Hevc);
        s.signal = ColorSignal::PQ;
        assert!(config_for(Format::Hevc, 1920, 1080, FrameRate::FPS_24, &s, "/dev/dri/renderD128".into()).is_err());

        // MXF container
        let mut s = base_settings(Format::MxfOp1a);
        assert!(config_for(Format::H264, 1920, 1080, FrameRate::FPS_24, &s, "/dev/dri/renderD128".into()).is_err());

        // Non-VAAPI format
        s = base_settings(Format::ProRes);
        assert!(config_for(Format::ProRes, 1920, 1080, FrameRate::FPS_24, &s, "/dev/dri/renderD128".into()).is_err());

        // Interlaced
        let mut s = base_settings(Format::H264);
        s.field_order = FieldOrder::UpperFirst;
        assert!(config_for(Format::H264, 1920, 1080, FrameRate::FPS_24, &s, "/dev/dri/renderD128".into()).is_err());

        // Non-square pixels
        let mut s = base_settings(Format::H264);
        s.pixel_aspect = Some((4, 3));
        assert!(config_for(Format::H264, 1920, 1080, FrameRate::FPS_24, &s, "/dev/dri/renderD128".into()).is_err());

        // Odd, zero, or oversized dimensions
        let s = base_settings(Format::H264);
        for (w, h) in [(0, 1080), (1920, 0), (1921, 1080), (1920, 1081), (8194, 1080), (1920, 8194)] {
            assert!(config_for(Format::H264, w, h, FrameRate::FPS_24, &s, "/dev/dri/renderD128".into()).is_err(), "{w}x{h} should be declined");
        }

        // Invalid frame rate
        assert!(config_for(Format::H264, 1920, 1080, FrameRate { num: 0, den: 1 }, &s, "/dev/dri/renderD128".into()).is_err());
        assert!(config_for(Format::H264, 1920, 1080, FrameRate { num: 24, den: 0 }, &s, "/dev/dri/renderD128".into()).is_err());
    }

    #[test]
    fn keyint_defaults_to_two_seconds() {
        let mut s = base_settings(Format::H264);
        s.keyframe_distance = None;
        let cfg = config_for(Format::H264, 1920, 1080, FrameRate::FPS_29_97, &s, "/dev/dri/renderD128".into()).unwrap();
        assert_eq!(cfg.keyint, 60);
    }
}
