//! The sync engine's UniFFI exports.

use std::{
	panic::{AssertUnwindSafe, catch_unwind},
	sync::Arc,
};

use tokio::sync::oneshot;

use super::{
	JsSyncEngine, JsSyncPairPreparation,
	delivery::{Delivery, Listener, ListenerCall, listener_calls},
	types::{SyncPairParams, SyncPassEvent, SyncRefusal, sync_refusal},
};
use crate::{
	Error,
	auth::JsClient,
	error::FilenSdkError,
	js::{ManagedFuture, spawn_ordered_dispatch},
	sync_engine::{DEFAULT_IGNORE_PATTERNS, LocalScanProgress, WatchStatus},
};

/// The host every UniFFI open names: a JS reload's runtime replaces the old one in the same
/// process, and must attach to the engines it left open.
const HOST: u64 = 0;

/// Receives every pair's pass events and watch statuses, in the order they happened, on one
/// delivery thread, never the thread running the pass. Must return quickly. A call that throws is
/// logged and loses only the deliveries it carried: the rest of its chunk is still delivered.
#[uniffi::export(with_foreign)]
pub trait SyncEngineListener: Send + Sync {
	/// A run of consecutive pass events, at most 512.
	fn on_events(&self, events: Vec<SyncPassEvent>);
	/// A watch's status changed (and once when the watch starts).
	fn on_watch_status(&self, pair_id: u64, status: WatchStatus);
}

/// Receives how far a `prepare_pair` walk has got.
#[uniffi::export(with_foreign)]
pub trait SyncPairPrepareCallback: Send + Sync {
	/// At most one call every 500 ms, in order, on a thread that is not the walk's, and every call
	/// before the prepare returns. The hash counts are always zero: the survey reads no file's
	/// content.
	fn on_progress(&self, progress: LocalScanProgress);
}

/// The progress reporter of a prepare whose callback is `callback`: its reports reach
/// `on_progress` in order on the ordered dispatch thread, and the receiver resolves once the
/// reporter is dropped and every report it made has been handled.
fn prepare_progress(
	callback: Arc<dyn SyncPairPrepareCallback>,
) -> (
	impl FnMut(LocalScanProgress) + Send + 'static,
	oneshot::Receiver<()>,
) {
	let (reports, handled) = spawn_ordered_dispatch(move |progress| {
		guarded("on_progress", || callback.on_progress(progress));
	});
	let report = move |progress| {
		// Gone only once the dispatch thread is, with nobody left to report to.
		let _ = reports.send(progress);
	};
	(report, handled)
}

/// The delivery thread's listener around `listener`: each run of consecutive events is one
/// `on_events` call, each status one `on_watch_status` call, so the two keep their order. Each call
/// is guarded on its own, so one that throws does not lose the rest of the chunk.
fn listener_closure(listener: Arc<dyn SyncEngineListener>) -> Listener {
	Arc::new(move |deliveries: Vec<Delivery>| {
		for call in listener_calls(deliveries) {
			match call {
				ListenerCall::Events(events) => guarded("on_events", || listener.on_events(events)),
				ListenerCall::Status { pair_id, status } => guarded("on_watch_status", || {
					listener.on_watch_status(pair_id, status)
				}),
			}
		}
	})
}

/// Make one foreign listener call, logging a panic (UniFFI panics when a JS callback throws)
/// instead of letting it cut the chunk short.
fn guarded(method: &str, call: impl FnOnce()) {
	if catch_unwind(AssertUnwindSafe(call)).is_err() {
		tracing::error!("the sync engine listener's {method} threw; its deliveries were lost");
	}
}

#[uniffi::export]
impl JsClient {
	/// Open the sync engine on the baseline DB at `db_path`, whose directory must exist; call
	/// `configure_cache` first, or remote changes are not announced. `listener` receives every
	/// pair's events and watch statuses.
	///
	/// If this process already has the DB open for the same account (a JS reload), this attaches
	/// to that engine instead: its watches keep running, and `listener` replaces the old one from
	/// the next delivery round. The old one still receives the rest of the round in progress. If
	/// it has it open for another account, or is still shutting it down, or another process has
	/// it open, this fails with the `BaselineInUse` sync refusal. A DB at a schema version this
	/// build does not read fails with the `BaselineSchemaMismatch` one, and is left as it was.
	/// On Android nothing guards across processes: open it in one process only.
	pub async fn open_sync_engine(
		&self,
		db_path: String,
		listener: Arc<dyn SyncEngineListener>,
	) -> Result<JsSyncEngine, Error> {
		JsSyncEngine::open(self.inner(), db_path, HOST, listener_closure(listener)).await
	}
}

#[uniffi::export]
impl JsSyncEngine {
	/// Survey `params` for a new pair without reading file content (but a `.filenignore`'s), and
	/// return the survey with a token for `confirm_pair`; nothing is registered. A survey that
	/// would be refused carries the refusal and no token, and walks nothing. The remote root is
	/// asked for once (not for the drive root): one the server reports missing or in the trash is
	/// a refusal, one it cannot answer for is reported as unverified.
	///
	/// A later prepare of the same local and remote roots supersedes this one: its token is then
	/// refused, and a prepare still running fails as cancelled, its `sync_refusal`
	/// `PreparationSuperseded`. One still running when the engine closes, paused or not, also fails
	/// as cancelled, with no refusal. An abort through `managed_future` stops the walk and rejects
	/// as cancelled; a pause holds back the progress calls while the walk runs on.
	pub async fn prepare_pair(
		&self,
		params: SyncPairParams,
		callback: Option<Arc<dyn SyncPairPrepareCallback>>,
		managed_future: ManagedFuture,
	) -> Result<JsSyncPairPreparation, Error> {
		let Some(callback) = callback else {
			return self
				.prepare_pair_managed(params, |_| {}, managed_future)
				.await;
		};
		let (report, handled) = prepare_progress(callback);
		once_handled(
			self.prepare_pair_managed(params, report, managed_future),
			handled,
		)
		.await
	}
}

/// What `prepared` resolves to, once `handled` has resolved too. The reporter goes with the
/// prepare's future, which an abort or a close cancels on the commander: this returns once every
/// report it made has reached the callback.
async fn once_handled<T>(prepared: impl Future<Output = T>, handled: oneshot::Receiver<()>) -> T {
	let prepared = prepared.await;
	let _ = handled.await;
	prepared
}

// Named by the struct, not the `Error` alias: UniFFI registers these methods under the name it is
// given, and the object JS knows is `FilenSdkError`.
#[uniffi::export]
impl FilenSdkError {
	/// The sync refusal this error is, for a UI to act on without reading the message: a baseline
	/// another sync engine has open, a baseline at a schema version this build does not read, a
	/// pair whose roots overlap an existing one's, a refused conflict resolution, a local or remote
	/// root a new pair cannot have, or a preparation token `confirmPair` refuses. `None` for every
	/// other error.
	pub fn sync_refusal(&self) -> Option<SyncRefusal> {
		sync_refusal(self)
	}
}

/// The ignore patterns every sync pair applies below its own, for an ignore editor to show as
/// built in.
#[uniffi::export]
pub fn default_sync_ignore_patterns() -> Vec<String> {
	DEFAULT_IGNORE_PATTERNS
		.iter()
		.map(|pattern| (*pattern).to_owned())
		.collect()
}

#[cfg(test)]
mod tests {
	use std::sync::{Mutex, mpsc};

	use super::*;
	use crate::sync_engine::{WatchState, js_impl::types::SyncEventMessage};

	/// One listener call, by the pass ids or pair it carried.
	#[derive(Debug, PartialEq)]
	enum Call {
		Events(Vec<u64>),
		Status(u64),
	}

	/// Records every call, then throws from the first.
	#[derive(Default)]
	struct ThrowsOnce {
		calls: Mutex<Vec<Call>>,
	}

	impl ThrowsOnce {
		fn record(&self, call: Call) {
			let first = {
				let mut calls = self.calls.lock().unwrap();
				calls.push(call);
				calls.len() == 1
			};
			if first {
				panic!("the listener threw");
			}
		}
	}

	impl SyncEngineListener for ThrowsOnce {
		fn on_events(&self, events: Vec<SyncPassEvent>) {
			self.record(Call::Events(
				events.iter().map(|event| event.pass_id).collect(),
			));
		}

		fn on_watch_status(&self, pair_id: u64, _status: WatchStatus) {
			self.record(Call::Status(pair_id));
		}
	}

	fn event(pass_id: u64) -> Delivery {
		Delivery::Event(SyncPassEvent {
			pair_id: 1,
			pass_id,
			emitted_at_ms: 0,
			event: SyncEventMessage::Planned { actions: 0 },
		})
	}

	fn status(pair_id: u64) -> Delivery {
		Delivery::Status {
			pair_id,
			status: WatchStatus {
				state: WatchState::Running,
				..WatchStatus::default()
			},
		}
	}

	/// Records every progress report, then throws from the first.
	#[derive(Default)]
	struct Progress {
		entries: Mutex<Vec<u64>>,
	}

	impl SyncPairPrepareCallback for Progress {
		fn on_progress(&self, progress: LocalScanProgress) {
			let first = {
				let mut entries = self.entries.lock().unwrap();
				entries.push(progress.entries);
				entries.len() == 1
			};
			if first {
				panic!("the callback threw");
			}
		}
	}

	#[tokio::test]
	async fn a_prepares_progress_reaches_the_callback_in_order_once_handled() {
		let callback = Arc::new(Progress::default());
		let (mut report, handled) =
			prepare_progress(Arc::clone(&callback) as Arc<dyn SyncPairPrepareCallback>);

		for entries in 1..=100 {
			report(LocalScanProgress {
				entries,
				..LocalScanProgress::default()
			});
		}
		drop(report);
		handled.await.unwrap();

		assert_eq!(
			*callback.entries.lock().unwrap(),
			(1..=100).collect::<Vec<u64>>(),
			"a report that threw loses none of the others"
		);
	}

	/// Records every progress report, each once the test lets it through.
	struct Gated {
		gate: Mutex<mpsc::Receiver<()>>,
		entries: Mutex<Vec<u64>>,
	}

	impl SyncPairPrepareCallback for Gated {
		fn on_progress(&self, progress: LocalScanProgress) {
			self.gate.lock().unwrap().recv().unwrap();
			self.entries.lock().unwrap().push(progress.entries);
		}
	}

	#[tokio::test]
	async fn a_prepare_returns_only_once_every_report_has_reached_the_callback() {
		let (open, gate) = mpsc::channel();
		let callback = Arc::new(Gated {
			gate: Mutex::new(gate),
			entries: Mutex::default(),
		});
		let (mut report, handled) =
			prepare_progress(Arc::clone(&callback) as Arc<dyn SyncPairPrepareCallback>);
		let prepare = async move {
			for entries in 1..=3 {
				report(LocalScanProgress {
					entries,
					..LocalScanProgress::default()
				});
			}
			"prepared"
		};
		let mut prepared = std::pin::pin!(once_handled(prepare, handled));

		assert!(
			futures::poll!(prepared.as_mut()).is_pending(),
			"the prepare is done, its reports are not"
		);
		for _ in 1..=3 {
			open.send(()).unwrap();
		}
		assert_eq!(prepared.await, "prepared");
		assert_eq!(*callback.entries.lock().unwrap(), [1, 2, 3]);
	}

	#[test]
	fn a_throwing_call_loses_none_of_the_other_calls_of_its_chunk() {
		let listener = Arc::new(ThrowsOnce::default());
		let closure = listener_closure(Arc::clone(&listener) as Arc<dyn SyncEngineListener>);

		closure(vec![event(1), event(2), status(1), event(3), status(2)]);

		assert_eq!(
			*listener.calls.lock().unwrap(),
			vec![
				Call::Events(vec![1, 2]),
				Call::Status(1),
				Call::Events(vec![3]),
				Call::Status(2),
			]
		);
	}
}
