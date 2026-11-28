//! A native, dependency-free **MPEG-TS** ([`MpegTsMuxer`]) implementing
//! [`Muxer`](super::Muxer).
//!
//! Unlike [`PassthroughMuxer`](super::PassthroughMuxer), this produces a real,
//! player-compatible transport stream: 188-byte packets, a Program Association
//! Table (PAT) and Program Map Table (PMT) at every segment boundary, PES
//! packetization with 90 kHz PTS/DTS, and a PCR carried on each keyframe. The
//! output is exactly what an HLS player expects from a `.ts` segment, so it
//! drops straight into [`HlsSegmenter`](super::HlsSegmenter).
//!
//! Carries **H.264** (`stream_type` 0x1B) or **H.265/HEVC** (0x24) video plus
//! **AAC-ADTS** audio; the video codec is learned from the first frame and the
//! PMT is emitted to match.
//!
//! Gated behind the `mpegts` feature (which implies `hls` + `codec-h264`).
//!
//! ## Expected elementary-stream format
//!
//! The muxer is a pure container — it does not transcode. Frames must arrive in
//! the elementary form TS carries natively:
//!
//! * **Video (H.264)** — Annex-B (`00 00 00 01` start codes). Keyframes should
//!   already carry their SPS/PPS (the [`rtmp`](crate::protocol::rtmp) handler
//!   emits frames in exactly this shape).
//! * **Audio (AAC)** — raw access units plus a leading `CONFIG`
//!   (AudioSpecificConfig) frame, as RTMP/fMP4 deliver them; the muxer wraps each
//!   AU in a 7-byte ADTS header (already-ADTS input is passed through).
//!
//! ```no_run
//! # #[cfg(all(feature = "mpegts", feature = "storage-fs"))]
//! # async fn demo(handle: arcly_stream::StreamHandle) -> arcly_stream::Result<()> {
//! use arcly_stream::packager::{HlsSegmenter, MpegTsMuxer, Packager};
//! use arcly_stream::storage::FsStorage;
//!
//! let mut seg = HlsSegmenter::new(
//!     MpegTsMuxer::new(),
//!     FsStorage::new("/var/hls"),
//!     "live/cam",
//!     6, // target segment duration (s)
//!     5, // live window (segments)
//! );
//! let mut sub = handle.subscribe_resilient();
//! while let Some(frame) = sub.recv().await {
//!     seg.push(&frame).await?;
//! }
//! seg.finish().await?;
//! # Ok(())
//! # }
//! ```

use super::Muxer;
use crate::{CodecId, MediaFrame, Result};
use bytes::{BufMut, Bytes, BytesMut};

// ── PID / stream-type assignments ───────────────────────────────────────────

const TS_PACKET_LEN: usize = 188;
const SYNC_BYTE: u8 = 0x47;

const PID_PAT: u16 = 0x0000;
const PID_PMT: u16 = 0x1000;
const PID_VIDEO: u16 = 0x0100;
const PID_AUDIO: u16 = 0x0101;

const STREAM_TYPE_H264: u8 = 0x1B;
const STREAM_TYPE_H265: u8 = 0x24;
const STREAM_TYPE_AAC_ADTS: u8 = 0x0F;

const PES_STREAM_ID_VIDEO: u8 = 0xE0;
const PES_STREAM_ID_AUDIO: u8 = 0xC0;

/// 90 kHz → multiply a millisecond timestamp to reach the MPEG-TS clock.
const TS_CLOCK_HZ_PER_MS: i64 = 90;

/// Native MPEG-TS muxer: packages H.264 or H.265 video + AAC audio elementary
/// streams into a single-program transport stream.
///
/// One instance packages one rendition. Continuity counters persist across
/// segments while PAT/PMT are re-emitted at each [`start_segment`], so every
/// produced segment is independently decodable.
///
/// ```
/// use arcly_stream::packager::MpegTsMuxer;
/// use arcly_stream::packager::Muxer;
/// use arcly_stream::{MediaFrame, CodecId};
/// use bytes::Bytes;
///
/// let mut mux = MpegTsMuxer::new();
/// mux.start_segment().unwrap();
/// // A keyframe access unit (Annex-B) — real callers pass decoded frames.
/// let idr = MediaFrame::new_video(0, 0, Bytes::from_static(&[0,0,0,1,0x65,0x88]), CodecId::H264, true);
/// mux.write(&idr).unwrap();
/// let segment = mux.finish_segment().unwrap();
/// // A 188-byte-aligned transport stream beginning with the sync byte.
/// assert_eq!(segment.len() % 188, 0);
/// assert_eq!(segment[0], 0x47);
/// ```
///
/// [`start_segment`]: Muxer::start_segment
pub struct MpegTsMuxer {
    buf: BytesMut,
    cc_pat: u8,
    cc_pmt: u8,
    cc_video: u8,
    cc_audio: u8,
    /// Set once a video CONFIG (SPS/PPS) frame has been seen.
    codec_string: Option<String>,
    /// Whether the audio elementary stream should be declared in the PMT.
    has_audio: bool,
    /// AAC `(profile, sampling_frequency_index, channel_configuration)` parsed
    /// from the AudioSpecificConfig, used to frame each raw AU with an ADTS
    /// header (TS carries AAC as ADTS; RTMP/fMP4 deliver raw AUs). `None` until
    /// a CONFIG audio frame is seen.
    aac_cfg: Option<(u8, u8, u8)>,
    /// The video codec, learned from the first video frame; drives the PMT
    /// `stream_type` (H.264 = 0x1B, H.265 = 0x24). `None` until the first video
    /// frame is written.
    video_codec: Option<CodecId>,
    /// Whether the PAT/PMT have been emitted into the current segment yet. PSI is
    /// emitted lazily on the first write so the PMT reflects the video codec
    /// (known only once the first frame arrives) rather than a guessed default.
    psi_written: bool,
}

impl Default for MpegTsMuxer {
    fn default() -> Self {
        Self::new()
    }
}

impl MpegTsMuxer {
    /// Create a muxer for a video-only or video+audio program.
    ///
    /// The audio elementary stream is declared in the PMT lazily, the first time
    /// an audio frame is written, so a video-only stream produces a clean
    /// single-ES program.
    pub fn new() -> Self {
        Self {
            buf: BytesMut::new(),
            cc_pat: 0,
            cc_pmt: 0,
            cc_video: 0,
            cc_audio: 0,
            codec_string: None,
            has_audio: false,
            aac_cfg: None,
            video_codec: None,
            psi_written: false,
        }
    }

    /// The PMT video `stream_type` for the learned codec (defaulting to H.264
    /// before the first video frame).
    fn video_stream_type(&self) -> u8 {
        match self.video_codec {
            Some(CodecId::H265) => STREAM_TYPE_H265,
            _ => STREAM_TYPE_H264,
        }
    }

    /// Emit the PAT/PMT pair that opens every segment, exactly once per segment.
    fn ensure_psi(&mut self) {
        if self.psi_written {
            return;
        }
        let pat = build_pat();
        push_section_packet(&mut self.buf, PID_PAT, &mut self.cc_pat, &pat);
        let pmt = build_pmt(self.has_audio, self.video_stream_type());
        push_section_packet(&mut self.buf, PID_PMT, &mut self.cc_pmt, &pmt);
        self.psi_written = true;
    }

    fn write_video(&mut self, frame: &MediaFrame) {
        let pts = frame.pts * TS_CLOCK_HZ_PER_MS;
        let dts = frame.dts * TS_CLOCK_HZ_PER_MS;
        let es = ensure_aud(&frame.data, self.video_codec.unwrap_or(CodecId::H264));
        let pes = build_pes(PES_STREAM_ID_VIDEO, pts, Some(dts), &es);
        // Carry a PCR + random-access indicator on keyframes so a player can
        // start cleanly at any segment head.
        let pcr = if frame.is_keyframe() { Some(dts) } else { None };
        let mut cc = self.cc_video;
        packetize(
            &mut self.buf,
            PID_VIDEO,
            &mut cc,
            &pes,
            pcr,
            frame.is_keyframe(),
        );
        self.cc_video = cc;
    }

    fn write_audio(&mut self, frame: &MediaFrame) {
        let pts = frame.pts * TS_CLOCK_HZ_PER_MS;
        // TS carries AAC as ADTS. If the AU is already ADTS-framed (starts with
        // the 0xFFF syncword) pass it through; otherwise wrap the raw AU using
        // the parsed AudioSpecificConfig (RTMP/fMP4 deliver raw AUs).
        let already_adts =
            frame.data.len() >= 2 && frame.data[0] == 0xFF && (frame.data[1] & 0xF0) == 0xF0;
        let es: std::borrow::Cow<[u8]> = if already_adts {
            std::borrow::Cow::Borrowed(&frame.data)
        } else if let Some(cfg) = self.aac_cfg {
            std::borrow::Cow::Owned(prepend_adts(cfg, &frame.data))
        } else {
            // No config seen yet — emit raw (best effort) rather than dropping.
            std::borrow::Cow::Borrowed(&frame.data)
        };
        let pes = build_pes(PES_STREAM_ID_AUDIO, pts, None, &es);
        let mut cc = self.cc_audio;
        // Audio packets carry their own PCR-less adaptation only when stuffing
        // is required; `packetize` handles that.
        packetize(&mut self.buf, PID_AUDIO, &mut cc, &pes, None, false);
        self.cc_audio = cc;
    }
}

impl Muxer for MpegTsMuxer {
    fn extension(&self) -> &'static str {
        "ts"
    }

    fn start_segment(&mut self) -> Result<()> {
        self.buf.clear();
        // PSI is emitted lazily on the first write of the segment (see
        // `ensure_psi`) so the PMT carries the correct video `stream_type`.
        self.psi_written = false;
        Ok(())
    }

    fn write(&mut self, frame: &MediaFrame) -> Result<()> {
        match frame.codec {
            CodecId::H264 | CodecId::H265 => {
                self.video_codec = Some(frame.codec);
                if frame.flags.contains(crate::FrameFlags::CONFIG) {
                    // Capture the codec string for the master playlist; the
                    // parameter-set bytes still flow through so keyframes remain
                    // self-contained.
                    self.codec_string = video_codec_string(frame.codec, &frame.data);
                }
                self.ensure_psi();
                self.write_video(frame);
            }
            CodecId::AAC => {
                if frame.flags.contains(crate::FrameFlags::CONFIG) {
                    // Parse the AudioSpecificConfig so each raw AU can be wrapped
                    // in an ADTS header (TS audio is ADTS-framed); then drop the
                    // config AU — ADTS is self-describing on the wire.
                    self.aac_cfg = parse_audio_specific_config(&frame.data);
                    self.has_audio = true;
                    return Ok(());
                }
                self.has_audio = true;
                self.ensure_psi();
                self.write_audio(frame);
            }
            other => {
                return Err(crate::StreamError::UnsupportedCodec(format!(
                    "MpegTsMuxer carries H.264/H.265 + AAC only, got {other:?}"
                )));
            }
        }
        Ok(())
    }

    fn finish_segment(&mut self) -> Result<Bytes> {
        Ok(std::mem::take(&mut self.buf).freeze())
    }

    /// LL-HLS partial segment: the TS packets buffered since the last part/segment
    /// start. Concatenating a segment's parts reproduces the whole segment (PSI
    /// rides in the first part). Without this, LL-HLS would emit empty `.ts`
    /// segments (the buffered data is never flushed by the LL cut path).
    fn take_partial(&mut self) -> Result<Option<Bytes>> {
        if self.buf.is_empty() {
            return Ok(None);
        }
        Ok(Some(std::mem::take(&mut self.buf).freeze()))
    }

    fn codec_string(&self) -> Option<String> {
        self.codec_string.clone()
    }
}

// ── AAC ADTS framing ────────────────────────────────────────────────────────

/// Parse an AudioSpecificConfig into `(profile, sampling_frequency_index,
/// channel_configuration)` for ADTS. Returns `None` if it can't be read.
///
/// ASC bitstream: 5 bits audioObjectType, 4 bits samplingFrequencyIndex, 4 bits
/// channelConfiguration. (Escape values for AOT 31 / freq-index 15 are rare in
/// RTMP/WebRTC AAC-LC streams and not handled.)
fn parse_audio_specific_config(data: &[u8]) -> Option<(u8, u8, u8)> {
    if data.len() < 2 {
        return None;
    }
    let aot = data[0] >> 3; // 5 bits
    let freq_idx = ((data[0] & 0x07) << 1) | (data[1] >> 7); // 4 bits
    let chan = (data[1] >> 3) & 0x0F; // 4 bits
    if aot == 0 || aot == 31 || freq_idx == 15 {
        return None;
    }
    // ADTS profile is audioObjectType - 1 (e.g. AAC-LC AOT 2 → profile 1).
    Some((aot.saturating_sub(1), freq_idx, chan))
}

/// Prefix a raw AAC access unit with a 7-byte ADTS header (no CRC).
fn prepend_adts((profile, freq_idx, chan): (u8, u8, u8), au: &[u8]) -> Vec<u8> {
    let frame_len = (au.len() + 7) as u32; // header + payload
    let mut out = Vec::with_capacity(frame_len as usize);
    out.push(0xFF); // syncword high
    out.push(0xF1); // syncword low + MPEG-4, layer 0, protection_absent=1
    out.push(((profile & 0x03) << 6) | ((freq_idx & 0x0F) << 2) | ((chan >> 2) & 0x01));
    out.push(((chan & 0x03) << 6) | ((frame_len >> 11) & 0x03) as u8);
    out.push(((frame_len >> 3) & 0xFF) as u8);
    out.push((((frame_len & 0x07) << 5) as u8) | 0x1F); // + buffer fullness hi
    out.push(0xFC); // buffer fullness lo (0x7FF) + num_raw_blocks=0
    out.extend_from_slice(au);
    out
}

// ── PSI (PAT / PMT) construction ────────────────────────────────────────────

/// Build the PAT section body (without the leading pointer field).
fn build_pat() -> Vec<u8> {
    let mut s = Vec::with_capacity(16);
    s.push(0x00); // table_id = program_association_section
                  // section_syntax_indicator(1)=1, '0', reserved '11', section_length(12).
                  // section_length spans from transport_stream_id through CRC = 5 + 4 = 9.
    let section_len = 5 + 4 + 4; // ts_id..current_next(5) + program loop(4) + CRC(4)
    s.push(0xB0 | (((section_len >> 8) & 0x0F) as u8));
    s.push((section_len & 0xFF) as u8);
    s.extend_from_slice(&[0x00, 0x01]); // transport_stream_id = 1
    s.push(0xC1); // reserved '11', version 0, current_next_indicator 1
    s.push(0x00); // section_number
    s.push(0x00); // last_section_number
                  // One program: program_number = 1 → program_map_PID.
    s.extend_from_slice(&[0x00, 0x01]);
    s.push(0xE0 | (((PID_PMT >> 8) & 0x1F) as u8));
    s.push((PID_PMT & 0xFF) as u8);
    append_crc32(&mut s);
    s
}

/// Build the PMT section body (without the leading pointer field).
fn build_pmt(has_audio: bool, video_stream_type: u8) -> Vec<u8> {
    let mut es = Vec::with_capacity(10);
    // Video ES entry.
    es.push(video_stream_type);
    es.push(0xE0 | (((PID_VIDEO >> 8) & 0x1F) as u8));
    es.push((PID_VIDEO & 0xFF) as u8);
    es.push(0xF0); // reserved '1111', ES_info_length hi
    es.push(0x00); // ES_info_length lo = 0
    if has_audio {
        es.push(STREAM_TYPE_AAC_ADTS);
        es.push(0xE0 | (((PID_AUDIO >> 8) & 0x1F) as u8));
        es.push((PID_AUDIO & 0xFF) as u8);
        es.push(0xF0);
        es.push(0x00);
    }

    let mut s = Vec::with_capacity(20 + es.len());
    s.push(0x02); // table_id = TS_program_map_section
                  // section_length: program_number..program_info(9) + es + CRC(4).
    let section_len = 9 + es.len() + 4;
    s.push(0xB0 | (((section_len >> 8) & 0x0F) as u8));
    s.push((section_len & 0xFF) as u8);
    s.extend_from_slice(&[0x00, 0x01]); // program_number = 1
    s.push(0xC1); // version 0, current_next 1
    s.push(0x00); // section_number
    s.push(0x00); // last_section_number
    s.push(0xE0 | (((PID_VIDEO >> 8) & 0x1F) as u8)); // reserved '111', PCR_PID hi
    s.push((PID_VIDEO & 0xFF) as u8); // PCR_PID lo (video carries the PCR)
    s.push(0xF0); // reserved '1111', program_info_length hi
    s.push(0x00); // program_info_length lo = 0
    s.extend_from_slice(&es);
    append_crc32(&mut s);
    s
}

/// Wrap a PSI section in a single TS packet (PUSI set, pointer_field = 0,
/// payload-only, stuffed to 188 with `0xFF`). PSI sections here are always small
/// enough to fit one packet.
fn push_section_packet(out: &mut BytesMut, pid: u16, cc: &mut u8, section: &[u8]) {
    let mut pkt = Vec::with_capacity(TS_PACKET_LEN);
    pkt.push(SYNC_BYTE);
    pkt.push(0x40 | ((pid >> 8) & 0x1F) as u8); // PUSI = 1
    pkt.push((pid & 0xFF) as u8);
    pkt.push(0x10 | (*cc & 0x0F)); // AFC = payload only
    *cc = (*cc + 1) & 0x0F;
    pkt.push(0x00); // pointer_field
    pkt.extend_from_slice(section);
    pkt.resize(TS_PACKET_LEN, 0xFF);
    out.put_slice(&pkt);
}

// ── PES construction ────────────────────────────────────────────────────────

/// Build a PES packet for an elementary-stream access unit.
fn build_pes(stream_id: u8, pts: i64, dts: Option<i64>, payload: &[u8]) -> Vec<u8> {
    let pts_dts_flags = if dts.is_some() { 0b11 } else { 0b10 };
    let header_data_len = if dts.is_some() { 10 } else { 5 };

    let mut pes = Vec::with_capacity(payload.len() + 14);
    pes.extend_from_slice(&[0x00, 0x00, 0x01]); // packet_start_code_prefix
    pes.push(stream_id);

    // PES_packet_length: 0 = unbounded (only legal for video). For audio we set
    // the real length so the demuxer can frame it without a following start code.
    let pes_payload_len = 3 + header_data_len + payload.len();
    let length_field = if stream_id == PES_STREAM_ID_VIDEO {
        0
    } else {
        pes_payload_len.min(0xFFFF) as u16
    };
    pes.put_u16(length_field);

    pes.push(0x80); // '10', scrambling 0, priority 0, alignment 0, copyright 0, original 0
    pes.push((pts_dts_flags << 6) as u8); // PTS_DTS_flags, other flags 0
    pes.push(header_data_len as u8);

    write_timestamp(&mut pes, if dts.is_some() { 0b0011 } else { 0b0010 }, pts);
    if let Some(dts) = dts {
        write_timestamp(&mut pes, 0b0001, dts);
    }
    pes.extend_from_slice(payload);
    pes
}

/// Encode a 33-bit 90 kHz timestamp in the 5-byte PES form with the given
/// 4-bit prefix (`0b0011` PTS-with-DTS, `0b0010` PTS-only, `0b0001` DTS).
fn write_timestamp(out: &mut Vec<u8>, prefix: u8, ts: i64) {
    let ts = ts as u64 & 0x1_FFFF_FFFF; // 33 bits
    out.push((prefix << 4) | (((ts >> 30) & 0x07) as u8) << 1 | 0x01);
    out.push(((ts >> 22) & 0xFF) as u8);
    out.push((((ts >> 15) & 0x7F) as u8) << 1 | 0x01);
    out.push(((ts >> 7) & 0xFF) as u8);
    out.push(((ts & 0x7F) as u8) << 1 | 0x01);
}

/// Split a PES packet across 188-byte TS packets for `pid`, optionally carrying
/// a PCR (and random-access indicator) in the first packet's adaptation field.
fn packetize(out: &mut BytesMut, pid: u16, cc: &mut u8, pes: &[u8], pcr: Option<i64>, rai: bool) {
    let mut pos = 0;
    let mut first = true;
    while pos < pes.len() {
        let remaining = pes.len() - pos;
        let want_af = first && (pcr.is_some() || rai);

        // Fixed adaptation-field overhead: length byte + flags byte + 6-byte PCR.
        let af_fixed = if want_af {
            2 + if pcr.is_some() { 6 } else { 0 }
        } else {
            2 // length byte + flags byte, used only when stuffing is needed
        };
        let max_payload_with_af = TS_PACKET_LEN - 4 - af_fixed;
        let use_af = want_af || remaining < (TS_PACKET_LEN - 4);

        let (payload_len, stuffing) = if use_af {
            let take = remaining.min(max_payload_with_af);
            (take, max_payload_with_af - take)
        } else {
            (TS_PACKET_LEN - 4, 0)
        };

        let mut pkt = Vec::with_capacity(TS_PACKET_LEN);
        pkt.push(SYNC_BYTE);
        let pusi = if first { 0x40 } else { 0x00 };
        pkt.push(pusi | ((pid >> 8) & 0x1F) as u8);
        pkt.push((pid & 0xFF) as u8);
        let afc = if use_af { 0b11 } else { 0b01 };
        pkt.push((afc << 4) | (*cc & 0x0F));
        *cc = (*cc + 1) & 0x0F;

        if use_af {
            let mut flags = 0u8;
            if want_af && rai {
                flags |= 0x40; // random_access_indicator
            }
            let pcr_present = want_af && pcr.is_some();
            if pcr_present {
                flags |= 0x10; // PCR_flag
            }
            // adaptation_field_length = flags(1) + pcr(6?) + stuffing.
            let af_len = 1 + if pcr_present { 6 } else { 0 } + stuffing;
            pkt.push(af_len as u8);
            pkt.push(flags);
            if pcr_present {
                write_pcr(&mut pkt, pcr.unwrap());
            }
            pkt.resize(pkt.len() + stuffing, 0xFF);
        }

        pkt.extend_from_slice(&pes[pos..pos + payload_len]);
        debug_assert_eq!(pkt.len(), TS_PACKET_LEN);
        out.put_slice(&pkt);

        pos += payload_len;
        first = false;
    }
}

/// Encode a 42-bit Program Clock Reference (33-bit base @ 90 kHz, 9-bit
/// extension fixed at 0) into the 6-byte adaptation-field form.
fn write_pcr(out: &mut Vec<u8>, base90: i64) {
    let base = base90 as u64 & 0x1_FFFF_FFFF;
    out.push(((base >> 25) & 0xFF) as u8);
    out.push(((base >> 17) & 0xFF) as u8);
    out.push(((base >> 9) & 0xFF) as u8);
    out.push(((base >> 1) & 0xFF) as u8);
    out.push((((base & 0x01) as u8) << 7) | 0x7E); // marker '111111', ext bit 8 = 0
    out.push(0x00); // ext bits 7..0 = 0
}

/// Prepend an Access Unit Delimiter NAL if the Annex-B AU does not already start
/// with one, improving demuxer/player compatibility. The AUD differs by codec:
/// H.264 uses NAL type 9 (1-byte header), H.265 uses type 35 (2-byte header).
fn ensure_aud(annexb: &[u8], codec: CodecId) -> Bytes {
    match codec {
        CodecId::H265 => {
            let starts_with_aud = match annexb {
                [0, 0, 0, 1, b, ..] | [0, 0, 1, b, ..] => ((b >> 1) & 0x3F) == 35,
                _ => false,
            };
            if starts_with_aud {
                return Bytes::copy_from_slice(annexb);
            }
            let mut out = BytesMut::with_capacity(annexb.len() + 7);
            // AUD NAL: 2-byte header (type 35, TID+1=1) + 1-byte RBSP (pic_type).
            out.put_slice(&[0x00, 0x00, 0x00, 0x01, 0x46, 0x01, 0x50]);
            out.put_slice(annexb);
            out.freeze()
        }
        _ => {
            let starts_with_aud = match annexb {
                [0, 0, 0, 1, b, ..] | [0, 0, 1, b, ..] => (b & 0x1F) == 9,
                _ => false,
            };
            if starts_with_aud {
                return Bytes::copy_from_slice(annexb);
            }
            let mut out = BytesMut::with_capacity(annexb.len() + 6);
            out.put_slice(&[0x00, 0x00, 0x00, 0x01, 0x09, 0xF0]); // AUD, primary_pic_type 7
            out.put_slice(annexb);
            out.freeze()
        }
    }
}

/// Derive the HLS `CODECS` string from a video CONFIG access unit.
///
/// Delegates to the shared codec dispatch so every supported codec yields its
/// correct attribute — `avc1.*` for H.264 and `hvc1.*` for H.265 (which Safari
/// needs to initialise its HEVC decoder; the TS `stream_type` 0x24 is emitted
/// regardless). Returns `None` if the config can't be parsed.
fn video_codec_string(codec: CodecId, annexb: &[u8]) -> Option<String> {
    let params = crate::codec::dispatch::parse_config(codec, annexb)?;
    crate::codec::dispatch::hls_codec_string(codec, &params)
}

// ── CRC-32/MPEG-2 ───────────────────────────────────────────────────────────

/// Append the MPEG-2 systems CRC-32 (poly `0x04C11DB7`, init `0xFFFFFFFF`, no
/// reflection, no final XOR) over `data`'s current contents.
fn append_crc32(data: &mut Vec<u8>) {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in data.iter() {
        crc ^= (b as u32) << 24;
        for _ in 0..8 {
            crc = if crc & 0x8000_0000 != 0 {
                (crc << 1) ^ 0x04C1_1DB7
            } else {
                crc << 1
            };
        }
    }
    data.extend_from_slice(&crc.to_be_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FrameFlags;
    use bytes::Bytes;

    fn annexb_keyframe() -> Bytes {
        // SPS (valid baseline 1280x720) + PPS + IDR slice, all Annex-B.
        Bytes::from_static(&[
            0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1F, 0xF4, 0x02, 0x80, 0x2D, 0x80, // SPS
            0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0x80, // PPS
            0, 0, 0, 1, 0x65, 0x88, 0x84, 0x00, // IDR slice
        ])
    }

    #[test]
    fn raw_aac_au_is_adts_framed_in_ts() {
        let mut mux = MpegTsMuxer::new();
        mux.start_segment().unwrap();
        // AudioSpecificConfig: AAC-LC (AOT 2), 44.1 kHz (idx 4), stereo (2).
        let asc = Bytes::from_static(&[0x12, 0x10]);
        let cfg = MediaFrame {
            flags: FrameFlags::CONFIG,
            ..MediaFrame::new_audio(0, asc, CodecId::AAC)
        };
        mux.write(&cfg).unwrap();
        // A raw AAC AU (no ADTS syncword).
        let au = Bytes::from_static(&[0x01, 0x02, 0x03, 0x04, 0x05]);
        mux.write(&MediaFrame::new_audio(0, au, CodecId::AAC))
            .unwrap();
        let ts = mux.finish_segment().unwrap();

        // Reassemble the audio PES payload and confirm it now begins with an ADTS
        // syncword (0xFFF) — without it, HLS players can't decode the AAC.
        let mut payload = Vec::new();
        for p in ts.chunks(TS_PACKET_LEN) {
            let pid = (((p[1] & 0x1F) as u16) << 8) | p[2] as u16;
            if pid == PID_AUDIO {
                // Skip the 4-byte TS header and any adaptation field.
                let mut off = 4;
                if p[3] & 0x20 != 0 {
                    off += 1 + p[4] as usize;
                }
                payload.extend_from_slice(&p[off..]);
            }
        }
        // Locate the ADTS syncword inside the PES payload.
        let h = (0..payload.len() - 1)
            .find(|&i| payload[i] == 0xFF && (payload[i + 1] & 0xF0) == 0xF0)
            .expect("ADTS syncword present (HLS players need it)");
        // frame_length field = header(7) + au(5) = 12.
        let fl = (((payload[h + 3] & 0x03) as u32) << 11)
            | ((payload[h + 4] as u32) << 3)
            | ((payload[h + 5] as u32) >> 5);
        assert_eq!(fl, 12, "ADTS frame_length = header + AU");
    }

    fn all_packets_aligned(ts: &[u8]) {
        assert_eq!(ts.len() % TS_PACKET_LEN, 0, "stream is packet-aligned");
        for chunk in ts.chunks(TS_PACKET_LEN) {
            assert_eq!(chunk[0], SYNC_BYTE, "every packet starts with 0x47");
        }
    }

    fn pids(ts: &[u8]) -> Vec<u16> {
        ts.chunks(TS_PACKET_LEN)
            .map(|p| (((p[1] & 0x1F) as u16) << 8) | p[2] as u16)
            .collect()
    }

    #[test]
    fn segment_opens_with_pat_pmt_and_is_packet_aligned() {
        let mut m = MpegTsMuxer::new();
        m.start_segment().unwrap();
        let kf = MediaFrame::new_video(0, 0, annexb_keyframe(), CodecId::H264, true);
        m.write(&kf).unwrap();
        let seg = m.finish_segment().unwrap();

        all_packets_aligned(&seg);
        let pids = pids(&seg);
        assert_eq!(pids[0], PID_PAT, "first packet is the PAT");
        assert_eq!(pids[1], PID_PMT, "second packet is the PMT");
        assert!(pids[2..].contains(&PID_VIDEO), "video PID present");
    }

    #[test]
    fn hevc_segment_declares_h265_stream_type_and_inserts_aud() {
        let mut m = MpegTsMuxer::new();
        m.start_segment().unwrap();
        // Minimal HEVC AU: VPS (type 32) + IDR (type 19). Only NAL framing matters
        // for the muxer; the payload need not be a conformant bitstream.
        let hevc = Bytes::from_static(&[
            0, 0, 0, 1, 0x40, 0x01, 0xAA, // VPS (type 32)
            0, 0, 0, 1, 0x26, 0x01, 0x88, 0x99, // IDR (type 19)
        ]);
        let kf = MediaFrame::new_video(0, 0, hevc, CodecId::H265, true);
        m.write(&kf).unwrap();
        let seg = m.finish_segment().unwrap();
        all_packets_aligned(&seg);

        // The PMT's first ES entry must declare HEVC (stream_type 0x24). Packet
        // layout: [sync, b1, b2, b3, pointer_field, section…]; the ES loop's
        // stream_type sits 12 bytes into the section.
        let pmt = seg
            .chunks(TS_PACKET_LEN)
            .find(|p| (((p[1] & 0x1F) as u16) << 8 | p[2] as u16) == PID_PMT)
            .expect("PMT packet");
        assert_eq!(pmt[5 + 12], STREAM_TYPE_H265, "PMT declares HEVC");
        assert!(pids(&seg)[2..].contains(&PID_VIDEO), "video PID present");

        // An HEVC AUD (NAL type 35) is prepended to the elementary stream.
        let has_hevc_aud = seg.windows(7).any(|w| w == [0, 0, 0, 1, 0x46, 0x01, 0x50]);
        assert!(has_hevc_aud, "HEVC access unit delimiter inserted");
    }

    #[test]
    fn h264_segment_still_declares_avc_stream_type() {
        let mut m = MpegTsMuxer::new();
        m.start_segment().unwrap();
        m.write(&MediaFrame::new_video(
            0,
            0,
            annexb_keyframe(),
            CodecId::H264,
            true,
        ))
        .unwrap();
        let seg = m.finish_segment().unwrap();
        let pmt = seg
            .chunks(TS_PACKET_LEN)
            .find(|p| (((p[1] & 0x1F) as u16) << 8 | p[2] as u16) == PID_PMT)
            .expect("PMT packet");
        assert_eq!(pmt[5 + 12], STREAM_TYPE_H264, "PMT declares H.264");
    }

    #[test]
    fn keyframe_packet_carries_pcr_and_random_access() {
        let mut m = MpegTsMuxer::new();
        m.start_segment().unwrap();
        m.write(&MediaFrame::new_video(
            0,
            0,
            annexb_keyframe(),
            CodecId::H264,
            true,
        ))
        .unwrap();
        let seg = m.finish_segment().unwrap();

        // Find the first video packet; it must have an adaptation field (AFC=11)
        // with the random-access + PCR flags set.
        let vpkt = seg
            .chunks(TS_PACKET_LEN)
            .find(|p| (((p[1] & 0x1F) as u16) << 8 | p[2] as u16) == PID_VIDEO)
            .expect("video packet");
        let afc = (vpkt[3] >> 4) & 0x03;
        assert_eq!(afc, 0b11, "adaptation field + payload present");
        let flags = vpkt[5];
        assert_ne!(flags & 0x40, 0, "random_access_indicator set");
        assert_ne!(flags & 0x10, 0, "PCR_flag set");
    }

    #[test]
    fn audio_is_declared_in_pmt_only_after_first_audio_frame() {
        let mut m = MpegTsMuxer::new();
        m.start_segment().unwrap();
        // ADTS AAC frame (syncword 0xFFF…) — 7-byte header + 1 payload byte.
        let adts = Bytes::from_static(&[0xFF, 0xF1, 0x50, 0x80, 0x01, 0xA0, 0x01, 0xCC]);
        m.write(&MediaFrame::new_audio(0, adts, CodecId::AAC))
            .unwrap();
        let seg = m.finish_segment().unwrap();
        assert!(pids(&seg).contains(&PID_AUDIO), "audio PID present");
    }

    #[test]
    fn long_payload_spans_multiple_packets_and_stays_aligned() {
        let mut m = MpegTsMuxer::new();
        m.start_segment().unwrap();
        let mut big = vec![0, 0, 0, 1, 0x65]; // IDR start
        big.extend(std::iter::repeat_n(0xAB, 1000)); // force several TS packets
        m.write(&MediaFrame::new_video(
            33,
            33,
            Bytes::from(big),
            CodecId::H264,
            true,
        ))
        .unwrap();
        let seg = m.finish_segment().unwrap();
        all_packets_aligned(&seg);
        let video_packets = pids(&seg).iter().filter(|&&p| p == PID_VIDEO).count();
        assert!(video_packets > 1, "payload spread over multiple packets");
    }

    #[test]
    fn config_frame_sets_codec_string() {
        let mut m = MpegTsMuxer::new();
        m.start_segment().unwrap();
        let mut cfg = MediaFrame::new_video(0, 0, annexb_keyframe(), CodecId::H264, false);
        cfg.flags |= FrameFlags::CONFIG;
        m.write(&cfg).unwrap();
        assert!(
            m.codec_string().is_some_and(|s| s.starts_with("avc1.")),
            "codec string derived from SPS"
        );
    }

    #[test]
    fn crc32_matches_known_vector() {
        // CRC-32/MPEG-2 of "123456789" is 0x0376E6E7.
        let mut data = b"123456789".to_vec();
        append_crc32(&mut data);
        let crc = &data[data.len() - 4..];
        assert_eq!(crc, &[0x03, 0x76, 0xE6, 0xE7]);
    }
}
