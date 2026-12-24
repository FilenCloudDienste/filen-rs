//! The network state's and a transfer's wait's unit tests (`src/network/wasm_tests.rs`), on wasm32
//! under node, beside the web clock's: the crate's other unit tests do not build for wasm32. From
//! `filen-sdk-rs`:
//!
//! ```sh
//! CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUNNER=wasm-bindgen-test-runner \
//!     cargo test --target wasm32-unknown-unknown -F wasm-full --test web_network_tests \
//!     -Z build-std=panic_abort,std
//! ```
#![cfg(all(target_family = "wasm", target_os = "unknown"))]

// The modules as the crate builds them, with their tests; the test crate uses only some of their
// items, and re-exports of them. The crate itself is not linked: its exports would clash with
// these modules'.
#[allow(dead_code, unused_imports)]
#[path = "../src/clock/mod.rs"]
mod clock;

#[allow(dead_code)]
#[path = "../src/consts.rs"]
mod consts;

#[allow(dead_code, unused_imports)]
#[path = "../src/network/mod.rs"]
mod network;

#[allow(dead_code, unused_imports)]
#[path = "../src/schedule/mod.rs"]
mod schedule;

/// The control of a job, which only a native build's transfers are paused by: the web build makes
/// none. The module itself spawns on the crate's runtime.
mod job {
	#[derive(Debug, Clone)]
	pub(crate) enum JobControl {}

	pub(crate) struct Stopped;

	impl JobControl {
		pub(crate) fn is_pause_requested(&self) -> bool {
			match *self {}
		}

		pub(crate) async fn checkpoint(&self) -> Result<(), Stopped> {
			match *self {}
		}

		pub(crate) async fn pause_changed(&self, _paused: bool) {
			match *self {}
		}
	}
}

/// The crate's own aliases, as the web build has them.
mod util {
	pub(crate) type MaybeArc<T> = std::rc::Rc<T>;
	pub(crate) type MaybeSendCallback<'a, T> = std::rc::Rc<dyn Fn(T) + 'a>;
}

/// The kinds of error the tests report a failed attempt with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, tsify::Tsify)]
#[tsify(into_wasm_abi)]
pub enum ErrorKind {
	Reqwest,
}
