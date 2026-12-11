//! Progress/events a sync pass reports to whoever initiated it.
//!
//! A [`SyncObserver`] is called SYNCHRONOUSLY, in happen-before order, as a pass plans and applies
//! its actions — so a caller (or UI) can show exactly what the engine is doing and why, live,
//! instead of only the post-hoc [`SyncReport`](super::SyncReport). Mirrors the cache's
//! `SyncRootCallback` shape. Register one via
//! [`SyncEngine::sync_once_observed`](super::SyncEngine::sync_once_observed) (one-shot) or
//! [`SyncEngine::watch_observed`](super::SyncEngine::watch_observed) (continuous).

use std::{
	panic::{AssertUnwindSafe, catch_unwind},
	path::PathBuf,
	sync::Arc,
};

use filen_macros::js_type;

use super::{
	ConflictReason, GuardReason, SyncMode,
	apply::SyncReport,
	problem::{SyncFailure, SyncProblemCause},
};
use crate::{Error, network::TransferNetState};

/// A single event from a sync pass, delivered to a [`SyncObserver`] in the order it happens.
///
/// The lifecycle of one pass is: [`PassStarted`](Self::PassStarted) → any number of
/// [`Conflict`](Self::Conflict) / [`DeletionsHeld`](Self::DeletionsHeld) then
/// [`Planned`](Self::Planned) followed by one in-progress event per applied action, each possibly
/// trailed by
/// [`ActionFailed`](Self::ActionFailed) or accompanied by
/// [`Quarantined`](Self::Quarantined) where the action moved a local copy aside →
/// [`PassCompleted`](Self::PassCompleted). A pass the pair's
/// pause cut short, or that could not take the drive lock, reports one
/// [`Interrupted`](Self::Interrupted) before it completes. A file
/// transfer ticks [`Progress`](Self::Progress) while it runs.
///
/// A pass that fails outright ends with [`PassFailed`](Self::PassFailed) instead of
/// `PassCompleted` — with or without a `PassStarted` before it, depending on how far it got. A
/// pass that has to wait for the cache to finish listing the remote reports
/// [`AwaitingRemote`](Self::AwaitingRemote) before any of that.
///
/// A pass that walks the whole local tree reports how far the walk has got with
/// [`Scanning`](Self::Scanning) while it runs, which is before `PassStarted`.
// The report inline makes every event as large as `PassCompleted`, a copy of a few hundred bytes per
// action event, which is noise beside the transfer it reports. Boxing it would make callers match
// through a `Box` for a variant delivered once per pass.
//
// Not comparable: the errors it carries are not.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum SyncEvent {
	/// A pass began (after the read-only prepare), in this mode.
	PassStarted { mode: SyncMode },
	/// How many executable actions this pass will apply (after guard screening) — the denominator
	/// for progress; the in-progress events below tick through it.
	Planned { actions: usize },
	/// A path held as a conflict, surfaced or re-reported by this pass and left untouched for the
	/// caller to resolve; `reason` says why.
	Conflict {
		rel_path: String,
		reason: ConflictReason,
	},
	/// The guard held some deletions back this pass, for `reason` (its `Display` says it as a
	/// sentence); `pass_token` identifies this exact batch, held for this kind of reason, for
	/// [`SyncEngine::approve_deletions`](super::SyncEngine::approve_deletions).
	DeletionsHeld {
		count: usize,
		reason: GuardReason,
		pass_token: String,
	},
	/// A local file was uploaded to the remote. File transfers run concurrently and report this
	/// once the upload has landed, after its [`Progress`](Self::Progress); one that fails reports
	/// [`ActionFailed`](Self::ActionFailed) instead.
	Uploading { rel_path: String },
	/// A remote file was downloaded into the local tree, reported as
	/// [`Uploading`](Self::Uploading) is: once the download has landed.
	Downloading { rel_path: String },
	/// Bytes moved so far by the upload or download of `rel_path`. File transfers run concurrently
	/// and report their [`Uploading`](Self::Uploading) / [`Downloading`](Self::Downloading) event
	/// once they finish, so a transfer's progress comes BEFORE that event; `direction` says which
	/// of the two it is while it runs.
	///
	/// `bytes` is cumulative and never decreases within one transfer. `total` is the file size the
	/// pass planned with: the remote file's size for a download, the size the local scan read for
	/// an upload — a file still being written to can upload more than that. Delivered at most once
	/// per 200 ms per transfer, plus a last one as the transfer's final bytes land; an empty file
	/// moves no bytes and reports none. A transfer that fails or is cancelled can stop short of
	/// `total`.
	///
	/// An upload that continues one an earlier pass, or an earlier engine on the same database,
	/// left unfinished counts the bytes that one already sent as well: they are reported at once,
	/// before anything is sent. When the server refuses to finish such an upload and it is sent
	/// again from the start, the bytes sent again count again, so `bytes` can exceed `total`.
	Progress {
		rel_path: String,
		/// The way the transfer goes: the same as the [`Uploading`](Self::Uploading) /
		/// [`Downloading`](Self::Downloading) event a successful transfer ends with.
		direction: TransferDirection,
		bytes: u64,
		total: u64,
	},
	/// The upload or download of `rel_path` started or stopped waiting for the network (see
	/// [`TransferNetState`]): changes only, in order with its [`Progress`](Self::Progress).
	NetworkState {
		rel_path: String,
		direction: TransferDirection,
		state: TransferNetState,
	},
	/// Creating a directory on the remote.
	CreatingRemoteDir { rel_path: String },
	/// Creating a directory in the local tree.
	CreatingLocalDir { rel_path: String },
	/// Trashing an item on the remote (a propagated local deletion). A directory goes with its
	/// whole subtree, which gets no event of its own.
	TrashingRemote { rel_path: String },
	/// Moving a locally-removed item into the pair's quarantine dir (a propagated remote deletion).
	/// A directory goes with its whole subtree, which gets no event of its own.
	DeletingLocal { rel_path: String },
	/// Re-parenting/renaming a file on the remote in place of a re-upload (a detected local move).
	MovingRemote { from: String, to: String },
	/// Renaming a local file in place of a re-download (a detected remote move).
	MovingLocal { from: String, to: String },
	/// A local copy the pass moved into the pair's quarantine bin to clear the way for a write it
	/// was about to make: a remote-wins download over a copy the baseline cannot vouch for, or a
	/// move onto a destination that was occupied by the time the pass got there. `bin_path` is
	/// where that copy went: under `.filen-sync-trash/YYYY-MM-DD/` in the pair's local root, the
	/// bucket of the UTC day the pass moved it, at its original path. The bytes stay there for 30
	/// days, until somebody recovers them or the engine deletes that bucket permanently.
	///
	/// Nothing else the pass says names that path: no action failed, and the edit such a copy
	/// holds is by definition one no scan could see — which is why the write was planned over it
	/// at all. Without this the file simply reverts and the pass reads as a clean download.
	///
	/// Delivered with the action that moved it, always before the pass completes: ahead of a
	/// transfer's own event where the transfer ran concurrently (like
	/// [`Progress`](Self::Progress), since a transfer reports when it finishes), after the
	/// action's event where one was applied serially, and ahead of an
	/// [`ActionFailed`](Self::ActionFailed) where the write landed but the record of it did not.
	/// Every path is also listed in
	/// [`SyncReport::quarantined`](super::SyncReport::quarantined) — including that last case,
	/// which is the one where nothing else the pass reports is about those bytes at all.
	///
	/// Not [`DeletingLocal`](Self::DeletingLocal): that is a propagated remote deletion the pass
	/// carries out and counts, while this accompanies a WRITE to the same path.
	Quarantined { rel_path: String, bin_path: PathBuf },
	/// An individual action failed; the pass continues past it, and the failure is also its entry
	/// in [`SyncReport::failures`](super::SyncReport::failures), sharing its error. A failure no
	/// transfer to that side can get past — a full disk or a full account — also holds back the
	/// transfers that write there (see [`SyncReport::halted`](super::SyncReport::halted)). Its
	/// `cause` is what the error says is wrong, as the pass's
	/// [`SyncReport::problems`](super::SyncReport::problems) have it; one that stops the pass, or
	/// that a directory's failure brings on everything under it, is one problem there and an event
	/// per action here.
	ActionFailed(SyncFailure),
	/// The pass was cut short: the pair was paused with
	/// [`PauseMode::Cancel`](super::PauseMode::Cancel) while it ran, so `actions` of its planned
	/// actions were not carried out — the transfer dropped in flight plus everything behind it — or
	/// the pass could not take the drive lock and carried out none of them.
	/// They left nothing behind and the next pass re-plans them (see
	/// [`SyncReport::interrupted`](super::SyncReport::interrupted)).
	Interrupted { actions: usize },
	/// A path that is already identical on both sides was adopted into the baseline (no transfer) —
	/// so a later one-sided change at that path is classified correctly rather than misread.
	AdoptedBaseline { rel_path: String },
	/// The pass finished; carries the full [`SyncReport`].
	PassCompleted { report: SyncReport },
	/// The pass failed outright, so there is no report: `error` is the error
	/// [`sync_once_observed`](super::SyncEngine::sync_once_observed) returns (an unknown or
	/// removed pair, an unreadable baseline, a sync root the server no longer has), shared with it
	/// once nothing else holds this one. The last event of that pass; no
	/// [`PassCompleted`](Self::PassCompleted) follows. Failures of single actions are
	/// [`ActionFailed`](Self::ActionFailed) instead. Its [`kind`](Error::kind) tells a session the
	/// server no longer accepts ([`Unauthenticated`](crate::ErrorKind::Unauthenticated)) from the
	/// rest, and `cause` is what it says is wrong.
	PassFailed {
		error: Arc<Error>,
		cause: SyncProblemCause,
	},
	/// The cache has not finished listing the pair's remote folder — its first listing, or a
	/// relist after it lost track of the drive or after a change its events do not carry whole (a
	/// folder moved in from outside or restored from the trash, a file version restored, an event
	/// it could not read) — so the pass waits for it before it reads either
	/// side, as a plan against part of the remote would upload over what the listing has not
	/// reached. Sent once, before [`PassStarted`](Self::PassStarted); a wait that runs out ends
	/// in [`PassFailed`](Self::PassFailed) with an error of kind
	/// [`StaleState`](crate::ErrorKind::StaleState) instead, and the next pass waits again.
	AwaitingRemote,
	/// How far the pass's walk of the whole local tree has got. Delivered BEFORE
	/// [`PassStarted`](Self::PassStarted): the walk is part of the read that a pass starts once it
	/// has done, and the read a pair's first pass makes hashes every file it finds, which on a large
	/// tree takes hours.
	///
	/// At most one every 500 ms per pass, and only when a figure moved since the last one; once the
	/// walk has ended, one more with its final figures unless the last one already carried them. A
	/// walk that ends within its first 500 ms reports none, and a pass that walks nothing whole (it
	/// re-read only what changed since the last one) reports none either. Every figure only grows
	/// within a pass, and the figures of a walk the pass gave up to walk again with other ignore
	/// rules stay counted.
	Scanning { progress: LocalScanProgress },
}

/// How far a walk of a pair's local tree has got (see [`SyncEvent::Scanning`]).
///
/// The walk finds the files it has to hash as it goes, so `files_to_hash` and `bytes_to_hash` grow
/// with it and are the totals only once it has ended. `files_hashed` never exceeds `files_to_hash`,
/// nor `bytes_hashed` `bytes_to_hash`.
#[js_type(export, no_deser, napi)]
#[derive(Default, Copy)]
pub struct LocalScanProgress {
	/// Entries the walk has listed, files and directories alike; what the ignore rules hide is not
	/// listed.
	pub entries: u64,
	/// Files found so far whose content has to be read: a file whose size and modification time
	/// still match what the last pass synced is not read again.
	pub files_to_hash: u64,
	/// The combined size of those files in bytes, as listed.
	pub bytes_to_hash: u64,
	/// Of those, the files whose read has ended, read whole or failed.
	pub files_hashed: u64,
	/// Bytes of those files read so far, each file counted up to its listed size; a file whose read
	/// ended counts in full.
	pub bytes_hashed: u64,
}

/// Which way a file transfer moves its bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[js_type(export, no_deser, no_default, napi)]
pub enum TransferDirection {
	/// A local file going to the remote.
	Upload,
	/// A remote file coming into the local tree.
	Download,
}

/// A sink for [`SyncEvent`]s, owned for the lifetime of a continuous
/// [`watch`](super::SyncEngine::watch_observed). Called SYNCHRONOUSLY between the pass's async
/// steps, in happen-before order, so keep it quick — offload heavy work onto a channel/queue.
///
/// One-shot callers use [`SyncEngine::sync_once_observed`](super::SyncEngine::sync_once_observed),
/// which takes any `&mut (dyn FnMut(SyncEvent) + Send)` (e.g. `&mut |event| { … }`).
///
/// An observer that panics does not take the pass down with it: the panic is caught at the call,
/// logged once, and that observer receives nothing more for the rest of the pass, which carries on
/// and still returns its report. The next pass calls it again. (The panic still reaches the process's
/// panic hook, and under `panic = "abort"` there is nothing to catch.)
pub type SyncObserver = Box<dyn FnMut(SyncEvent) + Send + 'static>;

/// A [`SyncObserver`] that is also handed the id of the pass each event belongs to, for the
/// bindings, which tag every event they deliver with it. A pass's id is minted when it takes its
/// changelists, and every event it reports from then on carries it; an event from before the take
/// (an [`AwaitingRemote`](SyncEvent::AwaitingRemote), a [`PassFailed`](SyncEvent::PassFailed) of a
/// pass that never got that far) carries an id minted for it alone. Ids are unique within the
/// engine and only go up, with gaps.
pub(super) type PassObserver = Box<dyn FnMut(u64, SyncEvent) + Send + 'static>;

/// Wrap `observer` so a panic inside it stays inside it: caught, logged once, and the observer is
/// skipped from then on. A pass calls its observer while holding the drive-write lock and between
/// the steps that keep the baseline and the two trees in step, so an unwind out of it could leave a
/// half-applied action behind; the pass is worth more than the observer's remaining events.
pub(super) fn contain_panics(
	observer: &mut (dyn FnMut(SyncEvent) + Send),
) -> impl FnMut(SyncEvent) + Send + '_ {
	let mut panicked = false;
	move |event| {
		if panicked {
			return;
		}
		if catch_unwind(AssertUnwindSafe(|| observer(event))).is_err() {
			panicked = true;
			tracing::error!(
				"a sync observer panicked; it receives no further events for the rest of this pass"
			);
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A panic inside the observer is caught, and the observer is never called again by that
	/// wrapper; an observer that did not panic sees every event.
	#[test]
	fn a_panicking_observer_is_contained_and_then_skipped() {
		let mut calls = 0usize;
		let mut observer = |_event: SyncEvent| {
			calls += 1;
			if calls == 2 {
				panic!("observer failure");
			}
		};
		{
			let mut contained = contain_panics(&mut observer);
			for actions in 0..5 {
				contained(SyncEvent::Planned { actions });
			}
		}
		assert_eq!(calls, 2, "the observer was called again after it panicked");

		let mut seen = Vec::new();
		let mut recorder = |event: SyncEvent| seen.push(event);
		{
			let mut contained = contain_panics(&mut recorder);
			for actions in 0..3 {
				contained(SyncEvent::Planned { actions });
			}
		}
		assert_eq!(seen.len(), 3);
	}
}
