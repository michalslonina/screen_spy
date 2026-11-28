//! `cargo test --workspace` entry point: one test executable for the workspace.

fn main() {
    std::process::exit(screen_spy_tests::run());
}
