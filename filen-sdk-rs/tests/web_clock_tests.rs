//! The web clock's unit tests (`src/clock/wasm.rs`, and `src/clock/loop_timer.rs` on top of it), on
//! their own: the crate's other unit tests do not build for wasm32, so `cargo test --lib` cannot
//! run these there. They run under node, with the threaded build's flags (`.cargo/config.toml`)
//! and std rebuilt for them, from `filen-sdk-rs`:
//!
//! ```sh
//! CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUNNER=wasm-bindgen-test-runner \
//!     cargo test --target wasm32-unknown-unknown -F wasm-full --test web_clock_tests \
//!     -Z build-std=panic_abort,std
//! ```
//!
//! `wasm-bindgen-test-runner` is wasm-bindgen-cli's, at the version of `wasm-bindgen` in
//! `Cargo.lock`.
#![cfg(all(target_family = "wasm", target_os = "unknown"))]

// The module as the crate builds it, with its tests; the test crate uses only some of its items.
#[allow(dead_code)]
#[path = "../src/clock/wasm.rs"]
mod clock;

// Reaches the clock as `crate::clock`, which is the module above here; its `after` has no caller in
// the test crate.
#[allow(dead_code)]
#[path = "../src/clock/loop_timer.rs"]
mod loop_timer;
