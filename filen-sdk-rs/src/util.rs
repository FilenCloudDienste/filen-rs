use std::{
	collections::{HashMap, HashSet},
	hash::BuildHasher,
	sync::{Arc, atomic::Ordering},
};

pub struct PathIterator<'a> {
	path: &'a str,
	split: std::str::MatchIndices<'a, char>,
	last_idx: usize,
}

impl<'a> PathIterator<'a> {
	fn new(path: &'a str) -> Self {
		let path = path.trim_start_matches('/');
		Self {
			path,
			split: path.match_indices('/'),
			last_idx: 0,
		}
	}
}

impl<'a> Iterator for PathIterator<'a> {
	type Item = (&'a str, &'a str);

	// Every index is 0, a `/` from `match_indices`, or one past one; all are char boundaries.
	#[allow(clippy::string_slice)]
	fn next(&mut self) -> Option<Self::Item> {
		loop {
			if self.last_idx >= self.path.len() {
				return None;
			}
			match self.split.next() {
				Some((idx, _)) => {
					let slice = &self.path[self.last_idx..idx];
					// Skip empty components produced by consecutive '/', so
					// "a//b" behaves like "a/b" — consistent with the
					// leading-slash trim in `new` and with POSIX path semantics.
					if slice.is_empty() {
						self.last_idx = idx + 1;
						continue;
					}
					// Trim leading separators off the remainder so it never
					// starts with '/' (interior duplicates deeper in the path
					// collapse as iteration continues).
					let rest = self.path[idx + 1..].trim_start_matches('/');
					self.last_idx = idx + 1;
					return Some((slice, rest));
				}
				None => {
					let slice = &self.path[self.last_idx..];
					self.last_idx = self.path.len();
					return Some((slice, ""));
				}
			}
		}
	}
}

pub trait PathIteratorExt {
	fn path_iter(&self) -> PathIterator<'_>;
}

impl PathIteratorExt for str {
	fn path_iter(&self) -> PathIterator<'_> {
		PathIterator::new(self)
	}
}

/// Waits `until`: on the web, one `setTimeout` on the calling thread (see `clock`).
pub async fn sleep(until: std::time::Duration) {
	crate::clock::sleep(until).await;
}

#[cfg(not(target_family = "wasm"))]
pub type MaybeSendBoxFuture<'a, T> = futures::future::BoxFuture<'a, T>;
#[cfg(target_family = "wasm")]
pub type MaybeSendBoxFuture<'a, T> = futures::future::LocalBoxFuture<'a, T>;

#[cfg(not(target_family = "wasm"))]
pub(crate) type MaybeSendBoxStream<'a, T> = futures::stream::BoxStream<'a, T>;
#[cfg(target_family = "wasm")]
pub(crate) type MaybeSendBoxStream<'a, T> = futures::stream::LocalBoxStream<'a, T>;

#[cfg(not(target_family = "wasm"))]
pub trait MaybeSendSync: Send + Sync {}
#[cfg(target_family = "wasm")]
pub trait MaybeSendSync {}

#[cfg(not(target_family = "wasm"))]
impl<T: Send + Sync> MaybeSendSync for T {}
#[cfg(target_family = "wasm")]
impl<T> MaybeSendSync for T {}

#[cfg(not(target_family = "wasm"))]
pub trait MaybeSend: Send {}
#[cfg(target_family = "wasm")]
pub trait MaybeSend {}

#[cfg(not(target_family = "wasm"))]
impl<T: Send> MaybeSend for T {}
#[cfg(target_family = "wasm")]
impl<T> MaybeSend for T {}

#[cfg(not(target_family = "wasm"))]
pub type MaybeSendCallback<'a, T> = std::sync::Arc<dyn Fn(T) + Send + Sync + 'a>;
#[cfg(target_family = "wasm")]
pub type MaybeSendCallback<'a, T> = std::rc::Rc<dyn Fn(T) + 'a>;

/// A borrowed callback on `&T`, `Send + Sync` where the target has threads, so a future holding a
/// reference to it stays `Send` there.
#[cfg(not(target_family = "wasm"))]
pub(crate) type MaybeSendSyncRefFn<'a, T> = dyn Fn(&T) + Send + Sync + 'a;
#[cfg(target_family = "wasm")]
pub(crate) type MaybeSendSyncRefFn<'a, T> = dyn Fn(&T) + 'a;

#[cfg(not(target_family = "wasm"))]
pub type MaybeArc<T> = std::sync::Arc<T>;
#[cfg(target_family = "wasm")]
pub type MaybeArc<T> = std::rc::Rc<T>;

#[cfg(not(target_family = "wasm"))]
pub type MaybeArcWeak<T> = std::sync::Weak<T>;
#[cfg(target_family = "wasm")]
pub type MaybeArcWeak<T> = std::rc::Weak<T>;

// Used only by the JS glue: `commander_thread` in runtime.rs (under `uniffi`, `wasm-full` and
// `napi`) and `chats::js_impls` (under `uniffi`, `wasm-full` and `napi`).
#[cfg(any(feature = "uniffi", feature = "wasm-full", feature = "napi"))]
pub(crate) trait WasmResultExt<T> {
	fn expect_or_throw(self, msg: &str) -> T;
}

#[cfg(any(feature = "uniffi", feature = "wasm-full", feature = "napi"))]
impl<T, E: std::fmt::Debug> WasmResultExt<T> for Result<T, E> {
	fn expect_or_throw(self, msg: &str) -> T {
		#[cfg(all(target_family = "wasm", target_os = "unknown"))]
		{
			use wasm_bindgen::UnwrapThrowExt;
			self.expect_throw(msg)
		}
		#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
		{
			self.expect(msg)
		}
	}
}

#[cfg(any(feature = "uniffi", feature = "wasm-full", feature = "napi"))]
impl<T> WasmResultExt<T> for Option<T> {
	fn expect_or_throw(self, msg: &str) -> T {
		#[cfg(all(target_family = "wasm", target_os = "unknown"))]
		{
			use wasm_bindgen::UnwrapThrowExt;
			self.expect_throw(msg)
		}
		#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
		{
			self.expect(msg)
		}
	}
}

#[cfg(feature = "uniffi")]
type DateTime = chrono::DateTime<chrono::Utc>;
#[cfg(feature = "uniffi")]
uniffi::custom_type!(DateTime, i64, {
	remote,
	lower: |dt: &DateTime| dt.timestamp_millis(),
	try_lift: |millis: i64| {
		chrono::DateTime::<chrono::Utc>::from_timestamp_millis(millis).ok_or_else(|| uniffi::deps::anyhow::anyhow!("invalid timestamp millis: {}", millis))
	},
});

#[cfg(feature = "multi-threaded-crypto")]
pub(crate) trait IntoMaybeParallelIterator: rayon::iter::IntoParallelIterator {
	fn into_maybe_par_iter(self) -> Self::Iter
	where
		Self: Sized,
	{
		Self::into_par_iter(self)
	}
}
#[cfg(feature = "multi-threaded-crypto")]
impl<T> IntoMaybeParallelIterator for T where T: rayon::iter::IntoParallelIterator {}

#[cfg(not(feature = "multi-threaded-crypto"))]
pub(crate) trait IntoMaybeParallelIterator: IntoIterator {
	fn into_maybe_par_iter(self) -> Self::IntoIter
	where
		Self: Sized,
	{
		Self::into_iter(self)
	}
}
#[cfg(not(feature = "multi-threaded-crypto"))]
impl<T> IntoMaybeParallelIterator for T where T: IntoIterator {}

/// BLAKE3 hashing on the rayon pool when there is one: without `multi-threaded-crypto` the
/// crate links no rayon, so blake3's `rayon` feature (which pulls in rayon-core for
/// `update_rayon`) is enabled only with it.
pub(crate) trait MaybeParallelHasher {
	fn update_maybe_par(&mut self, data: &[u8]);
}

impl MaybeParallelHasher for blake3::Hasher {
	fn update_maybe_par(&mut self, data: &[u8]) {
		#[cfg(feature = "multi-threaded-crypto")]
		self.update_rayon(data);
		#[cfg(not(feature = "multi-threaded-crypto"))]
		self.update(data);
	}
}

pub(crate) struct AtomicDropCanceller {
	cancelled: Arc<std::sync::atomic::AtomicBool>,
}

impl AtomicDropCanceller {
	pub fn cancelled(&self) -> &Arc<std::sync::atomic::AtomicBool> {
		&self.cancelled
	}
}

impl Default for AtomicDropCanceller {
	fn default() -> Self {
		Self {
			cancelled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
		}
	}
}

impl Drop for AtomicDropCanceller {
	fn drop(&mut self) {
		self.cancelled.store(true, Ordering::Relaxed);
	}
}

/// An [`UnboundedReceiver`](tokio::sync::mpsc::UnboundedReceiver) with a one-slot PEEK buffer:
/// [`peek`](Self::peek) reads the next message WITHOUT removing it from the logical queue, so a later
/// [`recv`](Self::recv)/[`try_recv`](Self::try_recv) still yields it. Useful when a `select!` arm must
/// react to "a message is waiting" — e.g. to abort a wait — while the message itself has to be CONSUMED
/// elsewhere: an mpsc receiver has neither a peek nor a push-front, so the only way to look without
/// losing is to pull and park. Peeking is IDEMPOTENT while a message is buffered (a second peek returns
/// the buffered one and pulls nothing new), so racing peeks can never clobber or reorder messages — the
/// rest stay queued in the channel, in order. A closed-and-empty channel surfaces as `peek`/`recv` →
/// `None`.
#[cfg(feature = "cache")]
pub(crate) struct PeekableReceiver<T> {
	inner: tokio::sync::mpsc::UnboundedReceiver<T>,
	buffered: Option<T>,
}

#[cfg(feature = "cache")]
impl<T> PeekableReceiver<T> {
	pub fn new(inner: tokio::sync::mpsc::UnboundedReceiver<T>) -> Self {
		Self {
			inner,
			buffered: None,
		}
	}

	/// Await the next message and park it WITHOUT consuming it; a following `recv`/`try_recv` returns it.
	/// Idempotent while a message is already buffered (returns the buffered one, pulls nothing new).
	/// Resolves to `None` once the channel is closed and empty.
	pub async fn peek(&mut self) -> Option<&T> {
		if self.buffered.is_none() {
			self.buffered = self.inner.recv().await;
		}
		self.buffered.as_ref()
	}

	/// Await the next message, draining the peek buffer first. `None` once the channel is closed and empty.
	pub async fn recv(&mut self) -> Option<T> {
		match self.buffered.take() {
			Some(msg) => Some(msg),
			None => self.inner.recv().await,
		}
	}

	/// Non-blocking take, draining the peek buffer first. `None` if nothing is buffered or queued.
	pub fn try_recv(&mut self) -> Option<T> {
		match self.buffered.take() {
			Some(msg) => Some(msg),
			None => self.inner.try_recv().ok(),
		}
	}

	/// The receiver, for a caller that peeks no more. A message still parked by a [`peek`](Self::peek)
	/// is dropped with the buffer.
	#[cfg(any(test, all(target_family = "wasm", target_os = "unknown")))]
	pub fn into_inner(self) -> tokio::sync::mpsc::UnboundedReceiver<T> {
		self.inner
	}
}

/// A [`BuildHasher`] keyed with fresh randomness per map, for maps keyed by names an archive or
/// a drive listing chose.
///
/// std's default `RandomState` is not used for them because it has no entropy source on
/// `wasm32-unknown-unknown`: there it takes its keys from the address of a stack slot and of a
/// fresh heap allocation, which a wasm module's linear memory hands out the same way run after
/// run, so its keys are in effect fixed and can be guessed, and such a map could be made to
/// collide on purpose. `rand::random` draws on the browser's `crypto.getRandomValues` there.
#[derive(Clone)]
pub(crate) struct SeededState {
	keys: (u64, u64),
}

impl Default for SeededState {
	fn default() -> Self {
		Self {
			keys: (rand::random(), rand::random()),
		}
	}
}

impl BuildHasher for SeededState {
	type Hasher = siphasher::sip::SipHasher13;

	fn build_hasher(&self) -> Self::Hasher {
		siphasher::sip::SipHasher13::new_with_keys(self.keys.0, self.keys.1)
	}
}

pub(crate) type SeededMap<K, V> = HashMap<K, V, SeededState>;
pub(crate) type SeededSet<K> = HashSet<K, SeededState>;

/// `n` as a `u64`, for a count or offset that crosses a wire or a public API. Never saturates in
/// practice: no target this builds for has a `usize` wider than 64 bits.
#[cfg(feature = "cache")]
pub(crate) fn widen(n: usize) -> u64 {
	u64::try_from(n).unwrap_or(u64::MAX)
}

/// A panic's message, when its payload is text (what `panic!` makes).
#[cfg(any(feature = "archive", feature = "cache"))]
pub(crate) fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
	if let Some(s) = payload.downcast_ref::<&str>() {
		(*s).to_string()
	} else if let Some(s) = payload.downcast_ref::<String>() {
		s.clone()
	} else {
		"non-string panic payload".to_string()
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn path_iterator() {
		assert_eq!(
			"root/dir/file.txt".path_iter().collect::<Vec<_>>(),
			vec![
				("root", "dir/file.txt"),
				("dir", "file.txt"),
				("file.txt", "")
			]
		);
		assert_eq!(
			"root/dir/".path_iter().collect::<Vec<_>>(),
			vec![("root", "dir/"), ("dir", "")]
		);
		assert_eq!(
			"/root/dir/".path_iter().collect::<Vec<_>>(),
			vec![("root", "dir/"), ("dir", "")]
		);
		assert_eq!("root".path_iter().collect::<Vec<_>>(), vec![("root", "")]);
		assert_eq!("/".path_iter().collect::<Vec<_>>(), vec![]);
		assert_eq!("".path_iter().collect::<Vec<_>>(), vec![]);
	}

	#[test]
	fn path_iterator_collapses_consecutive_slashes() {
		// An interior double slash must not yield an empty component; "a//b"
		// behaves exactly like "a/b".
		assert_eq!(
			"a//b".path_iter().collect::<Vec<_>>(),
			vec![("a", "b"), ("b", "")]
		);
		assert_eq!(
			"a///b".path_iter().collect::<Vec<_>>(),
			vec![("a", "b"), ("b", "")]
		);
		// Trailing duplicate slashes collapse just like a single trailing slash.
		assert_eq!("a//".path_iter().collect::<Vec<_>>(), vec![("a", "")]);
		// Leading duplicate slashes are trimmed like a single leading slash.
		assert_eq!("//a".path_iter().collect::<Vec<_>>(), vec![("a", "")]);
		// No component is ever empty, even with several interior duplicates.
		let components: Vec<&str> = "a//b//c".path_iter().map(|(c, _)| c).collect();
		assert_eq!(components, vec!["a", "b", "c"]);
	}
}

#[cfg(all(test, feature = "cache"))]
mod peekable_receiver_tests {
	use super::PeekableReceiver;

	#[tokio::test]
	async fn recv_drains_in_fifo_order() {
		let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
		let mut rx = PeekableReceiver::new(rx);
		tx.send(1).unwrap();
		tx.send(2).unwrap();
		drop(tx);
		assert_eq!(rx.recv().await, Some(1));
		assert_eq!(rx.recv().await, Some(2));
		assert_eq!(rx.recv().await, None, "closed + empty -> None");
	}

	/// Peeking is idempotent while a message is buffered: a second peek returns the buffered message and
	/// pulls nothing new, so two racing peeks never clobber or reorder the queue.
	#[tokio::test]
	async fn peek_is_idempotent_and_preserves_order() {
		let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
		let mut rx = PeekableReceiver::new(rx);
		tx.send(1).unwrap();
		tx.send(2).unwrap();
		assert_eq!(rx.peek().await, Some(&1));
		// Peeking again must NOT pull message 2 — it returns the already-buffered message 1.
		assert_eq!(rx.peek().await, Some(&1));
		// The buffered message is delivered first, then message 2 (never consumed by the peeks).
		assert_eq!(rx.recv().await, Some(1));
		assert_eq!(rx.recv().await, Some(2));
	}

	#[tokio::test]
	async fn try_recv_drains_buffer_then_channel() {
		let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
		let mut rx = PeekableReceiver::new(rx);
		tx.send(1).unwrap();
		tx.send(2).unwrap();
		// Buffer message 1 via peek; try_recv must return it before pulling message 2.
		assert_eq!(rx.peek().await, Some(&1));
		assert_eq!(rx.try_recv(), Some(1));
		assert_eq!(rx.try_recv(), Some(2));
		assert_eq!(rx.try_recv(), None, "drained -> None");
	}

	/// A closed channel surfaces as `peek`/`recv` -> `None` (the signal `CacheState::run` treats as the
	/// synthetic shutdown), with no sentinel value to construct.
	#[tokio::test]
	async fn closed_channel_yields_none() {
		let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<i32>();
		let mut rx = PeekableReceiver::new(rx);
		drop(tx);
		assert_eq!(rx.peek().await, None);
		assert_eq!(rx.recv().await, None);
	}
}
