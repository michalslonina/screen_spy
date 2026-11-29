//! AAC access-unit size checks against the vendored arcly-stream fork.
//!
//! Feeds synthetic access units through the fork's `AacPacketizer` and
//! `AacDepacketizer` and prints machine-readable `key=value` lines. The gate
//! script (`scripts/limits.sh`) parses those lines and exits nonzero if a
//! control or an asserted behaviour does not hold.
//!
//! Facts established here:
//!   * an AU of 8191 bytes (the AAC-hbr maximum) produces exactly one RTP packet
//!     and round-trips through `AacDepacketizer`;
//!   * an AU of 9000 bytes produces zero RTP packets (silently dropped);
//!   * a standards-shaped RFC 3640 fragmentation of an AU (one AU-header per
//!     fragment, each carrying the FULL AU size, same timestamp, marker on the
//!     last only) is NOT reassembled by the fork's `AacDepacketizer` — each
//!     fragment is independently parsed and rejected as truncated;
//!   * the 13-bit AU-size field cannot represent 9000 at all: the declared size
//!     wraps to 808, which a naive receiver would misparse;
//!   * the packetizer ignores its `mtu` argument, so even a legal 8191-byte AU
//!     becomes one ~8.2 kB RTP packet (no MTU fragmentation).

use std::process::ExitCode;

use arcly_stream::protocol::rtp::{AacDepacketizer, AacPacketizer, RtpHeader, MAX_AAC_AU_SIZE};

const PT_AAC: u8 = 97;
const SSRC: u32 = 0x5254_5341;
const MTU: usize = 1400;

/// Build the RTP packets of one RFC 3640 AAC-hbr access unit fragmented across
/// `fragment_bytes` payload chunks. Every fragment carries the SAME full-AU size
/// in its AU-header (`sizelength=13`, `indexlength=3`), the SAME timestamp, and
/// the marker bit only on the final fragment (RFC 3640 §3.2.1.1, §3.2.3.1).
fn rfc3640_fragments(au: &[u8], fragment_bytes: usize, timestamp: u32) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let declared = (au.len() as u16 & 0x1FFF) << 3; // 13-bit size + 3-bit index 0
    for (i, chunk) in au.chunks(fragment_bytes).enumerate() {
        let last = (i + 1) * fragment_bytes >= au.len();
        let mut payload = Vec::with_capacity(4 + chunk.len());
        payload.extend_from_slice(&16u16.to_be_bytes()); // AU-headers-length = 16 bits
        payload.extend_from_slice(&declared.to_be_bytes()); // full AU size, index 0
        payload.extend_from_slice(chunk);

        let mut pkt = Vec::with_capacity(12 + payload.len());
        pkt.push(0x80); // V=2
        pkt.push(if last { 0x80 } else { 0 } | PT_AAC); // marker on last fragment
        pkt.extend_from_slice(&(i as u16).to_be_bytes()); // sequence
        pkt.extend_from_slice(&timestamp.to_be_bytes()); // same timestamp
        pkt.extend_from_slice(&SSRC.to_be_bytes());
        pkt.extend_from_slice(&payload);
        out.push(pkt);
    }
    out
}

fn main() -> ExitCode {
    let mut failures: Vec<String> = Vec::new();
    let mut check = |cond: bool, msg: &str| {
        if !cond {
            failures.push(msg.to_string());
            println!("FAIL {msg}");
        }
    };

    println!("MAX_AAC_AU_SIZE={MAX_AAC_AU_SIZE}");

    // Known-positive: one byte, well under any limit.
    let mut pkt = AacPacketizer::new(PT_AAC, SSRC, MTU);
    let small = [0xA1u8, 0xA2, 0xA3];
    let mut out = Vec::new();
    pkt.packetize_into(&small, 0, &mut out);
    println!("case=small_3_bytes packets={}", out.len());
    check(out.len() == 1, "a 3-byte AU must produce exactly one packet");

    // Boundary: the AAC-hbr maximum, 8191 bytes.
    let mut pkt = AacPacketizer::new(PT_AAC, SSRC, MTU);
    let max_au = vec![0x5Au8; MAX_AAC_AU_SIZE];
    let mut out = Vec::new();
    pkt.packetize_into(&max_au, 48000, &mut out);
    println!("case=max_8191_bytes packets={}", out.len());
    check(out.len() == 1, "an 8191-byte AU must produce exactly one packet");

    let max_pkt_bytes = out.first().map(Vec::len).unwrap_or(0);
    println!(
        "case=max_8191_rtp_packet_bytes={max_pkt_bytes} mtu={MTU} exceeds_mtu={}",
        u8::from(max_pkt_bytes > MTU)
    );
    check(
        max_pkt_bytes > MTU,
        "the 8191-byte AU should exceed the supplied 1400-byte MTU (mtu is ignored)",
    );

    // The legal maximum must round-trip through the fork's depacketizer.
    let mut roundtrip_ok = false;
    if let Some(p) = out.first() {
        if let Some(h) = RtpHeader::parse(p) {
            let aus = AacDepacketizer::new().push(&p[h.payload_offset..]);
            if let Ok(aus) = aus {
                println!(
                    "case=max_8191_roundtrip aus_out={} au_out={}",
                    aus.len(),
                    aus.iter().map(|a| a.len()).sum::<usize>()
                );
                roundtrip_ok = aus.len() == 1 && aus[0].len() == MAX_AAC_AU_SIZE;
            }
        }
    }
    check(roundtrip_ok, "an 8191-byte AU must round-trip through AacDepacketizer");

    // Oversized: 9000 bytes. Current behaviour: silently dropped, zero packets.
    let mut pkt = AacPacketizer::new(PT_AAC, SSRC, MTU);
    let oversized = vec![0x77u8; 9000];
    let mut out = Vec::new();
    pkt.packetize_into(&oversized, 48000, &mut out);
    println!(
        "case=oversized_9000_bytes packets={} dropped={}",
        out.len(),
        u8::from(out.is_empty())
    );
    check(
        out.is_empty(),
        "current packetizer is expected to drop a 9000-byte AU (zero packets)",
    );

    // 13-bit AU-size cannot encode 9000: the field wraps.
    let wrapped = (9000u16 & 0x1FFF) << 3;
    let decoded_wrapped = wrapped >> 3;
    println!(
        "case=au_size_9000_representable=0 size13_bits={wrapped:016b} decoded_size={decoded_wrapped}"
    );
    check(
        decoded_wrapped != 9000,
        "the 13-bit AU-size field must not be able to represent 9000",
    );

    // Standards-shaped fragmentation of an 8000-byte AU. An 8000-byte AU fits
    // the 13-bit size field, so this is the legal fragmentation case.
    let au8000 = vec![0x33u8; 8000];
    let frags = rfc3640_fragments(&au8000, MTU - 4, 4800);
    println!(
        "case=fragment_8000_rfc packets={} declared_size=8000",
        frags.len()
    );
    check(frags.len() > 1, "an 8000-byte AU must fragment across the 1400-byte MTU");

    let mut depack = AacDepacketizer::new();
    let mut aus_out = 0usize;
    let mut errors = 0usize;
    let mut out_bytes = 0usize;
    for f in &frags {
        let h = RtpHeader::parse(f).expect("fragment header parses");
        match depack.push(&f[h.payload_offset..]) {
            Ok(aus) => {
                aus_out += aus.len();
                out_bytes += aus.iter().map(|a| a.len()).sum::<usize>();
            }
            Err(_) => errors += 1,
        }
    }
    let reassembled = aus_out == 1 && out_bytes == au8000.len();
    println!(
        "case=fragment_8000_fork_depack aus_out={aus_out} errors={errors} out_bytes={out_bytes} reassembled={}",
        u8::from(reassembled)
    );
    // This is the *finding*: the fork's depacketizer has no cross-packet state,
    // so it cannot round-trip RFC 3640 fragmentation. If this ever flips to 1,
    // the report's claim is stale and the gate should say so.
    check(
        !reassembled,
        "AacDepacketizer is expected NOT to reassemble an RFC 3640 fragmented AU",
    );

    // Fragmentation of the 9000-byte AU truncates the declared size to 808; a
    // naive depacketizer then emits 808-byte chunks rather than the full AU.
    let frags9000 = rfc3640_fragments(&oversized, MTU - 4, 4800);
    let mut depack = AacDepacketizer::new();
    let mut sizes = Vec::new();
    let mut errors = 0usize;
    for f in &frags9000 {
        let h = RtpHeader::parse(f).expect("fragment header parses");
        match depack.push(&f[h.payload_offset..]) {
            Ok(aus) => sizes.extend(aus.iter().map(|a| a.len())),
            Err(_) => errors += 1,
        }
    }
    println!(
        "case=fragment_9000_fork_depack packets={} aus_out={:?} errors={errors} misparse={}",
        frags9000.len(),
        sizes,
        u8::from(sizes.iter().any(|&s| s != 9000))
    );
    check(
        sizes.iter().all(|&s| s != 9000),
        "a fragmented 9000-byte AU must not be representable (13-bit size wraps)",
    );

    if failures.is_empty() {
        println!("AAC_LIMITS=PASS");
        ExitCode::SUCCESS
    } else {
        eprintln!("AAC_LIMITS=FAIL failures={}", failures.len());
        ExitCode::FAILURE
    }
}
