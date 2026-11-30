//! Screen capture agent: capture, compression, storage, and remote control.
//!
//! The binary in `main.rs` is a thin wrapper around this library so the test
//! suite can link the same code into a single test executable.

pub mod audio;
pub mod capture;
pub mod client;
pub mod config;
#[cfg(target_os = "linux")]
pub(crate) mod detile;
pub mod encoder;
#[cfg(target_os = "linux")]
pub mod fbgrab;
#[cfg(target_os = "linux")]
pub mod kmsgrab;
pub mod logs;
pub mod media;
pub mod state;
pub mod store;
pub mod synthetic;
pub mod util;
pub mod wayland;

#[cfg(feature = "test-support")]
pub fn test_cases() -> Vec<(&'static str, fn())> {
    let mut cases = Vec::new();
    cases.extend(config::tests::cases());
    cases.extend(store::tests::cases());
    cases.extend(util::tests::cases());
    cases.extend(synthetic::tests::cases());
    cases.extend(capture::tests::cases());
    #[cfg(target_os = "linux")]
    cases.extend(fbgrab::tests::cases());
    #[cfg(target_os = "linux")]
    cases.extend(kmsgrab::tests::cases());
    #[cfg(target_os = "linux")]
    cases.extend(detile::tests::cases());
    cases.extend(wayland::tests::cases());
    cases.extend(encoder::tests::cases());
    cases.extend(media::tests::cases());
    cases.extend(logs::tests::cases());
    cases.extend(client::tests::cases());
    cases
}
