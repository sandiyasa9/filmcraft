//! Streaming ISO BMFF (`ftyp`/`moov`/`moof`/`mdat`) parser for FFmpeg fragmented MP4 output.
//!
//! Reads boxes incrementally from any [`std::io::Read`] stream (typically `ffmpeg`'s `stdout`
//! pipe), extracts the codec [`SampleEntry`] from `moov`, and yields [`EncodedPacket`]s from each
//! `moof` + `mdat` fragment pair in O(1) memory per fragment with full bounds checking and zero
//! panics on hostile or truncated input.

use std::io::Read;

use filmcraft_export::{ColorSignal, EncodedPacket};
use filmcraft_isobmff::{Av1Config, AvcConfig, HevcConfig, SampleEntry};

use super::VaapiCodec;

/// Safety cap on a single ISO BMFF box payload allocation (128 MiB).
pub const MAX_BOX_BYTES: usize = 128 * 1024 * 1024;

/// Safety cap on sample count inside a single `trun` box to prevent OOM on malformed headers.
const MAX_SAMPLES_PER_TRUN: usize = 65_536;

/// ISO/IEC 14496-12 `VisualSampleEntry` fixed payload size before child configuration boxes.
const VISUAL_SAMPLE_ENTRY_HEADER_LEN: usize = 78;

/// Metadata for a single sample described by a `moof` (`tfhd` + `trun`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SampleMeta {
    pub size: usize,
    pub is_key: bool,
}

/// Read one top-level ISO BMFF box `(fourcc, payload)` from `reader`.
///
/// Returns `Ok(None)` on clean EOF at a box boundary, `Err` on truncated headers/payloads or
/// boxes exceeding [`MAX_BOX_BYTES`].
pub(crate) fn read_box<R: Read>(reader: &mut R) -> Result<Option<([u8; 4], Vec<u8>)>, String> {
    let mut header = [0u8; 8];
    if !read_exact_or_clean_eof(reader, &mut header)? {
        return Ok(None);
    }
    let size32 = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
    let fourcc = [header[4], header[5], header[6], header[7]];

    let payload = match size32 {
        0 => read_to_eof_capped(reader, fourcc)?,
        1 => {
            let mut ext = [0u8; 8];
            reader.read_exact(&mut ext).map_err(|e| format!("truncated extended box size for {}: {e}", fmt_fourcc(fourcc)))?;
            let size64 = u64::from_be_bytes(ext);
            let payload_len = size64.checked_sub(16).ok_or_else(|| format!("invalid extended box size {size64} for {}", fmt_fourcc(fourcc)))?;
            read_payload_capped(reader, fourcc, payload_len)?
        }
        2..=7 => return Err(format!("invalid box size {size32} for {}", fmt_fourcc(fourcc))),
        n => read_payload_capped(reader, fourcc, u64::from(n - 8))?,
    };
    Ok(Some((fourcc, payload)))
}

fn read_exact_or_clean_eof<R: Read>(reader: &mut R, buf: &mut [u8]) -> Result<bool, String> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) if filled == 0 => return Ok(false),
            Ok(0) => return Err(format!("truncated ISO BMFF box header ({filled}/{} bytes)", buf.len())),
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("reading ISO BMFF box header: {e}")),
        }
    }
    Ok(true)
}

fn read_payload_capped<R: Read>(reader: &mut R, fourcc: [u8; 4], payload_len: u64) -> Result<Vec<u8>, String> {
    let len = usize::try_from(payload_len)
        .ok()
        .filter(|&n| n <= MAX_BOX_BYTES)
        .ok_or_else(|| format!("ISO BMFF box {} payload ({payload_len} bytes) exceeds {MAX_BOX_BYTES}-byte limit", fmt_fourcc(fourcc)))?;
    // Cap initial allocation so a hostile header on a short stream fails at EOF without OOM.
    let mut buf = Vec::with_capacity(len.min(64 * 1024));
    reader.take(payload_len).read_to_end(&mut buf).map_err(|e| format!("reading ISO BMFF box {}: {e}", fmt_fourcc(fourcc)))?;
    if buf.len() != len {
        return Err(format!("truncated ISO BMFF box {} ({}/{} bytes)", fmt_fourcc(fourcc), buf.len(), len));
    }
    Ok(buf)
}

fn read_to_eof_capped<R: Read>(reader: &mut R, fourcc: [u8; 4]) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    let limit = (MAX_BOX_BYTES as u64).saturating_add(1);
    reader.take(limit).read_to_end(&mut buf).map_err(|e| format!("reading open-ended box {}: {e}", fmt_fourcc(fourcc)))?;
    if buf.len() > MAX_BOX_BYTES {
        return Err(format!("open-ended ISO BMFF box {} exceeds {MAX_BOX_BYTES}-byte limit", fmt_fourcc(fourcc)));
    }
    Ok(buf)
}

fn fmt_fourcc(fourcc: [u8; 4]) -> String {
    let s: String = fourcc.iter().map(|&b| if b.is_ascii_graphic() { b as char } else { '?' }).collect();
    format!("'{s}'")
}

/// Cursor for iterating child ISO BMFF boxes within an in-memory container slice.
struct BoxSliceIter<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> BoxSliceIter<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn next_box(&mut self) -> Result<Option<([u8; 4], &'a [u8])>, String> {
        if self.pos == self.data.len() {
            return Ok(None);
        }
        let rem = self.data.get(self.pos..).ok_or_else(|| "box cursor out of bounds".to_string())?;
        if rem.len() < 8 {
            return Err("truncated child ISO BMFF box header".into());
        }
        let size32 = u32::from_be_bytes([rem[0], rem[1], rem[2], rem[3]]);
        let fourcc = [rem[4], rem[5], rem[6], rem[7]];
        let (header_len, total_len) = match size32 {
            0 => (8usize, rem.len()),
            1 => {
                if rem.len() < 16 {
                    return Err(format!("truncated extended child box {}", fmt_fourcc(fourcc)));
                }
                let size64 = u64::from_be_bytes([rem[8], rem[9], rem[10], rem[11], rem[12], rem[13], rem[14], rem[15]]);
                let total = usize::try_from(size64).map_err(|_| format!("overflow in child box {} size", fmt_fourcc(fourcc)))?;
                if total < 16 {
                    return Err(format!("invalid extended child box {} size {total}", fmt_fourcc(fourcc)));
                }
                (16usize, total)
            }
            2..=7 => return Err(format!("invalid child box {} size {size32}", fmt_fourcc(fourcc))),
            n => (8usize, n as usize),
        };
        if total_len > rem.len() {
            return Err(format!("child box {} ({total_len} bytes) extends past parent ({} bytes left)", fmt_fourcc(fourcc), rem.len()));
        }
        let payload = &rem[header_len..total_len];
        self.pos += total_len;
        Ok(Some((fourcc, payload)))
    }
}

fn find_child<'a>(container: &'a [u8], target: &[u8; 4]) -> Result<Option<&'a [u8]>, String> {
    let mut iter = BoxSliceIter::new(container);
    while let Some((fourcc, payload)) = iter.next_box()? {
        if &fourcc == target {
            return Ok(Some(payload));
        }
    }
    Ok(None)
}

/// Extract the video [`SampleEntry`] from an init segment's `moov` payload.
pub(crate) fn parse_moov_sample_entry(moov: &[u8], codec: VaapiCodec, width: u32, height: u32, signal: ColorSignal) -> Result<SampleEntry, String> {
    let mut tracks = BoxSliceIter::new(moov);
    let mut last_err = None;
    while let Some((fourcc, trak)) = tracks.next_box()? {
        if &fourcc != b"trak" {
            continue;
        }
        match parse_trak_sample_entry(trak, codec, width, height, signal) {
            Ok(entry) => return Ok(entry),
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| "moov box contains no video trak".into()))
}

fn parse_trak_sample_entry(trak: &[u8], codec: VaapiCodec, width: u32, height: u32, signal: ColorSignal) -> Result<SampleEntry, String> {
    let mdia = find_child(trak, b"mdia")?.ok_or_else(|| "trak missing mdia".to_string())?;
    let minf = find_child(mdia, b"minf")?.ok_or_else(|| "mdia missing minf".to_string())?;
    let stbl = find_child(minf, b"stbl")?.ok_or_else(|| "minf missing stbl".to_string())?;
    let stsd = find_child(stbl, b"stsd")?.ok_or_else(|| "stbl missing stsd".to_string())?;
    parse_stsd(stsd, codec, width, height, signal)
}

fn parse_stsd(stsd: &[u8], codec: VaapiCodec, width: u32, height: u32, signal: ColorSignal) -> Result<SampleEntry, String> {
    if stsd.len() < 8 {
        return Err("truncated stsd box".into());
    }
    let entry_count = u32::from_be_bytes([stsd[4], stsd[5], stsd[6], stsd[7]]);
    if entry_count == 0 {
        return Err("stsd box has zero sample entries".into());
    }
    let mut entries = BoxSliceIter::new(&stsd[8..]);
    let (entry_fourcc, entry_payload) = entries.next_box()?.ok_or_else(|| "stsd box missing sample entry".to_string())?;
    validate_entry_fourcc(codec, entry_fourcc)?;
    let children = entry_payload
        .get(VISUAL_SAMPLE_ENTRY_HEADER_LEN..)
        .ok_or_else(|| format!("{} sample entry shorter than {VISUAL_SAMPLE_ENTRY_HEADER_LEN} bytes", fmt_fourcc(entry_fourcc)))?;

    let w16 = u16::try_from(width).unwrap_or(u16::MAX);
    let h16 = u16::try_from(height).unwrap_or(u16::MAX);
    let mut entry = match codec {
        VaapiCodec::H264 => {
            let avcc = find_child(children, b"avcC")?.ok_or_else(|| "H.264 sample entry missing avcC box".to_string())?;
            let cfg = AvcConfig::parse(avcc).map_err(|e| format!("invalid avcC box: {e}"))?;
            SampleEntry::avc(cfg, w16, h16)
        }
        VaapiCodec::Hevc => {
            let hvcc = find_child(children, b"hvcC")?.ok_or_else(|| "HEVC sample entry missing hvcC box".to_string())?;
            let cfg = HevcConfig::parse(hvcc).map_err(|e| format!("invalid hvcC box: {e}"))?;
            SampleEntry::hevc(cfg, w16, h16)
        }
        VaapiCodec::Av1 => {
            let av1c = find_child(children, b"av1C")?.ok_or_else(|| "AV1 sample entry missing av1C box".to_string())?;
            let cfg = Av1Config::parse(av1c).map_err(|e| format!("invalid av1C box: {e}"))?;
            SampleEntry::av1(cfg, w16, h16)
        }
    };
    signal.apply_to(&mut entry, false);
    Ok(entry)
}

fn validate_entry_fourcc(codec: VaapiCodec, fourcc: [u8; 4]) -> Result<(), String> {
    let ok = match codec {
        VaapiCodec::H264 => matches!(&fourcc, b"avc1" | b"avc3"),
        VaapiCodec::Hevc => matches!(&fourcc, b"hvc1" | b"hev1"),
        VaapiCodec::Av1 => &fourcc == b"av01",
    };
    if ok { Ok(()) } else { Err(format!("unexpected sample entry {} for {} stream", fmt_fourcc(fourcc), codec.label())) }
}

#[derive(Default)]
struct TfhdDefaults {
    default_sample_size: Option<u32>,
    default_sample_flags: Option<u32>,
}

fn read_u32_be(data: &[u8], pos: &mut usize, label: &str) -> Result<u32, String> {
    let end = pos.checked_add(4).ok_or_else(|| format!("{label}: offset overflow"))?;
    let bytes = data.get(*pos..end).ok_or_else(|| format!("truncated {label}"))?;
    *pos = end;
    Ok(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn skip_bytes(data: &[u8], pos: &mut usize, count: usize, label: &str) -> Result<(), String> {
    let end = pos.checked_add(count).ok_or_else(|| format!("{label}: offset overflow"))?;
    if end > data.len() {
        return Err(format!("truncated {label}"));
    }
    *pos = end;
    Ok(())
}

fn parse_tfhd(payload: &[u8]) -> Result<TfhdDefaults, String> {
    if payload.len() < 8 {
        return Err("truncated tfhd box".into());
    }
    let flags = u32::from_be_bytes([0, payload[1], payload[2], payload[3]]);
    let mut pos = 8usize;
    if (flags & 0x0000_0001) != 0 {
        skip_bytes(payload, &mut pos, 8, "tfhd base_data_offset")?;
    }
    if (flags & 0x0000_0002) != 0 {
        skip_bytes(payload, &mut pos, 4, "tfhd sample_description_index")?;
    }
    if (flags & 0x0000_0008) != 0 {
        skip_bytes(payload, &mut pos, 4, "tfhd default_sample_duration")?;
    }
    let default_sample_size = if (flags & 0x0000_0010) != 0 { Some(read_u32_be(payload, &mut pos, "tfhd default_sample_size")?) } else { None };
    let default_sample_flags = if (flags & 0x0000_0020) != 0 { Some(read_u32_be(payload, &mut pos, "tfhd default_sample_flags")?) } else { None };
    Ok(TfhdDefaults { default_sample_size, default_sample_flags })
}

fn parse_trun(payload: &[u8], defaults: &TfhdDefaults, out: &mut Vec<SampleMeta>) -> Result<(), String> {
    if payload.len() < 8 {
        return Err("truncated trun box".into());
    }
    let flags = u32::from_be_bytes([0, payload[1], payload[2], payload[3]]);
    let sample_count = u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]) as usize;
    if sample_count > MAX_SAMPLES_PER_TRUN {
        return Err(format!("trun sample_count ({sample_count}) exceeds {MAX_SAMPLES_PER_TRUN} limit"));
    }
    let mut pos = 8usize;
    if (flags & 0x0000_0001) != 0 {
        skip_bytes(payload, &mut pos, 4, "trun data_offset")?;
    }
    let first_sample_flags = if (flags & 0x0000_0004) != 0 { Some(read_u32_be(payload, &mut pos, "trun first_sample_flags")?) } else { None };

    let has_duration = (flags & 0x0000_0100) != 0;
    let has_size = (flags & 0x0000_0200) != 0;
    let has_flags = (flags & 0x0000_0400) != 0;
    let has_cto = (flags & 0x0000_0800) != 0;
    let entry_bytes = 4usize * (usize::from(has_duration) + usize::from(has_size) + usize::from(has_flags) + usize::from(has_cto));
    let needed = sample_count.checked_mul(entry_bytes).ok_or_else(|| "trun size overflow".to_string())?;
    if payload.len().saturating_sub(pos) < needed {
        return Err(format!("truncated trun sample table (need {needed} bytes, have {})", payload.len().saturating_sub(pos)));
    }

    out.reserve(sample_count);
    for i in 0..sample_count {
        if has_duration {
            skip_bytes(payload, &mut pos, 4, "trun sample_duration")?;
        }
        let per_sample_size = if has_size { Some(read_u32_be(payload, &mut pos, "trun sample_size")?) } else { None };
        let per_sample_flags = if has_flags { Some(read_u32_be(payload, &mut pos, "trun sample_flags")?) } else { None };
        if has_cto {
            skip_bytes(payload, &mut pos, 4, "trun sample_composition_time_offset")?;
        }

        let size_u32 = per_sample_size.or(defaults.default_sample_size).ok_or_else(|| "trun sample has neither per-sample nor default size".to_string())?;
        let size = usize::try_from(size_u32).map_err(|_| "trun sample size overflow".to_string())?;
        let sample_flags = if i == 0 {
            first_sample_flags.or(per_sample_flags).or(defaults.default_sample_flags).unwrap_or(0)
        } else {
            per_sample_flags.or(defaults.default_sample_flags).unwrap_or(0)
        };
        // ISO/IEC 14496-12 §8.8.3.1: bit 16 (0x0001_0000) is `sample_is_non_sync_sample`.
        let is_key = (sample_flags & 0x0001_0000) == 0;
        out.push(SampleMeta { size, is_key });
    }
    Ok(())
}

/// Parse sample metadata (`size`, `is_key`) from a `moof` box payload.
pub(crate) fn parse_moof(moof: &[u8]) -> Result<Vec<SampleMeta>, String> {
    let mut samples = Vec::new();
    let mut moof_iter = BoxSliceIter::new(moof);
    while let Some((fourcc, traf)) = moof_iter.next_box()? {
        if &fourcc != b"traf" {
            continue;
        }
        let mut defaults = TfhdDefaults::default();
        let mut truns = Vec::new();
        let mut traf_iter = BoxSliceIter::new(traf);
        while let Some((child_fourcc, child_payload)) = traf_iter.next_box()? {
            match &child_fourcc {
                b"tfhd" => defaults = parse_tfhd(child_payload)?,
                b"trun" => truns.push(child_payload),
                _ => {}
            }
        }
        for trun in truns {
            parse_trun(trun, &defaults, &mut samples)?;
        }
    }
    Ok(samples)
}

/// Slice sequential [`EncodedPacket`]s from an `mdat` payload according to `samples`.
pub(crate) fn slice_mdat(samples: &[SampleMeta], mdat: &[u8], duration: u32) -> Result<Vec<EncodedPacket>, String> {
    let mut packets = Vec::with_capacity(samples.len());
    let mut offset = 0usize;
    for sample in samples {
        let end = offset.checked_add(sample.size).ok_or_else(|| "mdat sample offset overflow".to_string())?;
        let slice = mdat.get(offset..end).ok_or_else(|| format!("mdat shorter than moof sample table (need {end} bytes, have {})", mdat.len()))?;
        packets.push(EncodedPacket { data: slice.to_vec(), key: sample.is_key, duration, composition_offset: 0 });
        offset = end;
    }
    Ok(packets)
}

/// Stream parameters for [`read_fmp4_stream`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct Fmp4StreamParams {
    pub codec: VaapiCodec,
    pub width: u32,
    pub height: u32,
    pub sample_duration: u32,
    pub signal: ColorSignal,
}

/// Stream-parse fragmented MP4 boxes from `reader`, invoking `on_entry` when `moov` arrives and
/// `on_packet` for every encoded sample extracted from `moof` + `mdat` pairs.
///
/// Stops early if `on_packet` returns `false` (receiver dropped).
pub(crate) fn read_fmp4_stream<R: Read>(
    reader: &mut R,
    params: Fmp4StreamParams,
    mut on_entry: impl FnMut(SampleEntry),
    mut on_packet: impl FnMut(EncodedPacket) -> bool,
) -> Result<(), String> {
    let mut pending: Option<Vec<SampleMeta>> = None;
    while let Some((fourcc, payload)) = read_box(reader)? {
        match &fourcc {
            b"moov" => {
                let entry = parse_moov_sample_entry(&payload, params.codec, params.width, params.height, params.signal)?;
                on_entry(entry);
            }
            b"moof" => {
                if pending.as_ref().is_some_and(|s| !s.is_empty()) {
                    return Err("received a second moof box before mdat".into());
                }
                pending = Some(parse_moof(&payload)?);
            }
            b"mdat" => {
                let samples = pending.take().unwrap_or_default();
                if samples.is_empty() && !payload.is_empty() {
                    return Err("received non-empty mdat box without preceding moof".into());
                }
                for packet in slice_mdat(&samples, &payload, params.sample_duration)? {
                    if !on_packet(packet) {
                        return Ok(());
                    }
                }
            }
            b"ftyp" | b"free" | b"skip" | b"mfra" | b"styp" | b"sidx" => {}
            _ => {}
        }
    }
    if pending.as_ref().is_some_and(|s| !s.is_empty()) {
        return Err("stream ended after moof without matching mdat".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use filmcraft_isobmff::{CodecConfig, ColorInfo};

    use super::*;

    fn make_box(fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let size = (8 + payload.len()) as u32;
        let mut out = Vec::with_capacity(size as usize);
        out.extend_from_slice(&size.to_be_bytes());
        out.extend_from_slice(fourcc);
        out.extend_from_slice(payload);
        out
    }

    fn make_full_box(fourcc: &[u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
        let mut payload = Vec::with_capacity(4 + body.len());
        payload.push(version);
        payload.extend_from_slice(&flags.to_be_bytes()[1..4]);
        payload.extend_from_slice(body);
        make_box(fourcc, &payload)
    }

    fn make_moov(sample_fourcc: &[u8; 4], cfg_fourcc: &[u8; 4], cfg_payload: &[u8]) -> Vec<u8> {
        let mut entry_payload = vec![0u8; VISUAL_SAMPLE_ENTRY_HEADER_LEN];
        entry_payload.extend_from_slice(&make_box(cfg_fourcc, cfg_payload));
        let sample_entry = make_box(sample_fourcc, &entry_payload);

        let mut stsd_body = Vec::new();
        stsd_body.extend_from_slice(&1u32.to_be_bytes());
        stsd_body.extend_from_slice(&sample_entry);
        let stsd = make_full_box(b"stsd", 0, 0, &stsd_body);
        let stbl = make_box(b"stbl", &stsd);
        let minf = make_box(b"minf", &stbl);
        let mdia = make_box(b"mdia", &minf);
        let trak = make_box(b"trak", &mdia);
        make_box(b"moov", &trak)
    }

    fn make_moof_and_mdat(
        tfhd_default_size: Option<u32>,
        tfhd_default_flags: Option<u32>,
        first_sample_flags: Option<u32>,
        samples: &[(Option<u32>, Option<u32>, &[u8])],
    ) -> Vec<u8> {
        let mut tfhd_flags = 0u32;
        let mut tfhd_body = Vec::new();
        tfhd_body.extend_from_slice(&1u32.to_be_bytes()); // track_id
        if let Some(sz) = tfhd_default_size {
            tfhd_flags |= 0x0000_0010;
            tfhd_body.extend_from_slice(&sz.to_be_bytes());
        }
        if let Some(fl) = tfhd_default_flags {
            tfhd_flags |= 0x0000_0020;
            tfhd_body.extend_from_slice(&fl.to_be_bytes());
        }
        let tfhd = make_full_box(b"tfhd", 0, tfhd_flags, &tfhd_body);

        let has_sizes = samples.iter().any(|(sz, _, _)| sz.is_some());
        let has_flags = samples.iter().any(|(_, fl, _)| fl.is_some());
        let mut trun_flags = 0x0000_0001u32; // data_offset present
        if first_sample_flags.is_some() {
            trun_flags |= 0x0000_0004;
        }
        if has_sizes {
            trun_flags |= 0x0000_0200;
        }
        if has_flags {
            trun_flags |= 0x0000_0400;
        }
        let mut trun_body = Vec::new();
        trun_body.extend_from_slice(&(samples.len() as u32).to_be_bytes());
        trun_body.extend_from_slice(&0u32.to_be_bytes()); // dummy data_offset
        if let Some(fl) = first_sample_flags {
            trun_body.extend_from_slice(&fl.to_be_bytes());
        }
        let mut mdat_payload = Vec::new();
        for &(sz, fl, bytes) in samples {
            if has_sizes {
                trun_body.extend_from_slice(&sz.unwrap_or(bytes.len() as u32).to_be_bytes());
            }
            if has_flags {
                trun_body.extend_from_slice(&fl.unwrap_or(0).to_be_bytes());
            }
            mdat_payload.extend_from_slice(bytes);
        }
        let trun = make_full_box(b"trun", 0, trun_flags, &trun_body);
        let mut traf_payload = Vec::new();
        traf_payload.extend_from_slice(&tfhd);
        traf_payload.extend_from_slice(&trun);
        let traf = make_box(b"traf", &traf_payload);
        let mut out = make_box(b"moof", &traf);
        out.extend_from_slice(&make_box(b"mdat", &mdat_payload));
        out
    }

    #[test]
    fn parses_avc_hevc_and_av1_init_segments_with_bt709_colr() {
        let avc_cfg = AvcConfig::new(vec![vec![0x67, 0x64, 0x00, 0x1F]], vec![vec![0x68, 0xEE, 0x3C, 0x80]], 4);
        let moov_avc = make_moov(b"avc1", b"avcC", &avc_cfg.to_bytes());
        let mut entry = None;
        let params = Fmp4StreamParams { codec: VaapiCodec::H264, width: 1920, height: 1080, sample_duration: 1, signal: ColorSignal::default() };
        read_fmp4_stream(&mut Cursor::new(moov_avc), params, |e| entry = Some(e), |_| true).unwrap();
        let entry = entry.expect("avc entry");
        assert!(matches!(entry.codec, CodecConfig::Avc(_)));
        assert_eq!(entry.video.as_ref().and_then(|v| v.color.clone()), Some(ColorInfo::Nclx { primaries: 1, transfer: 1, matrix: 1, full_range: false }));

        let hevc_cfg = HevcConfig::default();
        let moov_hevc = make_moov(b"hvc1", b"hvcC", &hevc_cfg.to_bytes());
        let mut entry = None;
        let params = Fmp4StreamParams { codec: VaapiCodec::Hevc, width: 1920, height: 1080, sample_duration: 1, signal: ColorSignal::default() };
        read_fmp4_stream(&mut Cursor::new(moov_hevc), params, |e| entry = Some(e), |_| true).unwrap();
        assert!(matches!(entry.expect("hevc entry").codec, CodecConfig::Hevc(_)));

        let av1_cfg = Av1Config {
            seq_profile: 0,
            seq_level_idx_0: 8,
            seq_tier_0: false,
            high_bitdepth: false,
            twelve_bit: false,
            monochrome: false,
            chroma_subsampling_x: true,
            chroma_subsampling_y: true,
            chroma_sample_position: 0,
            initial_presentation_delay_minus_one: None,
            config_obus: vec![0x0A, 0x02, 0x00, 0x00],
        };
        let moov_av1 = make_moov(b"av01", b"av1C", &av1_cfg.to_bytes());
        let mut entry = None;
        let params = Fmp4StreamParams { codec: VaapiCodec::Av1, width: 1920, height: 1080, sample_duration: 1, signal: ColorSignal::default() };
        read_fmp4_stream(&mut Cursor::new(moov_av1), params, |e| entry = Some(e), |_| true).unwrap();
        assert!(matches!(entry.expect("av1 entry").codec, CodecConfig::Av1(_)));
    }

    #[test]
    fn parses_single_and_multi_sample_fragments_with_sync_and_non_sync_flags() {
        let avc_cfg = AvcConfig::new(vec![vec![0x67, 0x64, 0x00, 0x1F]], vec![vec![0x68, 0xEE]], 4);
        let mut stream = make_box(b"ftyp", b"iso5\0\0\0\0iso5");
        stream.extend_from_slice(&make_moov(b"avc1", b"avcC", &avc_cfg.to_bytes()));
        // Fragment 1: 1 sync keyframe using tfhd default_sample_size and default_sample_flags
        stream.extend_from_slice(&make_moof_and_mdat(Some(4), Some(0x0200_0000), None, &[(None, None, &[1, 2, 3, 4])]));
        // Fragment 2: multi-sample with first_sample_flags = sync (0), later samples non-sync (0x0001_0000) via tfhd default
        stream.extend_from_slice(&make_moof_and_mdat(
            None,
            Some(0x0101_0000),
            Some(0x0200_0000),
            &[(Some(3), None, &[10, 11, 12]), (Some(5), None, &[20, 21, 22, 23, 24])],
        ));
        // Fragment 3: explicit per-sample flags
        stream.extend_from_slice(&make_moof_and_mdat(None, None, None, &[(Some(2), Some(0x0001_0000), &[30, 31]), (Some(2), Some(0x0200_0000), &[40, 41])]));
        stream.extend_from_slice(&make_box(b"mfra", b""));

        let mut entry = None;
        let mut packets = Vec::new();
        let params = Fmp4StreamParams { codec: VaapiCodec::H264, width: 640, height: 360, sample_duration: 1001, signal: ColorSignal::default() };
        read_fmp4_stream(
            &mut Cursor::new(stream),
            params,
            |e| entry = Some(e),
            |p| {
                packets.push(p);
                true
            },
        )
        .unwrap();

        assert!(entry.is_some());
        assert_eq!(packets.len(), 5);
        assert_eq!((&packets[0].data[..], packets[0].key, packets[0].duration), (&[1, 2, 3, 4][..], true, 1001));
        assert_eq!((&packets[1].data[..], packets[1].key), (&[10, 11, 12][..], true));
        assert_eq!((&packets[2].data[..], packets[2].key), (&[20, 21, 22, 23, 24][..], false));
        assert_eq!((&packets[3].data[..], packets[3].key), (&[30, 31][..], false));
        assert_eq!((&packets[4].data[..], packets[4].key), (&[40, 41][..], true));
    }

    #[test]
    fn hostile_and_truncated_boxes_return_err_without_panicking() {
        let params = Fmp4StreamParams { codec: VaapiCodec::H264, width: 640, height: 360, sample_duration: 1, signal: ColorSignal::default() };
        let hostile_inputs: &[&[u8]] = &[
            // Truncated 8-byte box header
            &[0, 0, 0, 16, b'm'],
            // Box size < 8 (size == 4)
            &[0, 0, 0, 4, b'm', b'o', b'o', b'v'],
            // Extended size < 16
            &[0, 0, 0, 1, b'm', b'o', b'o', b'v', 0, 0, 0, 0, 0, 0, 0, 12],
            // Huge box exceeding MAX_BOX_BYTES
            &[0x7F, 0xFF, 0xFF, 0xFF, b'm', b'd', b'a', b't'],
            // Claimed 100 bytes, truncated after 2
            &[0, 0, 0, 100, b'm', b'o', b'o', b'v', 1, 2],
            // Non-empty mdat with no preceding moof
            &[0, 0, 0, 12, b'm', b'd', b'a', b't', 1, 2, 3, 4],
        ];
        for bytes in hostile_inputs {
            let res = std::panic::catch_unwind(|| read_fmp4_stream(&mut Cursor::new(*bytes), params, |_| {}, |_| true));
            assert!(res.is_ok(), "parser panicked on hostile input {bytes:?}");
            assert!(res.unwrap().is_err(), "parser accepted hostile input {bytes:?}");
        }

        // Hostile trun claiming u32::MAX samples
        let mut bad_trun_body = Vec::new();
        bad_trun_body.extend_from_slice(&u32::MAX.to_be_bytes());
        let bad_trun = make_full_box(b"trun", 0, 0x0000_0200, &bad_trun_body);
        let bad_moof = make_box(b"moof", &make_box(b"traf", &bad_trun));
        assert!(parse_moof(&bad_moof[8..]).is_err());
    }
}
