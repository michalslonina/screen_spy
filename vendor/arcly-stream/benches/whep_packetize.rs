//! Is M4 (shared RTP packetization) worth wiring into the WHEP egress pump?
//!
//! For an N-viewer fan-out, today every viewer independently fragments each
//! access unit into RTP packets (`RtpPacketizer::packetize_into`). M4 would
//! fragment **once per stream** (`fragment_into`) and have each viewer only
//! stamp its own RTP header (`stamp_into`) — sharing the NAL scan + FU-A framing,
//! but **not** the per-viewer payload copy (each viewer needs its own buffer to
//! encrypt) and **not** the SRTP encryption (per-viewer, different keys).
//!
//! This bench isolates the shareable cost:
//!
//! * `per_viewer`     — N × `packetize_into`  (today)
//! * `shared_fragment`— 1 × `fragment_into` + N × `stamp_into`  (M4)
//!
//! The **difference** is the CPU M4 saves per frame for N viewers. To decide
//! whether to do the WHEP-pump refactor, compare that saving against the
//! per-viewer cost it does **not** remove — SRTP AES-128-GCM encryption, roughly
//! **0.5–2 ns/byte** with AES-NI (≈ 1–4 µs for a full 1500-byte packet's worth on
//! a typical frame). If fragmentation is a small fraction of encrypt, M4's
//! integration is not worth the hot-path risk; invest in edge fan-out (M3)
//! instead.
//!
//! Run: `cargo bench --bench whep_packetize --features webrtc`

fn main() {
    #[cfg(feature = "webrtc")]
    bench::run();
    #[cfg(not(feature = "webrtc"))]
    eprintln!("whep_packetize requires `--features webrtc` (the `rtp` module); skipped");
}

#[cfg(feature = "webrtc")]
mod bench {
    use std::hint::black_box;

    use arcly_stream::protocol::rtp::{RtpFragment, RtpPacketizer};
    use criterion::{BenchmarkId, Criterion, Throughput};

    /// One representative IDR access unit: SPS + PPS (single-NAL packets) and a
    /// large slice NAL that fragments into ~25 FU-A packets at a 1200-byte MTU —
    /// the case where fragmentation work is non-trivial.
    fn idr_access_unit() -> Vec<u8> {
        let mut au = Vec::new();
        au.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1f]); // SPS
        au.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xce, 0x3c, 0x80]); // PPS
        au.extend_from_slice(&[0, 0, 0, 1, 0x65]); // IDR NAL header
        au.extend((0..30_000u32).map(|i| i as u8)); // ~30 KB slice → FU-A
        au
    }

    const MTU: usize = 1200;
    const PT: u8 = 96;
    const TS: u32 = 90_000;

    pub fn run() {
        let mut c = Criterion::default().configure_from_args();
        let au = idr_access_unit();
        let mut group = c.benchmark_group("whep_packetize_per_frame");

        for viewers in [1usize, 16, 64, 256] {
            group.throughput(Throughput::Elements(viewers as u64));

            // TODAY: each viewer fragments + stamps the whole AU itself.
            group.bench_with_input(
                BenchmarkId::new("per_viewer", viewers),
                &viewers,
                |b, &n| {
                    let mut pkts: Vec<RtpPacketizer> = (0..n)
                        .map(|i| RtpPacketizer::new(PT, 0x1000 + i as u32, MTU))
                        .collect();
                    let mut out: Vec<Vec<u8>> = Vec::new();
                    b.iter(|| {
                        for p in pkts.iter_mut() {
                            p.packetize_into(black_box(&au), TS, &mut out);
                            black_box(&out);
                        }
                    });
                },
            );

            // M4: fragment once, then each viewer only stamps its RTP header.
            group.bench_with_input(
                BenchmarkId::new("shared_fragment", viewers),
                &viewers,
                |b, &n| {
                    let template = RtpPacketizer::new(PT, 1, MTU);
                    let mut pkts: Vec<RtpPacketizer> = (0..n)
                        .map(|i| RtpPacketizer::new(PT, 0x1000 + i as u32, MTU))
                        .collect();
                    let mut frags: Vec<RtpFragment> = Vec::new();
                    let mut buf: Vec<u8> = Vec::new();
                    b.iter(|| {
                        template.fragment_into(black_box(&au), &mut frags);
                        for p in pkts.iter_mut() {
                            for f in frags.iter() {
                                p.stamp_into(f, TS, &mut buf);
                                black_box(&buf);
                            }
                        }
                    });
                },
            );
        }
        group.finish();
        c.final_summary();
    }
}
