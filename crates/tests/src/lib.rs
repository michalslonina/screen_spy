//! Runs every test in the workspace in a single executable.
//!
//! Each crate exposes its tests through the `test-support` feature as a list
//! of `(name, fn())` pairs. The runner isolates each case with `catch_unwind`,
//! reports pass/fail, and returns a nonzero exit code if anything failed.

use std::panic::{self, AssertUnwindSafe};
use std::time::Instant;

type Case = (&'static str, fn());

/// The WHEP e2e viewer/probe, built only with the `webrtc` feature.
#[cfg(feature = "webrtc")]
pub mod whep_probe;

pub fn run() -> i32 {
    // Panics are expected test failures; the runner prints them itself.
    let previous_hook = panic::take_hook();
    panic::set_hook(Box::new(|_| {}));

    let suites: [(&str, Vec<Case>); 5] = [
        ("proto", screen_spy_proto::test_cases()),
        ("media", screen_spy_media::test_cases()),
        ("agent", screen_spy_agent::test_cases()),
        ("server", screen_spy_server::test_cases()),
        ("cli", screen_spy_cli::test_cases()),
    ];

    let total: usize = suites.iter().map(|(_, cases)| cases.len()).sum();
    println!("screen-spy tests: {total} case(s) in one executable\n");

    let started = Instant::now();
    let mut passed = 0usize;
    let mut failed: Vec<String> = Vec::new();

    for (suite, cases) in suites {
        for (name, case) in cases {
            let case_started = Instant::now();
            let outcome = panic::catch_unwind(AssertUnwindSafe(case));
            let elapsed = case_started.elapsed().as_millis();
            match outcome {
                Ok(()) => {
                    passed += 1;
                    println!("PASS  {suite}::{name} ({elapsed} ms)");
                }
                Err(payload) => {
                    let message = payload
                        .downcast_ref::<&str>()
                        .map(|text| (*text).to_string())
                        .or_else(|| payload.downcast_ref::<String>().cloned())
                        .unwrap_or_else(|| "test panicked".to_string());
                    println!("FAIL  {suite}::{name} ({elapsed} ms): {message}");
                    failed.push(format!("{suite}::{name}"));
                }
            }
        }
    }

    panic::set_hook(previous_hook);

    println!(
        "\n{passed} passed, {} failed, {total} total in {:.2?}",
        failed.len(),
        started.elapsed()
    );
    if failed.is_empty() {
        0
    } else {
        for name in &failed {
            eprintln!("failed: {name}");
        }
        1
    }
}
