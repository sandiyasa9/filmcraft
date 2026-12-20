//! Subprocess-backed [`VideoEncoder`] driving `ffmpeg` with Linux VA-API.
//!
//! Raw straight-sRGB RGBA8 frames are streamed into `ffmpeg`'s `stdin`; dedicated reader threads
//! drain `stdout` (fragmented MP4 parsed into [`SampleEntry`] + [`EncodedPacket`]s over a bounded
//! channel) and `stderr` (last 16 KiB kept for diagnostics) so OS pipe buffers can never deadlock.

use std::io::{BufReader, Read, Write};
use std::process::{Child, ChildStderr, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};

use filmcraft_export::{ColorSignal, EncodedPacket, EncoderFrame, ExportError, Result, VideoEncoder};
use filmcraft_isobmff::{Av1Config, AvcConfig, HevcConfig, SampleEntry};
use filmcraft_time::FrameRate;

use super::command::{VaapiCodec, VaapiConfig, build_args};
use super::fmp4::{Fmp4StreamParams, read_fmp4_stream};

/// Bounded channel depth between the `stdout` fMP4 reader thread and [`VideoEncoder::encode`].
const PACKET_CHANNEL_CAP: usize = 64;

/// Maximum bytes retained from `ffmpeg`'s `stderr` for error reporting.
const STDERR_CAP_BYTES: usize = 16 * 1024;

/// Stream metadata needed by [`FfmpegVaapiEncoder`] independent of the CLI arguments.
#[derive(Clone, Copy, Debug)]
pub(crate) struct StreamSpec {
    pub codec: VaapiCodec,
    pub width: u32,
    pub height: u32,
    pub rate: FrameRate,
    pub signal: ColorSignal,
}

/// [`VideoEncoder`] that pipes RGBA8 frames to an `ffmpeg` VA-API child process and demuxes its
/// fragmented MP4 output stream.
pub struct FfmpegVaapiEncoder {
    spec: StreamSpec,
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    rx: Option<Receiver<std::result::Result<EncodedPacket, String>>>,
    stdout_thread: Option<JoinHandle<()>>,
    stderr_thread: Option<JoinHandle<String>>,
    sample_entry: Arc<Mutex<Option<SampleEntry>>>,
    submitted: u64,
    emitted: u64,
    flushed: bool,
}

impl FfmpegVaapiEncoder {
    /// Spawn `ffmpeg_bin` configured for `cfg` and start its `stdout`/`stderr` reader threads.
    pub fn new(ffmpeg_bin: &str, cfg: &VaapiConfig) -> std::result::Result<Self, String> {
        let mut cmd = Command::new(ffmpeg_bin);
        cmd.args(build_args(cfg));
        let spec = StreamSpec { codec: cfg.codec, width: cfg.width, height: cfg.height, rate: cfg.rate, signal: cfg.signal };
        Self::spawn_command(cmd, spec)
    }

    pub(crate) fn spawn_command(mut cmd: Command, spec: StreamSpec) -> std::result::Result<Self, String> {
        let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| format!("failed to spawn ffmpeg: {e}"))?;

        let stdin = child.stdin.take().ok_or_else(|| "ffmpeg child has no stdin pipe".to_string())?;
        let stdout = child.stdout.take().ok_or_else(|| "ffmpeg child has no stdout pipe".to_string())?;
        let stderr = child.stderr.take().ok_or_else(|| "ffmpeg child has no stderr pipe".to_string())?;

        let sample_entry = Arc::new(Mutex::new(None));
        let entry_slot = Arc::clone(&sample_entry);
        let (tx, rx) = mpsc::sync_channel(PACKET_CHANNEL_CAP);
        let stream_params = Fmp4StreamParams {
            codec: spec.codec,
            width: spec.width,
            height: spec.height,
            sample_duration: u32::try_from(spec.rate.den).unwrap_or(u32::MAX),
            signal: spec.signal,
        };

        let stdout_thread = thread::Builder::new()
            .name("ffmpeg-vaapi-out".into())
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
                let result = read_fmp4_stream(
                    &mut reader,
                    stream_params,
                    |entry| {
                        *entry_slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(entry);
                    },
                    |pkt| tx.send(Ok(pkt)).is_ok(),
                );
                if let Err(err) = result {
                    let _ = tx.send(Err(err));
                }
            })
            .map_err(|e| {
                let _ = child.kill();
                let _ = child.wait();
                format!("failed to start ffmpeg stdout reader thread: {e}")
            })?;

        let stderr_thread = match thread::Builder::new().name("ffmpeg-vaapi-err".into()).spawn(move || drain_stderr_tail(stderr)) {
            Ok(h) => h,
            Err(e) => {
                drop(stdin);
                drop(rx);
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_thread.join();
                return Err(format!("failed to start ffmpeg stderr reader thread: {e}"));
            }
        };

        Ok(Self {
            spec,
            child: Some(child),
            stdin: Some(stdin),
            rx: Some(rx),
            stdout_thread: Some(stdout_thread),
            stderr_thread: Some(stderr_thread),
            sample_entry,
            submitted: 0,
            emitted: 0,
            flushed: false,
        })
    }

    fn expected_rgba_bytes(&self) -> Result<usize> {
        (self.spec.width as usize)
            .checked_mul(self.spec.height as usize)
            .and_then(|pixels| pixels.checked_mul(4))
            .ok_or_else(|| ExportError::Encode("FFmpeg VA-API: frame byte size overflow".into()))
    }

    /// Tear down the child after an unexpected write/stream error and return the real FFmpeg exit
    /// status + stderr tail so callers see the root cause rather than a bare `Broken pipe`.
    fn fail_with_process_diagnostic(&mut self, context: &str) -> ExportError {
        self.flushed = true;
        drop(self.stdin.take());
        drop(self.rx.take());
        let status = self.child.take().and_then(|mut c| c.wait().ok());
        if let Some(h) = self.stdout_thread.take() {
            let _ = h.join();
        }
        let stderr = self.stderr_thread.take().and_then(|h| h.join().ok()).unwrap_or_default();
        match (status, stderr.is_empty()) {
            (Some(st), false) => ExportError::Encode(format!("FFmpeg VA-API failed ({st}): {stderr}")),
            (Some(st), true) => ExportError::Encode(format!("FFmpeg VA-API failed ({st}): {context}")),
            (None, false) => ExportError::Encode(format!("FFmpeg VA-API {context}: {stderr}")),
            (None, true) => ExportError::Encode(format!("FFmpeg VA-API {context}")),
        }
    }
}

fn drain_stderr_tail(mut stderr: ChildStderr) -> String {
    let mut tail = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match stderr.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                tail.extend_from_slice(&chunk[..n]);
                if tail.len() > STDERR_CAP_BYTES {
                    let drop_len = tail.len() - STDERR_CAP_BYTES;
                    tail.drain(..drop_len);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&tail).trim().to_string()
}

impl VideoEncoder for FfmpegVaapiEncoder {
    fn id(&self) -> &'static str {
        "ffmpeg_vaapi"
    }

    fn hardware(&self) -> Option<&'static str> {
        Some("FFmpeg VA-API")
    }

    fn timescale(&self) -> u32 {
        u32::try_from(self.spec.rate.num).unwrap_or(u32::MAX)
    }

    fn sample_entry_ready(&self) -> bool {
        self.sample_entry.lock().unwrap_or_else(PoisonError::into_inner).is_some()
    }

    fn sample_entry(&self) -> SampleEntry {
        if let Some(entry) = self.sample_entry.lock().unwrap_or_else(PoisonError::into_inner).clone() {
            return entry;
        }
        let (w, h) = (u16::try_from(self.spec.width).unwrap_or(u16::MAX), u16::try_from(self.spec.height).unwrap_or(u16::MAX));
        let mut entry = match self.spec.codec {
            VaapiCodec::H264 => SampleEntry::avc(AvcConfig::new(Vec::new(), Vec::new(), 4), w, h),
            VaapiCodec::Hevc => SampleEntry::hevc(HevcConfig::default(), w, h),
            VaapiCodec::Av1 => SampleEntry::av1(Av1Config::default(), w, h),
        };
        self.spec.signal.apply_to(&mut entry, false);
        entry
    }

    fn encode(&mut self, frame: &EncoderFrame<'_>) -> Result<Vec<EncodedPacket>> {
        if frame.hdr.is_some() {
            return Err(ExportError::Unsupported("FFmpeg VA-API 8-bit encoder does not take HDR pictures".into()));
        }
        if frame.width != self.spec.width || frame.height != self.spec.height {
            return Err(ExportError::Encode(format!(
                "FFmpeg VA-API: a {}x{} picture for a {}x{} encoder",
                frame.width, frame.height, self.spec.width, self.spec.height
            )));
        }
        let expected = self.expected_rgba_bytes()?;
        if frame.rgba.len() < expected {
            return Err(ExportError::Encode(format!("FFmpeg VA-API: short RGBA buffer ({} < {expected} bytes)", frame.rgba.len())));
        }

        let write_result = match self.stdin.as_mut() {
            Some(stdin) => stdin.write_all(&frame.rgba[..expected]),
            None => return Err(ExportError::Encode("FFmpeg VA-API encoder already flushed".into())),
        };
        if let Err(e) = write_result {
            return Err(self.fail_with_process_diagnostic(&format!("stdin write failed: {e}")));
        }

        self.submitted += 1;
        filmcraft_export::note_hw_encode_frame();

        let mut packets = Vec::new();
        let mut stream_err = None;
        if let Some(rx) = self.rx.as_ref() {
            loop {
                match rx.try_recv() {
                    Ok(Ok(pkt)) => {
                        self.emitted += 1;
                        packets.push(pkt);
                    }
                    Ok(Err(msg)) => {
                        stream_err = Some(msg);
                        break;
                    }
                    Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
                }
            }
        }
        if let Some(msg) = stream_err {
            return Err(self.fail_with_process_diagnostic(&format!("stream parse error: {msg}")));
        }
        Ok(packets)
    }

    fn flush(&mut self) -> Result<Vec<EncodedPacket>> {
        if self.flushed {
            return Ok(Vec::new());
        }
        self.flushed = true;
        drop(self.stdin.take());

        let mut packets = Vec::new();
        let mut stream_err: Option<String> = None;
        if let Some(rx) = self.rx.take() {
            for item in rx {
                match item {
                    Ok(pkt) => {
                        self.emitted += 1;
                        packets.push(pkt);
                    }
                    Err(msg) if stream_err.is_none() => stream_err = Some(msg),
                    Err(_) => {}
                }
            }
        }

        if let Some(h) = self.stdout_thread.take() {
            let _ = h.join();
        }
        let status = self.child.take().map(|mut c| c.wait()).transpose().map_err(|e| ExportError::Encode(format!("FFmpeg VA-API wait failed: {e}")))?;
        let stderr = self.stderr_thread.take().and_then(|h| h.join().ok()).unwrap_or_default();

        if let Some(st) = status
            && !st.success()
        {
            let msg = if stderr.is_empty() { format!("FFmpeg VA-API failed ({st})") } else { format!("FFmpeg VA-API failed ({st}): {stderr}") };
            return Err(ExportError::Encode(msg));
        }
        if let Some(err) = stream_err {
            return Err(ExportError::Encode(format!("FFmpeg VA-API stream error: {err}")));
        }
        if self.submitted > 0 && !self.sample_entry_ready() {
            return Err(ExportError::Encode("FFmpeg VA-API produced no codec sample entry (moov)".into()));
        }
        if self.emitted != self.submitted {
            return Err(ExportError::Encode(format!(
                "FFmpeg VA-API frame count mismatch: submitted {} frames, received {} packets",
                self.submitted, self.emitted
            )));
        }
        Ok(packets)
    }
}

impl Drop for FfmpegVaapiEncoder {
    fn drop(&mut self) {
        drop(self.stdin.take());
        drop(self.rx.take());
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(h) = self.stdout_thread.take() {
            let _ = h.join();
        }
        if let Some(h) = self.stderr_thread.take() {
            let _ = h.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    fn test_spec() -> StreamSpec {
        StreamSpec { codec: VaapiCodec::H264, width: 64, height: 64, rate: FrameRate::FPS_24, signal: ColorSignal::default() }
    }

    #[test]
    fn nonzero_exit_surfaces_stderr_cleanly() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo 'Cannot open VA display /dev/dri/renderD128' >&2; exit 2"]);
        let mut enc = FfmpegVaapiEncoder::spawn_command(cmd, test_spec()).unwrap();
        let err = match enc.flush() {
            Err(e) => e.to_string(),
            Ok(_) => panic!("expected flush to fail for non-zero exit"),
        };
        assert!(err.contains("Cannot open VA display /dev/dri/renderD128"), "stderr missing from error: {err}");
    }

    #[test]
    fn drop_terminates_running_child_without_hanging() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 30"]);
        let enc = FfmpegVaapiEncoder::spawn_command(cmd, test_spec()).unwrap();
        let started = Instant::now();
        drop(enc);
        assert!(started.elapsed() < Duration::from_secs(5), "Drop took too long to kill child");
    }

    #[test]
    fn encode_rejects_hdr_wrong_size_and_short_buffer() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 30"]);
        let mut enc = FfmpegVaapiEncoder::spawn_command(cmd, test_spec()).unwrap();
        let ok_buf = vec![0u8; 64 * 64 * 4];
        let hdr_buf = vec![0.0f32; 64 * 64 * 3];

        assert!(enc.encode(&EncoderFrame { width: 64, height: 64, rgba: &ok_buf, hdr: Some(&hdr_buf), index: 0 }).is_err());
        assert!(enc.encode(&EncoderFrame { width: 32, height: 64, rgba: &ok_buf, hdr: None, index: 0 }).is_err());
        assert!(enc.encode(&EncoderFrame { width: 64, height: 64, rgba: &ok_buf[..100], hdr: None, index: 0 }).is_err());
    }

    #[test]
    fn optional_ffmpeg_software_pipe_round_trip() {
        let has_libx264 = Command::new("ffmpeg")
            .args(["-hide_banner", "-encoders"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .is_some_and(|o| String::from_utf8_lossy(&o.stdout).contains("libx264"));
        if !has_libx264 {
            return;
        }

        let spec = test_spec();
        let mut cmd = Command::new("ffmpeg");
        cmd.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgba",
            "-s",
            "64x64",
            "-r",
            "24/1",
            "-i",
            "pipe:0",
            "-vf",
            "scale=out_color_matrix=bt709:out_range=tv,format=yuv420p",
            "-c:v",
            "libx264",
            "-bf",
            "0",
            "-g",
            "4",
            "-an",
            "-f",
            "mp4",
            "-movflags",
            "frag_every_frame+empty_moov+default_base_moof",
            "-flush_packets",
            "1",
            "pipe:1",
        ]);
        let mut enc = FfmpegVaapiEncoder::spawn_command(cmd, spec).unwrap();
        let mut packets = Vec::new();
        for i in 0..6u64 {
            let rgba = [(i * 40) as u8, 128, 200, 255].repeat(64 * 64);
            packets.extend(enc.encode(&EncoderFrame { width: 64, height: 64, rgba: &rgba, hdr: None, index: i }).unwrap());
        }
        packets.extend(enc.flush().unwrap());
        assert!(enc.sample_entry_ready());
        assert_eq!(packets.len(), 6);
        assert!(packets[0].key);
        assert!(packets.iter().all(|p| !p.data.is_empty() && p.duration == 1));
    }
}
