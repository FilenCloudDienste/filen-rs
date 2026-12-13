use std::{
	future::Future,
	num::NonZeroUsize,
	sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak},
};

use filen_sdk_rs::auth::{Client, http::LogLevel};
use tokio::{
	runtime::{Builder, Runtime},
	task::{AbortHandle, JoinSet},
};

static RUNTIME: OnceLock<Runtime> = OnceLock::new();

/// Idempotent; installs the per-target tracing subscriber (logcat on Android, os_log on Apple
/// targets, fmt elsewhere) unless a host already installed one.
pub(crate) fn init_logger() {
	filen_sdk_rs::obs::try_init(default_log_level(cfg!(target_os = "android")));
}

/// The first-party level [`init_logger`] starts at: Debug on Android, Info everywhere else
/// (Apple, and the desktop targets such as Windows and Linux). Takes the target as a flag so both
/// answers are testable on any host.
fn default_log_level(android: bool) -> LogLevel {
	if android {
		LogLevel::Debug
	} else {
		LogLevel::Info
	}
}

/// Idempotent; caps the global rayon pool at 2 threads so the extension stays near-idle. Must
/// run before anything uses the pool, or the pool keeps its default size.
#[cfg(target_vendor = "apple")]
pub(crate) fn init_rayon_pool() {
	static INIT: std::sync::Once = std::sync::Once::new();
	INIT.call_once(|| {
		if let Err(e) = rayon::ThreadPoolBuilder::new()
			.num_threads(2)
			.build_global()
		{
			tracing::warn!("Failed to size the rayon pool: {e}");
		}
	});
}

#[cfg(target_os = "android")]
static VM: OnceLock<jni::JavaVM> = OnceLock::new();

#[cfg(target_os = "android")]
// JNI entry point: export_name is an unsafe attribute.
#[allow(unsafe_code)]
#[unsafe(export_name = "Java_io_filen_app_FilenDocumentsProvider_initJavaVM")]
pub extern "system" fn java_init(env: jni::JNIEnv, _class: jni::objects::JClass) {
	let vm = env.get_java_vm().unwrap();
	_ = VM.set(vm);
}

/// `io.filen.app.FilenProviderTls.nativeInit(context)`: hands this library's copy of the SDK's
/// Android certificate verifier the JVM and the app's `Context`. Until it has run, every TLS
/// handshake the Documents Provider makes fails closed (`filen_sdk_rs::platform_net::tls_status`
/// says why). A class of its own: the app's copy of the SDK exports `FilenTls.nativeInit`.
#[cfg(target_os = "android")]
// JNI entry point: export_name is an unsafe attribute.
#[allow(unsafe_code)]
#[unsafe(export_name = "Java_io_filen_app_FilenProviderTls_nativeInit")]
pub extern "system" fn provider_tls_native_init<'local>(
	env: filen_sdk_rs::platform_net::android::jni::EnvUnowned<'local>,
	_class: filen_sdk_rs::platform_net::android::jni::objects::JObject<'local>,
	context: filen_sdk_rs::platform_net::android::jni::objects::JObject<'local>,
) -> filen_sdk_rs::platform_net::android::jni::sys::jboolean {
	filen_sdk_rs::platform_net::android::native_init(env, context)
}

/// Tells this library's copy of the SDK whether the device has a network (see
/// [`filen_sdk_rs::network::set_network_online`]): transfers that fail while it has none wait for
/// it instead of spending their retry budget. Online until told otherwise.
#[uniffi::export]
pub fn set_network_online(online: bool) {
	filen_sdk_rs::network::set_network_online(online);
}

/// How many files this library's copies of the SDK's clients move at once, as the host last set it,
/// and the clients it reaches.
static FILES_AT_ONCE: Mutex<FilesAtOnce> = Mutex::new(FilesAtOnce {
	max: None,
	clients: Vec::new(),
});

struct FilesAtOnce {
	/// `None` for no limit.
	max: Option<NonZeroUsize>,
	clients: Vec<Weak<Client>>,
}

/// How many files the cache's transfers upload or download at once from now on, 0 for no limit
/// (see [`filen_sdk_rs::auth::Client::set_max_concurrent_files`]): its clients now and the ones it
/// builds later, for another session too. No limit until told otherwise. Nothing in flight is
/// stopped: raised, the files waiting start at once; lowered, the files moving finish first.
#[uniffi::export]
pub fn set_max_concurrent_files(max: u32) {
	set_in(&FILES_AT_ONCE, max);
}

/// `client`, under the files-at-once limit the host sets.
pub(crate) fn following_files_at_once(client: Client) -> Arc<Client> {
	follow_in(&FILES_AT_ONCE, client)
}

fn set_in(files: &Mutex<FilesAtOnce>, max: u32) {
	let max = NonZeroUsize::new(usize::try_from(max).unwrap_or(usize::MAX));
	let mut files = files.lock().unwrap_or_else(PoisonError::into_inner);
	files.max = max;
	files.clients.retain(|client| {
		client
			.upgrade()
			.inspect(|client| client.set_max_concurrent_files(max))
			.is_some()
	});
}

fn follow_in(files: &Mutex<FilesAtOnce>, client: Client) -> Arc<Client> {
	let client = Arc::new(client);
	let mut files = files.lock().unwrap_or_else(PoisonError::into_inner);
	client.set_max_concurrent_files(files.max);
	files.clients.retain(|client| client.strong_count() > 0);
	files.clients.push(Arc::downgrade(&client));
	client
}

#[cfg(any(target_os = "ios", target_os = "macos"))]
fn build_tokio_runtime() -> Runtime {
	Builder::new_multi_thread()
		.enable_all()
		.worker_threads(1)
		.thread_stack_size(1024 * 1024)
		.build()
		.expect("Failed to create Tokio runtime")
}

#[cfg(target_os = "android")]
fn build_tokio_runtime() -> Runtime {
	Builder::new_multi_thread()
		.enable_all()
		.thread_stack_size(1024 * 1024 * 2)
		.on_thread_start(|| {
			let vm = VM.get().expect("init java vm");
			vm.attach_current_thread_permanently().unwrap();
		})
		.build()
		.expect("Failed to create Tokio runtime")
}

#[cfg(not(any(target_os = "ios", target_os = "macos", target_os = "android")))]
fn build_tokio_runtime() -> Runtime {
	Builder::new_multi_thread()
		.enable_all()
		.thread_stack_size(1024 * 1024 * 2)
		.build()
		.expect("Failed to create Tokio runtime")
}

pub(crate) fn get_runtime() -> &'static Runtime {
	RUNTIME.get_or_init(|| {
		tracing::info!("Creating Tokio runtime");
		let rt = build_tokio_runtime();
		// Start the hang watchdog on the runtime we just built (enter it so the spawn sees a
		// current handle). Runs at most once per process.
		let _guard = rt.enter();
		filen_sdk_rs::obs::spawn_inflight_watchdog();
		rt
	})
}

/// The fire-and-forget tasks one `FilenMobileCacheState` has spawned: the cleanup sweeps, the
/// auth-file re-check, the live-path start and its drainer. Every one of them captures the
/// state's `Arc<RwLock<CacheState>>` — the sweeps hold a read guard across their whole run — so
/// it is these tasks, not the `FilenMobileCacheState` handle, that decide when the authenticated
/// state and the SQLite connection inside it actually go away. One `JoinSet` holds them so that
/// dropping the state aborts them all, and so [`shutdown`](Self::shutdown) can wait for those
/// aborts to land — which a drop cannot: an abort only takes effect at the task's next yield, on
/// a runtime thread, and a caller reopening the same directory in the meantime found the DB
/// still open (a sharing violation on Windows; elsewhere a task working on a file it no longer
/// owns).
///
/// Cloneable so a task can file a follow-up under the same state (the live start spawns its
/// drainer).
#[derive(Clone, Default)]
pub(crate) struct BackgroundTasks(Arc<Mutex<JoinSet<()>>>);

impl BackgroundTasks {
	/// Spawns `task` on the shared runtime and tracks it. The handle only aborts.
	pub(crate) fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) -> AbortHandle {
		let mut set = self.lock();
		// Reap what has finished, or the set keeps a handle per FFI call for the state's
		// lifetime (every unauthenticated call launches a cleanup).
		while set.try_join_next().is_some() {}
		set.spawn_on(task, get_runtime().handle())
	}

	/// Aborts every task and returns once each has actually stopped — its future, and every
	/// guard and `Arc` inside it, dropped. Repeats for anything a stopping task managed to
	/// spawn on its way out. Terminal for the live path: a start aborted mid-way keeps its
	/// claim, so a later auth path does not bring the socket back up.
	pub(crate) async fn shutdown(&self) {
		loop {
			let mut set = std::mem::take(&mut *self.lock());
			if set.is_empty() {
				return;
			}
			set.shutdown().await;
		}
	}

	fn lock(&self) -> MutexGuard<'_, JoinSet<()>> {
		self.0
			.lock()
			.unwrap_or_else(|poisoned| poisoned.into_inner())
	}
}

#[cfg(test)]
mod log_level_tests {
	use filen_sdk_rs::auth::http::LogLevel;

	use super::default_log_level;

	#[test]
	fn android_starts_at_debug() {
		assert!(matches!(default_log_level(true), LogLevel::Debug));
	}

	/// Apple, Windows and Linux all start at Info.
	#[test]
	fn every_other_target_starts_at_info() {
		assert!(matches!(default_log_level(false), LogLevel::Info));
	}
}

#[cfg(test)]
mod background_tasks_tests {
	use std::sync::Arc;

	use super::BackgroundTasks;

	/// The point of `shutdown` over a drop: when it returns, the task's captures are gone.
	#[tokio::test]
	async fn shutdown_returns_only_once_an_aborted_task_has_let_go() {
		let tasks = BackgroundTasks::default();
		let held = Arc::new(());
		let pinned = held.clone();
		tasks.spawn(async move {
			let _pinned = pinned;
			std::future::pending::<()>().await;
		});
		assert_eq!(
			Arc::strong_count(&held),
			2,
			"the task owns its capture while it lives"
		);

		tasks.shutdown().await;

		assert_eq!(Arc::strong_count(&held), 1);
	}

	/// A follow-up that a tracked task spawned is stopped by the same shutdown.
	#[tokio::test]
	async fn shutdown_also_stops_what_a_task_spawned() {
		let tasks = BackgroundTasks::default();
		let held = Arc::new(());
		let pinned = held.clone();
		let inner = tasks.clone();
		let (spawned, has_spawned) = tokio::sync::oneshot::channel();
		tasks.spawn(async move {
			inner.spawn(async move {
				let _pinned = pinned;
				std::future::pending::<()>().await;
			});
			let _ = spawned.send(());
			std::future::pending::<()>().await;
		});
		has_spawned.await.unwrap();
		assert_eq!(Arc::strong_count(&held), 2);

		tasks.shutdown().await;

		assert_eq!(Arc::strong_count(&held), 1);
	}

	/// Finished tasks are reaped on the next spawn, so a long-lived state does not keep a handle
	/// per FFI call.
	#[tokio::test]
	async fn finished_tasks_are_reaped_on_the_next_spawn() {
		let tasks = BackgroundTasks::default();
		let done = tasks.spawn(async {});
		while !done.is_finished() {
			tokio::time::sleep(std::time::Duration::from_millis(5)).await;
		}
		tasks.spawn(std::future::pending());
		assert_eq!(tasks.lock().len(), 1);
		tasks.shutdown().await;
	}
}

#[cfg(test)]
mod files_at_once_tests {
	use std::{num::NonZeroUsize, sync::Mutex};

	use super::{FilesAtOnce, follow_in, set_in};
	use crate::auth::{
		AuthFile, client_from_config,
		test_support::{ROOT_A, ROOT_B, sdk_config},
	};

	/// The limit the host sets reaches the clients built before it and after it. On a registry
	/// of its own, so no other test's clients see it.
	#[test]
	fn the_limit_reaches_the_clients_built_before_and_after_it() {
		let files = Mutex::new(FilesAtOnce {
			max: None,
			clients: Vec::new(),
		});
		let client = |user_id, root| {
			follow_in(
				&files,
				client_from_config(sdk_config(user_id, root, "key"), &AuthFile::default())
					.expect("a test config builds"),
			)
		};
		let before = client(1, ROOT_A);
		set_in(&files, 2);
		let after = client(2, ROOT_B);
		assert_eq!(before.max_concurrent_files(), NonZeroUsize::new(2));
		assert_eq!(after.max_concurrent_files(), NonZeroUsize::new(2));

		drop(after);
		set_in(&files, 0);
		assert_eq!(before.max_concurrent_files(), None);
		assert_eq!(files.lock().unwrap().clients.len(), 1);
	}
}
