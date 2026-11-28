//! Broadcast fan-out throughput: the engine's headline property.
//!
//! Measures `StreamHandle::publish_frame` cost as the subscriber count grows —
//! it should stay flat, because publish clones one `Arc<MediaFrame>` pointer per
//! receiver rather than the payload. Run with `cargo bench`.

use std::hint::black_box;

use arcly_stream::prelude::*;
use bytes::Bytes;
use criterion::{criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};

fn make_frame() -> MediaFrame {
    // A representative ~4 KiB encoded video slice.
    MediaFrame::new_video(0, 0, Bytes::from(vec![0u8; 4096]), CodecId::H264, false)
}

fn bench_fanout(c: &mut Criterion) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime");

    let mut group = c.benchmark_group("publish_frame_fanout");
    for subscribers in [0usize, 1, 16, 256, 4096] {
        // One pointer-clone per receiver is the unit of work we expect to scale.
        group.throughput(Throughput::Elements(1));
        group.bench_with_input(
            BenchmarkId::from_parameter(subscribers),
            &subscribers,
            |b, &n| {
                let engine = Engine::builder()
                    .application(AppSpec::new("live").broadcast_capacity(8192))
                    .build();
                let key = StreamKey::new("live", "bench");
                let handle = rt.block_on(engine.start_publish(&key)).expect("start");

                // Hold N live receivers so each publish fans out to all of them.
                let _subs: Vec<_> = (0..n).map(|_| handle.subscribe()).collect();

                b.iter(|| {
                    let _ = black_box(handle.publish_frame(make_frame()));
                });
            },
        );
    }
    group.finish();
}

criterion_group!(benches, bench_fanout);
criterion_main!(benches);
