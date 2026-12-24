//! The records the sync engine's bindings hand JS in place of the engine's own types: those carry
//! `usize` counts, `PathBuf`s, `Duration`s, private fields or lists as long as the tree, none of
//! which crosses as is. Counts and bytes widen to `u64`, durations become milliseconds, paths
//! become (lossy UTF-8) strings, and a report's lists are capped at [`REPORT_LIST_LIMIT`].

use std::{
	fmt::Display,
	path::{Path, PathBuf},
	sync::Arc,
	time::Duration,
};

use filen_macros::js_type;
use filen_types::fs::Uuid;

pub(super) use self::survey::{SurveyLists, split_preparation};
// Reached from outside the bindings only through the mobile one, inside a `SyncPairSurvey`.
#[cfg(feature = "uniffi")]
pub use self::survey::SyncRemoteRootCheck;
pub use self::survey::{
	SyncPairParams, SyncPairSurvey, SyncSurveyCollision, SyncSurveyLoop, SyncSurveyOutsideDir,
	SyncSurveyUnreadable,
};
use crate::{
	Error, ErrorKind,
	job::millis,
	network::TransferNetState,
	sync_engine::{
		BaselineInUse, BaselineSchemaMismatch, ConflictReason, ConflictResolution,
		ConflictResolved, DeleteGuard, DeletionDecisionOutcome, GuardReason, HaltReason,
		IgnoredPath, LocalScanProgress, PairId, PairOverlap, PairRecord, PairRefusal, PauseMode,
		PauseOptions, PlanOutcome, PlannedAction, PlannedActionKind, PlannedConflict,
		PreparationRefused, RefuseReason, ResolutionRefused, RestoreRefusal, ScanGap, ScanGapCause,
		SyncEvent, SyncFailure, SyncMode, SyncProblem, SyncProblemCause, SyncReport,
		TransferDirection, UnsyncablePath, UnsyncableReason, UntrustedAbsence, UnverifiedHold,
		WatchConfig, WatchStatus,
	},
};

/// How many entries each list of a [`SyncPassReport`] carries at most; its `*_total` says how
/// many the pass had. A report's lists are as long as the tree on a first sync, and every one
/// crosses the bridge whole and stays in memory as the pair's last report.
pub(super) const REPORT_LIST_LIMIT: usize = 1000;

/// A pair id as JS sees it. The engine's are sqlite rowids, which are positive, so one that does
/// not fit is a broken invariant, not an input error.
pub(super) fn pair_id_out(pair: PairId) -> Result<u64, Error> {
	u64::try_from(pair).map_err(|error| {
		Error::custom_with_source(
			ErrorKind::Internal,
			error,
			Some(format!("sync pair id {pair} is negative")),
		)
	})
}

/// `list` cut down to [`REPORT_LIST_LIMIT`] entries, and how many it had.
fn capped<T>(mut list: Vec<T>) -> (Vec<T>, u64) {
	let total = list.len() as u64;
	list.truncate(REPORT_LIST_LIMIT);
	// The report is kept as the pair's last one: without this a capped list would keep the whole
	// list's allocation alive.
	list.shrink_to_fit();
	(list, total)
}

/// The entries of `list` from `offset` on, at most `limit` of them and never more than
/// [`REPORT_LIST_LIMIT`]; none past the end.
pub(super) fn page<T: Clone>(list: &[T], offset: u64, limit: u64) -> Vec<T> {
	usize::try_from(offset)
		.ok()
		.and_then(|offset| list.get(offset..))
		.unwrap_or_default()
		.iter()
		.take(page_limit(limit))
		.cloned()
		.collect()
}

/// How many entries a page asked for with `limit` holds at most.
pub(super) fn page_limit(limit: u64) -> usize {
	usize::try_from(limit).map_or(REPORT_LIST_LIMIT, |limit| limit.min(REPORT_LIST_LIMIT))
}

/// `path` as JS gets it: lossy UTF-8.
pub(super) fn path_string(path: PathBuf) -> String {
	path.into_os_string()
		.into_string()
		.unwrap_or_else(|path| path.to_string_lossy().into_owned())
}

/// Mirror of [`GuardReason`], with its counts widened from `usize`.
#[js_type(export, no_deser, tagged, napi)]
pub enum SyncGuardReason {
	/// The local scan did not complete, so every deletion is held.
	ScanIncomplete,
	/// The pair's first sync would delete what the destination already held.
	FirstSyncWithDeletions { deletions: u64 },
	/// The remote view has never converged, so its absences cannot be trusted yet.
	RemoteUnconverged { deletions: u64 },
	/// The remote listed nothing at all while the pair tracks remote items.
	RemoteEmptied { deletions: u64 },
	/// More deletions than the pair's [`DeleteGuardState`] allows.
	ExceededThreshold { deletions: u64, limit: u64 },
	/// A restoration the caller chose has not landed whole yet, so every deletion is held.
	RestoreUnfinished { deletions: u64 },
}

impl From<GuardReason> for SyncGuardReason {
	fn from(reason: GuardReason) -> Self {
		match reason {
			GuardReason::ScanIncomplete => Self::ScanIncomplete,
			GuardReason::FirstSyncWithDeletions { deletions } => Self::FirstSyncWithDeletions {
				deletions: deletions as u64,
			},
			GuardReason::RemoteUnconverged { deletions } => Self::RemoteUnconverged {
				deletions: deletions as u64,
			},
			GuardReason::RemoteEmptied { deletions } => Self::RemoteEmptied {
				deletions: deletions as u64,
			},
			GuardReason::ExceededThreshold { deletions, limit } => Self::ExceededThreshold {
				deletions: deletions as u64,
				limit: limit as u64,
			},
			GuardReason::RestoreUnfinished { deletions } => Self::RestoreUnfinished {
				deletions: deletions as u64,
			},
		}
	}
}

/// Mirror of [`UnverifiedHold`], with its counts widened from `usize`.
#[js_type(export, no_deser, tagged, napi)]
pub enum SyncUnverifiedHold {
	/// The local scan did not complete.
	ScanIncomplete,
	/// The remote view has never converged.
	RemoteUnconverged { deletions: u64 },
	/// The remote listed nothing at all while the pair tracks remote items.
	RemoteEmptied { deletions: u64 },
}

impl From<UnverifiedHold> for SyncUnverifiedHold {
	fn from(hold: UnverifiedHold) -> Self {
		match hold {
			UnverifiedHold::ScanIncomplete => Self::ScanIncomplete,
			UnverifiedHold::RemoteUnconverged { deletions } => Self::RemoteUnconverged {
				deletions: deletions as u64,
			},
			UnverifiedHold::RemoteEmptied { deletions } => Self::RemoteEmptied {
				deletions: deletions as u64,
			},
		}
	}
}

/// Mirror of [`RestoreRefusal`], with the guard's counts widened from `usize`.
#[js_type(export, no_deser, tagged, napi)]
pub enum SyncRestoreRefusal {
	/// The batch is held for a reason whose deletions may not be real, so nothing of it is written
	/// back: an incomplete scan, or a remote view that has never converged or lists nothing.
	Guard { reason: SyncUnverifiedHold },
	/// The batch's deletions are real, but the pass's evidence of absence cannot be acted on.
	Untrusted { absence: UntrustedAbsence },
	/// The pass holds no batch.
	NoBatch,
}

impl From<RestoreRefusal> for SyncRestoreRefusal {
	fn from(refusal: RestoreRefusal) -> Self {
		match refusal {
			RestoreRefusal::Guard(reason) => Self::Guard {
				reason: reason.into(),
			},
			RestoreRefusal::Untrusted(absence) => Self::Untrusted { absence },
			RestoreRefusal::NoBatch => Self::NoBatch,
		}
	}
}

/// Mirror of [`DeletionDecisionOutcome`]: what became of an approval or a restoration of a held
/// batch that the pass did not carry out whole. The batch, or what is left of it, stays held.
#[js_type(export, no_deser, tagged, napi)]
pub enum SyncDeletionDecisionOutcome {
	/// The approval released none of the batch, since the pass's remote view would hold it for
	/// this reason; it is kept for a later pass.
	ApprovalRefused { reason: SyncGuardReason },
	/// The approval released part of the batch; the rest stays held for this reason.
	ApprovalPartial { reason: SyncGuardReason },
	/// The restoration was not carried out, for this reason.
	RestoreRefused { refusal: SyncRestoreRefusal },
}

impl From<DeletionDecisionOutcome> for SyncDeletionDecisionOutcome {
	fn from(outcome: DeletionDecisionOutcome) -> Self {
		match outcome {
			DeletionDecisionOutcome::ApprovalRefused(reason) => Self::ApprovalRefused {
				reason: reason.into(),
			},
			DeletionDecisionOutcome::ApprovalPartial(reason) => Self::ApprovalPartial {
				reason: reason.into(),
			},
			DeletionDecisionOutcome::RestoreRefused(refusal) => Self::RestoreRefused {
				refusal: refusal.into(),
			},
		}
	}
}

/// A pair's mass-delete guard (mirror of [`DeleteGuard`], whose fields are private).
// `ratio` is an `f64`, so no `Eq`, hence `no_default`.
#[derive(Debug, Clone, PartialEq)]
#[js_type(export, no_deser, no_default, tagged, napi)]
pub enum DeleteGuardState {
	/// A pass's deletions beyond `max(floor, ratio × tracked items)` are held.
	Limited { floor: u64, ratio: f64 },
	/// No volume check (`DeleteGuard::unlimited()`); the holds about untrustworthy evidence still
	/// apply.
	Unlimited,
}

impl From<DeleteGuard> for DeleteGuardState {
	fn from(guard: DeleteGuard) -> Self {
		if guard == DeleteGuard::unlimited() {
			Self::Unlimited
		} else {
			Self::Limited {
				floor: guard.floor() as u64,
				ratio: guard.ratio(),
			}
		}
	}
}

/// The guard `setDeleteGuard` asks for. A floor this platform cannot count to is refused, as the
/// engine refuses a ratio outside `0.0..=1.0`.
pub(super) fn delete_guard(floor: u64, ratio: f64) -> Result<DeleteGuard, Error> {
	let floor = usize::try_from(floor).map_err(|error| {
		Error::custom_with_source(
			ErrorKind::InvalidState,
			error,
			Some(format!(
				"a delete-guard floor of {floor} does not fit this platform"
			)),
		)
	})?;
	DeleteGuard::new(floor, ratio)
}

/// What the binding is running for a pair.
#[js_type(export, no_deser, napi)]
pub enum SyncPairActivity {
	/// Nothing: the pair is neither watched nor syncing once.
	Idle,
	/// A watch is being started.
	Starting,
	/// A watch is running.
	Watching,
	/// A watch is being stopped.
	Stopping,
	/// A one-shot pass is running.
	SyncingOnce,
}

/// Mirror of `pausePair`'s options ([`PauseOptions`]): what it takes, and what
/// [`SyncPairInfo::pause_options`] says it was given.
#[js_type(import, export, napi)]
pub struct SyncPauseOptions {
	/// What happens to the pass in flight.
	pub mode: PauseMode,
	/// Milliseconds after the pause call a `Suspend` becomes a `Cancel`. `None` never escalates:
	/// the pass then parks until the pair is resumed. A parked pass lets the account-wide
	/// drive-write lock go, except between actions that depend on one another.
	pub cancel_after_ms: Option<u64>,
}

impl From<SyncPauseOptions> for PauseOptions {
	fn from(options: SyncPauseOptions) -> Self {
		Self {
			mode: options.mode,
			cancel_after: options.cancel_after_ms.map(Duration::from_millis),
		}
	}
}

impl From<PauseOptions> for SyncPauseOptions {
	fn from(options: PauseOptions) -> Self {
		let PauseOptions { mode, cancel_after } = options;
		Self {
			mode,
			cancel_after_ms: cancel_after.map(millis),
		}
	}
}

/// Mirror of [`WatchConfig`], in milliseconds. The engine refuses a zero debounce and a safety
/// net no longer than the debounce.
#[js_type(import, no_ser, napi)]
pub struct SyncWatchConfig {
	/// Quiet window a burst of changes is coalesced over before a pass runs.
	pub debounce_ms: u64,
	/// The least time between two passes that read both sides whole.
	pub safety_net_ms: u64,
}

impl From<SyncWatchConfig> for WatchConfig {
	fn from(config: SyncWatchConfig) -> Self {
		Self {
			debounce: Duration::from_millis(config.debounce_ms),
			safety_net: Duration::from_millis(config.safety_net_ms),
		}
	}
}

/// Mirror of [`PairRecord`], plus what the binding knows live about the pair, so a screen mounted
/// mid-pass, or after a JS reload, learns what the listener would have told it.
// Not comparable: a failure is not.
#[derive(Debug, Clone)]
#[js_type(export, no_deser, no_default, napi)]
pub struct SyncPairInfo {
	/// The pair's id, as every pair-taking call takes it.
	pub id: u64,
	/// The canonicalized local root.
	pub local_root: String,
	/// The remote folder the pair syncs against.
	pub remote_root: Uuid,
	pub mode: SyncMode,
	/// The pair's mass-delete guard.
	pub delete_guard: DeleteGuardState,
	/// Whether the pair is paused (persisted by the engine).
	pub paused: bool,
	/// Whether a pass of the pair has completed cleanly (persisted by the engine). Until one has,
	/// every pass is a first sync, and the guard holds its deletions for approval.
	pub first_pass_completed: bool,
	pub activity: SyncPairActivity,
	/// The watch's latest status; set exactly while `activity` is `Watching` or `Stopping`.
	pub watch_status: Option<WatchStatus>,
	/// The `pass_id` of the pass running now, from its `PassStarted` to its `PassCompleted` or
	/// `PassFailed`.
	pub pass_in_flight: Option<u64>,
	/// When (Unix epoch milliseconds) the last pass this process saw complete did so.
	pub last_pass_completed_at_ms: Option<u64>,
	/// Why the last pass this process saw end failed: for a `PassFailed`, a failure of the pass as a
	/// whole (step `Pass`) with its error and cause, or for a `PassCompleted`, its
	/// [`SyncPassReport::pass_failure`]: the drive lock's failure, the one it halted on, or what
	/// stopped it recording its work. A watch of the pair publishes the failure of a completed pass
	/// as its [`WatchStatus::last_failure`](crate::sync_engine::WatchStatus::last_failure) too, the
	/// same value; for a pass that failed outright it builds its own around the error the pass
	/// returned, with the same path, step, cause, kind and text but not the same shared error.
	/// `None` when it succeeded.
	pub last_pass_failure: Option<SyncFailure>,
	/// When (Unix epoch milliseconds) this process paused the pair; `None` while it runs, and for
	/// a pause from before this process started (the engine persists only the flag).
	pub paused_at_ms: Option<u64>,
	/// The options of that pause.
	pub pause_options: Option<SyncPauseOptions>,
}

/// A pair the binding runs nothing for and knows nothing live about.
impl TryFrom<PairRecord> for SyncPairInfo {
	type Error = Error;

	fn try_from(record: PairRecord) -> Result<Self, Error> {
		let PairRecord {
			id,
			local_root,
			remote_root,
			mode,
			delete_guard,
			paused,
			first_pass_completed,
		} = record;
		Ok(Self {
			id: pair_id_out(id)?,
			local_root,
			remote_root,
			mode,
			delete_guard: delete_guard.into(),
			paused,
			first_pass_completed,
			activity: SyncPairActivity::Idle,
			watch_status: None,
			pass_in_flight: None,
			last_pass_completed_at_ms: None,
			last_pass_failure: None,
			paused_at_ms: None,
			pause_options: None,
		})
	}
}

/// Mirror of [`SyncReport`]. Every list holds at most 1000 entries (`REPORT_LIST_LIMIT`), the
/// first ones in the engine's order; its `*_total` counts them all.
// Not comparable: a failure's error is not.
#[derive(Debug, Clone)]
#[js_type(export, no_deser, no_default, napi)]
pub struct SyncPassReport {
	pub downloaded: u64,
	pub uploaded: u64,
	pub local_dirs_created: u64,
	pub remote_dirs_created: u64,
	/// Items moved into the local quarantine bin; a directory counts once.
	pub locally_deleted: u64,
	/// Items moved to the Filen trash; a directory counts once.
	pub remotely_trashed: u64,
	pub moved_remote: u64,
	pub moved_local: u64,
	/// Paths held as conflicts: in two-way, both sides changed; in a backup mode, the two
	/// sides hold items of different kinds. Each with its reason.
	pub conflicts: Vec<PlannedConflict>,
	pub conflicts_total: u64,
	/// What the mass-delete guard held back: the deletions, plus the create half of a held type
	/// flip.
	pub held: Vec<PlannedAction>,
	pub held_total: u64,
	/// How many of the held actions are deletions, counted over all of them.
	pub held_deletions: u64,
	/// Paths the engine will not act on, and why.
	pub unsyncable: Vec<UnsyncablePath>,
	pub unsyncable_total: u64,
	/// How many of the unsyncable paths are directories synced under another path (`LocalAlias`):
	/// directory symlinks, and directories under a symlink outside the root that another link
	/// syncs. Counted over all of them: the rest are what needs a person.
	pub unsyncable_local_alias_total: u64,
	/// The top of each subtree the ignore rules hide.
	pub ignored: Vec<IgnoredPath>,
	pub ignored_total: u64,
	/// Set when the pass refused to run, so applied nothing.
	pub refused: Option<RefuseReason>,
	/// Paths the pass deliberately left alone.
	pub deferred_paths: u64,
	/// Why the guard held deletions, when it did.
	pub guard: Option<SyncGuardReason>,
	/// The token to approve the held deletions with, when the guard held some.
	pub deletion_token: Option<String>,
	/// What became of an approval or a restoration of the held batch that this pass took up and
	/// did not carry out whole; `None` when it took up none, or carried it out.
	pub deletion_decision: Option<SyncDeletionDecisionOutcome>,
	/// What the pass failed at, once per time it did, in the order it did.
	pub failures: Vec<SyncFailure>,
	pub failures_total: u64,
	/// Paths whose local copy was moved into the quarantine bin to make way for a write.
	pub quarantined: Vec<String>,
	pub quarantined_total: u64,
	/// The pair was paused, so the pass did nothing.
	pub paused: bool,
	/// Planned actions the pass did not carry out (a cancel, or a drive lock it could not take).
	pub interrupted: u64,
	/// Set when a side ran out of room during the pass, or the remote was out of reach or refused
	/// the session.
	pub halted: Option<HaltReason>,
	/// Why the pass read both sides whole; diagnostic text only.
	pub full_pass_reason: Option<String>,
	/// Why this pass FAILED although it returned a report, or `None` for a healthy one: the verdict
	/// a watch backs off on (see [`SyncReport::pass_failure`]). For a pass that halted, its error is
	/// of the kind the condition names: `Reqwest` for a remote out of reach, `Unauthenticated` for a
	/// session refused, `MaxStorageReached` for a full account and `IO` for a full disk.
	pub pass_failure: Option<SyncFailure>,
	/// The paths that left the local read incomplete, and why: the first 100 it met. Every deletion
	/// of such a pass is held as `ScanIncomplete`.
	pub scan_gaps: Vec<SyncScanGap>,
	/// How many such paths the read met.
	pub scan_gaps_total: u64,
	/// What is wrong with the pair as far as the pass saw, each thing once. The pair's own problems
	/// and those that hold its deletions come first.
	pub problems: Vec<SyncProblem>,
	/// How many such things there are.
	pub problems_total: u64,
}

/// Mirror of [`ScanGap`]: a path the local read could not vouch for.
#[js_type(export, no_deser, napi)]
pub struct SyncScanGap {
	/// Relative to the local root, `/`-joined; `""` is the root itself.
	pub rel_path: String,
	pub cause: SyncScanGapCause,
}

/// Mirror of [`ScanGapCause`].
#[js_type(export, no_deser, tagged, napi)]
pub enum SyncScanGapCause {
	/// Reading or listing it failed. `kind` names the `std::io::ErrorKind`, as in
	/// `PermissionDenied`; `cause` is what the error says is wrong.
	Unreadable {
		kind: String,
		cause: SyncProblemCause,
	},
	/// It changed while the read was looking at it; the next pass reads it as it settled.
	ChangedDuringScan,
	/// Its name is not valid UTF-8.
	NonUtf8Name,
}

impl From<ScanGap> for SyncScanGap {
	fn from(gap: ScanGap) -> Self {
		let ScanGap { rel_path, cause } = gap;
		Self {
			rel_path,
			cause: match cause {
				ScanGapCause::Unreadable { kind, cause } => SyncScanGapCause::Unreadable {
					kind: format!("{kind:?}"),
					cause,
				},
				ScanGapCause::ChangedDuringScan => SyncScanGapCause::ChangedDuringScan,
				ScanGapCause::NonUtf8Name => SyncScanGapCause::NonUtf8Name,
			},
		}
	}
}

impl From<SyncReport> for SyncPassReport {
	fn from(report: SyncReport) -> Self {
		// Both read lists the report gives up below. A path and a handle on the error.
		let pass_failure = report.pass_failure().cloned();
		let held_deletions = report.held_deletions() as u64;
		// Whole, so a field the engine adds does not silently stay behind.
		let SyncReport {
			downloaded,
			uploaded,
			local_dirs_created,
			remote_dirs_created,
			locally_deleted,
			remotely_trashed,
			moved_remote,
			moved_local,
			conflicts,
			held,
			unsyncable,
			ignored,
			refused,
			deferred_paths,
			guard,
			deletion_token,
			deletion_decision,
			failures,
			problems,
			problems_total,
			scan_gaps,
			scan_gaps_total,
			quarantined,
			paused,
			interrupted,
			halted,
			full_pass,
			// What these say for JS is `pass_failure`, read above.
			lock_failed: _,
			store_failed: _,
			halted_by: _,
			// The engine's own bookkeeping: `failures` has what they say for JS.
			dropped_actions: _,
			read_cost: _,
			failed_paths: _,
			transient_failures: _,
			landed: _,
			mismatched: _,
			// What `problems` was listed from.
			pair_wide: _,
			streaks: _,
		} = report;
		let (conflicts, conflicts_total) = capped(conflicts);
		let (held, held_total) = capped(held);
		let unsyncable_local_alias_total = unsyncable
			.iter()
			.filter(|path| matches!(path.reason, UnsyncableReason::LocalAlias { .. }))
			.count() as u64;
		let (unsyncable, unsyncable_total) = capped(unsyncable);
		let (ignored, ignored_total) = capped(ignored);
		let (failures, failures_total) = capped(failures);
		let (quarantined, quarantined_total) = capped(quarantined);
		// The engine's own total, as its list may be cut short already.
		let (problems, _) = capped(problems);
		Self {
			downloaded: downloaded as u64,
			uploaded: uploaded as u64,
			local_dirs_created: local_dirs_created as u64,
			remote_dirs_created: remote_dirs_created as u64,
			locally_deleted: locally_deleted as u64,
			remotely_trashed: remotely_trashed as u64,
			moved_remote: moved_remote as u64,
			moved_local: moved_local as u64,
			conflicts,
			conflicts_total,
			held,
			held_total,
			held_deletions,
			unsyncable,
			unsyncable_total,
			unsyncable_local_alias_total,
			ignored,
			ignored_total,
			refused,
			deferred_paths: deferred_paths as u64,
			guard: guard.map(Into::into),
			deletion_token,
			deletion_decision: deletion_decision.map(Into::into),
			failures,
			failures_total,
			quarantined,
			quarantined_total,
			paused,
			interrupted: interrupted as u64,
			halted,
			full_pass_reason: full_pass.map(|reason| reason.to_string()),
			pass_failure,
			// Capped at the source already.
			scan_gaps: scan_gaps.into_iter().map(Into::into).collect(),
			scan_gaps_total: scan_gaps_total as u64,
			problems,
			problems_total: problems_total as u64,
		}
	}
}

/// Mirror of [`SyncEvent`]: the same variants in the same order, with the same meaning.
// Not comparable: a report's failures are not.
#[derive(Debug, Clone)]
#[js_type(export, no_deser, no_default, tagged, napi)]
pub enum SyncEventMessage {
	PassStarted {
		mode: SyncMode,
	},
	/// How many actions the pass will apply: the denominator of its progress.
	Planned {
		actions: u64,
	},
	Conflict {
		rel_path: String,
		reason: ConflictReason,
	},
	DeletionsHeld {
		count: u64,
		reason: SyncGuardReason,
		pass_token: String,
	},
	/// Sent when the upload FINISHED, after its `Progress`.
	Uploading {
		rel_path: String,
	},
	/// Sent when the download FINISHED, after its `Progress`.
	Downloading {
		rel_path: String,
	},
	/// Bytes moved so far by a transfer, a resumed upload's counting what an earlier pass sent;
	/// `bytes` can exceed `total`.
	Progress {
		rel_path: String,
		direction: TransferDirection,
		bytes: u64,
		total: u64,
	},
	/// A transfer started or stopped waiting for the network: changes only.
	NetworkState {
		rel_path: String,
		direction: TransferDirection,
		state: TransferNetState,
	},
	CreatingRemoteDir {
		rel_path: String,
	},
	CreatingLocalDir {
		rel_path: String,
	},
	TrashingRemote {
		rel_path: String,
	},
	DeletingLocal {
		rel_path: String,
	},
	MovingRemote {
		from: String,
		to: String,
	},
	MovingLocal {
		from: String,
		to: String,
	},
	/// A local copy moved into the quarantine bin to make way for a write; `bin_path` is where it
	/// went (lossy UTF-8).
	Quarantined {
		rel_path: String,
		bin_path: String,
	},
	/// An action failed: its entry in the pass's `failures`, sharing its error.
	ActionFailed {
		failure: SyncFailure,
	},
	Interrupted {
		actions: u64,
	},
	AdoptedBaseline {
		rel_path: String,
	},
	PassCompleted {
		report: SyncPassReport,
	},
	/// The pass failed outright with `error`, which says `cause` is wrong.
	PassFailed {
		error: Arc<Error>,
		cause: SyncProblemCause,
	},
	/// The pass waits for the cache to finish listing the pair's remote folder; sent before its
	/// `PassStarted`. Under a pass id of its own when the pass waits before it takes its
	/// changelists (see `SyncPassEvent::pass_id`), and under the pass's when it waits again after
	/// having the cache catch up with the server.
	AwaitingRemote,
	/// How far the local walk of a whole read has got: at most one every 500 ms, BEFORE the pass's
	/// `PassStarted`, and under the same `pass_id`.
	Scanning {
		progress: LocalScanProgress,
	},
}

impl From<SyncEvent> for SyncEventMessage {
	fn from(event: SyncEvent) -> Self {
		match event {
			SyncEvent::PassStarted { mode } => Self::PassStarted { mode },
			SyncEvent::Planned { actions } => Self::Planned {
				actions: actions as u64,
			},
			SyncEvent::Conflict { rel_path, reason } => Self::Conflict { rel_path, reason },
			SyncEvent::DeletionsHeld {
				count,
				reason,
				pass_token,
			} => Self::DeletionsHeld {
				count: count as u64,
				reason: reason.into(),
				pass_token,
			},
			SyncEvent::Uploading { rel_path } => Self::Uploading { rel_path },
			SyncEvent::Downloading { rel_path } => Self::Downloading { rel_path },
			SyncEvent::Progress {
				rel_path,
				direction,
				bytes,
				total,
			} => Self::Progress {
				rel_path,
				direction,
				bytes,
				total,
			},
			SyncEvent::NetworkState {
				rel_path,
				direction,
				state,
			} => Self::NetworkState {
				rel_path,
				direction,
				state,
			},
			SyncEvent::CreatingRemoteDir { rel_path } => Self::CreatingRemoteDir { rel_path },
			SyncEvent::CreatingLocalDir { rel_path } => Self::CreatingLocalDir { rel_path },
			SyncEvent::TrashingRemote { rel_path } => Self::TrashingRemote { rel_path },
			SyncEvent::DeletingLocal { rel_path } => Self::DeletingLocal { rel_path },
			SyncEvent::MovingRemote { from, to } => Self::MovingRemote { from, to },
			SyncEvent::MovingLocal { from, to } => Self::MovingLocal { from, to },
			SyncEvent::Quarantined { rel_path, bin_path } => Self::Quarantined {
				rel_path,
				bin_path: path_string(bin_path),
			},
			SyncEvent::ActionFailed(failure) => Self::ActionFailed { failure },
			SyncEvent::Interrupted { actions } => Self::Interrupted {
				actions: actions as u64,
			},
			SyncEvent::AdoptedBaseline { rel_path } => Self::AdoptedBaseline { rel_path },
			SyncEvent::PassCompleted { report } => Self::PassCompleted {
				report: report.into(),
			},
			SyncEvent::PassFailed { error, cause } => Self::PassFailed { error, cause },
			SyncEvent::AwaitingRemote => Self::AwaitingRemote,
			SyncEvent::Scanning { progress } => Self::Scanning { progress },
		}
	}
}

/// One event of one pass of one pair.
// Not comparable: a report's failures are not.
#[derive(Debug, Clone)]
#[js_type(export, no_deser, no_default, napi)]
pub struct SyncPassEvent {
	/// The pair whose pass this is.
	pub pair_id: u64,
	/// Minted by the engine when the pass takes its pair's changelists, which decides what the pass
	/// covers, and carried by every event the pass reports from then on, its `Scanning` included.
	/// Unique within an open engine and never reused: a pass cancelled while it reads sends no
	/// terminal event, and its id goes to no other pass. Ids only go up, with gaps, and start again
	/// at 1 when the engine is opened again. An event from before the take, an `AwaitingRemote` or
	/// the `PassFailed` of a pass that never got that far, carries an id minted for it alone. A
	/// pass's events end with its `PassCompleted` or `PassFailed`. `requestPass` returns the first
	/// id that can serve its request.
	pub pass_id: u64,
	/// When (Unix epoch milliseconds) the binding saw the event.
	pub emitted_at_ms: u64,
	pub event: SyncEventMessage,
}

/// What a dry run would do; its lists are paged separately.
#[js_type(export, no_deser, napi)]
pub struct SyncPlanSummary {
	pub actions_total: u64,
	/// Bytes the planned uploads would send (saturating; for display).
	pub upload_bytes: u64,
	/// Bytes the planned downloads would fetch (saturating; for display).
	pub download_bytes: u64,
	pub held_total: u64,
	/// How many of the held actions are deletions.
	pub held_deletions: u64,
	pub held_reason: Option<SyncGuardReason>,
	/// The token to approve the held deletions with.
	pub pass_token: Option<String>,
	pub conflicts_total: u64,
	pub unsyncable_total: u64,
	pub ignored_total: u64,
	pub refused: Option<RefuseReason>,
}

impl From<&PlanOutcome> for SyncPlanSummary {
	fn from(outcome: &PlanOutcome) -> Self {
		// Whole, so a list the engine adds does not silently go uncounted.
		let PlanOutcome {
			actions,
			held,
			held_reason,
			pass_token,
			conflicts,
			unsyncable,
			ignored,
			refused,
		} = outcome;
		let bytes = |kind: PlannedActionKind| {
			actions
				.iter()
				.filter(|action| action.kind == kind)
				.filter_map(|action| action.size)
				.fold(0, u64::saturating_add)
		};
		Self {
			actions_total: actions.len() as u64,
			upload_bytes: bytes(PlannedActionKind::UploadFile),
			download_bytes: bytes(PlannedActionKind::DownloadFile),
			held_total: held.len() as u64,
			held_deletions: held
				.iter()
				.filter(|action| action.kind.is_deletion())
				.count() as u64,
			// The plan keeps its own: it is paged after this.
			held_reason: held_reason.clone().map(Into::into),
			pass_token: pass_token.clone(),
			conflicts_total: conflicts.len() as u64,
			unsyncable_total: unsyncable.len() as u64,
			ignored_total: ignored.len() as u64,
			refused: *refused,
		}
	}
}

/// Where a conflict resolution put the copy that lost; at most one is set (see
/// [`ConflictResolved`]).
#[js_type(export, no_deser, napi)]
pub struct SyncConflictResolved {
	/// The bin path a `KeepRemote` moved a different local copy to.
	pub quarantined: Option<String>,
	/// The relative path a `KeepBoth` kept the losing copy at (`<stem>.old.<ext>`), which the next
	/// pass uploads as a new file.
	pub kept_as: Option<String>,
}

impl From<ConflictResolved> for SyncConflictResolved {
	fn from(
		ConflictResolved {
			quarantined,
			kept_as,
		}: ConflictResolved,
	) -> Self {
		Self {
			quarantined: quarantined.map(path_string),
			kept_as,
		}
	}
}

/// One page of a pair's held conflicts, in path order.
#[js_type(export, no_deser, napi)]
pub struct SyncConflictPage {
	pub conflicts: Vec<PlannedConflict>,
	/// How many conflicts the pair holds in all.
	pub total: u64,
}

/// The refusals a sync call fails with that JS can tell apart without reading the message, or that
/// a pair's preparation reports in its summary (`SyncPairSurvey.refusal`).
#[js_type(export, no_deser, tagged, napi)]
pub enum SyncRefusal {
	/// Another sync engine, in this process or another, has this baseline DB open.
	BaselineInUse { path: String },
	/// This baseline DB is stamped at schema version `found`, and this build reads only `expected`.
	/// It was left as it was; removing it re-syncs every pair it held from scratch.
	BaselineSchemaMismatch {
		path: String,
		found: i64,
		expected: i64,
	},
	/// Sync pair `pair` already syncs this local folder.
	LocalRootInUse { pair: u64, existing: String },
	/// The local folder is inside sync pair `pair`'s.
	LocalRootNested { pair: u64, existing: String },
	/// The local folder contains sync pair `pair`'s.
	LocalRootContains { pair: u64, existing: String },
	/// Sync pair `pair` already syncs this remote folder.
	RemoteRootInUse { pair: u64, existing: Uuid },
	/// The remote folder is inside sync pair `pair`'s.
	RemoteRootNested { pair: u64, existing: Uuid },
	/// The remote folder contains sync pair `pair`'s.
	RemoteRootContains { pair: u64, existing: Uuid },
	/// `resolution` cannot clear the conflict held at `rel_path`, which is held for `reason`;
	/// nothing was changed. The engine's `conflictResolutions` lists the ones that can.
	ResolutionRefused {
		rel_path: String,
		resolution: ConflictResolution,
		reason: ConflictReason,
	},
	/// `confirmPair` was given a token no preparation of this engine has: never issued, issued by
	/// another engine or before a restart (tokens are not persisted), or forgotten as one of the
	/// oldest of more than 64.
	PreparationUnknown,
	/// `confirmPair` was given a token confirmed already, which registered sync pair `pair`.
	PreparationUsed { pair: u64 },
	/// A later `preparePair` of the same local and remote roots replaced this preparation: its
	/// token is refused, or the prepare still walking was stopped.
	PreparationSuperseded,
	/// The local folder `path` (as given) does not resolve: it does not exist, or a folder on the
	/// way to it cannot be read. `reason` is what resolving it failed with.
	LocalRootUnresolvable { path: String, reason: String },
	/// The local folder resolves to `path`, which is not a directory.
	LocalRootNotADirectory { path: String },
	/// The local folder resolves to `path` (lossy UTF-8 here), which is not valid UTF-8.
	LocalRootNotUtf8 { path: String },
	/// The local folder resolved to `prepared` when it was prepared and resolves to another
	/// directory, `now`, at the confirmation: it, or a folder on the way to it, was replaced.
	LocalRootChanged { prepared: String, now: String },
	/// The server has no folder `root`.
	RemoteRootMissing { root: Uuid },
	/// The folder `root` is in the trash.
	RemoteRootTrashed { root: Uuid },
	/// Sync pair `pair` is registered for these roots already, in `mode`, where `requested` was
	/// asked for: `reconfigurePair` changes its mode.
	RegisteredWithMode {
		pair: u64,
		mode: SyncMode,
		requested: SyncMode,
	},
}

impl From<&BaselineInUse> for SyncRefusal {
	fn from(in_use: &BaselineInUse) -> Self {
		Self::BaselineInUse {
			path: in_use.path.to_string_lossy().into_owned(),
		}
	}
}

impl From<&BaselineSchemaMismatch> for SyncRefusal {
	fn from(mismatch: &BaselineSchemaMismatch) -> Self {
		Self::BaselineSchemaMismatch {
			path: mismatch.path.to_string_lossy().into_owned(),
			found: mismatch.found,
			expected: mismatch.expected,
		}
	}
}

impl From<&ResolutionRefused> for SyncRefusal {
	fn from(
		ResolutionRefused {
			rel_path,
			resolution,
			reason,
		}: &ResolutionRefused,
	) -> Self {
		Self::ResolutionRefused {
			rel_path: rel_path.clone(),
			resolution: *resolution,
			reason: *reason,
		}
	}
}

impl TryFrom<&PairOverlap> for SyncRefusal {
	type Error = Error;

	fn try_from(overlap: &PairOverlap) -> Result<Self, Error> {
		Ok(match overlap {
			PairOverlap::LocalRootInUse { pair, existing } => Self::LocalRootInUse {
				pair: pair_id_out(*pair)?,
				existing: existing.clone(),
			},
			PairOverlap::LocalRootNested { pair, existing } => Self::LocalRootNested {
				pair: pair_id_out(*pair)?,
				existing: existing.clone(),
			},
			PairOverlap::LocalRootContains { pair, existing } => Self::LocalRootContains {
				pair: pair_id_out(*pair)?,
				existing: existing.clone(),
			},
			PairOverlap::RemoteRootInUse { pair, existing } => Self::RemoteRootInUse {
				pair: pair_id_out(*pair)?,
				existing: *existing,
			},
			PairOverlap::RemoteRootNested { pair, existing } => Self::RemoteRootNested {
				pair: pair_id_out(*pair)?,
				existing: *existing,
			},
			PairOverlap::RemoteRootContains { pair, existing } => Self::RemoteRootContains {
				pair: pair_id_out(*pair)?,
				existing: *existing,
			},
		})
	}
}

impl TryFrom<&PairRefusal> for SyncRefusal {
	type Error = Error;

	fn try_from(refusal: &PairRefusal) -> Result<Self, Error> {
		// JS gets its own copies of the paths; the error keeps its refusal.
		let path = |path: &Path| path_string(path.to_path_buf());
		Ok(match refusal {
			PairRefusal::LocalRootUnresolvable {
				path: given,
				source,
			} => Self::LocalRootUnresolvable {
				path: path(given),
				reason: source.to_string(),
			},
			PairRefusal::LocalRootNotADirectory { path: canonical } => {
				Self::LocalRootNotADirectory {
					path: path(canonical),
				}
			}
			PairRefusal::LocalRootNotUtf8 { path: canonical } => Self::LocalRootNotUtf8 {
				path: path(canonical),
			},
			PairRefusal::LocalRootChanged { prepared, now } => Self::LocalRootChanged {
				prepared: path(prepared),
				now: path(now),
			},
			PairRefusal::RemoteRootMissing { root } => Self::RemoteRootMissing { root: *root },
			PairRefusal::RemoteRootTrashed { root } => Self::RemoteRootTrashed { root: *root },
			PairRefusal::RegisteredWithMode {
				pair,
				mode,
				requested,
			} => Self::RegisteredWithMode {
				pair: pair_id_out(*pair)?,
				mode: *mode,
				requested: *requested,
			},
		})
	}
}

impl TryFrom<&PreparationRefused> for SyncRefusal {
	type Error = Error;

	fn try_from(refused: &PreparationRefused) -> Result<Self, Error> {
		Ok(match refused {
			PreparationRefused::Unknown => Self::PreparationUnknown,
			PreparationRefused::Used { pair } => Self::PreparationUsed {
				pair: pair_id_out(*pair)?,
			},
			PreparationRefused::Superseded => Self::PreparationSuperseded,
		})
	}
}

/// The typed refusal `error` carries, if it is one.
pub(crate) fn sync_refusal(error: &Error) -> Option<SyncRefusal> {
	if let Some(in_use) = error.downcast_ref::<BaselineInUse>() {
		return Some(in_use.into());
	}
	if let Some(mismatch) = error.downcast_ref::<BaselineSchemaMismatch>() {
		return Some(mismatch.into());
	}
	if let Some(refused) = error.downcast_ref::<ResolutionRefused>() {
		return Some(refused.into());
	}
	if let Some(overlap) = error.downcast_ref::<PairOverlap>() {
		return crossed(SyncRefusal::try_from(overlap), overlap);
	}
	if let Some(refusal) = error.downcast_ref::<PairRefusal>() {
		return crossed(SyncRefusal::try_from(refusal), refusal);
	}
	let refused = error.downcast_ref::<PreparationRefused>()?;
	crossed(SyncRefusal::try_from(refused), refused)
}

/// `refusal`, the mirror of `what`, or `None` where it cannot cross (logged).
fn crossed(refusal: Result<SyncRefusal, Error>, what: &dyn Display) -> Option<SyncRefusal> {
	match refusal {
		Ok(refusal) => Some(refusal),
		Err(broken) => {
			tracing::warn!("sync refusal {what} cannot cross to JS: {broken}");
			None
		}
	}
}

// The mirrors of a pair's preparation.
mod survey;
#[cfg(test)]
mod tests;
