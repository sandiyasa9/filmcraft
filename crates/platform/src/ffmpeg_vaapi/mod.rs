//! Linux VA-API hardware video export via external `ffmpeg` (`h264_vaapi`, `hevc_vaapi`,
//! `av1_vaapi`).
//!
//! Streams raw RGBA8 frames into `ffmpeg`'s `stdin` and demuxes its per-frame fragmented MP4
//! `stdout` into FilmCraft's [`VideoEncoder`] interface so FilmCraft's existing exporter keeps
//! handling compositing, overlays, audio, muxing, faststart, progress, and cancellation.

pub mod command;
pub mod encoder;
pub mod fmp4;
pub mod probe;

use filmcraft_export::{ExportError, ExportSettings, Format, HardwareEncoding, Result, VideoEncoder};
use filmcraft_time::FrameRate;

pub use self::command::{VaapiCodec, VaapiConfig, VaapiRateControl};
pub use self::encoder::FfmpegVaapiEncoder;
pub use self::probe::{VaapiCapabilities, av1_available, h264_available, hevc_available, probe};

/// Export encoder factory registered with `filmcraft_export::register_encoder` on Linux.
pub fn factory(format: Format, width: u32, height: u32, rate: FrameRate, settings: &ExportSettings) -> Option<Result<Box<dyn VideoEncoder>>> {
    let ffmpeg_bin = probe::resolve_ffmpeg_bin();
    factory_with(
        format,
        width,
        height,
        rate,
        settings,
        || probe::probe_for_device(settings.vaapi_device.as_deref()),
        |cfg| FfmpegVaapiEncoder::new(&ffmpeg_bin, cfg).map(|e| Box::new(e) as Box<dyn VideoEncoder>),
    )
}

fn factory_with(
    format: Format,
    width: u32,
    height: u32,
    rate: FrameRate,
    settings: &ExportSettings,
    probe_caps: impl FnOnce() -> VaapiCapabilities,
    open: impl FnOnce(&VaapiConfig) -> std::result::Result<Box<dyn VideoEncoder>, String>,
) -> Option<Result<Box<dyn VideoEncoder>>> {
    let codec = VaapiCodec::from_format(format)?;
    if codec == VaapiCodec::H264 && !settings.ffmpeg_vaapi && settings.hardware_encoding != HardwareEncoding::Auto {
        return None;
    }

    let caps = probe_caps();
    if !caps.supports(codec) {
        let why = caps.unavailable_reason(codec).unwrap_or_else(|| "VA-API unavailable".into());
        if codec == VaapiCodec::H264 && settings.ffmpeg_vaapi {
            log::warn!("FFmpeg VA-API H.264 requested but unavailable ({why}); falling back to software H.264");
            filmcraft_export::note_hw_encode_declined_by("FFmpeg VA-API", &why);
        } else if codec != VaapiCodec::H264 {
            log::info!("FFmpeg VA-API {} unavailable: {why}", codec.label());
        }
        return None;
    }

    let cfg = match command::config_for(format, width, height, rate, settings, caps.device) {
        Ok(cfg) => cfg,
        Err(why) => {
            log::info!("FFmpeg VA-API {} encoding declined: {why}", codec.label());
            filmcraft_export::note_hw_encode_declined_by("FFmpeg VA-API", &why);
            if codec == VaapiCodec::H264 {
                return None;
            }
            return Some(Err(ExportError::Unsupported(format!("{} export with FFmpeg VA-API: {why}", format.label()))));
        }
    };

    match open(&cfg) {
        Ok(enc) => {
            filmcraft_export::note_hw_encode_session();
            Some(Ok(enc))
        }
        Err(why) => {
            log::warn!("FFmpeg VA-API {} failed to start: {why}", codec.label());
            filmcraft_export::note_hw_encode_declined_by("FFmpeg VA-API", &why);
            if codec == VaapiCodec::H264 {
                return None;
            }
            Some(Err(ExportError::Encode(format!("{} export with FFmpeg VA-API: {why}", format.label()))))
        }
    }
}

#[cfg(test)]
mod tests {
    use filmcraft_export::{BitrateMode, ColorSignal, EncodedPacket, EncoderFrame};
    use filmcraft_isobmff::{AvcConfig, SampleEntry};

    use super::*;

    struct DummyEncoder;

    impl VideoEncoder for DummyEncoder {
        fn sample_entry(&self) -> SampleEntry {
            SampleEntry::avc(AvcConfig::new(Vec::new(), Vec::new(), 4), 64, 64)
        }
        fn timescale(&self) -> u32 {
            24
        }
        fn encode(&mut self, _frame: &EncoderFrame<'_>) -> Result<Vec<EncodedPacket>> {
            Ok(Vec::new())
        }
        fn flush(&mut self) -> Result<Vec<EncodedPacket>> {
            Ok(Vec::new())
        }
        fn hardware(&self) -> Option<&'static str> {
            Some("FFmpeg VA-API")
        }
        fn id(&self) -> &'static str {
            "ffmpeg_vaapi"
        }
    }

    fn all_caps() -> VaapiCapabilities {
        VaapiCapabilities { device: "/dev/dri/renderD128".into(), h264: true, hevc: true, av1: true, reason: None }
    }

    fn no_caps() -> VaapiCapabilities {
        VaapiCapabilities {
            device: "/dev/dri/renderD128".into(),
            h264: false,
            hevc: false,
            av1: false,
            reason: Some("/dev/dri/renderD128: No such file or directory".into()),
        }
    }

    #[test]
    fn h264_stays_inactive_when_neither_auto_nor_ffmpeg_vaapi_is_set() {
        let s = ExportSettings::default();
        let res = factory_with(Format::H264, 1920, 1080, FrameRate::FPS_24, &s, all_caps, |_| Ok(Box::new(DummyEncoder)));
        assert!(res.is_none());
    }

    #[test]
    fn h264_engages_for_ffmpeg_vaapi_and_falls_back_on_unavailable_or_declined() {
        let mut s = ExportSettings { ffmpeg_vaapi: true, ..Default::default() };
        let res = factory_with(Format::H264, 1920, 1080, FrameRate::FPS_24, &s, all_caps, |_| Ok(Box::new(DummyEncoder)));
        assert!(matches!(res, Some(Ok(_))));

        // Unavailable device falls back to None (software H.264)
        let res = factory_with(Format::H264, 1920, 1080, FrameRate::FPS_24, &s, no_caps, |_| Ok(Box::new(DummyEncoder)));
        assert!(res.is_none());

        // Declined setting (two-pass) falls back to None (software H.264)
        s.bitrate_mode = BitrateMode::Vbr2Pass;
        let res = factory_with(Format::H264, 1920, 1080, FrameRate::FPS_24, &s, all_caps, |_| Ok(Box::new(DummyEncoder)));
        assert!(res.is_none());
    }

    #[test]
    fn hevc_and_av1_return_none_when_unavailable_and_err_when_settings_declined() {
        let mut s = ExportSettings { format: Format::Hevc, ..Default::default() };
        // Unavailable -> None (lets NVENC or standard "encoder not available" handle it)
        let res = factory_with(Format::Hevc, 1920, 1080, FrameRate::FPS_24, &s, no_caps, |_| Ok(Box::new(DummyEncoder)));
        assert!(res.is_none());

        // Available but declined (HDR) -> Some(Err(ExportError::Unsupported))
        s.signal = ColorSignal::PQ;
        let res = factory_with(Format::Hevc, 1920, 1080, FrameRate::FPS_24, &s, all_caps, |_| Ok(Box::new(DummyEncoder)));
        assert!(matches!(res, Some(Err(ExportError::Unsupported(_)))));

        // AV1 available with valid settings -> Some(Ok)
        let s_av1 = ExportSettings { format: Format::Av1, ..Default::default() };
        let res = factory_with(Format::Av1, 1920, 1080, FrameRate::FPS_24, &s_av1, all_caps, |_| Ok(Box::new(DummyEncoder)));
        assert!(matches!(res, Some(Ok(_))));
    }
}
