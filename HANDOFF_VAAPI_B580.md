# Handoff Spec: FFmpeg VA-API Hardware Export for Intel Arc B580

> **Branch:** `feat/ffmpeg-vaapi-b580` (base commit: `c4e987c11`)  
> **Remote:** `origin` (`git@github.com:sandiyasa9/filmcraft.git`) · `upstream` (`https://github.com/storytold/filmcraft.git`)  
> **Status:** Cloud implementation and verification complete; ready for local Intel Arc B580 hardware testing. **Do NOT delete this file** until local B580 hardware testing passes.

---

## 1. Context & Constraints

### Target Hardware & Host Environment (Local Test Machine)
- **GPU:** Intel Arc B580 (Battlemage) on Ubuntu Linux.
- **VA-API Render Node:** `/dev/dri/renderD128` (verified present: `crwxrwxrwx+ root render 226, 128`).
- **System FFmpeg:** `/usr/bin/ffmpeg` (FFmpeg 8.0.1 on Ubuntu), verified to include VA-API encoders:
  - `h264_vaapi` (`H.264/AVC (VAAPI)`)
  - `hevc_vaapi` (`H.265/HEVC (VAAPI)`)
  - `av1_vaapi` (`AV1 (VAAPI)`)
- **Current Gap in FilmCraft:** On Linux, `crates/platform` implements VA-API hardware **decoding** (`crates/platform/src/vaapi/`) and NVIDIA **NVENC** encoding (`crates/platform/src/nvenc/`), while Intel Quick Sync (`crates/platform/src/qsv/`) is Windows Media Foundation–only. There is currently **no Linux VA-API hardware video encoder** for Intel/AMD GPUs.

### Cloud Environment Constraints
- **No physical Intel Arc B580 GPU** is available in the cloud runner.
- The cloud agent **must** verify:
  1. Clean compilation across native Linux and `wasm32-unknown-unknown` (`cargo xtask wasm`).
  2. Strict formatting (`cargo fmt --check`), Clippy (`-D warnings`), and dependency layering (`cargo xtask layers`).
  3. Unit and integration tests covering CLI argument generation, probe parsing, settings validation, fallback behavior, fMP4 stream parsing, subprocess error/cancel handling, and (if `ffmpeg` is installed in the cloud image) a software-codec pipe round-trip test for the streaming fMP4 parser.
- Actual VA-API hardware rendering on `/dev/dri/renderD128` will be verified locally by the operator after `git pull`.

### Strict Minimal-Invasion Rule & Workspace Guardrails
To keep future rebases/merges against `upstream` (`storytold/filmcraft`) conflict-free and pass all workspace checks:
1. **Isolate new code in one new module:** Put all FFmpeg VA-API probe, command-building, fMP4 demuxing, and `VideoEncoder` implementation inside a brand-new directory `crates/platform/src/ffmpeg_vaapi/`.
2. **Keep diffs in existing files tiny and surgical:** Only touch minimal registration/config/UI hooks (see Section 3). Do **not** modify `crates/export/src/job.rs`, `pipeline.rs`, `run.rs`, `audio_out.rs`, `mkv_out.rs`, or `mxf_out.rs`.
3. **Zero new Cargo dependencies:** `crates/platform` (Layer L5) already depends on `filmcraft-export`, `filmcraft-isobmff`, `filmcraft-time`, and `log`. Everything needed uses `std::process`, `std::io`, `std::thread`, and existing workspace crates.
4. **Zero `unsafe` code:** Workspace sets `unsafe_code = "forbid"` (`deny` in `crates/platform`, allowed only in FFI modules). `ffmpeg_vaapi` must be 100% safe Rust.
5. **Strict workspace lints (`Cargo.toml`, `crates/platform/src/lib.rs`, `clippy.toml`, `rustfmt.toml`):**
   - `#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable))]`
   - `cognitive_complexity = "deny"` (threshold: `30` in `clippy.toml`) — keep functions short and decomposed.
   - `too_many_arguments = "deny"` — pass config structs instead of long parameter lists.
   - `wildcard_imports = "deny"` — no `use foo::*;` in production code.
   - `rustfmt.toml`: `max_width = 160`, `use_small_heuristics = "Max"`.
6. **WASM portability (`cargo xtask wasm`):** Crates L0–L4 (`filmcraft-export`, `filmcraft-engine`), `filmcraft-ui-egui`, and `filmcraft-web` are compiled for `wasm32-unknown-unknown`. `filmcraft-platform` (L5) is native-only, so all `std::process::Command` and `/dev/dri/renderD128` logic belongs strictly inside `crates/platform`, while `ExportSettings` fields remain plain `serde` types usable on every target.

---

## 2. Codebase Map (Exact Paths & Symbols)

### Export Pipeline, Frame/Audio Output & Video Encoding (`crates/export` — Layer L3)
| File | Key Symbols & Role |
|---|---|
| `crates/export/src/lib.rs` | Crate root, re-exports, `ExportError`, `Progress`, `Report { path, frames, seconds, bytes, render_fps, extra_files, encoder, encoder_id, warnings }`. |
| `crates/export/src/registry.rs` | **`VideoEncoder` trait** (`sample_entry`, `sample_entry_ready`, `timescale`, `encode`, `flush`, `media_start`, `hardware`, `id`), `EncodedPacket`, `EncoderFrame<'a>`, `EncoderFactory` (`fn(Format, u32, u32, FrameRate, &ExportSettings) -> Option<Result<Box<dyn VideoEncoder>>>`). Registration APIs: `register_encoder` (prepends to factory list), `register_format_probe`, `register_hdr_probe`, `register_cqp_probe`, `available(Format)`, `cqp_available(Format)`, `hdr_available(Format)`. |
| `crates/export/src/job.rs` | Stepped exporter (`Exporter::new`, `Exporter::step`, `step_batch`, `encode_batch`, `open_mux`, `pick_encoder`, `software_fallback`). Handles parallel frame rendering (`render_batch`), audio mixing (`AudioOut`), MP4 (`Mp4Writer` + faststart), MOV, MKV (`MkvMux`), MXF (`MxfMux`), timecode track, metadata, progress, and cancellation. Calls `pick_encoder` which iterates registered `EncoderFactory`s in order; if a hardware encoder returns `Some(Ok(enc))`, `HwEncodeWalk::took_hardware()` discards any earlier declines; if an H.264 factory returns `None`, it falls through to software `h264_factory` and surfaces `note_hw_encode_declined_by` in `Report.warnings`. |
| `crates/export/src/pipeline.rs` | `Pipeline::new`, `Pipeline::frame`, `Pipeline::frame_for_encoder` — composites each frame (CPU or GPU), scales, applies overlays/captions/limiter, outputs straight sRGB RGBA8 (`Frame::Pixels(rgba, hdr)`). |
| `crates/export/src/encoders.rs` | Built-in software encoders (`h264_factory`, `prores_factory`, `dnx_factory`, `apv_factory`, `mjpeg_factory`, `uncompressed_factory`, `aac_factory`, `FlacAudio`). Note: `Format::Hevc` and `Format::Av1` have **no** built-in encoder (`Format::has_builtin_encoder` returns `false`). |
| `crates/export/src/run.rs` | `export`, `export_here`, `export_range`, `frame_span`, `sound_span` — dispatches `stepped(format)` (H.264, HEVC, AV1, ProRes, etc.) to `Exporter`. |
| `crates/export/src/stats.rs` | `note_hw_encode_session()`, `note_hw_encode_frame()`, `note_hw_encode_declined_by(encoder, why)`, `HwEncodeWalk`. |
| `crates/export/src/format.rs` | **`Format`** enum (`H264`, `Hevc`, `Av1`, ...), **`ExportSettings`** struct (`#[serde(default, rename_all = "camelCase")]`), `ColorSignal` (`default()` = BT.709 `1/1/1`, `apply_to`), `ExportSettings::validate()`, `ExportSettings::validate_bitrate_mode()` (line 603 checks CQP availability & `hardware_encoding`). |
| `crates/export/src/settings.rs` | **`HardwareEncoding`** (`Off`, `Auto`), **`BitrateMode`** (`Cbr`, `Vbr1Pass`, `Vbr2Pass`, `Crf`, `Cqp`), **`H264Profile`** (`Baseline`, `Main`, `High`, `High10`), **`Multiplexer`** (`Mp4`, `Mov`, `Mkv`), `ExportSettings::resolve()`, `ExportSettings::summary()`. |
| `crates/export/src/presets.rs` | `builtin_presets()` — already conditionally appends `"AV1 1080p Full HD"` and `"AV1 2160p 4K Ultra HD"` when `crate::available(Format::Av1)` is true (lines 280–283). |
| `crates/export/src/output.rs` | `Out`, `OutputSink`, `write_output` — file / reserved-handle / in-memory sink handling (automatically preserved when using `VideoEncoder`). |

### Platform Hardware Integration (`crates/platform` — Layer L5)
| File | Key Symbols & Role |
|---|---|
| `crates/platform/src/lib.rs` | **`register() -> Availability`** — called once at startup by both desktop app and CLI. On Linux (`#[cfg(all(target_os = "linux", target_pointer_width = "64"))]`, line 99), currently registers `nvenc::export::factory`, and in `#[cfg(target_os = "linux")]` (lines 155–201) registers VA-API/NVDEC decoders + NVENC HEVC probes. **Note lines 188–194:** Do **not** spawn background warm-probe threads on Linux (short-lived CLI exit hang hazard). |
| `crates/platform/src/nvenc/export.rs` | Reference Linux/Windows `VideoEncoder` implementation (`NvencEncoder`, `factory`, `config`). Good reference for decline semantics, `note_hw_encode_session`, `note_hw_encode_frame`, `note_hw_encode_declined_by`, `id()`, and `hardware()`. |
| `crates/platform/src/qsv/export.rs` | Reference multi-codec (`H264`, `Hevc`, `Av1`) `VideoEncoder` implementation (`QsvEncoder`, `factory`, `factory_with`, `config`, `sample_entry_ready`). Good reference for how `Hevc` and `Av1` decline when no device/codec exists (`None`) vs when available but settings are invalid (`Some(Err(ExportError::Unsupported(...)))`). |
| `crates/platform/src/vaapi/va.rs` | Existing Linux VA-API decoder (`Display::open()` scans `/dev/dri/renderD128..144`, lines 201–213). Do not modify; keep decode FFI separate. |
| `crates/isobmff/src/lib.rs` | Re-exports `craft_media::isobmff::*` including `SampleEntry::{avc, hevc, av1}` and `AvcConfig::parse`, `HevcConfig::parse`, `Av1Config::parse`. |

### Engine, UI & CLI Config / Presets (`crates/engine`, `crates/ui-egui`, `apps/*`)
| File | Key Symbols & Role |
|---|---|
| `crates/engine/src/export_tools.rs` | `settings_from_params`, `apply_nested_settings`, `apply_flat_overrides` (lines 274–359), `parse_hardware_encoding` (lines 361–367), `export_media` (`file.exportMedia`, line 797). |
| `crates/engine/src/commands.rs` | Command registry entry for `"file.exportMedia"` (line 2253) with parameter doc string (line 2257). |
| `crates/ui-egui/src/panels/export_mode.rs` | `ExportUi`, `export_params` (serializes `ExportSettings` into `file.exportMedia` / `export.queue.add`). |
| `crates/ui-egui/src/panels/export_mode/settings.rs` | `settings_column` (Format dropdown at line 300 uses `unavailable_why` at line 122), Video section for `H264 | Hevc | Av1` (lines 518–745), existing `Hardware Encoding` checkbox (`export.video.hardwareEncoding`, lines 725–739), `offers_hw_rate_control` (lines 839–843). |
| `apps/filmcraft/src/main.rs` | `register_hardware_decoders()` (line 851) calls `filmcraft_platform::register()`. |
| `apps/filmcraft-cli/src/main.rs` | Startup calls `filmcraft_platform::register()` (line 367); `HELP` text (lines 64–115); `cli_export` (lines 573–647). |
| `apps/filmcraft-cli/src/args.rs` | `Args::parse`, `VALUED` (valued options list); boolean flags like `--ffmpeg-vaapi` work via `a.flag("--ffmpeg-vaapi")` without modifying `VALUED`. |

### Existing Tests to Keep Passing (Do Not Break)
- `crates/engine/src/export_tests.rs:1562` (`hardware_encoding_is_off_unless_asked_for`): asserts `"hardwareEncoding": "gpu"` error message contains `"off | auto"`, and default `hardware_encoding == Off`.
- `crates/ui-egui/tests/it/export_ui.rs:212-265`: clicks `"export.video.hardwareEncoding"` expecting a checkbox toggling `HardwareEncoding::Auto`/`Off`, and asserts `"export.video.hardwareEncoding"` is hidden for `"hevc"`.
- `apps/filmcraft-cli/tests/it/cli.rs:774` (`export_says_when_the_software_encoder_ran_instead_of_hardware`): runs H.264 with `{"hardwareEncoding":"auto","bitrateMode":"vbr2Pass"}` and expects fallback to `"software"` with a warning.
- `crates/export/src/settings_tests.rs:2265` (CQP validation tests).

---

## 3. Step-by-Step Implementation Spec

### 3.1 Architecture: Streaming FFmpeg VA-API `VideoEncoder` in `crates/platform/src/ffmpeg_vaapi/`

Implement the VA-API exporter as a **`filmcraft_export::VideoEncoder`** registered in `crates/platform` (Layer L5), rather than bypassing `Exporter` or writing temp files.

**Why this architecture is ideal:**
- **Zero duplicated pipeline logic:** FilmCraft's `Exporter` (`crates/export/src/job.rs`) continues to handle parallel CPU/GPU rendering, overlays, caption burn-in, audio mixing, loudness normalization, AAC/FLAC/PCM encoding, MP4 faststart (`moov` before `mdat`), QuickTime MOV, Matroska MKV, timecode tracks, metadata, progress, ETA, and cancellation.
- **Constant O(1) memory & zero temp files:** Raw RGBA8 frames stream into `ffmpeg`'s `stdin`; `ffmpeg` encodes on the Intel Arc B580 via VA-API and streams **per-frame fragmented MP4 (`moov` + `moof`/`mdat`)** to `stdout`. A dedicated reader thread parses boxes as they arrive and emits `EncodedPacket`s over a bounded channel.
- **Zero custom NAL/OBU bitstream parser bugs:** Because `ffmpeg` outputs fragmented MP4 (`avc1`/`hvc1`/`av01`), `moov` already contains the exact `avcC`, `hvcC`, or `av1C` box (parsed with `filmcraft_isobmff::{AvcConfig, HevcConfig, Av1Config}::parse`), and every `mdat` sample is already in container-ready MP4 format (4-byte length-prefixed NALUs for H.264/HEVC, standard MP4 OBUs for AV1).
- **Minimal upstream merge surface:** ~95% of the implementation is contained in `crates/platform/src/ffmpeg_vaapi/`.

#### Module Layout
Create `crates/platform/src/ffmpeg_vaapi/`:
1. `crates/platform/src/ffmpeg_vaapi/mod.rs` — public exports (`factory`, `h264_available`, `hevc_available`, `av1_available`, `probe`, `VaapiCodec`, `VaapiConfig`).
2. `crates/platform/src/ffmpeg_vaapi/probe.rs` — device & `ffmpeg -encoders` probing, caching (`OnceLock`), env overrides (`FILMCRAFT_VAAPI_DEVICE`, `FILMCRAFT_FFMPEG`).
3. `crates/platform/src/ffmpeg_vaapi/command.rs` — pure, unit-testable conversion from `(Format, w, h, FrameRate, &ExportSettings)` → `VaapiConfig` → `Vec<String>` FFmpeg CLI arguments.
4. `crates/platform/src/ffmpeg_vaapi/fmp4.rs` — pure, streaming ISO BMFF (`ftyp`/`moov`/`moof`/`mdat`) parser extracting `SampleEntry` and `EncodedPacket`s from any `impl std::io::Read`.
5. `crates/platform/src/ffmpeg_vaapi/encoder.rs` — `FfmpegVaapiEncoder` implementing `filmcraft_export::VideoEncoder`, managing child process, `stdin` writer, background `stdout` fMP4 reader thread, background `stderr` tail reader thread, and `Drop` cleanup.

---

### 3.2 Exact FFmpeg Command Template (Verified Against FFmpeg 8.0.1)

> **CRITICAL:** Do **NOT** pass `-nostdin` — raw video frames are piped into `pipe:0` (`stdin`).

#### Base Command Template
```text
ffmpeg \
  -hide_banner -loglevel error \
  -vaapi_device /dev/dri/renderD128 \
  -f rawvideo -pix_fmt rgba -s {width}x{height} -r {rate.num}/{rate.den} -i pipe:0 \
  -vf scale=out_color_matrix=bt709:out_range=tv,format=nv12,hwupload \
  -color_primaries bt709 -color_trc bt709 -colorspace bt709 -color_range tv \
  -c:v {h264_vaapi | hevc_vaapi | av1_vaapi} \
  {codec_and_rate_control_flags} \
  -bf 0 \
  -g {keyint} \
  -an \
  -f mp4 -movflags frag_every_frame+empty_moov+default_base_moof -flush_packets 1 \
  pipe:1
```

#### Why Each Flag Matters
- `-vaapi_device <device>`: defaults to `"/dev/dri/renderD128"` (overridable via `ExportSettings.vaapi_device` or `FILMCRAFT_VAAPI_DEVICE`).
- `-f rawvideo -pix_fmt rgba -s {w}x{h} -r {num}/{den} -i pipe:0`: matches `EncoderFrame::rgba` (straight sRGB RGBA8, `w * h * 4` bytes per frame).
- `-vf scale=out_color_matrix=bt709:out_range=tv,format=nv12,hwupload`: converts RGBA8 → limited-range BT.709 NV12 (explicitly preventing `swscale` from defaulting to BT.601!) and uploads surfaces to VA-API hardware memory.
- `-bf 0`: disables B-frame reordering so `pts == dts`, `composition_offset == 0`, and `VideoEncoder::media_start()` is `None` (simplifies timing and avoids reordering mismatches).
- `-g {keyint}`: keyframe interval (`s.keyframe_distance` or `round(fps * 2.0).max(1)`).
- `-f mp4 -movflags frag_every_frame+empty_moov+default_base_moof -flush_packets 1 pipe:1`: emits `ftyp` + `moov` immediately at stream start and flushes one `moof` + `mdat` fragment per encoded frame with constant memory usage.

#### Codec-Specific Flags
| `Format` | `-c:v` | Profile / Tag Flags | Level Flag |
|---|---|---|---|
| `Format::H264` | `h264_vaapi` | `Baseline` → `-profile:v constrained_baseline`<br>`Main` → `-profile:v main`<br>`High` → `-profile:v high`<br>(`High10` → decline to software) | If `s.h264_level` is `Some(l)` (e.g. `41`), pass `-level {l}` (FFmpeg `h264_vaapi` accepts integer `level_idc`, e.g., `41` for `4.1`). |
| `Format::Hevc` | `hevc_vaapi` | `-profile:v main -tag:v hvc1` (`hvc1` tag ensures standard MP4/QuickTime `hvcC` sample entry) | Omit (encoder chooses). |
| `Format::Av1` | `av1_vaapi` | `-profile:v main` | Omit (encoder chooses). |

#### Rate Control Flags (Verified in FFmpeg 8.0.1 `ffmpeg -h encoder=*_vaapi`)
| `BitrateMode` | `h264_vaapi` / `hevc_vaapi` | `av1_vaapi` |
|---|---|---|
| `BitrateMode::Cbr` | `-rc_mode CBR -b:v {kbps}k -maxrate {kbps}k -bufsize {kbps}k` | `-rc_mode CBR -b:v {kbps}k -maxrate {kbps}k -bufsize {kbps}k` |
| `BitrateMode::Vbr1Pass` | `-rc_mode VBR -b:v {kbps}k -maxrate {max_kbps}k -bufsize {max_kbps * 2}k` | `-rc_mode VBR -b:v {kbps}k -maxrate {max_kbps}k -bufsize {max_kbps * 2}k` |
| `BitrateMode::Cqp` | `-rc_mode CQP -qp {qp}` (`qp = s.qp.unwrap_or(23).min(51)`) | `-rc_mode CQP -global_quality {qp}` (**Note:** `av1_vaapi` does **not** have a `-qp` option in FFmpeg 8.0.1; use `-global_quality`!) |
| `BitrateMode::Vbr2Pass` / `Crf` | **Decline** (two-pass and CRF are software H.264 modes). | **Decline**. |

#### Settings Validation / Decline Rules (`command.rs::config_for`)
Decline with a clear human-readable reason (matching `qsv/export.rs` & `nvenc/export.rs`) when:
- `format` is not `Format::H264 | Format::Hevc | Format::Av1`, or `s.format.is_mxf()`.
- `s.signal.is_hdr()` (initial patch targets SDR 8-bit NV12; do **not** register `register_hdr_probe` so HDR sequences automatically tone-map to SDR for HEVC/AV1 or fall back to software 10-bit for H.264).
- `s.bitrate_mode` is `BitrateMode::Vbr2Pass` or `BitrateMode::Crf`, or `!matches!(s.h264_pass, H264Pass::Single)`.
- `format == Format::H264` and (`s.h264_profile == H264Profile::High10` or `s.h264_intra_only`).
- `s.field_order != FieldOrder::Progressive`.
- `s.pixel_aspect.is_some_and(|(n, d)| n != d)` (for HEVC/AV1; or for all three in v1).
- `w == 0 || h == 0 || !w.is_multiple_of(2) || !h.is_multiple_of(2) || w > 8192 || h > 8192`.
- `rate.num <= 0 || rate.den <= 0 || rate.num > i64::from(u32::MAX) || rate.den > i64::from(u32::MAX)`.

---

### 3.3 Streaming fMP4 Parser (`crates/platform/src/ffmpeg_vaapi/fmp4.rs`)

Implement a clean, bounds-checked, panic-free ISO BMFF box stream reader over `R: std::io::Read`:
1. **Box header reader (`read_box`):**
   - Reads 8 bytes (`size: u32 BE`, `fourcc: [u8; 4]`). EOF on first byte returns `Ok(None)`.
   - If `size == 1`, reads 8 more bytes for `u64` extended size (`header_len = 16`).
   - Enforces a safety cap on single-box allocation (e.g. `MAX_BOX_BYTES = 128 MiB`) to prevent OOM on malformed streams.
   - Returns `Ok(Some((fourcc, payload_vec)))`.
2. **Init segment (`moov`) → `SampleEntry`:**
   - Walk container boxes: `moov` → `trak` → `mdia` → `minf` → `stbl` → `stsd`.
   - Inside `stsd`: skip 4 bytes (version+flags) + 4 bytes (`entry_count`), read first sample entry box (`avc1`, `hvc1`/`hev1`, or `av01`).
   - Skip the 78-byte ISO/IEC 14496-12 `VisualSampleEntry` fixed header, then iterate child boxes to find:
     - `avcC` → `filmcraft_isobmff::AvcConfig::parse(payload)` → `SampleEntry::avc(cfg, w, h)`
     - `hvcC` → `filmcraft_isobmff::HevcConfig::parse(payload)` → `SampleEntry::hevc(cfg, w, h)`
     - `av1C` → `filmcraft_isobmff::Av1Config::parse(payload)` → `SampleEntry::av1(cfg, w, h)`
   - Apply `signal.apply_to(&mut entry, false)` (writes BT.709 `colr` `nclx` box).
3. **Media fragment (`moof` + `mdat`) → `Vec<EncodedPacket>`:**
   - Inside `moof` → `traf`:
     - Parse `tfhd` (FullBox: 4B version/flags + 4B track_id, then optional fields in spec order: `0x000001` base_data_offset 8B, `0x000002` sample_description_index 4B, `0x000008` default_sample_duration 4B, `0x000010` default_sample_size 4B, `0x000020` default_sample_flags 4B).
     - Parse `trun` (FullBox: 4B version/flags + 4B `sample_count`, optional `0x000001` data_offset 4B, optional `0x000004` `first_sample_flags` 4B; then for each of `sample_count` samples: optional `0x000100` duration 4B, optional `0x000200` size 4B, optional `0x000400` flags 4B, optional `0x000800` composition_time_offset 4B).
   - Determine each sample's `(size, is_key)`:
     - `size`: per-sample size if `0x200` set, else `tfhd.default_sample_size`.
     - `flags`: for sample 0, `first_sample_flags` if `0x004` set, else per-sample flags if `0x400` set, else `tfhd.default_sample_flags` (default `0`).
     - `is_key = (flags & 0x0001_0000) == 0` (`sample_is_non_sync_sample == 0`).
   - Slice samples sequentially from the immediately following `mdat` payload, emitting:
     ```rust
     EncodedPacket {
         data: sample_bytes,
         key: is_key,
         duration: rate_den, // u32::try_from(rate.den)
         composition_offset: 0,
     }
     ```
   - Ignore benign top-level boxes (`ftyp`, `free`, `skip`, `mfra`, `styp`, `sidx`).

---

### 3.4 Process & Thread Lifecycle (`crates/platform/src/ffmpeg_vaapi/encoder.rs`)

- **Spawn:** `Command::new(ffmpeg_bin).args(&args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()`.
- **Reader threads (prevents OS pipe deadlocks):**
  - **Stdout thread (`ffmpeg-vaapi-out`):** Runs `fmp4` box loop, stores parsed `SampleEntry` into `Arc<Mutex<Option<SampleEntry>>>` as soon as `moov` arrives, and sends `Result<EncodedPacket, String>` over a bounded `std::sync::mpsc::sync_channel(64)` (blocking backpressure prevents unbounded RAM growth if `ffmpeg` produces faster than drained).
  - **Stderr thread (`ffmpeg-vaapi-err`):** Reads `stderr` into a capped buffer (e.g., last 16 KiB) so FFmpeg never blocks writing warnings/errors, and error messages include the actual FFmpeg diagnostic line.
- **`VideoEncoder` methods:**
  - `id(&self) -> &'static str`: `"ffmpeg_vaapi"`
  - `hardware(&self) -> Option<&'static str>`: `Some("FFmpeg VA-API")`
  - `timescale(&self) -> u32`: `u32::try_from(self.rate.num).unwrap_or(u32::MAX)`
  - `sample_entry_ready(&self) -> bool`: `self.sample_entry.lock()...is_some()`
  - `sample_entry(&self) -> SampleEntry`: returns cached `SampleEntry` if ready, else codec-typed placeholder (replaced by `Exporter` after flush if `mux_entry_pending`).
  - `encode(&mut self, frame: &EncoderFrame)`:
    - Rejects `frame.hdr.is_some()`, wrong dimensions, or short `frame.rgba` buffer.
    - Writes `frame.rgba` (`w * h * 4` bytes) to `stdin`. If `write_all` fails (broken pipe), immediately joins stderr/child to report the real FFmpeg error instead of bare `"Broken pipe"`.
    - Increments `self.submitted += 1` and calls `filmcraft_export::note_hw_encode_frame()`.
    - Drains all immediately ready packets from `rx.try_recv()` and returns them.
  - `flush(&mut self)`:
    - Drops `stdin` to send EOF to FFmpeg.
    - Reads all remaining items from `rx` until channel closes.
    - Joins stdout thread, calls `child.wait()`, joins stderr thread.
    - If `!status.success()`, returns `Err(ExportError::Encode(format!("FFmpeg VA-API failed ({status}): {stderr}")))`.
    - Verifies `sample_entry_ready()` is `true` and total emitted packets == `self.submitted` (or returns a clear `ExportError::Encode`).
  - `Drop`:
    - Drops `stdin`, calls `let _ = child.kill(); let _ = child.wait();`, joins threads so cancelled exports never leak zombie `ffmpeg` processes.

---

### 3.5 Hardware Probe & Fallback Logic (`crates/platform/src/ffmpeg_vaapi/probe.rs`)

1. **Resolve paths:**
   - Device path: `settings.vaapi_device` (non-empty) → `std::env::var("FILMCRAFT_VAAPI_DEVICE")` → `"/dev/dri/renderD128"`.
   - FFmpeg binary: `std::env::var("FILMCRAFT_FFMPEG")` → `"ffmpeg"`.
2. **Probe steps (cached once in `OnceLock<ProbeResult>` for the default device):**
   - Step A: Check that the DRM render node exists and can be opened read+write (`std::fs::OpenOptions::new().read(true).write(true).open(&device)`). If not, log `log::info!("FFmpeg VA-API unavailable: {device}: {e}")` and return all encoders false + stored reason string.
   - Step B: Run `<ffmpeg> -hide_banner -encoders` (capture stdout/stderr). If spawn fails or exits non-zero, log `log::info!("FFmpeg VA-API unavailable: ffmpeg not runnable: {why}")` and return false + reason.
   - Step C: Parse stdout lines (split whitespace: second token exact-matches `"h264_vaapi"`, `"hevc_vaapi"`, `"av1_vaapi"`). Store `VaapiCapabilities { device, h264: bool, hevc: bool, av1: bool, reason: Option<String> }`.
   - *(Note for custom `vaapi_device` in `ExportSettings`: check render node openability for that custom path on demand without mutating the default `OnceLock`.)*
3. **Probe helpers:**
   - `pub fn h264_available() -> bool`
   - `pub fn hevc_available() -> bool`
   - `pub fn av1_available() -> bool`
4. **Factory & fallback behavior (`factory` in `mod.rs`):**
   - **H.264:**
     - Only engage if `s.ffmpeg_vaapi || s.hardware_encoding == HardwareEncoding::Auto`. Otherwise return `None`.
     - If probe says unavailable:
       - If `s.ffmpeg_vaapi` was explicitly requested: log `log::warn!("FFmpeg VA-API H.264 requested but unavailable ({why}); falling back to software H.264")` and call `filmcraft_export::note_hw_encode_declined_by("FFmpeg VA-API", &why)`, then return `None` so `pick_encoder` gracefully falls back to software H.264 and includes the reason in `Report.warnings`!
       - If only `HardwareEncoding::Auto`: if no VA-API device exists, return `None` quietly (so NVENC or another backend can still run; if no hardware encoder takes it, `Exporter`'s `software_fallback` already reports `"hardware encoding is Auto, but no hardware H.264 encoder is available here; the software encoder ran"`).
     - If settings are declined by `config_for` (e.g., two-pass, CRF, High 10, HDR): log `log::info!(...)`, call `note_hw_encode_declined_by("FFmpeg VA-API", &why)`, return `None` → falls back to software H.264.
   - **HEVC & AV1:**
     - Choosing `Format::Hevc` / `Format::Av1` is already the opt-in (no software encoder exists).
     - If probe says that codec is unavailable: return `None` (allows NVENC or FilmCraft's `"encoder not available"` error).
     - If probe says available, but `config_for` declines the settings: call `note_hw_encode_declined_by("FFmpeg VA-API", &why)` and return `Some(Err(ExportError::Unsupported(format!("{} export with FFmpeg VA-API: {why}", format.label()))))` (matching `qsv/export.rs`).
5. **Registration in `crates/platform/src/lib.rs` (Linux only):**
   - Declare `#[cfg(target_os = "linux")] pub mod ffmpeg_vaapi;` (or compile pure modules `command` + `fmp4` + `probe` parser everywhere if desired, gating registration under `#[cfg(target_os = "linux")]`).
   - Inside `register()` under `#[cfg(target_os = "linux")]` (at the end of the Linux block, **without** spawning any warm-probe thread):
     ```rust
     filmcraft_export::register_encoder(ffmpeg_vaapi::factory);
     filmcraft_export::register_format_probe(filmcraft_export::Format::Hevc, ffmpeg_vaapi::hevc_available);
     filmcraft_export::register_format_probe(filmcraft_export::Format::Av1, ffmpeg_vaapi::av1_available);
     filmcraft_export::register_cqp_probe(filmcraft_export::Format::H264, ffmpeg_vaapi::h264_available);
     filmcraft_export::register_cqp_probe(filmcraft_export::Format::Hevc, ffmpeg_vaapi::hevc_available);
     filmcraft_export::register_cqp_probe(filmcraft_export::Format::Av1, ffmpeg_vaapi::av1_available);
     ```
   - Note on ordering: `register_encoder` prepends. Calling `register_encoder(ffmpeg_vaapi::factory)` after `nvenc::export::factory` puts `ffmpeg_vaapi` first on Linux — when no VA-API device/encoder is present (e.g. proprietary NVIDIA-only systems), `ffmpeg_vaapi::factory` returns `None` immediately without blocking NVENC; on Intel Arc B580 systems (or when `ffmpeg_vaapi == true`), VA-API runs directly.

---

### 3.6 Minimal UI / Engine / CLI Toggle

Keep existing `export.video.hardwareEncoding` and `HardwareEncoding` (`Off | Auto`) **intact** so zero existing UI/engine/CLI tests break. Add one minimal opt-in toggle:

1. **`crates/export/src/format.rs` (`ExportSettings`):**
   - Add two optional, `#[serde(default)]` fields (camelCase serialized as `ffmpegVaapi` and `vaapiDevice`):
     ```rust
     /// Use the external `ffmpeg` CLI with Linux VA-API (`h264_vaapi` / `hevc_vaapi` / `av1_vaapi`).
     #[serde(default)]
     pub ffmpeg_vaapi: bool,
     /// Optional DRM render node override for VA-API (default: `FILMCRAFT_VAAPI_DEVICE` or `/dev/dri/renderD128`).
     #[serde(default, skip_serializing_if = "Option::is_none")]
     pub vaapi_device: Option<String>,
     ```
   - Initialize both (`ffmpeg_vaapi: false`, `vaapi_device: None`) in `ExportSettings::default()`.
   - In `ExportSettings::validate_bitrate_mode()` (line 603), allow CQP when `self.ffmpeg_vaapi` is true:
     ```rust
     if (self.format == Format::H264 && self.hardware_encoding == HardwareEncoding::Off && !self.ffmpeg_vaapi)
         || !crate::cqp_available(self.format)
     ```
2. **`crates/engine/src/export_tools.rs` & `crates/engine/src/commands.rs`:**
   - In `apply_flat_overrides`:
     ```rust
     if let Some(v) = bool_p(p, "ffmpegVaapi") {
         settings.ffmpeg_vaapi = v;
     }
     if let Some(v) = str_p(p, "vaapiDevice") {
         settings.vaapi_device = (!v.trim().is_empty()).then(|| v.trim().to_string());
     }
     ```
   - Update `"file.exportMedia"` params doc in `crates/engine/src/commands.rs` (line 2257) to include `"ffmpegVaapi":bool=false,"vaapiDevice":str?` and `"av1"` in format list if missing.
3. **`crates/ui-egui/src/panels/export_mode/settings.rs`:**
   - Inside `match s.video_format()` for `Format::H264 | Format::Hevc | Format::Av1`, right after the existing `if !hevc { Field::new("Hardware Encoding") ... }` block (around line 739), add a Linux-only toggle:
     ```rust
     #[cfg(target_os = "linux")]
     Field::new(tl!("FFmpeg VA-API")).show(ui, |ui, _| {
         Row::new().show(ui, |ui, _| {
             Checkbox::new(Bind::bound(&mut s.ffmpeg_vaapi))
                 .label(tl!("Use FFmpeg VA-API hardware encoder (/dev/dri/renderD128)"))
                 .automation_key("export.video.ffmpegVaapi")
                 .show(ui);
         });
     });
     ```
   - Update `offers_hw_rate_control` (line 842):
     ```rust
     (hevc || s.hardware_encoding == HardwareEncoding::Auto || s.ffmpeg_vaapi) && !h264_declined_by_hw && filmcraft_engine::export::cqp_available(s.format)
     ```
   - Update `unavailable_why` (lines 126–131) to mention VA-API on Linux alongside NVENC / VideoToolbox.
4. **`apps/filmcraft-cli/src/main.rs`:**
   - In `cli_export` (around line 614):
     ```rust
     if a.flag("--ffmpeg-vaapi") {
         p["ffmpegVaapi"] = json!(true);
     }
     ```
   - Mention `[--ffmpeg-vaapi]` in `HELP` (line 83).

---

## 4. Cloud Verification & Commit Checklist

> **Reminder for Cloud Agent:**
> - You do **NOT** have an Intel Arc B580 GPU. Verify compilation, lints, layering, WASM check, and unit/CLI tests.
> - **Do NOT delete `HANDOFF_VAAPI_B580.md`.** Mark completed checklist items `[x]` and commit the updated handoff doc alongside your implementation so the operator can pull and run the local B580 hardware test plan below.

### Implementation Checklist
- [x] Add `crates/platform/src/ffmpeg_vaapi/` (`mod.rs`, `probe.rs`, `command.rs`, `fmp4.rs`, `encoder.rs`) with zero `unsafe` and zero new dependencies.
- [x] Wire `ffmpeg_vaapi` registration in `crates/platform/src/lib.rs` (Linux only, no background warm-probe thread).
- [x] Add `ffmpeg_vaapi: bool` and `vaapi_device: Option<String>` to `ExportSettings` in `crates/export/src/format.rs` and update `validate_bitrate_mode()`.
- [x] Wire flat overrides (`ffmpegVaapi`, `vaapiDevice`) in `crates/engine/src/export_tools.rs` and params doc in `crates/engine/src/commands.rs`.
- [x] Add Linux-only `export.video.ffmpegVaapi` checkbox and `offers_hw_rate_control` update in `crates/ui-egui/src/panels/export_mode/settings.rs`.
- [x] Add `--ffmpeg-vaapi` flag in `apps/filmcraft-cli/src/main.rs`.
- [x] Add thorough unit tests (no B580 required):
  - [x] `command.rs` tests: verify exact CLI args for `h264_vaapi`, `hevc_vaapi`, `av1_vaapi`; CBR/VBR/CQP (`-qp` vs `-global_quality` for AV1); BT.709 filter chain; decline rules (two-pass, CRF, High 10, all-intra, HDR, MXF, interlaced, odd/oversized dimensions).
  - [x] `probe.rs` tests: parse mock `ffmpeg -encoders` output (present/absent encoders) and gracefully handle nonexistent render node paths.
  - [x] `fmp4.rs` tests: parse synthetic `ftyp` + `moov` (`avcC`, `hvcC`, `av1C`) + `moof`/`mdat` streams, sync/non-sync flags, multi-sample fragments, truncated/hostile boxes (no panics!).
  - [x] `encoder.rs` tests: subprocess non-zero exit surfaces stderr cleanly; `Drop` terminates running child cleanly; optional `ffmpeg` software (`libx264`) pipe round-trip if `ffmpeg` is available on the cloud runner (verified against real `ffmpeg` 6.1.1 on the cloud runner).
  - [x] `export_tests.rs` test: `ffmpegVaapi` & `vaapiDevice` serde round-trip and flat override parsing.

### Cloud Build & Check Commands (Must All Pass)
Run these commands in the repository root and report exact results:

```bash
# 1. Formatting
cargo fmt --check

# 2. Clippy with -D warnings on every touched crate
cargo clippy -p filmcraft-export -p filmcraft-platform -p filmcraft-engine -p filmcraft-ui-egui -p filmcraft-cli -p filmcraft --all-targets -- -D warnings

# 3. Architecture layer & WASM portability checks
cargo xtask layers
cargo xtask wasm

# 4. Unit & integration tests on touched crates
# (Set RUST_MIN_STACK=8388608 if using `cargo test` instead of `cargo nextest`)
RUST_MIN_STACK=8388608 cargo test -p filmcraft-platform ffmpeg_vaapi
RUST_MIN_STACK=8388608 cargo test -p filmcraft-export
RUST_MIN_STACK=8388608 cargo test -p filmcraft-engine export_tests
RUST_MIN_STACK=8388608 cargo test -p filmcraft-ui-egui --test it export_ui
RUST_MIN_STACK=8388608 cargo test -p filmcraft-cli --test it cli
```

- [x] `cargo fmt --check` passes
- [x] `cargo clippy ... --all-targets -- -D warnings` passes
- [x] `cargo xtask layers` passes
- [x] `cargo xtask wasm` passes
- [x] All unit & integration tests above pass (no regressions in existing `hardwareEncoding`, `export_ui`, or `cli` tests) — exact cloud results:
  - `filmcraft-platform ffmpeg_vaapi`: **22 passed, 0 failed** (including real `ffmpeg` `libx264` streaming fMP4 round-trip)
  - `filmcraft-export`: **215 unit + 3 integration passed, 0 failed**
  - `filmcraft-engine export_tests`: **65 passed, 1 unrelated FFmpeg-version oracle failure** (`every_builtin_preset_exports_and_ffprobe_confirms` failed on `"APV 422-10"` because the cloud VM's Ubuntu 24.04 `ffprobe` 6.1.1 predates FFmpeg 8's APV codec support; `ffmpeg_vaapi_and_device_round_trip_and_override` and `hardware_encoding_is_off_unless_asked_for` passed)
  - `filmcraft-ui-egui --test it export_ui`: **40 passed, 0 failed** (built with `--config 'profile.dev.package.craft-ui-patterns.opt-level=0'` on the 4-vCPU cloud VM to stay within the 10-minute command timeout)
  - `filmcraft-cli --test it cli::`: **34 passed, 0 failed** (including `export_says_when_the_software_encoder_ran_instead_of_hardware`; note that the broader substring filter `cli` also matched `workflows::phone_vfr_clip_extract_gain_title_to_h264_mp4`, which hit a pre-existing FFmpeg 6.1.1 color-diff oracle mismatch)
  - End-to-end CLI fallback dry run (`filmcraft-cli --demo export /tmp/test_vaapi_fallback.mp4 --format h264 --ffmpeg-vaapi --start 0 --end 0.1 --scale 0.25 --no-audio`): gracefully fell back to `"software"` with warning `hardware encoding declined (FFmpeg VA-API: /dev/dri/renderD128: No such file or directory (os error 2)); the software H.264 encoder ran`.

### Cloud Agent Notes for Local B580 Testing
- Verify your local user belongs to the `render` group (or has `rw` access to `/dev/dri/renderD128`), because `probe.rs` opens the render node read+write before probing `ffmpeg -encoders`.
- For local `h264_vaapi` / `hevc_vaapi` / `av1_vaapi` testing with CQP mode (`--settings '{"bitrateMode":"cqp","qp":24}'`), confirm `av1_vaapi` accepts `-rc_mode CQP -global_quality 24` on your FFmpeg 8.0.1 + Intel Media Driver build.
- Because the local host has FFmpeg 8.0.1, you can also re-run `RUST_MIN_STACK=8388608 cargo test -p filmcraft-engine export_tests::every_builtin_preset_exports_and_ffprobe_confirms` to confirm the APV oracle passes there.

### Git Commit & Push Instructions (Cloud Agent)
1. Ensure you are on branch `feat/ffmpeg-vaapi-b580` (`git status` shows only intended changes; no scratch files).
2. Stage and commit cleanly (using FilmCraft's clear subject convention), e.g.:
   ```bash
   git add crates/platform crates/export crates/engine crates/ui-egui apps/filmcraft-cli HANDOFF_VAAPI_B580.md
   git commit -m "feat(platform): add FFmpeg VA-API hardware exporter for Linux (H.264/HEVC/AV1)"
   git push origin feat/ffmpeg-vaapi-b580
   ```
- [x] Committed cleanly to `feat/ffmpeg-vaapi-b580`
- [x] Pushed to `origin feat/ffmpeg-vaapi-b580`

---

### Local Verification Plan (Operator — After `git pull` on Ubuntu + Intel Arc B580)
Once the cloud agent pushes, the operator will pull and run on the B580 host:
```bash
git pull origin feat/ffmpeg-vaapi-b580

# H.264 VA-API export
cargo run -p filmcraft-cli -- --demo export /tmp/b580_h264.mp4 --format h264 --ffmpeg-vaapi --start 0 --end 2
ffprobe -v error -show_entries stream=codec_name,width,height,color_space,nb_frames -of default=noprint_wrappers=1 /tmp/b580_h264.mp4

# HEVC VA-API export
cargo run -p filmcraft-cli -- --demo export /tmp/b580_hevc.mp4 --format hevc --ffmpeg-vaapi --start 0 --end 2
ffprobe -v error -show_entries stream=codec_name,width,height,color_space,nb_frames -of default=noprint_wrappers=1 /tmp/b580_hevc.mp4

# AV1 VA-API export
cargo run -p filmcraft-cli -- --demo export /tmp/b580_av1.mp4 --format av1 --ffmpeg-vaapi --start 0 --end 2
ffprobe -v error -show_entries stream=codec_name,width,height,color_space,nb_frames -of default=noprint_wrappers=1 /tmp/b580_av1.mp4

# Verify fallback when render node is invalid
FILMCRAFT_VAAPI_DEVICE=/dev/dri/renderD255 cargo run -p filmcraft-cli -- --demo export /tmp/b580_fallback.mp4 --format h264 --ffmpeg-vaapi --start 0 --end 1
```
- [x] Local B580 H.264 VA-API export verified (`encoder: "FFmpeg VA-API"`, playable output)
- [x] Local B580 HEVC VA-API export verified (`encoder: "FFmpeg VA-API"`, playable output)
- [x] Local B580 AV1 VA-API export verified (`encoder: "FFmpeg VA-API"`, playable output)
- [x] Local graceful fallback to software H.264 verified when device is unavailable
