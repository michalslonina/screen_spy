//! Entry point for the single workspace test executable.
//!
//! Build and run with `cargo run -p screen-spy-tests`, or run the whole suite
//! through `cargo test --workspace` (the `all` test target calls the same code).

fn main() {
    std::process::exit(screen_spy_tests::run());
}
