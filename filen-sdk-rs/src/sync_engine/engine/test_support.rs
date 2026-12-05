//! Seams for the engine's own tests: one the store-hold tests watch ([`off_store`](super::off_store)
//! reports here, on its blocking thread, right before it takes a store's lock, so a test can tell
//! that a read has reached a lock it holds rather than inferring it from the read being
//! unfinished), a registration without a preparation, and one through a preparation.

use std::{
	path::{Path, PathBuf},
	sync::{Arc, Mutex, PoisonError},
};

use tokio::sync::oneshot;
use uuid::Uuid;

use super::{PairParams, PairPreparation, SharedStore, SyncEngine, prepare::resolve_local_root};
use crate::{
	Error,
	sync_engine::{SyncMode, baseline::PairId},
};

/// The stores a test is waiting on, each with the sender its next lock attempt fires. Keyed by the
/// store's address, which stays unique for as long as the test that registered it holds the store.
static WATCHED: Mutex<Vec<(usize, oneshot::Sender<()>)>> = Mutex::new(Vec::new());

fn key(store: &SharedStore) -> usize {
	Arc::as_ptr(store).addr()
}

/// Answers once a blocking hop is about to take `store`'s lock.
pub(super) fn next_store_lock(store: &SharedStore) -> oneshot::Receiver<()> {
	let (tx, rx) = oneshot::channel();
	WATCHED
		.lock()
		.unwrap_or_else(PoisonError::into_inner)
		.push((key(store), tx));
	rx
}

/// Fire every waiter registered for `store`; a no-op for a store nobody watches.
pub(super) fn reaching_store_lock(store: &SharedStore) {
	let key = key(store);
	let mut watched = WATCHED.lock().unwrap_or_else(PoisonError::into_inner);
	for (_, tx) in watched.extract_if(.., |(watched, _)| *watched == key) {
		// The waiting test may have given up already; nothing else listens.
		let _ = tx.send(());
	}
}

/// Register `local_root` against `remote_root` in `mode` as a confirmation does, with its checks,
/// but with no preparation: for a test that needs a pair and not a survey, or that registers one
/// between a prepare and its confirmation, which a second prepare of the same roots would
/// supersede.
pub(super) async fn register(
	engine: &SyncEngine,
	local_root: &Path,
	remote_root: Uuid,
	mode: SyncMode,
) -> Result<PairId, Error> {
	let (local_root, local) = resolve_local_root(local_root)?;
	let registering = engine.registrations.lock().await;
	engine
		.register_pair(&registering, &local_root, local, remote_root, mode)
		.await
}

/// Prepare `local_root` against `remote_root` in `mode`, then confirm the token straight away. A
/// refused preparation is the error, as its refusal.
pub(in crate::sync_engine) async fn prepare_and_confirm(
	engine: &SyncEngine,
	local_root: PathBuf,
	remote_root: Uuid,
	mode: SyncMode,
) -> Result<PairId, Error> {
	let params = PairParams {
		local_root,
		remote_root,
		mode,
	};
	match engine.prepare_pair(&params, &mut |_| {}).await? {
		PairPreparation::Confirmable { token, .. } => engine.confirm_pair(&token).await,
		PairPreparation::Refused { refusal, .. } => Err(refusal),
	}
}
