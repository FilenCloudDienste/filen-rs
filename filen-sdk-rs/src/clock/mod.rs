//! The timers of the tasks that own a thread or a web worker of their own: the socket's and the
//! cache's.
//!
//! Natively these are tokio's, re-exported unchanged. On the web, wasmtimer keeps one timer heap
//! that every wasm thread shares, driven by a `setTimeout` chain on whichever thread last woke it
//! and advanced with that thread's clock. A deadline there is late for as long as that thread is
//! busy (the cache worker in a synchronous apply) or parked in `Atomics.wait` (a rayon thread),
//! and off by the gap between the two threads' time origins. The web timers here are one
//! `setTimeout` on the event loop of the thread that waits on them, which nothing but that thread
//! being busy delays.
//!
//! On the web a timer is bound to the thread that first polls it (`futures_timer::Delay` is a
//! `SendWrapper`): poll and drop it on that thread, as a task's own locals are. An [`Instant`]
//! reads the calling thread's clock, so only compare those taken on one thread.

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
mod wasm;

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
pub(crate) use tokio::time::{Instant, interval, sleep, sleep_until, timeout};
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub(crate) use wasm::{Instant, interval, sleep, sleep_until, timeout};
