//! RTP / H.264 access-unit accounting for the WHEP probe viewer, plus the
//! known-positive/known-negative self-test the e2e gate runs as its first
//! control. Adapted from `prototype/whep-live/src/analyze.rs`.

use std::collections::BTreeSet;

/// Per-session RTP statistics gathered from decrypted packets.
pub struct RtpStats {
    expected_pt: u8,
    pub packets: u64,
    pub bytes: u64,
    /// Access units, counted by the RTP marker bit (last packet of a frame).
    pub frames: u64,
    /// Access units reported by str0m's depacketizer (`Event::MediaData`).
    pub media_frames: u64,
    pub keyframe_frames: u64,
    pub wrong_pt_packets: u64,
    pub seq_violations: u64,
    last_seq: Option<u16>,
    pub nal_types: BTreeSet<u8>,
    pub first_seq: Option<u16>,
    pub last_seq_seen: Option<u16>,
}

impl RtpStats {
    pub fn new(expected_pt: u8) -> Self {
        Self {
            expected_pt,
            packets: 0,
            bytes: 0,
            frames: 0,
            media_frames: 0,
            keyframe_frames: 0,
            wrong_pt_packets: 0,
            seq_violations: 0,
            last_seq: None,
            nal_types: BTreeSet::new(),
            first_seq: None,
            last_seq_seen: None,
        }
    }

    pub fn expected_pt(&self) -> u8 {
        self.expected_pt
    }

    /// Observe one decrypted RTP packet. Returns the H.264 NAL types recognised
    /// in its payload (empty for a non-video / unparseable payload).
    pub fn observe_rtp(&mut self, pt: u8, seq: u16, marker: bool, payload: &[u8]) -> Vec<u8> {
        if pt != self.expected_pt {
            self.wrong_pt_packets += 1;
            return Vec::new();
        }
        self.packets += 1;
        self.bytes += payload.len() as u64;
        if self.first_seq.is_none() {
            self.first_seq = Some(seq);
        }
        if let Some(prev) = self.last_seq {
            // Strictly forward modulo 2^16: a zero delta is a duplicate, and a
            // delta in the upper half means a reorder/backward jump.
            let delta = seq.wrapping_sub(prev);
            if delta == 0 || delta >= 0x8000 {
                self.seq_violations += 1;
            }
        }
        self.last_seq = Some(seq);
        self.last_seq_seen = Some(seq);
        if marker {
            self.frames += 1;
        }
        let nals = h264_nal_types(payload);
        for n in &nals {
            self.nal_types.insert(*n);
        }
        nals
    }

    pub fn observe_media_data(&mut self, keyframe: bool) {
        self.media_frames += 1;
        if keyframe {
            self.keyframe_frames += 1;
        }
    }

    pub fn has_nal(&self, t: u8) -> bool {
        self.nal_types.contains(&t)
    }

    pub fn nal_list(&self) -> String {
        self.nal_types
            .iter()
            .map(|t| t.to_string())
            .collect::<Vec<_>>()
            .join(",")
    }
}

/// Extract the H.264 NAL unit types carried by one RTP payload.
///
/// Handles single-NAL, STAP-A (24), and FU-A (28) / FU-B (29) packetization
/// (RFC 6184). Returns one entry per NAL the packet touches; a fragmented NAL
/// contributes its type on every fragment.
pub fn h264_nal_types(payload: &[u8]) -> Vec<u8> {
    if payload.is_empty() {
        return Vec::new();
    }
    let t = payload[0] & 0x1f;
    match t {
        1..=23 => vec![t],
        24 => {
            // STAP-A: [STAP header][u16 size][NAL]...
            let mut out = Vec::new();
            let mut i = 1;
            while i + 2 <= payload.len() {
                let size = u16::from_be_bytes([payload[i], payload[i + 1]]) as usize;
                i += 2;
                if size == 0 || i + size > payload.len() {
                    break;
                }
                out.push(payload[i] & 0x1f);
                i += size;
            }
            out
        }
        28 | 29 => {
            if payload.len() >= 2 {
                vec![payload[1] & 0x1f]
            } else {
                Vec::new()
            }
        }
        _ => Vec::new(),
    }
}

/// Known-positive / known-negative control for [`RtpStats`].
///
/// Positive: a synthetic H.264 access-unit sequence (SPS, PPS, fragmented IDR,
/// non-IDR) and a sequence-number wrap must produce exactly 3 frames, 5
/// packets, NAL types {1,5,7,8}, and zero sequence violations.
/// Negative: a wrong payload type must be ignored and a backward sequence
/// number must be flagged.
pub fn selfcheck() -> Result<String, String> {
    let mut s = RtpStats::new(96);
    // Wrong PT first: must not count.
    s.observe_rtp(97, 99, true, &[0x65, 0x01]);
    if s.packets != 0 || s.wrong_pt_packets != 1 {
        return Err(format!(
            "wrong-PT control: packets={} wrong_pt={}",
            s.packets, s.wrong_pt_packets
        ));
    }
    // SPS (7) and PPS (8) form one access unit (marker on the last packet).
    s.observe_rtp(96, 100, false, &[0x67, 0x01, 0x02]);
    s.observe_rtp(96, 101, true, &[0x68, 0x01, 0x02]);
    // IDR (5) fragmented into FU-A start + end.
    s.observe_rtp(96, 102, false, &[0x7c, 0x85, 0x01]);
    s.observe_rtp(96, 103, true, &[0x7c, 0x45, 0x01]);
    // Non-IDR (1).
    s.observe_rtp(96, 104, true, &[0x41, 0x01]);

    let want_nal: BTreeSet<u8> = [1, 5, 7, 8].into_iter().collect();
    if s.packets != 5 || s.frames != 3 || s.nal_types != want_nal || s.seq_violations != 0 {
        return Err(format!(
            "positive control: packets={} frames={} nal={} seq_violations={}",
            s.packets,
            s.frames,
            s.nal_list(),
            s.seq_violations
        ));
    }

    // Sequence wrap must stay monotonic (65535 -> 0 is a +1 forward step).
    let mut w = RtpStats::new(96);
    w.observe_rtp(96, 65534, false, &[0x41, 0x01]);
    w.observe_rtp(96, 65535, false, &[0x41, 0x01]);
    w.observe_rtp(96, 0, true, &[0x41, 0x01]);
    if w.seq_violations != 0 {
        return Err(format!("wrap control: seq_violations={}", w.seq_violations));
    }

    // Backward sequence must be flagged.
    let mut b = RtpStats::new(96);
    b.observe_rtp(96, 10, false, &[0x41, 0x01]);
    b.observe_rtp(96, 9, true, &[0x41, 0x01]);
    if b.seq_violations != 1 {
        return Err(format!(
            "backward-seq control: seq_violations={} (want 1)",
            b.seq_violations
        ));
    }

    Ok(format!(
        "positive_frames={} positive_packets={} positive_nal={} negative_wrong_pt={} negative_seq_violations={} wrap_ok=true",
        s.frames,
        s.packets,
        s.nal_list(),
        s.wrong_pt_packets,
        b.seq_violations,
    ))
}
