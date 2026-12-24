use futures::FutureExt;
#[cfg(feature = "wasm-full")]
pub use wasm_bindgen_rayon::init_thread_pool;

use crate::util::MaybeSend;

// Scoped tasks: rayon runs closures that borrow the caller's stack, and the handle blocks on
// drop until they finish.
#[allow(unsafe_code)]
mod async_scoped_task {
	// The mt-crypto-only scoped-task machinery, gated once at the module rather than per item.
	#[cfg(feature = "multi-threaded-crypto")]
	mod multi_threaded {
		use std::mem::ManuallyDrop;

		pub(super) struct AsyncTaskHandle<T> {
			async_receiver: ManuallyDrop<tokio::sync::oneshot::Receiver<T>>,
		}

		impl<T> AsyncTaskHandle<T> {
			pub(super) fn new(receiver: tokio::sync::oneshot::Receiver<T>) -> Self {
				Self {
					async_receiver: ManuallyDrop::new(receiver),
				}
			}
		}

		impl<T> Drop for AsyncTaskHandle<T> {
			fn drop(&mut self) {
				// SAFETY: we are taking the receiver out of the ManuallyDrop
				// we do this exactly once, in the drop impl, so it's safe
				let mut async_receiver = unsafe { ManuallyDrop::take(&mut self.async_receiver) };

				match async_receiver.try_recv() {
					Ok(_) | Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {}
					Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {
						tracing::debug!(
							"AsyncTaskHandle being dropped before completion, blocking current thread to avoid UB"
						);
						// This wait is mandatory for soundness: the rayon task may still be
						// using data borrowed from the caller's stack. Panicking here would
						// skip the wait and free those borrows early. Every ready-made
						// blocking primitive can panic in some host context —
						// `block_in_place` outside a blocking-allowed multi-threaded-runtime
						// thread (including inside a current-thread `block_on`, whatever
						// handle is entered), `blocking_recv` on any runtime-driving thread,
						// `futures::executor::block_on` inside another futures executor (its
						// `enter()` re-entrancy guard) — so this parks the thread manually
						// instead, consulting no executor thread-locals at all.
						#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
						{
							let _ = park_until_received(async_receiver);
						}
						#[cfg(all(target_family = "wasm", target_os = "unknown"))]
						{
							let _ = async_receiver.blocking_recv();
						}
					}
				}
			}
		}

		impl<T> Future for AsyncTaskHandle<T> {
			type Output = T;

			fn poll(
				self: std::pin::Pin<&mut Self>,
				cx: &mut std::task::Context<'_>,
			) -> std::task::Poll<Self::Output> {
				let this = self.get_mut();
				std::pin::Pin::new(&mut *this.async_receiver)
					.poll(cx)
					.map(|res| res.expect("Thread panicked"))
			}
		}

		/// Blocks the current thread until the receiver resolves by polling it with a
		/// `thread::park`-based waker. The oneshot's waker is fired directly by the rayon-side
		/// `send`/sender-drop, cross-thread, so completion needs no runtime; polling a tokio
		/// oneshot consults no executor state. This cannot panic in any host context (unlike
		/// `block_in_place`, `blocking_recv`, or `futures::executor::block_on`), which the
		/// soundness of [`AsyncTaskHandle`]'s drop depends on. Parking a runtime worker here is
		/// acceptable: the wait is bounded by the rayon task's pure-CPU duration and only happens
		/// on the rare drop-before-completion path.
		#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
		fn park_until_received<T>(
			mut receiver: tokio::sync::oneshot::Receiver<T>,
		) -> Result<T, tokio::sync::oneshot::error::RecvError> {
			use std::{
				pin::Pin,
				sync::Arc,
				task::{Context, Poll, Wake, Waker},
				thread,
			};

			struct ThreadUnparker(thread::Thread);

			impl Wake for ThreadUnparker {
				fn wake(self: Arc<Self>) {
					self.0.unpark();
				}

				fn wake_by_ref(self: &Arc<Self>) {
					self.0.unpark();
				}
			}

			let waker = Waker::from(Arc::new(ThreadUnparker(thread::current())));
			let mut cx = Context::from_waker(&waker);
			loop {
				match Pin::new(&mut receiver).poll(&mut cx) {
					Poll::Ready(res) => return res,
					// A lost unpark token cannot deadlock: `unpark` called between our poll
					// and `park` makes `park` return immediately, and spurious wakeups just
					// re-poll.
					Poll::Pending => thread::park(),
				}
			}
		}

		/// Spawns a closure on the rayon threadpool without requiring 'static lifetime.
		///
		/// # Safety
		/// The caller must guarantee that the closure does not outlive any references it captures.
		pub(super) unsafe fn spawn_unchecked<F>(f: F)
		where
			F: FnOnce() + Send,
		{
			let f = Box::into_raw(Box::new(f));
			struct SendPtr(*mut ());

			unsafe impl Send for SendPtr {}
			let ptr = SendPtr(f as *mut ());

			rayon::spawn(move || {
				let ptr = ptr;
				// SAFETY: we are doing this to bypass the 'static requirement of rayon::spawn
				// this function is unsafe because the caller must guarantee that the closure
				// does not outlive any references it captures
				let f = unsafe { Box::from_raw(ptr.0 as *mut F) };
				f();
			});
		}
	}

	/// Runs a CPU intensive intensive function on the rayon threadpool, returning a future that resolves to the result.
	///
	/// # Important
	/// Requires that this future is ***NEVER*** forgotten, or it can cause UB.
	/// Will block the current thread if dropped before completion.
	///
	/// # Safety
	/// This function should technically be unsafe, however it would be annoying to use unsafe everywhere it is used in this crate
	/// and as a general principle within this crate we should never be leaking any futures anywhere
	/// and with its pub(crate) visibility it should be safe enough.
	///
	/// # Futures Notes
	/// This is a 'naive' implementation of a Scoped Task system with an async interface.
	/// Hopefully, one day it will be possible for such an implementation to exist in a safe manner without the need for blocking on drop.
	/// This is blocked on 2 things
	/// 1) A functional AsyncDrop trait in Rust https://github.com/rust-lang/rust/issues/126482.
	///    I tried to use the existing nightly version behind the feature flag,
	///    but it was giving me a bunch of memory segfaults and other issues,
	///    so I would consider that to be not production ready yet.
	/// 2) A Linear Type system/!Forget trait/!Leak trait/drop guarantee in Rust.
	///    This would allow us to guarantee at compile time that the futures we create here are never leaked or forgotten.
	///    This is a longer term goal without a tracking issue that I could find.
	pub(crate) fn do_cpu_intensive<F, R>(f: F) -> impl Future<Output = R>
	where
		F: FnOnce() -> R + Send,
		R: Send,
	{
		#[cfg(feature = "multi-threaded-crypto")]
		{
			use multi_threaded::{AsyncTaskHandle, spawn_unchecked};

			let (async_sender, async_receiver) = tokio::sync::oneshot::channel::<R>();

			let handle = AsyncTaskHandle::new(async_receiver);
			unsafe {
				spawn_unchecked(move || {
					let res = f();
					let _ = async_sender.send(res);
				});
			};
			handle
		}
		#[cfg(not(feature = "multi-threaded-crypto"))]
		{
			// without being able to spawn on a threadpool, we just run the function asynchronously
			async move { f() }
		}
	}
}
pub(crate) use async_scoped_task::do_cpu_intensive;

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
mod worker_handle {
	use wasm_bindgen::prelude::*;
	use web_sys::{DedicatedWorkerGlobalScope, js_sys::Object};

	#[wasm_bindgen::prelude::wasm_bindgen]
	extern "C" {
		#[wasm_bindgen::prelude::wasm_bindgen(thread_local_v2, js_name = self)]
		static SELF: Option<Object>;
	}

	/// Handle to close the worker when dropped
	/// this is needed because wasm workers don't close automatically when all tasks are done
	/// so we hold a Weak reference to this handle in the worker thread
	/// and a strong reference for any task running on the worker
	/// when all the strong references are dropped the handle will be dropped and close the worker
	pub(super) struct WorkerHandle;

	impl Drop for WorkerHandle {
		fn drop(&mut self) {
			SELF.with(|s| {
				s.clone()
					.unwrap_throw()
					.dyn_into::<DedicatedWorkerGlobalScope>()
					.unwrap_throw()
					.close();
			})
		}
	}

	thread_local! {
		pub(super) static WORKER_HANDLE: std::cell::RefCell<std::rc::Weak<WorkerHandle>>  = const { std::cell::RefCell::new(std::rc::Weak::new()) };
	}
}

/// Why a worker spawned by `spawn_async_claiming` never started, for whatever waits on it to fail
/// with. Never set on native, where a spawned thread always starts.
#[cfg(not(all(
	target_family = "wasm",
	target_os = "unknown",
	not(feature = "wasm-full")
)))]
#[derive(Clone, Default)]
pub(crate) struct WorkerStart {
	#[cfg(any(
		test,
		all(feature = "wasm-full", target_family = "wasm", target_os = "unknown")
	))]
	failure: std::sync::Arc<std::sync::OnceLock<crate::error::WorkerStartupError>>,
}

#[cfg(not(all(
	target_family = "wasm",
	target_os = "unknown",
	not(feature = "wasm-full")
)))]
impl WorkerStart {
	#[cfg(any(
		test,
		all(feature = "wasm-full", target_family = "wasm", target_os = "unknown")
	))]
	fn reason(&self) -> Option<&crate::error::WorkerStartupError> {
		self.failure.get()
	}

	/// The error to fail a waiter with, once the spawner has given up on the worker.
	pub(crate) fn failure(&self) -> Option<crate::Error> {
		cfg_select! {
			any(
				test,
				all(feature = "wasm-full", target_family = "wasm", target_os = "unknown")
			) => {
				self.reason().cloned().map(Into::into)
			}
			_ => {
				None
			}
		}
	}
}

#[cfg(test)]
pub(crate) use worker_start::WorkerInbox;

// A web worker that never starts (its script fails to load, or it never gets as far as running its
// task) drops nothing: the closure it was handed, and every channel end inside, simply leaks. So
// whoever waits on such a worker hears silence, not an error, unless the spawner gives up on it.
#[cfg(any(
	test,
	all(feature = "wasm-full", target_family = "wasm", target_os = "unknown")
))]
mod worker_start {
	use std::{
		sync::{Mutex, PoisonError, TryLockError},
		time::Duration,
	};

	use super::WorkerStart;
	use crate::{Error, ErrorKind, error::WorkerStartupError};

	/// How long a spawned worker may take to start before it is presumed dead. Starting means
	/// fetching and compiling the SDK's wasm module again in the new worker, which takes seconds
	/// on a slow phone, never this long.
	pub(super) const WORKER_START_TIMEOUT: Duration = Duration::from_secs(30);

	/// The error for a worker `error` event, given the message it carried, if it was an
	/// `ErrorEvent` at all.
	pub(super) fn load_error(message: Option<String>) -> WorkerStartupError {
		match message {
			Some(message) if !message.is_empty() => WorkerStartupError::Load(message),
			_ => WorkerStartupError::LoadUnreported,
		}
	}

	/// A spawned worker's receiving end, held until the worker claims it. Exactly one side gets
	/// it: the worker, which then runs, or the spawner, which drops it so every sender sees the
	/// channel close and everything queued on it is dropped. A worker that starts after that
	/// finds nothing to claim and exits.
	pub(crate) struct WorkerInbox<R> {
		receiver: Mutex<Option<R>>,
		start: WorkerStart,
	}

	impl<R> WorkerInbox<R> {
		pub(crate) fn new(receiver: R) -> Self {
			Self {
				receiver: Mutex::new(Some(receiver)),
				start: WorkerStart::default(),
			}
		}

		/// Called by the worker as it starts; `None` once the spawner has given up on it.
		pub(super) fn claim(&self) -> Option<R> {
			self.receiver
				.lock()
				.unwrap_or_else(PoisonError::into_inner)
				.take()
		}

		/// Gives up on a worker that has not claimed the inbox yet, recording why; `false` if it
		/// already has, or is claiming it right now. Never blocks: the spawning thread can be a
		/// page's main thread, which may not wait on a lock.
		pub(crate) fn abandon(&self, reason: WorkerStartupError) -> bool {
			let mut slot = match self.receiver.try_lock() {
				Ok(slot) => slot,
				Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
				Err(TryLockError::WouldBlock) => return false,
			};
			let Some(receiver) = slot.take() else {
				return false;
			};
			// Recorded before the receiver drops, so a sender that sees the channel close can
			// read why.
			let _ = self.start.failure.set(reason);
			drop(slot);
			drop(receiver);
			true
		}

		/// What whoever waits on the worker reads why it never started from.
		pub(crate) fn start(&self) -> &WorkerStart {
			&self.start
		}
	}

	/// The value a commander call settles with when the commander worker could not run it.
	pub(crate) trait CommanderOutput {
		fn commander_unavailable(error: Error) -> Self;
	}

	impl<T, E: From<Error>> CommanderOutput for Result<T, E> {
		fn commander_unavailable(error: Error) -> Self {
			Err(error.into())
		}
	}

	/// The error for a call whose result sender was dropped unsent, given the commander's start.
	pub(super) fn commander_unavailable_error(start: &WorkerStart) -> Error {
		start.failure().unwrap_or_else(|| {
			Error::custom(
				ErrorKind::Internal,
				"commander worker dropped a call without a result",
			)
		})
	}

	#[cfg(test)]
	mod tests {
		use super::*;

		#[test]
		fn an_error_event_message_becomes_the_load_error() {
			assert_eq!(
				load_error(Some("SyntaxError: unexpected token".to_owned())),
				WorkerStartupError::Load("SyntaxError: unexpected token".to_owned())
			);
		}

		#[test]
		fn an_event_without_a_message_is_still_a_load_error() {
			assert_eq!(load_error(None), WorkerStartupError::LoadUnreported);
			assert_eq!(
				load_error(Some(String::new())),
				WorkerStartupError::LoadUnreported
			);
		}

		#[test]
		fn a_startup_error_says_why_the_worker_never_ran() {
			assert_eq!(
				WorkerStartupError::Spawn("SecurityError".to_owned()).to_string(),
				"worker could not be created: SecurityError"
			);
			assert_eq!(
				WorkerStartupError::Load("NetworkError".to_owned()).to_string(),
				"worker failed to load: NetworkError"
			);
			assert_eq!(
				WorkerStartupError::LoadUnreported.to_string(),
				"worker failed to load (no error details)"
			);
			assert_eq!(
				WorkerStartupError::TimedOut(WORKER_START_TIMEOUT).to_string(),
				"worker did not start within 30s"
			);
		}

		#[test]
		fn abandoning_an_unclaimed_inbox_fails_everything_queued_on_it() {
			let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
			let (result_sender, mut result_receiver) = tokio::sync::oneshot::channel::<()>();
			sender.send(result_sender).unwrap();
			let inbox = WorkerInbox::new(receiver);

			assert!(inbox.abandon(WorkerStartupError::TimedOut(WORKER_START_TIMEOUT)));

			assert!(sender.is_closed());
			assert_eq!(
				result_receiver.try_recv(),
				Err(tokio::sync::oneshot::error::TryRecvError::Closed)
			);
			assert_eq!(
				inbox.start().reason(),
				Some(&WorkerStartupError::TimedOut(Duration::from_secs(30)))
			);
		}

		#[test]
		fn a_worker_starting_after_it_was_abandoned_claims_nothing() {
			let inbox = WorkerInbox::new(());
			assert!(inbox.abandon(WorkerStartupError::LoadUnreported));
			assert_eq!(inbox.claim(), None);
		}

		#[test]
		fn a_claimed_inbox_cannot_be_abandoned() {
			let inbox = WorkerInbox::new(());
			assert_eq!(inbox.claim(), Some(()));
			assert!(!inbox.abandon(WorkerStartupError::LoadUnreported));
			assert_eq!(inbox.start().reason(), None);
		}

		#[test]
		fn an_inbox_being_claimed_is_left_to_the_worker() {
			let inbox = WorkerInbox::new(());
			let claiming = inbox.receiver.lock().unwrap();
			assert!(!inbox.abandon(WorkerStartupError::LoadUnreported));
			drop(claiming);
			assert_eq!(inbox.claim(), Some(()));
		}

		#[test]
		fn the_first_reason_to_abandon_an_inbox_is_kept() {
			let inbox = WorkerInbox::new(());
			assert!(inbox.abandon(WorkerStartupError::LoadUnreported));
			assert!(!inbox.abandon(WorkerStartupError::TimedOut(WORKER_START_TIMEOUT)));
			assert_eq!(
				inbox.start().reason(),
				Some(&WorkerStartupError::LoadUnreported)
			);
		}

		#[test]
		fn a_call_on_an_abandoned_commander_fails_with_the_startup_error() {
			let inbox = WorkerInbox::new(());
			inbox.abandon(WorkerStartupError::Load("NetworkError".to_owned()));

			let result = Result::<(), Error>::commander_unavailable(commander_unavailable_error(
				inbox.start(),
			));

			let error = result.unwrap_err();
			assert_eq!(error.kind(), ErrorKind::Internal);
			assert_eq!(
				error.downcast_ref::<WorkerStartupError>(),
				Some(&WorkerStartupError::Load("NetworkError".to_owned()))
			);
		}
	}
}

#[cfg(any(feature = "uniffi", feature = "wasm-full", feature = "napi"))]
mod commander_thread {
	#[cfg(all(target_family = "wasm", target_os = "unknown"))]
	use std::ops::Deref;
	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	use std::sync::OnceLock;
	#[cfg(all(target_family = "wasm", target_os = "unknown"))]
	use std::sync::{Mutex, PoisonError};
	use std::{mem::ManuallyDrop, pin::Pin};

	use futures::Stream;
	#[cfg(all(target_family = "wasm", target_os = "unknown"))]
	use futures::{StreamExt, stream::FuturesUnordered};

	use pin_project_lite::pin_project;

	use super::WorkerStart;
	#[cfg(all(target_family = "wasm", target_os = "unknown"))]
	use crate::runtime::{
		spawn_async_claiming,
		worker_start::{CommanderOutput, commander_unavailable_error},
	};
	use crate::util::MaybeSend;
	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	use crate::util::WasmResultExt;

	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	static COMMANDER_RUNTIME_HANDLE: OnceLock<RuntimeHandle> = OnceLock::new();
	// Replaceable on wasm: a commander worker that never started is given up on, and the next
	// call spawns a fresh one.
	#[cfg(all(target_family = "wasm", target_os = "unknown"))]
	static COMMANDER_RUNTIME_HANDLE: Mutex<Option<RuntimeHandle>> = Mutex::new(None);

	#[cfg(all(target_family = "wasm", target_os = "unknown"))]
	type TaskReceiver = tokio::sync::mpsc::UnboundedReceiver<Box<dyn FnOnceBox>>;

	#[cfg(all(target_family = "wasm", target_os = "unknown"))]
	trait FnOnceBox: Send + 'static {
		fn call_box(self: Box<Self>) -> Pin<Box<dyn Future<Output = ()> + 'static>>;
	}

	#[cfg(all(target_family = "wasm", target_os = "unknown"))]
	impl<F, Fut> FnOnceBox for F
	where
		F: FnOnce() -> Fut + Send + 'static,
		Fut: Future<Output = ()> + 'static,
	{
		fn call_box(self: Box<Self>) -> Pin<Box<dyn Future<Output = ()> + 'static>> {
			Box::pin((*self)())
		}
	}

	struct RuntimeHandle {
		#[cfg(all(target_family = "wasm", target_os = "unknown"))]
		sender: tokio::sync::mpsc::UnboundedSender<Box<dyn FnOnceBox>>,
		// Handed to every call, which reads from it why it failed if the worker never started.
		#[cfg(all(target_family = "wasm", target_os = "unknown"))]
		start: WorkerStart,
		#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
		tokio_handle: tokio::runtime::Handle,
		// Held only for its Drop: closing this oneshot signals the commander runtime
		// thread to stop (`close_receiver.await` resolves), shutting down the runtime.
		#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
		_close_sender: tokio::sync::oneshot::Sender<()>,
	}

	impl RuntimeHandle {
		fn new() -> Self {
			#[cfg(all(target_family = "wasm", target_os = "unknown"))]
			{
				let (sender, receiver) =
					tokio::sync::mpsc::unbounded_channel::<Box<dyn FnOnceBox>>();
				let start = spawn_async_claiming("commander", receiver, run_commander);
				Self { sender, start }
			}
			#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
			{
				let runtime = tokio::runtime::Builder::new_multi_thread()
					.enable_all()
					.build()
					.expect_or_throw("Failed to create commander runtime");
				let handle = runtime.handle().clone();

				// Drive the in-flight hang watchdog on this runtime too. The standalone SDK
				// artifact (uniffi/wasm-full: the Notes/Chats/transfers path) installs the
				// InflightLayer but, unlike the cache, had no runtime spawning the watchdog that
				// consumes it — so its per-span bookkeeping was dead weight and the "still running
				// after Ns" hang signal never fired. `spawn_inflight_watchdog` is idempotent via a
				// process-wide guard, so this is a no-op if the cache runtime already claimed it.
				{
					let _guard = handle.enter();
					crate::obs::spawn_inflight_watchdog();
				}

				let (close_sender, close_receiver) = tokio::sync::oneshot::channel::<()>();

				std::thread::spawn(move || {
					runtime.block_on(async {
						let _ = close_receiver.await;
						tracing::debug!("Commander runtime shutting down");
					});
				});

				Self {
					tokio_handle: handle,
					_close_sender: close_sender,
				}
			}
		}

		fn build_and_spawn<F, Fut>(&self, fut_builder: CommanderFutBuilder<F, Fut, Fut::Output>)
		where
			F: FnOnce() -> Fut + Send + 'static,
			Fut: Future + MaybeSend + 'static,
			Fut::Output: Send + 'static,
		{
			#[cfg(all(target_family = "wasm", target_os = "unknown"))]
			{
				// Fails only once the worker was given up on: the task drops here, and its
				// handle reports why.
				let _ = self.sender.send(Box::new(move || {
					Box::pin(CommanderTask::new(fut_builder))
						as Pin<Box<dyn Future<Output = ()> + 'static>>
				}));
			}
			#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
			{
				self.tokio_handle.spawn(CommanderTask::new(fut_builder));
			}
		}
	}

	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	fn get_or_init_async_runtime() -> &'static RuntimeHandle {
		COMMANDER_RUNTIME_HANDLE.get_or_init(RuntimeHandle::new)
	}

	/// Runs the commander worker's tasks until every sender is gone.
	#[cfg(all(target_family = "wasm", target_os = "unknown"))]
	async fn run_commander(mut receiver: TaskReceiver) {
		let mut futures = FuturesUnordered::new();

		loop {
			tokio::select! {
				val = receiver.recv() => {
					match val {
						Some(task_constructor) => {
							// Construct the future on THIS thread
							let fut = task_constructor.call_box();
							futures.push(fut);
						},
						None => {
							while (futures.next().await).is_some() {}
							tracing::debug!("Commander worker shutting down");
							break;
						},
					}
				},
				// The guard is load-bearing: `FuturesUnordered::next()` on an EMPTY set
				// is `Ready(None)` IMMEDIATELY, so without it this select never returns
				// `Pending` once the last resident future completes — the commander then
				// busy-spins and never yields to its JS event loop, starving every
				// `spawn_local` task on this thread (and nested-worker startup, which the
				// browser runs as parent-thread event-loop tasks).
				_ = futures.next(), if !futures.is_empty() => {}
			}
		}
	}

	pin_project! {
		// `paused`/`pause_signal` back the unused-for-now pause/resume/is_paused API below; kept
		// for potential future use.
		#[allow(dead_code)]
		pub(crate) struct CommanderFutHandle<T> {
			paused: bool,
			pause_signal: tokio::sync::watch::Sender<bool>,
			cancel_signal: ManuallyDrop<tokio::sync::oneshot::Sender<()>>,
			start: WorkerStart,
			#[pin]
			result_receiver: tokio::sync::oneshot::Receiver<T>,
		}

		impl<T> PinnedDrop for CommanderFutHandle<T> {
			fn drop(mut this: Pin<&mut Self>) {
				// SAFETY: this is the only place we take the cancel signal out of the ManuallyDrop
				// drop is only ever called once, so this is safe
				#[allow(unsafe_code)]
				let cancel_signal = unsafe { ManuallyDrop::take(&mut this.cancel_signal) };
				// don't care if it errors, just means the task was already completed/dropped
				let _ = cancel_signal.send(());
			}
		}
	}

	// Unused for now: a task-pause API kept for potential future use.
	#[allow(dead_code)]
	impl<T> CommanderFutHandle<T> {
		pub(crate) fn pause(&mut self) {
			if !self.paused {
				// don't care if it errors, just means the task was already completed/dropped
				let _ = self.pause_signal.send(true);
				self.paused = true;
			}
		}

		pub(crate) fn resume(&mut self) {
			if self.paused {
				// don't care if it errors, just means the task was already completed/dropped
				let _ = self.pause_signal.send(false);
				self.paused = false;
			}
		}

		pub(crate) fn is_paused(&self) -> bool {
			self.paused
		}
	}

	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	impl<T> Future for CommanderFutHandle<T> {
		type Output = T;

		fn poll(
			self: Pin<&mut Self>,
			cx: &mut std::task::Context<'_>,
		) -> std::task::Poll<Self::Output> {
			let this = self.project();
			this.result_receiver
				.poll(cx)
				.map(|res| res.expect_or_throw("CommanderFuture panicked"))
		}
	}

	#[cfg(all(target_family = "wasm", target_os = "unknown"))]
	impl<T: CommanderOutput> Future for CommanderFutHandle<T> {
		type Output = T;

		fn poll(
			self: Pin<&mut Self>,
			cx: &mut std::task::Context<'_>,
		) -> std::task::Poll<Self::Output> {
			let this = self.project();
			// wasm panics abort rather than unwind, so the commander drops a result sender unsent
			// only when its worker was given up on before it started.
			this.result_receiver.poll(cx).map(|res| {
				res.unwrap_or_else(|_| {
					T::commander_unavailable(commander_unavailable_error(this.start))
				})
			})
		}
	}

	pin_project! {
		struct CommanderFut<F, T>
		where
			F: Future<Output = T>,
		{
			#[pin]
			inner: F,
			#[pin]
			pause_stream: Option<tokio_stream::wrappers::WatchStream<bool>>,
			#[pin]
			cancel_signal: tokio::sync::oneshot::Receiver<()>,
			result_sender: Option<tokio::sync::oneshot::Sender<T>>,
			paused: bool,
			// When the pause stopped the future, which its transfers charge no budget for.
			pause_clock: crate::network::PauseClock,
			// Dropped after `pause_stream`, as declared after it (see `CommanderFutBuilder`).
			_pause_open: tokio::sync::watch::Sender<bool>,
		}
	}

	struct CommanderFutBuilder<F, Fut, T>
	where
		F: FnOnce() -> Fut + Send + 'static,
		Fut: Future<Output = T> + 'static,
		T: Send + 'static,
	{
		future_builder: F,
		pause_stream: tokio_stream::wrappers::WatchStream<bool>,
		/// Keeps the pause channel open for as long as the commander watches it, so that the
		/// handle's sender, which the page drops, is never the last one while the commander does.
		/// Dropping the last sender wakes the receivers under the lock a receiver takes as it
		/// starts or stops waiting for a change, and the page may not wait for a lock the
		/// commander holds (see `DropOnCommander`). The future drops its stream before this, so
		/// when the page's drop is the last, the commander is done with the channel.
		pause_open: tokio::sync::watch::Sender<bool>,
		cancel_signal: tokio::sync::oneshot::Receiver<()>,
		result_sender: tokio::sync::oneshot::Sender<T>,
	}

	impl<F, Fut, T> CommanderFutBuilder<F, Fut, T>
	where
		F: FnOnce() -> Fut + Send + 'static,
		Fut: Future<Output = T> + 'static,
		T: Send + 'static,
	{
		fn build(self) -> CommanderFut<Fut, T> {
			CommanderFut {
				inner: (self.future_builder)(),
				pause_stream: Some(self.pause_stream),
				cancel_signal: self.cancel_signal,
				result_sender: Some(self.result_sender),
				paused: false,
				pause_clock: crate::network::PauseClock::default(),
				_pause_open: self.pause_open,
			}
		}
	}

	pin_project! {
		/// What the commander runs for a call: its builder until the first poll, which builds the
		/// call's future on the commander, then that future, polled where it is pinned.
		///
		/// Not an `async move` block awaiting the built future: the block moves it into its await
		/// slot on its first poll, and an unoptimized build makes that move through a copy of the
		/// future in the block's poll frame, which every poll then reserves on the worker's
		/// stack, so a call with a large state costs its size again under everything it runs.
		/// The first poll still builds the future on the worker's stack, as the builder must run
		/// on the commander, but only that poll, and only until it is built.
		#[project = CommanderTaskProj]
		#[project_replace = CommanderTaskProjReplace]
		enum CommanderTask<F, Fut, T>
		// One bound to a line: pin_project_lite's where clause takes no `+`.
		where
			F: FnOnce() -> Fut,
			F: Send,
			F: 'static,
			Fut: Future<Output = T>,
			Fut: 'static,
			T: Send,
			T: 'static,
		{
			Unbuilt {
				// `None` only while the first poll builds the future, or after it panicked doing so
				builder: Option<CommanderFutBuilder<F, Fut, T>>,
			},
			Running {
				#[pin]
				fut: CommanderFut<Fut, T>,
			},
		}
	}

	impl<F, Fut, T> CommanderTask<F, Fut, T>
	where
		F: FnOnce() -> Fut + Send + 'static,
		Fut: Future<Output = T> + 'static,
		T: Send + 'static,
	{
		fn new(builder: CommanderFutBuilder<F, Fut, T>) -> Self {
			Self::Unbuilt {
				builder: Some(builder),
			}
		}

		/// Builds the call's future into `self`. Out of line so that the built future's
		/// temporaries live in this function's frame, which only the first poll enters, and not
		/// in `poll`'s; through `project_replace`, not [`Pin::set`], whose argument an
		/// unoptimized build copies into this frame once more.
		#[inline(never)]
		fn build_in_place(self: Pin<&mut Self>, builder: CommanderFutBuilder<F, Fut, T>) {
			self.project_replace(Self::Running {
				fut: builder.build(),
			});
		}
	}

	impl<F, Fut, T> Future for CommanderTask<F, Fut, T>
	where
		F: FnOnce() -> Fut + Send + 'static,
		Fut: Future<Output = T> + 'static,
		T: Send + 'static,
	{
		type Output = ();

		fn poll(
			mut self: Pin<&mut Self>,
			cx: &mut std::task::Context<'_>,
		) -> std::task::Poll<Self::Output> {
			loop {
				match self.as_mut().project() {
					CommanderTaskProj::Unbuilt { builder } => {
						let builder = builder.take().expect(
							"a commander task is polled again only once it is built (should be impossible)",
						);
						self.as_mut().build_in_place(builder);
					}
					CommanderTaskProj::Running { fut } => return fut.poll(cx).map(drop),
				}
			}
		}
	}

	impl<F, T> Future for CommanderFut<F, T>
	where
		F: Future<Output = T>,
	{
		type Output = bool;

		fn poll(
			self: Pin<&mut Self>,
			cx: &mut std::task::Context<'_>,
		) -> std::task::Poll<Self::Output> {
			let mut this = self.project();

			// check for cancellation
			match this.cancel_signal.poll(cx) {
				std::task::Poll::Ready(_) => {
					return std::task::Poll::Ready(false);
				}
				std::task::Poll::Pending => {}
			}

			// check for pause
			if let Some(mut pause_stream) = this.pause_stream.as_mut().as_pin_mut() {
				loop {
					match pause_stream.as_mut().poll_next(cx) {
						std::task::Poll::Ready(Some(paused)) => {
							*this.paused = paused;
							this.pause_clock.set(paused);
						}
						std::task::Poll::Ready(None) => {
							// pause signal closed, treat as unpaused
							this.pause_stream.set(None);
							*this.paused = false;
							this.pause_clock.set(false);
							break;
						}
						std::task::Poll::Pending => {
							break;
						}
					}
				}
			}

			if *this.paused {
				std::task::Poll::Pending
			} else {
				let inner = this.inner.as_mut();
				match crate::network::polled_with_pause(this.pause_clock, || inner.poll(cx)) {
					std::task::Poll::Ready(v) => {
						if let Some(sender) = this.result_sender.take() {
							let _ = sender.send(v);
						}
						std::task::Poll::Ready(true)
					}
					std::task::Poll::Pending => std::task::Poll::Pending,
				}
			}
		}
	}

	fn make_future_builder_with_handle<F, Fut>(
		pause_signal: Option<(
			tokio::sync::watch::Sender<bool>,
			tokio::sync::watch::Receiver<bool>,
		)>,
		fut_builder: F,
		start: WorkerStart,
	) -> (
		CommanderFutBuilder<F, Fut, Fut::Output>,
		CommanderFutHandle<Fut::Output>,
	)
	where
		F: FnOnce() -> Fut + Send + 'static,
		Fut: Future + 'static,
		Fut::Output: Send + 'static,
	{
		let (pause_signal_tx, pause_signal_rx) =
			pause_signal.unwrap_or_else(|| tokio::sync::watch::channel(false));
		let (cancel_signal_tx, cancel_signal_rx) = tokio::sync::oneshot::channel();
		let (result_sender, result_receiver) = tokio::sync::oneshot::channel();

		let fut_builder = CommanderFutBuilder {
			future_builder: fut_builder,
			pause_stream: tokio_stream::wrappers::WatchStream::new(pause_signal_rx),
			pause_open: pause_signal_tx.clone(),
			cancel_signal: cancel_signal_rx,
			result_sender,
		};

		let handle = CommanderFutHandle {
			paused: false,
			pause_signal: pause_signal_tx,
			cancel_signal: ManuallyDrop::new(cancel_signal_tx),
			start,
			result_receiver,
		};

		(fut_builder, handle)
	}

	fn inner_do_on_commander<F, Fut>(
		pause_signal: Option<(
			tokio::sync::watch::Sender<bool>,
			tokio::sync::watch::Receiver<bool>,
		)>,
		f: F,
	) -> CommanderFutHandle<Fut::Output>
	where
		F: FnOnce() -> Fut + Send + 'static,
		Fut: Future + MaybeSend + 'static,
		Fut::Output: Send + 'static,
	{
		#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
		{
			let runtime = get_or_init_async_runtime();

			let (fut_builder, handle) =
				make_future_builder_with_handle(pause_signal, f, WorkerStart::default());

			runtime.build_and_spawn(fut_builder);

			handle
		}
		#[cfg(all(target_family = "wasm", target_os = "unknown"))]
		{
			with_commander(|runtime| {
				let (fut_builder, handle) =
					make_future_builder_with_handle(pause_signal, f, runtime.start.clone());

				runtime.build_and_spawn(fut_builder);

				handle
			})
		}
	}

	/// Calls `f` with the commander's handle, spawning a commander first when there is none or
	/// the last one was given up on.
	#[cfg(all(target_family = "wasm", target_os = "unknown"))]
	fn with_commander<R>(f: impl FnOnce(&RuntimeHandle) -> R) -> R {
		let mut slot = COMMANDER_RUNTIME_HANDLE
			.lock()
			.unwrap_or_else(PoisonError::into_inner);
		// A worker given up on dropped its inbox, closing the channel.
		if slot
			.as_ref()
			.is_some_and(|runtime| runtime.sender.is_closed())
		{
			*slot = None;
		}
		f(slot.get_or_insert_with(RuntimeHandle::new))
	}

	/// Starts the future `f` builds on the commander worker, where it runs to its end: unlike
	/// [`do_on_commander`]'s, nothing waits for it and nothing cancels it.
	///
	/// When the commander is given up on before it starts, `f` is dropped unbuilt, on the thread
	/// that gave up on it, which is the one that spawned it.
	#[cfg(all(target_family = "wasm", target_os = "unknown"))]
	pub(crate) fn spawn_on_commander<F, Fut>(f: F)
	where
		F: FnOnce() -> Fut + Send + 'static,
		Fut: Future<Output = ()> + 'static,
	{
		with_commander(|runtime| {
			// Fails only once the worker was given up on, dropping `f` here.
			let _ = runtime.sender.send(Box::new(f));
		});
	}

	/// Runs an async function on a dedicated 'commander' worker thread, returning the result.
	///
	/// meant to be used for wasm so that we can use do_cpu_intensive on this thread.
	/// This is because wasm doesn't allow blocking the main thread
	/// which we might need to do to prevent UB if a do_cpu_intensive future is dropped before completion.
	pub(crate) fn do_on_commander<F, Fut>(f: F) -> CommanderFutHandle<Fut::Output>
	where
		F: FnOnce() -> Fut + Send + 'static,
		Fut: Future + MaybeSend + 'static,
		Fut::Output: Send + 'static,
	{
		inner_do_on_commander(None, f)
	}

	pub(crate) fn do_with_pause_channel_on_commander<F, Fut>(
		channel: (
			tokio::sync::watch::Sender<bool>,
			tokio::sync::watch::Receiver<bool>,
		),
		f: F,
	) -> CommanderFutHandle<Fut::Output>
	where
		F: FnOnce() -> Fut + Send + 'static,
		Fut: Future + MaybeSend + 'static,
		Fut::Output: Send + 'static,
	{
		inner_do_on_commander(Some(channel), f)
	}

	/// Holds a value whose drop must not run on the page's main thread, and drops it on the
	/// commander worker when the page drops this.
	///
	/// JS frees a wasm object on the thread that holds it, the page's as a rule. There, a drop that
	/// takes a lock a worker may hold waits for it with `Atomics.wait`, which the page forbids, and
	/// one that spawns work spawns it on the page.
	///
	/// Only for values the page drops: handing the value over takes the commander handle's mutex,
	/// which the page takes on every call to the commander, so a worker dropping one could hold
	/// that mutex while the page waits for it. A value workers drop should drop where it is.
	///
	/// The commander starts its tasks in the order they were sent, so the value is dropped before
	/// any call sent to the commander after this was dropped starts. It drops where this does only
	/// when the commander was given up on.
	#[cfg(all(target_family = "wasm", target_os = "unknown"))]
	pub(crate) struct DropOnCommander<T: Send + 'static>(
		// `None` only once this was dropped
		Option<T>,
	);

	#[cfg(all(target_family = "wasm", target_os = "unknown"))]
	impl<T: Send + 'static> DropOnCommander<T> {
		pub(crate) fn new(value: T) -> Self {
			Self(Some(value))
		}
	}

	#[cfg(all(target_family = "wasm", target_os = "unknown"))]
	impl<T: Send + 'static> Deref for DropOnCommander<T> {
		type Target = T;

		fn deref(&self) -> &T {
			self.0
				.as_ref()
				.expect("only Drop takes the value (should be impossible)")
		}
	}

	#[cfg(all(target_family = "wasm", target_os = "unknown"))]
	impl<T: Send + 'static> Drop for DropOnCommander<T> {
		fn drop(&mut self) {
			if let Some(value) = self.0.take() {
				// Nothing waits for the task, so its handle goes at once, which cancels it. The
				// commander calls this closure before it looks for the cancellation, so the value
				// drops there all the same.
				drop(do_on_commander(move || {
					drop(value);
					std::future::ready(())
				}));
			}
		}
	}

	#[cfg(all(test, not(all(target_family = "wasm", target_os = "unknown"))))]
	mod tests {
		use std::{
			pin::Pin,
			task::{Context, Poll},
		};

		use super::{RuntimeHandle, WorkerStart, make_future_builder_with_handle};

		/// The stack the only worker of [`run_on_small_stacked_worker`]'s runtime gets, in bytes.
		const SMALL_WORKER_STACK: usize = 1024 * 1024;

		/// The size of a [`LargeState`], in bytes: an eighth of [`SMALL_WORKER_STACK`], so the
		/// worker has room to build it.
		const LARGE_STATE: usize = SMALL_WORKER_STACK / 8;

		/// The stack a [`LargeState`]'s second poll uses, in bytes: all of
		/// [`SMALL_WORKER_STACK`] but one [`LARGE_STATE`], so that two copies of the state on
		/// the worker's stack under that poll overflow it.
		const DEEP_POLL: usize = SMALL_WORKER_STACK - LARGE_STATE;

		/// A future whose state is [`LARGE_STATE`] bytes held inline, that is pending on its
		/// first poll and on the second uses [`DEEP_POLL`] bytes of the stack, then resolves to
		/// its last byte.
		struct LargeState {
			bytes: [u8; LARGE_STATE],
			polled: bool,
		}

		impl Future for LargeState {
			type Output = u8;

			fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<u8> {
				if !self.polled {
					self.polled = true;
					cx.waker().wake_by_ref();
					return Poll::Pending;
				}
				go_deep();
				Poll::Ready(*std::hint::black_box(&self.bytes).last().unwrap())
			}
		}

		/// Uses [`DEEP_POLL`] bytes of the stack, as a call that goes deep does.
		#[inline(never)]
		fn go_deep() {
			let scratch = [0_u8; DEEP_POLL];
			std::hint::black_box(&scratch);
		}

		/// Spawns a call building a [`LargeState`] through the commander's
		/// `build_and_spawn`, from a thread with room for several copies of it, onto a runtime
		/// whose only worker has a [`SMALL_WORKER_STACK`] stack, and returns what the call
		/// resolves to.
		fn run_on_small_stacked_worker() -> u8 {
			let runtime = tokio::runtime::Builder::new_multi_thread()
				.worker_threads(1)
				.thread_stack_size(SMALL_WORKER_STACK)
				.build()
				.unwrap();
			std::thread::Builder::new()
				.stack_size(16 * LARGE_STATE)
				.spawn(move || {
					let (close_sender, _close_receiver) = tokio::sync::oneshot::channel();
					let commander = RuntimeHandle {
						tokio_handle: runtime.handle().clone(),
						_close_sender: close_sender,
					};
					let (fut_builder, handle) = make_future_builder_with_handle(
						None,
						|| LargeState {
							bytes: [7; LARGE_STATE],
							polled: false,
						},
						WorkerStart::default(),
					);
					commander.build_and_spawn(fut_builder);
					runtime.block_on(handle)
				})
				.unwrap()
				.join()
				.unwrap()
		}

		// A call copied onto the worker's stack on a poll leaves too little of it for the
		// call's deep second poll, which then overflows it and aborts the test binary rather
		// than failing this test alone. Only an unoptimized build makes such a copy
		// (`cargo test --profile dev`): at the test profile's opt-level 3 the optimizer elides
		// it, and this passes either way.
		#[test]
		fn a_commander_task_is_polled_in_place_not_on_the_worker_stack() {
			assert_eq!(run_on_small_stacked_worker(), 7);
		}
	}
}

/// Runs `call` as a task of its own, which runs to the end even when the wait for it is dropped (a
/// JS abort drops only the wait, never a binding call half-way). A panic in it fails with an
/// [`ErrorKind::Internal`](crate::ErrorKind::Internal) error whose context is `panicked`.
#[cfg(all(
	any(feature = "uniffi", feature = "napi"),
	any(feature = "sync-engine", feature = "rclone"),
	not(target_family = "wasm")
))]
pub(crate) async fn spawned<T, Fut>(call: Fut, panicked: &'static str) -> Result<T, crate::Error>
where
	T: Send + 'static,
	Fut: Future<Output = Result<T, crate::Error>> + Send + 'static,
{
	tokio::spawn(call).await.map_err(|error| {
		crate::Error::custom_with_source(crate::ErrorKind::Internal, error, Some(panicked))
	})?
}

#[cfg(any(feature = "uniffi", feature = "wasm-full", feature = "napi"))]
pub(crate) use commander_thread::{
	CommanderFutHandle, do_on_commander, do_with_pause_channel_on_commander,
};
#[cfg(all(
	any(feature = "uniffi", feature = "wasm-full", feature = "napi"),
	target_family = "wasm",
	target_os = "unknown"
))]
pub(crate) use commander_thread::{DropOnCommander, spawn_on_commander};

#[cfg(feature = "wasm-full")]
mod wasm_threading {
	use filen_macros::js_type;
	use wasm_bindgen::prelude::*;

	use super::{
		worker_handle::{WORKER_HANDLE, WorkerHandle},
		worker_start::load_error,
	};
	use crate::error::WorkerStartupError;

	#[js_type(export, no_deser, no_default)]
	pub struct WorkerInitEvent {
		#[cfg_attr(
			all(target_family = "wasm", target_os = "unknown"),
			tsify(type = "WebAssembly.Memory"),
			serde(with = "serde_wasm_bindgen::preserve")
		)]
		memory: JsValue,
		/// The compiled module, which the worker instantiates instead of fetching and compiling
		/// the `.wasm` again, as wasm-bindgen-rayon's workers do.
		#[cfg_attr(
			all(target_family = "wasm", target_os = "unknown"),
			tsify(type = "WebAssembly.Module"),
			serde(with = "serde_wasm_bindgen::preserve")
		)]
		module: JsValue,
		closure_ptr: usize,
		main_time_origin: f64,
	}

	#[cfg(all(target_family = "wasm", target_os = "unknown"))]
	/// The `performance.timeOrigin` of the spawning PAGE, in epoch milliseconds. Every worker this
	/// SDK spawns rebases its `performance.now()` onto this origin (see
	/// `filen-sdk-worker-thread.js`): raw `performance.now()` is relative to each context's OWN
	/// creation time, but rate-limiter state (`governor`'s limiter) lives in shared wasm memory
	/// and is read from every thread — mixing per-context clock domains there skews readings by
	/// the page-to-worker startup gap and stalls rate limits for exactly that long. The SDK's own
	/// `clock::Instant` adds this origin back, so threads' readings agree up to the difference
	/// between their contexts' `timeOrigin` snapshots.
	fn reference_time_origin() -> f64 {
		use web_sys::js_sys;

		let global = js_sys::global();
		// A worker we spawned earlier stored the page's origin at boot; hand the SAME reference
		// down so nested spawns keep normalizing to one domain.
		if let Ok(value) =
			js_sys::Reflect::get(&global, &JsValue::from_str("__filenMainTimeOrigin"))
			&& let Some(value) = value.as_f64()
		{
			return value;
		}
		js_sys::Reflect::get(&global, &JsValue::from_str("performance"))
			.ok()
			.and_then(|performance| {
				js_sys::Reflect::get(&performance, &JsValue::from_str("timeOrigin")).ok()
			})
			.and_then(|value| value.as_f64())
			.unwrap_or(0.0)
	}

	#[cfg(all(target_family = "wasm", target_os = "unknown"))]
	thread_local! {
		/// Worker wrappers retained for the life of the spawning thread: Chromium may terminate
		/// a dedicated worker whose JS wrapper is garbage-collected before the worker's script
		/// begins executing, so dropping the wrapper right after `new Worker()` races startup
		/// against the next GC. Retaining the wrapper pins only the JS object — workers still
		/// close themselves via [`WorkerHandle`] when their work ends.
		static SPAWNED_WORKERS: std::cell::RefCell<Vec<web_sys::Worker>> =
			const { std::cell::RefCell::new(Vec::new()) };
	}

	#[cfg(all(target_family = "wasm", target_os = "unknown"))]
	/// Spawns a web worker to run the given closure.
	///
	/// Currently hangs around forever unless manually terminated.
	///
	/// `on_error` gets every `error` event the worker raises, including the one for a script that
	/// failed to load.
	pub(super) fn spawn_worker(
		f: impl FnOnce() + Send + 'static,
		on_error: impl Fn(WorkerStartupError) + 'static,
	) -> Result<(), JsValue> {
		let options = web_sys::WorkerOptions::new();
		options.set_type(web_sys::WorkerType::Module);
		let worker = web_sys::Worker::new_with_options("./filen-sdk-worker-thread.js", &options)?;
		// Double-boxing because `dyn FnOnce` is unsized and so `Box<dyn FnOnce()>` is a fat pointer.
		// But `Box<Box<dyn FnOnce()>>` is just a plain pointer, and since wasm has 32-bit pointers,
		// we can cast it to a `u32` and back.
		let ptr = Box::into_raw(Box::new(Box::new(f) as Box<dyn FnOnce()>));

		// Send the worker a reference to our memory chunk and the compiled module, so it can
		// instantiate the module on the same memory without fetching or compiling it again.
		let event = WorkerInitEvent {
			memory: wasm_bindgen::memory(),
			module: wasm_bindgen::module(),
			closure_ptr: ptr as usize,
			main_time_origin: reference_time_origin(),
		};

		let event = serde_wasm_bindgen::to_value(&event)?;
		worker.post_message(&event)?;

		// A worker that dies without unwinding (panic=abort traps, script-fetch failures) leaks
		// every channel sender it owns, so its consumers see SILENCE, not errors — this log is
		// the only direct evidence of the death (it pairs with the cache's init-ack timeout).
		// Not always an ErrorEvent: a worker whose script fails to load fires a plain Event (Firefox), and
		// reading `message` off that hands undefined to wasm, throwing inside the handler and losing the log.
		let onerror = Closure::<dyn FnMut(web_sys::Event)>::new(move |e: web_sys::Event| {
			let error = load_error(
				e.dyn_ref::<web_sys::ErrorEvent>()
					.map(web_sys::ErrorEvent::message),
			);
			tracing::error!("worker startup/runtime error: {error}");
			on_error(error);
		});
		worker.set_onerror(Some(onerror.as_ref().unchecked_ref()));
		// The handler must outlive the worker; one small leaked closure per spawn is acceptable.
		onerror.forget();
		// The worker's own `postMessage` calls, which only ever answer a request of this thread's
		// for a port: with the port, or that none comes.
		let onmessage = Closure::<dyn FnMut(web_sys::MessageEvent)>::new(
			super::worker_ports::on_worker_message,
		);
		worker.set_onmessage(Some(onmessage.as_ref().unchecked_ref()));
		// as `onerror`
		onmessage.forget();
		SPAWNED_WORKERS.with_borrow_mut(|workers| workers.push(worker));

		Ok(())
	}

	#[wasm_bindgen]
	// Called by `./filen-sdk-worker-thread.js` with the closure pointer from spawn_worker.
	pub fn worker_entry_point(ptr: usize) {
		let worker_handle = std::rc::Rc::new(WorkerHandle);

		WORKER_HANDLE.with_borrow_mut(|weak_handle| {
			*weak_handle = std::rc::Rc::downgrade(&worker_handle);
		});
		// Interpret the address we were given as a pointer to a closure to call.
		#[allow(unsafe_code)]
		let closure = unsafe { Box::from_raw(ptr as *mut Box<dyn FnOnce()>) };
		(*closure)();
		std::mem::drop(worker_handle);
	}
}

/// Hands `MessagePort`s from workers to the thread that spawned them, so that the two can talk
/// without sharing anything in wasm memory.
///
/// The page's main thread may not wait on a lock: Chromium throws "Atomics.wait cannot be called
/// in this context" there, and WebKit traps. A channel in wasm memory can take a lock a worker
/// holds (tokio's bounded channel locks its waiters on every receive, as a sender waiting for room
/// does), so traffic between a worker and the page goes through a `MessageChannel` instead, whose
/// messages the page takes as events. A port gets to the other thread the only way one can,
/// transferred by `postMessage`: a thread asks for one with [`port_from_worker`] and hands the
/// [`PortRequest`] to a worker it spawned, which sends a port back with its own `postMessage`,
/// which reaches its `Worker` object on the thread that asked.
#[cfg(all(feature = "wasm-full", target_family = "wasm", target_os = "unknown"))]
mod worker_ports {
	use std::{
		cell::RefCell,
		collections::HashMap,
		sync::atomic::{AtomicU64, Ordering},
	};

	use wasm_bindgen::{JsCast, JsValue};
	use web_sys::{
		DedicatedWorkerGlobalScope, MessageEvent, MessagePort,
		js_sys::{self, Array},
	};

	/// What a thread does with the port it asked for, given `None` instead when its request was
	/// dropped unsent.
	type OnPort = Box<dyn FnOnce(Option<MessagePort>)>;

	thread_local! {
		/// This thread's requests that no port answered yet.
		static WAITING: RefCell<HashMap<u64, OnPort>> = RefCell::new(HashMap::new());
	}

	/// Unique across threads, so a port can only ever answer the thread that asked for it.
	static NEXT_REQUEST: AtomicU64 = AtomicU64::new(0);

	/// A thread's request for a port, for a worker that thread spawned to
	/// [`send`](Self::send) one with.
	pub(crate) struct PortRequest {
		/// `None` once sent.
		id: Option<u64>,
	}

	/// Asks for a port: a worker this thread spawned sends it with the returned request, and
	/// `on_port` gets it here, or gets `None` should the request be dropped unsent, on this thread
	/// or by that worker. A request a worker this thread did not spawn sends or drops is lost: the
	/// port goes to that worker's parent, which closes it, and `on_port`, and all it owns, stays
	/// waiting here for good. So a thread asks only a worker it spawned, as the stream bridges ask
	/// the commander only on the thread that spawned it.
	pub(crate) fn port_from_worker(
		on_port: impl FnOnce(Option<MessagePort>) + 'static,
	) -> PortRequest {
		let id = NEXT_REQUEST.fetch_add(1, Ordering::Relaxed);
		WAITING.with_borrow_mut(|waiting| waiting.insert(id, Box::new(on_port)));
		PortRequest { id: Some(id) }
	}

	impl PortRequest {
		/// Transfers `port` to the thread that asked. Only from a worker that thread spawned: it
		/// goes to this worker's parent.
		pub(crate) fn send(mut self, port: MessagePort) -> Result<(), JsValue> {
			let id = self.id.take().expect(
				"only `send` and `drop` take the id, and both consume the request (should be impossible)",
			);
			worker_scope()?.post_message_with_transfer(
				&Array::of2(&JsValue::from(id), &port),
				&Array::of1(&port),
			)
		}
	}

	impl Drop for PortRequest {
		fn drop(&mut self) {
			let Some(id) = self.id.take() else {
				return;
			};
			if let Some(on_port) = take_waiting(id) {
				on_port(None);
				return;
			}
			// asked for by the parent, which a request without its port tells that none comes
			let told = worker_scope()
				.and_then(|scope| scope.post_message(&Array::of1(&JsValue::from(id))));
			if let Err(e) = told {
				tracing::error!("failed to tell a thread that no port comes: {e:?}");
			}
		}
	}

	fn worker_scope() -> Result<DedicatedWorkerGlobalScope, JsValue> {
		js_sys::global()
			.dyn_into::<DedicatedWorkerGlobalScope>()
			.map_err(JsValue::from)
	}

	fn take_waiting(id: u64) -> Option<OnPort> {
		WAITING.with_borrow_mut(|waiting| waiting.remove(&id))
	}

	/// Takes a message a worker this thread spawned posted to it: the port of a [`PortRequest`], or
	/// that none comes.
	pub(super) fn on_worker_message(event: MessageEvent) {
		let sent = event.data().dyn_into::<Array>().ok().and_then(|sent| {
			let id = u64::try_from(sent.get(0)).ok()?;
			let port = match sent.length() {
				1 => None,
				_ => Some(sent.get(1).dyn_into::<MessagePort>().ok()?),
			};
			Some((id, port))
		});
		let Some((id, port)) = sent else {
			tracing::warn!("a worker posted a message that is not a port to its parent; dropped");
			return;
		};
		match take_waiting(id) {
			Some(on_port) => on_port(port),
			// asked for by another thread, which the worker is no child of
			None => {
				tracing::error!(
					"a worker answered a request for a port that this thread did not make"
				);
				if let Some(port) = port {
					port.close();
				}
			}
		}
	}
}

#[cfg(all(feature = "wasm-full", target_family = "wasm", target_os = "unknown"))]
pub(crate) use worker_ports::{PortRequest, port_from_worker};

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
fn spawn_local_on_worker(f: impl Future<Output = ()> + 'static) {
	let maybe_handle =
		worker_handle::WORKER_HANDLE.with_borrow(|weak_handle| weak_handle.upgrade());
	wasm_bindgen_futures::spawn_local(async move {
		f.await;
		std::mem::drop(maybe_handle);
	});
}

#[cfg(not(all(
	target_family = "wasm",
	target_os = "unknown",
	not(feature = "wasm-full")
)))]
pub fn spawn<F>(f: F)
where
	F: FnOnce() + Send + 'static,
{
	#[cfg(all(target_family = "wasm", target_os = "unknown"))]
	{
		use wasm_bindgen::UnwrapThrowExt;
		wasm_threading::spawn_worker(f, |_| {}).expect_throw("Failed to spawn worker");
	}
	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	{
		std::thread::spawn(f);
	}
}

#[derive(Debug)]
pub(crate) struct SpawnTaskHandle<T> {
	#[cfg(all(target_family = "wasm", target_os = "unknown"))]
	receiver: tokio::sync::oneshot::Receiver<T>,
	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	handle: TaskJoin<T>,
}

impl<T> SpawnTaskHandle<T> {
	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	pub(crate) fn new(handle: TaskJoin<T>) -> Self {
		Self { handle }
	}

	#[cfg(all(target_family = "wasm", target_os = "unknown"))]
	pub(crate) fn new(receiver: tokio::sync::oneshot::Receiver<T>) -> Self {
		Self { receiver }
	}
}

impl<T: 'static> std::future::Future for SpawnTaskHandle<T> {
	type Output = T;

	fn poll(
		mut self: std::pin::Pin<&mut Self>,
		cx: &mut std::task::Context<'_>,
	) -> std::task::Poll<Self::Output> {
		cfg_select! {
			all(target_family = "wasm", target_os = "unknown") => {
				self.as_mut().receiver
					.poll_unpin(cx)
					.map(|res| res.expect("Spawned task panicked"))
			}
			_ => {
				self.as_mut().handle.poll_unpin(cx)
					.map(|res| res.expect("Spawned task panicked"))
			}
		}
	}
}

pub(crate) fn spawn_task_maybe_send<F, T>(f: F) -> SpawnTaskHandle<T>
where
	F: Future<Output = T> + MaybeSend + 'static,
	T: 'static + MaybeSend,
{
	#[cfg(all(target_family = "wasm", target_os = "unknown"))]
	{
		let (sender, receiver) = tokio::sync::oneshot::channel();
		spawn_local_on_worker(async move {
			let _ = sender.send(f.await);
		});

		SpawnTaskHandle::new(receiver)
	}
	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	{
		SpawnTaskHandle::new(spawn_erased(f))
	}
}

#[cfg(not(all(
	target_family = "wasm",
	target_os = "unknown",
	not(feature = "wasm-full")
)))]
pub fn spawn_async<F, Fut>(f: F)
where
	F: FnOnce() -> Fut + Send + 'static,
	Fut: Future<Output = ()> + 'static,
{
	#[cfg(all(target_family = "wasm", target_os = "unknown"))]
	{
		use wasm_bindgen::UnwrapThrowExt;
		wasm_threading::spawn_worker(
			|| {
				spawn_local_on_worker(f());
			},
			|_| {},
		)
		.expect_throw("Failed to spawn worker");
	}
	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	{
		std::thread::spawn(move || {
			let runtime = tokio::runtime::Builder::new_current_thread()
				.enable_all()
				.build()
				.expect("failed to create websocket runtime");

			runtime.block_on(f());
		});
	}
}

/// [`spawn_async`] for a worker that is waited on through `input`, typically the receiving end of
/// its request channel: `f` gets `input` only once the worker runs. On wasm a worker that cannot
/// be created, fails to load or has not started within `WORKER_START_TIMEOUT` is given up on
/// instead, and `input` dropped, so its senders see the channel close; the returned
/// [`WorkerStart`] says why. `name` labels the worker in wasm logs.
#[cfg(not(all(
	target_family = "wasm",
	target_os = "unknown",
	not(feature = "wasm-full")
)))]
pub(crate) fn spawn_async_claiming<R, F, Fut>(name: &'static str, input: R, f: F) -> WorkerStart
where
	R: Send + 'static,
	F: FnOnce(R) -> Fut + Send + 'static,
	Fut: Future<Output = ()> + 'static,
{
	#[cfg(all(target_family = "wasm", target_os = "unknown"))]
	{
		use std::sync::Arc;

		use worker_start::{WORKER_START_TIMEOUT, WorkerInbox};

		use crate::error::WorkerStartupError;

		fn give_up<R>(name: &str, inbox: &WorkerInbox<R>, reason: WorkerStartupError) {
			if inbox.abandon(reason)
				&& let Some(reason) = inbox.start().reason()
			{
				tracing::error!(
					"giving up on the {name} worker, failing what waits on it: {reason}"
				);
			}
		}

		let inbox = Arc::new(WorkerInbox::new(input));
		let start = inbox.start().clone();
		let worker_inbox = Arc::clone(&inbox);
		let error_inbox = Arc::clone(&inbox);

		let spawned = wasm_threading::spawn_worker(
			move || {
				let Some(input) = worker_inbox.claim() else {
					tracing::warn!("{name} worker started after it was given up on; exiting");
					return;
				};
				spawn_local_on_worker(f(input));
			},
			move |error| give_up(name, &error_inbox, error),
		);
		match spawned {
			Ok(()) => spawn_local_on_worker(async move {
				// One `setTimeout` on the spawning thread, the page's main thread for the commander.
				futures_timer::Delay::new(WORKER_START_TIMEOUT).await;
				give_up(
					name,
					&inbox,
					WorkerStartupError::TimedOut(WORKER_START_TIMEOUT),
				);
			}),
			Err(e) => give_up(name, &inbox, WorkerStartupError::Spawn(format!("{e:?}"))),
		}
		start
	}
	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	{
		let _ = name;
		spawn_async(move || f(input));
		WorkerStart::default()
	}
}

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub fn spawn_local<F>(f: F)
where
	F: Future<Output = ()> + 'static,
{
	spawn_local_on_worker(f);
}

/// A macro to run blocking code in parallel using rayon's thread pool by nesting [rayon::join].
///
/// I want to make a generic version of this but I want to expand the left side before the right side
/// which I'm not sure how to do in macros while keeping the order of the returned tuple the same
/// so for now this only supports up to 4 expressions.
#[cfg(feature = "multi-threaded-crypto")]
macro_rules! blocking_join {
	($e:expr) => {
		$e
	};

	($e1:expr, $e2:expr) => {
		rayon::join($e1, $e2)
	};

	($e1:expr, $e2:expr, $e3:expr) => {{
		let ((a, b), c) = rayon::join(|| rayon::join($e1, $e2), $e3);
		(a, b, c)
	}};

	($e1:expr, $e2:expr, $e3:expr, $e4:expr) => {{
		let (((a, b), c), d) = rayon::join(|| rayon::join(|| rayon::join($e1, $e2), $e3), $e4);
		(a, b, c, d)
	}};
}

// Fallback implementation that just runs the expressions sequentially
#[cfg(not(feature = "multi-threaded-crypto"))]
macro_rules! blocking_join {
	($e:expr) => {
		$e
	};

	($e1:expr, $e2:expr) => {
		($e1(), $e2())
	};

	($e1:expr, $e2:expr, $e3:expr) => {
		($e1(), $e2(), $e3())
	};

	($e1:expr, $e2:expr, $e3:expr, $e4:expr) => {
		($e1(), $e2(), $e3(), $e4())
	};
}

pub(crate) use blocking_join;

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
mod erased_task {
	use std::{
		any::Any,
		marker::PhantomData,
		pin::Pin,
		task::{Context, Poll},
	};

	use futures::FutureExt;
	use pin_project_lite::pin_project;
	use tokio::task::{AbortHandle, JoinError, JoinHandle};

	/// What every [`spawn_erased`] task runs: the caller's future, boxed, resolving to its output
	/// boxed.
	type ErasedFuture = Pin<Box<dyn Future<Output = Box<dyn Any + Send>> + Send>>;

	/// What every [`spawn_blocking`] task runs: the caller's closure, boxed, returning its output
	/// boxed.
	type ErasedWork = Box<dyn FnOnce() -> Box<dyn Any + Send> + Send>;

	/// Runs `task` on the current tokio runtime, as [`tokio::spawn`] does, and returns a handle
	/// that resolves to its output, or to the [`JoinError`] of a panic in it or of an abort.
	///
	/// Every future runs as the same boxed task type, so tokio's task code (polling,
	/// completion, cancellation, the join handle, on both of its schedulers) is compiled once
	/// for all of them instead of once per future. The price is an allocation for the future
	/// and one for its output (none for a `()` output), next to the task tokio allocates anyway,
	/// and an indirect call per poll.
	///
	/// `task` starts when this is called, not when the handle is first polled, and dropping the
	/// handle detaches the task without stopping it, as with tokio's. Must be called from
	/// within a tokio runtime.
	pub fn spawn_erased<T, F>(task: F) -> TaskJoin<T>
	where
		F: Future<Output = T> + Send + 'static,
		T: Send + 'static,
	{
		let task: ErasedFuture = Box::pin(BoxOutput { task });
		TaskJoin::new(tokio::spawn(task))
	}

	pin_project! {
		/// A future resolving to `task`'s output, boxed, which polls `task` where it is pinned
		/// and leaves it there.
		///
		/// Neither an `async move` block awaiting `task` nor [`FutureExt::map`] does: the block
		/// moves `task` out of its captures on its first poll, and `map` builds a value of its
		/// own size to replace itself with on its last. An unoptimized build makes each of those
		/// through a copy of `task` in the poll's frame, which every poll then reserves on the
		/// worker's stack, so a task with a large state overflows it.
		struct BoxOutput<F> {
			#[pin]
			task: F,
		}
	}

	impl<F> Future for BoxOutput<F>
	where
		F: Future,
		F::Output: Send + 'static,
	{
		type Output = Box<dyn Any + Send>;

		fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
			self.project()
				.task
				.poll(cx)
				.map(|output| Box::new(output) as Box<dyn Any + Send>)
		}
	}

	/// Runs `work` on tokio's blocking thread pool, as [`tokio::task::spawn_blocking`] does, and
	/// returns a handle that resolves to its output, or to the [`JoinError`] of a panic in it.
	///
	/// Every closure runs as the same boxed task type, so tokio's task code (polling,
	/// completion, cancellation, the join handle) is compiled once for all of them instead of
	/// once per closure; that is most of what a blocking call site adds to a binary. The price
	/// is two small allocations per call, one for the closure and one for its output, next to
	/// the task tokio allocates anyway.
	///
	/// `work` starts when this is called, not when the handle is first polled, and dropping the
	/// handle detaches the task without stopping it, as with tokio's; nor does
	/// [`abort`](TaskJoin::abort) stop it once it has started. Must be called from within a
	/// tokio runtime.
	pub fn spawn_blocking<T, F>(work: F) -> TaskJoin<T>
	where
		F: FnOnce() -> T + Send + 'static,
		T: Send + 'static,
	{
		let work: ErasedWork = Box::new(move || Box::new(work()));
		TaskJoin::new(tokio::task::spawn_blocking(work))
	}

	/// The handle of a [`spawn_erased`] or [`spawn_blocking`] task: a future resolving to the
	/// task's output, or to the [`JoinError`] of a panic in it or of an abort.
	#[derive(Debug)]
	pub struct TaskJoin<T> {
		handle: JoinHandle<Box<dyn Any + Send>>,
		/// The type the task's boxed output is taken back out as. `fn() -> T` so that the handle
		/// is `Send` and `Sync` whatever `T` is: it holds no `T` until it hands one out.
		output: PhantomData<fn() -> T>,
	}

	impl<T> TaskJoin<T> {
		fn new(handle: JoinHandle<Box<dyn Any + Send>>) -> Self {
			Self {
				handle,
				output: PhantomData,
			}
		}

		/// Aborts the task, as [`JoinHandle::abort`] does: awaiting the handle afterwards gives a
		/// cancelled [`JoinError`], unless the task had finished already.
		pub fn abort(&self) {
			self.handle.abort();
		}

		/// A handle that aborts the task without owning it, as [`JoinHandle::abort_handle`] gives.
		pub fn abort_handle(&self) -> AbortHandle {
			self.handle.abort_handle()
		}
	}

	impl<T: 'static> Future for TaskJoin<T> {
		type Output = Result<T, JoinError>;

		fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
			self.handle.poll_unpin(cx).map(|joined| {
				joined.map(|output| {
					*output.downcast::<T>().expect(
						"a TaskJoin<T>'s task returns a T, as its spawn boxed it (should be impossible)",
					)
				})
			})
		}
	}

	#[cfg(test)]
	mod tests {
		use std::{
			pin::Pin,
			task::{Context, Poll},
			time::Duration,
		};

		use super::{spawn_blocking, spawn_erased};

		/// The stack each worker of [`run_on_small_stacked_worker`]'s runtime gets, in bytes.
		const SMALL_WORKER_STACK: usize = 256 * 1024;

		/// The size of a [`LargeState`], in bytes: four times [`SMALL_WORKER_STACK`], so a
		/// single copy of it on a worker's stack overflows it.
		const LARGE_STATE: usize = 4 * SMALL_WORKER_STACK;

		/// A future whose state is [`LARGE_STATE`] bytes held inline, that is pending on its
		/// first poll and resolves to its last byte on the second.
		struct LargeState {
			bytes: [u8; LARGE_STATE],
			polled: bool,
		}

		impl Future for LargeState {
			type Output = u8;

			fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<u8> {
				if !self.polled {
					self.polled = true;
					cx.waker().wake_by_ref();
					return Poll::Pending;
				}
				Poll::Ready(*std::hint::black_box(&self.bytes).last().unwrap())
			}
		}

		/// Builds a [`LargeState`] on a thread with room for several copies of it, spawns it
		/// with [`spawn_erased`] onto a runtime whose only worker has a [`SMALL_WORKER_STACK`]
		/// stack, and returns what the task resolves to.
		fn run_on_small_stacked_worker() -> u8 {
			let runtime = tokio::runtime::Builder::new_multi_thread()
				.worker_threads(1)
				.thread_stack_size(SMALL_WORKER_STACK)
				.build()
				.unwrap();
			std::thread::Builder::new()
				.stack_size(16 * LARGE_STATE)
				.spawn(move || {
					let _entered = runtime.enter();
					let task = spawn_erased(LargeState {
						bytes: [7; LARGE_STATE],
						polled: false,
					});
					runtime.block_on(task).unwrap()
				})
				.unwrap()
				.join()
				.unwrap()
		}

		// A task copied onto the worker's stack on a poll overflows it, which aborts the test
		// binary rather than failing this test alone. Only an unoptimized build makes such a
		// copy (`cargo test --profile dev`): at the test profile's opt-level 3 the optimizer
		// elides it, and this passes either way.
		#[test]
		fn an_erased_task_is_polled_in_place_not_on_the_worker_stack() {
			assert_eq!(run_on_small_stacked_worker(), 7);
		}

		#[tokio::test]
		async fn a_task_resolves_to_the_output_of_its_closure() {
			let joined = spawn_blocking(|| String::from("blocking output")).await;
			assert_eq!(joined.unwrap(), "blocking output");
		}

		#[tokio::test]
		async fn tasks_of_different_output_types_resolve_each_to_its_own() {
			let number = spawn_blocking(|| 42_u64);
			let pair = spawn_blocking(|| (vec![1_u8, 2, 3], 'x'));
			assert_eq!(pair.await.unwrap(), (vec![1_u8, 2, 3], 'x'));
			assert_eq!(number.await.unwrap(), 42);
		}

		#[tokio::test]
		async fn a_panic_in_the_closure_resolves_to_a_panic_join_error() {
			let joined = spawn_blocking(|| -> u32 { panic!("the closure panicked") }).await;
			let error = joined.unwrap_err();
			assert!(error.is_panic());
			let payload = error.into_panic();
			assert_eq!(
				payload.downcast_ref::<&str>(),
				Some(&"the closure panicked")
			);
		}

		#[tokio::test]
		async fn a_dropped_handle_leaves_the_task_running() {
			let (finished, done) = tokio::sync::oneshot::channel();
			drop(spawn_blocking(move || finished.send("ran")));
			// Only bounds a failure: a task stopped with its handle never sends.
			let sent = tokio::time::timeout(Duration::from_secs(30), done)
				.await
				.expect("the detached task never ran");
			assert_eq!(sent, Ok("ran"));
		}

		#[tokio::test]
		async fn an_erased_task_resolves_to_the_output_of_its_future() {
			let joined = spawn_erased(async { String::from("task output") }).await;
			assert_eq!(joined.unwrap(), "task output");
		}

		#[tokio::test]
		async fn erased_tasks_of_different_output_types_resolve_each_to_its_own() {
			let number = spawn_erased(async { 42_u64 });
			let pair = spawn_erased(async { (vec![1_u8, 2, 3], 'x') });
			let unit = spawn_erased(async {});
			assert_eq!(pair.await.unwrap(), (vec![1_u8, 2, 3], 'x'));
			assert_eq!(number.await.unwrap(), 42);
			unit.await.unwrap();
		}

		#[tokio::test]
		async fn a_panic_in_an_erased_task_resolves_to_a_panic_join_error() {
			let joined = spawn_erased::<u32, _>(async { panic!("the future panicked") }).await;
			let error = joined.unwrap_err();
			assert!(error.is_panic());
			let payload = error.into_panic();
			assert_eq!(payload.downcast_ref::<&str>(), Some(&"the future panicked"));
		}

		#[tokio::test]
		async fn an_aborted_erased_task_resolves_to_a_cancelled_join_error() {
			let task = spawn_erased(std::future::pending::<u32>());
			task.abort();
			assert!(task.await.unwrap_err().is_cancelled());
		}

		#[tokio::test]
		async fn an_abort_handle_aborts_the_erased_task() {
			let task = spawn_erased(std::future::pending::<u32>());
			task.abort_handle().abort();
			assert!(task.await.unwrap_err().is_cancelled());
		}

		#[tokio::test]
		async fn a_dropped_handle_leaves_the_erased_task_running() {
			let (finished, done) = tokio::sync::oneshot::channel();
			drop(spawn_erased(async move { finished.send("ran") }));
			// Only bounds a failure: a task stopped with its handle never sends.
			let sent = tokio::time::timeout(Duration::from_secs(30), done)
				.await
				.expect("the detached task never ran");
			assert_eq!(sent, Ok("ran"));
		}
	}
}

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
pub use erased_task::{TaskJoin, spawn_blocking, spawn_erased};

#[cfg(all(
	test,
	feature = "multi-threaded-crypto",
	not(all(target_family = "wasm", target_os = "unknown"))
))]
mod tests {
	use std::{
		sync::atomic::{AtomicBool, Ordering},
		time::Duration,
	};

	use super::do_cpu_intensive;

	// The dropped handle must block until the rayon task is done with the
	// caller-stack data it borrows (`data`/`finished`) — on every runtime flavor
	// and outside any runtime.
	fn assert_drop_in_flight_blocks_until_task_finishes() {
		let started = AtomicBool::new(false);
		let finished = AtomicBool::new(false);
		let data = vec![1u8, 2, 3];
		let data_ref = &data;
		let (started_ref, finished_ref) = (&started, &finished);
		let handle = do_cpu_intensive(move || {
			started_ref.store(true, Ordering::SeqCst);
			std::thread::sleep(Duration::from_millis(200));
			let sum: u32 = data_ref.iter().map(|&b| u32::from(b)).sum();
			finished_ref.store(true, Ordering::SeqCst);
			sum
		});
		while !started.load(Ordering::SeqCst) {
			std::thread::sleep(Duration::from_millis(1));
		}
		drop(handle);
		assert!(finished.load(Ordering::SeqCst));
	}

	#[test]
	fn drop_in_flight_on_current_thread_runtime_waits_without_panic() {
		let runtime = tokio::runtime::Builder::new_current_thread()
			.build()
			.unwrap();
		runtime.block_on(async {
			assert_drop_in_flight_blocks_until_task_finishes();
		});
	}

	#[test]
	fn drop_in_flight_on_multi_thread_runtime_waits_without_panic() {
		let runtime = tokio::runtime::Builder::new_multi_thread()
			.worker_threads(1)
			.build()
			.unwrap();
		runtime.block_on(async {
			assert_drop_in_flight_blocks_until_task_finishes();
		});
	}

	#[test]
	fn drop_in_flight_outside_runtime_waits_without_panic() {
		assert_drop_in_flight_blocks_until_task_finishes();
	}

	// A host application may drive SDK futures with `futures::executor::block_on`; a drop
	// mid-poll then runs while that executor's thread-local re-entrancy guard is set, where a
	// nested `futures::executor::block_on` would panic and skip the mandatory wait.
	#[test]
	fn drop_in_flight_inside_futures_executor_waits_without_panic() {
		futures::executor::block_on(async {
			assert_drop_in_flight_blocks_until_task_finishes();
		});
	}

	// A multi-thread handle entered on a current-thread `block_on` thread: the innermost
	// registered handle reports `MultiThread`, but blocking via `block_in_place` still panics
	// in this context — the drop wait must not rely on the registered handle's flavor.
	#[test]
	fn drop_in_flight_with_foreign_multi_thread_handle_entered_waits_without_panic() {
		let multi_thread_runtime = tokio::runtime::Builder::new_multi_thread()
			.worker_threads(1)
			.build()
			.unwrap();
		let multi_thread_handle = multi_thread_runtime.handle().clone();
		let current_thread_runtime = tokio::runtime::Builder::new_current_thread()
			.build()
			.unwrap();
		current_thread_runtime.block_on(async {
			let _guard = multi_thread_handle.enter();
			assert_drop_in_flight_blocks_until_task_finishes();
		});
	}
}
