#![feature(
	min_specialization,
	try_with_capacity,
	ascii_char,
	// only not stable because it broke crates relying on itertools (https://github.com/rust-lang/rust/issues/79524)
	// is virtually guaranteed to be stabilized as is once https://github.com/rust-lang/rust/issues/89151 is resolved
	iter_intersperse,
	// stable in 1.95
	cfg_select
)]
// `std::alloc::set_alloc_error_hook`, which `js::wasm_hooks` uses to report a failed allocation on
// wasm, where the default hook's message goes nowhere before the trap (rustc's `-Zoom=panic` is
// not on this toolchain).
#![cfg_attr(
	all(target_family = "wasm", target_os = "unknown"),
	feature(alloc_error_hook)
)]
#![allow(type_alias_bounds)]
// `Client::extract_archive`'s future nests deep enough that computing its layout overflows the
// default limit of 128 queries in an optimized build.
#![recursion_limit = "256"]

// The archive codecs run on a thread they may block, which on wasm only the threaded `wasm-full`
// build has (`blocking::WorkerSlot`).
#[cfg(all(
	feature = "archive",
	target_family = "wasm",
	target_os = "unknown",
	not(feature = "wasm-full")
))]
compile_error!(
	"the `archive` feature needs `wasm-full` on wasm32-unknown-unknown; the service-worker build \
	 turns default features off"
);

// The `napi` build is a Node-API addon, which only native Node loads, and a binding build of its
// own next to uniffi's: their exports share names and their runtimes are set up differently.
#[cfg(all(feature = "napi", target_family = "wasm"))]
compile_error!("the `napi` feature builds a Node-API addon and is native-only");
#[cfg(all(feature = "napi", feature = "uniffi"))]
compile_error!("`napi` and `uniffi` are separate binding builds; enable one");

// The lib test binary's allocator: the system one, metered so a test can bound the heap a codec
// takes.
#[cfg(test)]
mod alloc_meter;
#[cfg(test)]
#[global_allocator]
static ALLOCATOR: alloc_meter::Meter = alloc_meter::Meter;

pub(crate) mod api;
pub mod auth;
#[cfg(feature = "archive")]
pub(crate) mod blocking;
// Compiles on native AND wasm32-unknown-unknown (rusqlite ≥0.38 bundles a wasm SQLite). On wasm
// the cache additionally requires `wasm-full` (worker/socket hosting) and the DB lives in OPFS,
// in the account's `sqlite-wasm-vfs` sahpool pool (`cache::opfs`): it survives a reload and the
// startup resync reconciles it with the drive. A browser context without OPFS has no cache.
#[cfg(feature = "cache")]
pub mod cache;
pub mod chats;
// The socket's and the cache's timers, which the service-worker build has neither of.
#[cfg(any(
	not(all(target_family = "wasm", target_os = "unknown")),
	feature = "wasm-full"
))]
pub(crate) mod clock;
pub mod connect;
pub mod consts;
pub mod crypto;
pub mod error;
pub mod fs;
#[cfg(feature = "http-provider")]
pub mod http_provider;
pub mod io;
pub(crate) mod job;
#[cfg(any(
	all(target_family = "wasm", target_os = "unknown"),
	feature = "uniffi",
	feature = "napi"
))]
pub mod js;
pub mod notes;
pub mod obs;
// The OS's certificate verifier and proxy settings, on the desktop and mobile targets (build.rs's
// `platform_net`). Public for `tls_status` and Android's verifier initialisation.
#[cfg(platform_net)]
pub mod platform_net;
pub(crate) mod progress;
// Managed rclone (network drive mounts and `rclone serve`). Native-only: it runs rclone as a child
// process.
#[cfg(all(
	feature = "rclone",
	not(all(target_family = "wasm", target_os = "unknown"))
))]
pub mod rclone;
pub mod runtime;
pub(crate) mod serde;
#[cfg(any(
	not(all(target_family = "wasm", target_os = "unknown")),
	feature = "wasm-full"
))]
pub mod socket;
pub mod sync;
// Folder<->folder sync engine. Native-only: it owns local files, a private read connection to the
// cache, and (later) an FS watcher — none of which the wasm single-connection VFS supports. Builds
// on the `cache` feature (the remote-state mirror it reconciles against).
#[cfg(all(
	feature = "sync-engine",
	not(all(target_family = "wasm", target_os = "unknown"))
))]
pub mod sync_engine;
pub mod thumbnail;
pub mod user;
pub mod util;

pub use error::{Error, ErrorKind};

#[cfg(feature = "uniffi")]
uniffi::setup_scaffolding!();
