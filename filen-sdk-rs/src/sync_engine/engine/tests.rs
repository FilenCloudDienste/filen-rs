#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::{
	collections::HashSet,
	sync::{
		atomic::{AtomicBool, AtomicUsize, Ordering},
		mpsc,
	},
};

use filen_types::{crypto::Blake3Hash, fs::StableUuid};
use rand::{RngExt, SeedableRng, rngs::StdRng};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

use super::*;
#[cfg(unix)]
use crate::sync_engine::scan::protected_test_support::{DeniedLink, LINK, every_link};
use crate::{
	alloc_meter,
	auth::{
		test_support::{offline_client, offline_client_with_root},
		unauth,
	},
	cache::{
		CacheError, CacheSlot, CacheState, RemoteItem, ResyncReach, open_sqlite,
		open_sqlite_in_memory, open_sqlite_with_flags, test_support::rewrite_behind_sqlite,
	},
	fs::file::cache::CacheableFile,
	sync::lock::MAX_SLEEP_TIME_DEFAULT,
	sync_engine::{
		PauseMode, PlannedActionKind, ScanGapCause, SyncFailureStep, SyncProblemCause,
		SyncProblemRetry, SyncProblemSubject, SyncSide,
		apply::{MismatchedDownload, PassStart, test_support as apply_support},
		baseline::{BaselineChange, LegacyItem, LegacySide, NodeKind},
		bin::{
			PruneSummary,
			test_support::{bucket, dated_bin, day},
		},
		changes::{
			tests::{cacheable_dir, cacheable_file},
			watched,
		},
		derive::Derived,
		ignore::{FILENIGNORE, IgnoreRules},
		observe::FoldedNames,
		plan::{
			RemoteNode,
			test_support::{first_dir_deletion, folded},
		},
		problem::{
			Effect, Kind, Listed, Remembered,
			known::test_support::{LONG_AGO_MS, backdate, remembered},
		},
		scan::{LocalNode, QUARANTINE_DIR, ReadFailure, ScanError},
		side::test_support::copied,
		watch::{WatchStatus, WatchedRoot},
	},
};

fn failed_path(rel_path: &str, error: &str) -> FailedPath {
	FailedPath {
		rel_path: rel_path.to_string(),
		error: Arc::new(Error::custom(ErrorKind::Internal, error.to_owned())),
		cause: SyncProblemCause::Unknown,
		problem: None,
	}
}

fn lock_failure() -> SyncFailure {
	apply_support::failure(
		"",
		SyncFailureStep::DriveLock,
		ErrorKind::RetryFailed,
		"held by another device",
	)
}

/// A pass reconciled and screened as a list, in memory: what [`reconcile_and_screen`] screens in
/// the stage is held to this.
struct ResidentScreened {
	conflicts: Vec<PlannedConflict>,
	/// Every executable action in apply order — what an APPROVED pass runs, held deletions and
	/// all. Empty when the plan deletes nothing, which no approval can release.
	all: Vec<SyncAction>,
	decision: guard::test_support::GuardDecision,
	pass_token: Option<String>,
	deferred_paths: usize,
	dropped: usize,
}

/// The prepared inputs reconciled in memory and screened as a list, as a pass screened its plan
/// before it screened it in its stage (see [`ResidentScreened`]).
fn reconcile_and_screen_resident(prep: &Prepared, state: guard::ScreenState) -> ResidentScreened {
	let plan = plan::reconcile(
		prep.record.mode,
		&prep.baseline,
		&prep.local_scan.nodes.of(&prep.baseline),
		&prep.remote_view.nodes.of(&prep.baseline),
		&prep.holds,
		prep.read.paths(),
	);
	let mut actions = prep.dir_moves.clone();
	actions.extend(plan.actions);
	// What a hash mismatch or a protected link keeps skipping is no drop (see
	// `Prepared::skips_for_mismatch` and `Prepared::skips_for_link`).
	let links = prep.folded_links();
	let planned = actions.len()
		- actions
			.iter()
			.filter(|action| {
				prep.skips_for_mismatch(action) || Prepared::skips_for_link(&links, action)
			})
			.count();
	let collisions = prep.collisions();
	let actions = drop_blocked(
		actions,
		&prep.blocked_paths(),
		&prep.ignored_roots(),
		&prep.folded_blocks(),
	);
	let (actions, over_ignored) = withhold_deletions_over_unreachable(
		actions,
		&prep.facts.unknown_remote,
		&prep.holds.held_remote,
		[&prep.facts.ignored_local, &prep.facts.ignored_remote],
		&prep.blocked_rules(),
		&collisions,
	);
	let dropped = planned - actions.len();
	let deferred_paths = plan.deferred_paths + over_ignored;
	let actions = creates_before_dir_moves(actions);
	let (conflict_actions, executable): (Vec<_>, Vec<_>) = actions
		.into_iter()
		.partition(|a| matches!(a, SyncAction::Conflict { .. }));
	let conflicts = conflict_actions
		.iter()
		.map(|a| {
			held_conflict(
				prep,
				a.rel_path(),
				&prep.local_scan.nodes.of(&prep.baseline),
				&prep.remote_view.nodes.of(&prep.baseline),
			)
		})
		.collect();
	let all = if executable.iter().any(SyncAction::is_delete) {
		executable.clone()
	} else {
		Vec::new()
	};
	let unignored = prep.unignored();
	let first_sync = state.first_sync
		|| (!unignored.is_empty()
			&& executable.iter().any(|action| {
				let path = action.rel_path();
				action.is_delete()
					&& plan::ancestors(path)
						.chain([path])
						.any(|at| unignored.contains(at))
			})) || (prep.meets_new_link()
		&& executable
			.iter()
			.any(|action| prep.trashes_from_synced_dir(action)));
	let decision = guard::test_support::screen(
		executable,
		guard::ScreenState {
			first_sync,
			..state
		},
		prep.record.delete_guard,
	);
	let pass_token = decision
		.reason
		.as_ref()
		.map(|reason| deletion_batch_token(&decision.held, reason));
	ResidentScreened {
		conflicts,
		all,
		decision,
		pass_token,
		deferred_paths,
		dropped,
	}
}

/// [`Blocking`] over a list.
fn drop_blocked(
	actions: Vec<SyncAction>,
	blocked: &BTreeSet<String>,
	ignored: &BTreeSet<String>,
	collisions: &FoldedPaths,
) -> Vec<SyncAction> {
	let Some(mut blocking) = Blocking::new(blocked, ignored, collisions) else {
		return actions;
	};
	for action in &actions {
		blocking.note(action);
	}
	actions
		.into_iter()
		.filter(|action| blocking.keeps(action))
		.collect()
}

/// [`Withholding`] over a list, with the deletions it counts as deferred.
fn withhold_deletions_over_unreachable(
	actions: Vec<SyncAction>,
	unknown: &BTreeMap<String, UnsyncableReason>,
	held: &BTreeSet<String>,
	ignored: [&BTreeMap<String, IgnoreDecision>; 2],
	ignore_blocked: &BTreeSet<String>,
	collisions: &FoldedPaths,
) -> (Vec<SyncAction>, usize) {
	let mut withholding = Withholding::new(unknown, held, ignored, ignore_blocked, collisions);
	for action in &actions {
		withholding.note(action);
	}
	if !withholding.withholds() {
		return (actions, withholding.over_ignored);
	}
	let kept = actions
		.into_iter()
		.filter(|action| withholding.keeps(action))
		.collect();
	(kept, withholding.over_ignored)
}

/// Run each directory move right after the creates of the new directories above its
/// destination, on the side it moves (see `plan::parents_ready`); everything else keeps its
/// order. Those creates are planned with the rest of the pass, which runs after the moves. Over
/// a list: what [`Screen::lead_creates`] does in the stage.
fn creates_before_dir_moves(actions: Vec<SyncAction>) -> Vec<SyncAction> {
	let (moves, mut rest): (Vec<_>, Vec<_>) = actions.into_iter().partition(|action| {
		matches!(
			action,
			SyncAction::MoveLocal {
				kind: NodeKind::Dir,
				..
			} | SyncAction::MoveRemote {
				kind: NodeKind::Dir,
				..
			}
		)
	});
	let mut ordered = Vec::with_capacity(moves.len() + rest.len());
	for action in moves {
		let local = matches!(action, SyncAction::MoveLocal { .. });
		let to = action.rel_path();
		ordered.extend(rest.extract_if(.., |create| match create {
			SyncAction::CreateLocalDir { rel_path } => local && plan::is_under(to, rel_path),
			SyncAction::CreateRemoteDir { rel_path } => !local && plan::is_under(to, rel_path),
			_ => false,
		}));
		ordered.push(action);
	}
	ordered.extend(rest);
	ordered
}

/// A held batch's token over a list of it, its lines sorted in memory: what [`BatchToken`]
/// hashes as a staged plan streams them.
fn deletion_batch_token(held: &[SyncAction], reason: &GuardReason) -> String {
	let mut lines: Vec<String> = held
		.iter()
		.map(|action| match action {
			SyncAction::DeleteLocal { rel_path, .. } => format!("local\t{rel_path}"),
			SyncAction::TrashRemote { rel_path, .. } => format!("remote\t{rel_path}"),
			other => format!("other\t{}", other.rel_path()),
		})
		.collect();
	lines.sort_unstable();
	let mut hasher = blake3::Hasher::new();
	hasher.update(token_kind(reason).as_bytes());
	hasher.update(b"\n");
	for line in &lines {
		hasher.update(line.as_bytes());
		hasher.update(b"\n");
	}
	hasher.finalize().to_hex().chars().take(16).collect()
}

/// The pair whose writes the pending-write tests record.
const PAIR: PairId = 1;

fn upload(rel: &str) -> SyncAction {
	SyncAction::UploadFile {
		rel_path: rel.to_string(),
	}
}

/// The rows of the full-pass trigger table that are facts about the PREVIOUS pass: a refusal is
/// whole-tree state, a cut-short pass that read both sides whole planned from evidence no
/// changelist holds — a change-scoped one hands its two lists back instead — so did a pass
/// that planned work it could not carry out, and so did every deletion hold.
#[test]
fn a_passs_outcome_decides_whether_the_next_one_reads_everything() {
	assert_eq!(
		next_pass_scope(&SyncReport::default()),
		None,
		"a pass that ran to the end leaves the next one to its changelists"
	);
	assert_eq!(
		next_pass_scope(&SyncReport {
			mismatched: vec![MismatchedDownload {
				rel_path: "a.txt".to_string(),
				version: bad_version(Uuid::from_u128(2)),
				error: Arc::new(Error::custom(
					ErrorKind::Internal,
					"the content does not match its hash".to_owned()
				)),
			}],
			..SyncReport::default()
		}),
		None,
		"a download that did not match its hash leaves the path to its mark, not to a whole read"
	);
	for reason in [
		FullPassReason::LocalOverflow,
		FullPassReason::RemoteOverflow,
	] {
		assert_eq!(
			next_pass_scope(&SyncReport {
				full_pass: Some(reason),
				..SyncReport::default()
			}),
			None,
			"{reason:?}: a pass that read whole for a change too large to narrow it to read \
				 everything that change named, so the next one narrows again"
		);
	}
	assert_eq!(
		next_pass_scope(&SyncReport {
			dropped_actions: 1,
			..SyncReport::default()
		}),
		Some(FullPassReason::UnappliedWork),
		"an action the pass planned and dropped is named in no changelist any more"
	);
	assert_eq!(
		next_pass_scope(&SyncReport {
			refused: Some(RefuseReason::LocalCollision),
			..SyncReport::default()
		}),
		Some(FullPassReason::PreviousRefusal)
	);
	for reason in [
		UnsyncableReason::LocalNameCollision,
		UnsyncableReason::RemoteNameCollision,
	] {
		assert_eq!(
			next_pass_scope(&SyncReport {
				unsyncable: vec![UnsyncablePath {
					rel_path: "a.txt".to_string(),
					reason: reason.clone(),
				}],
				..SyncReport::default()
			}),
			Some(FullPassReason::NameCollision),
			"{reason:?}: a carried name may fold onto a collision only a whole read finds"
		);
	}
	assert_eq!(
		next_pass_scope(&SyncReport {
			unsyncable: vec![UnsyncablePath {
				rel_path: "a.txt".to_string(),
				reason: UnsyncableReason::RemoteUndecodable,
			}],
			..SyncReport::default()
		}),
		None,
		"any other unsyncable path leaves the next pass to its changelists"
	);
	assert_eq!(
		next_pass_scope(&SyncReport {
			paused: true,
			..SyncReport::default()
		}),
		Some(FullPassReason::InterruptedPass),
		"a cancel that beat the plan still consumed the changelists"
	);
	assert_eq!(
		next_pass_scope(&SyncReport {
			interrupted: 3,
			full_pass: Some(FullPassReason::SafetyNet),
			..SyncReport::default()
		}),
		Some(FullPassReason::InterruptedPass),
		"a whole read's evidence is in no changelist, so its remainder needs another one"
	);
	assert_eq!(
		next_pass_scope(&SyncReport {
			interrupted: 3,
			..SyncReport::default()
		}),
		None,
		"a change-scoped pass hands both its lists back, so the next one re-plans from them"
	);
	assert_eq!(
		next_pass_scope(&SyncReport {
			interrupted: 3,
			failed_paths: vec![failed_path("a.txt", "boom")],
			..SyncReport::default()
		}),
		Some(FullPassReason::UnappliedWork),
		"an action that FAILED is a debt of its own, and still wants a whole read"
	);

	// EVERY deletion hold: three want evidence only a whole-tree read supplies, and the other
	// two have to be able to offer the caller the very same batch again under the same token,
	// which means reproducing absences the holding pass consumed.
	for reason in [
		GuardReason::ScanIncomplete,
		GuardReason::RemoteUnconverged { deletions: 2 },
		GuardReason::RemoteEmptied { deletions: 2 },
		GuardReason::ExceededThreshold {
			deletions: 40,
			limit: 10,
		},
		GuardReason::FirstSyncWithDeletions { deletions: 4 },
	] {
		assert_eq!(
			next_pass_scope(&SyncReport {
				guard: Some(reason.clone()),
				..SyncReport::default()
			}),
			Some(FullPassReason::DeletionHold),
			"{reason:?}"
		);
	}

	// A pass that made a plan and did not apply it, in each of the four shapes. Every one of
	// them drained the changelists first, so the paths are owed and nothing else holds them.
	for (label, report) in [
		(
			"a drive lock it could not take",
			SyncReport {
				lock_failed: Some(lock_failure()),
				..SyncReport::default()
			},
		),
		(
			"a side that filled up",
			SyncReport {
				halted: Some(crate::sync_engine::HaltReason::LocalStorageFull),
				halted_by: Some(apply_support::halt_failure(
					crate::sync_engine::HaltReason::LocalStorageFull,
				)),
				..SyncReport::default()
			},
		),
		(
			"a record that did not land",
			SyncReport {
				store_failed: Some(apply::StoreFailure::record_not_written(
					&apply_support::failure(
						"a.txt",
						SyncFailureStep::Upload,
						ErrorKind::IO,
						"disk I/O error",
					),
				)),
				..SyncReport::default()
			},
		),
		(
			"an action that failed",
			SyncReport {
				failed_paths: vec![failed_path("a.txt", "boom")],
				..SyncReport::default()
			},
		),
	] {
		assert_eq!(
			next_pass_scope(&report),
			Some(FullPassReason::UnappliedWork),
			"{label}"
		);
	}
}

/// An approval names one batch AND the kind of reason it was held for: the same deletions held
/// for another reason are a hold the caller was never shown, so they get a token of their own.
/// The order the plan listed them in, and the counts a reason carries, are not part of it.
#[test]
fn a_held_batchs_token_names_its_deletions_and_the_kind_of_hold() {
	let trash = |rel: &str| SyncAction::TrashRemote {
		rel_path: rel.to_string(),
		kind: NodeKind::File,
		remote_uuid: Uuid::from_u128(1),
	};
	let batch = vec![
		trash("a.txt"),
		trash("b/c.txt"),
		SyncAction::DeleteLocal {
			rel_path: "d.txt".to_string(),
			kind: NodeKind::File,
		},
	];
	let over = GuardReason::ExceededThreshold {
		deletions: 3,
		limit: 2,
	};
	let token = deletion_batch_token(&batch, &over);
	assert_eq!(token.len(), 16);

	let reordered: Vec<SyncAction> = batch.iter().rev().cloned().collect();
	assert_eq!(
		deletion_batch_token(&reordered, &over),
		token,
		"the same batch in another order"
	);
	assert_eq!(
		deletion_batch_token(
			&batch,
			&GuardReason::ExceededThreshold {
				deletions: 3,
				limit: 1,
			}
		),
		token,
		"a limit that moved with the tracked set is still the same hold"
	);

	for other in [
		GuardReason::ScanIncomplete,
		GuardReason::FirstSyncWithDeletions { deletions: 3 },
		GuardReason::RemoteUnconverged { deletions: 3 },
		GuardReason::RemoteEmptied { deletions: 3 },
	] {
		assert_ne!(
			deletion_batch_token(&batch, &other),
			token,
			"the same deletions held for {other:?} must not take an approval of the volume hold"
		);
	}
	assert_ne!(
		deletion_batch_token(&batch[..2], &over),
		token,
		"a batch with one deletion fewer is another batch"
	);
}

#[test]
fn a_blocked_path_takes_its_subtree_but_not_its_lookalikes_out_of_the_plan() {
	let actions = vec![
		upload("ok.txt"),
		upload("bad"),
		upload("bad/inner.txt"),
		upload("bad/deep/x.txt"),
		// A sibling whose name merely STARTS with the blocked one: a different path entirely.
		upload("badly.txt"),
		upload("badge/y.txt"),
	];
	let blocked = BTreeSet::from(["bad".to_string()]);
	let kept: Vec<String> = drop_blocked(
		actions.clone(),
		&blocked,
		&BTreeSet::new(),
		&FoldedPaths::default(),
	)
	.iter()
	.map(|a| a.rel_path().to_string())
	.collect();
	assert_eq!(kept, vec!["ok.txt", "badly.txt", "badge/y.txt"]);

	// Nothing blocked -> the plan is untouched.
	assert_eq!(
		drop_blocked(
			actions.clone(),
			&BTreeSet::new(),
			&BTreeSet::new(),
			&FoldedPaths::default(),
		),
		actions
	);
}

/// A synced file whose remote item dropped out of the view (its metadata stopped decoding) reads
/// to the reconciler exactly like a remote deletion, and one deletion is far under the guard's
/// floor, so the guard lets it through. The block on the unknown path is what keeps the local
/// copy.
#[test]
fn a_synced_path_whose_remote_item_left_the_view_is_blocked_not_deleted() {
	let root = Uuid::new_v4();
	let uuid = Uuid::new_v4();
	let hash = Blake3Hash::from([3; 32]);
	let baseline = HashMap::from([(
		"doc.txt".to_string(),
		BaselineEntry {
			remote_stable_uuid: Some(StableUuid::new_for_test(uuid)),
			agreed_hash: Some(hash),
			..synced_file("doc.txt", uuid, hash, 4)
		},
	)]);
	let local = HashMap::from([(
		"doc.txt".to_string(),
		LocalNode {
			rel_path: "doc.txt".to_string(),
			kind: NodeKind::File,
			size: 4,
			mtime_millis: 0,
			mtime_nanos: 0,
			content_hash: Some(hash),
		},
	)]);
	let view = plan::build_remote_view(
		root,
		PairRoot::Directory,
		&[],
		&[],
		&[crate::cache::UndecodableItem {
			uuid,
			parent: root,
			stable_uuid: Some(StableUuid::new_for_test(uuid)),
		}],
		None,
	);
	let reconciled = plan::reconcile(
		SyncMode::TwoWay,
		&tree(&baseline),
		&local,
		&view.nodes.whole(),
		&plan::PassHolds::default(),
		plan::PassPaths::Whole,
	);
	assert_eq!(
		reconciled.actions,
		vec![SyncAction::DeleteLocal {
			rel_path: "doc.txt".to_string(),
			kind: NodeKind::File,
		}],
		"unblocked, the vanished item plans a local delete"
	);
	let healthy = guard::ScreenState {
		scan_complete: true,
		remote: guard::RemoteEvidence::Listed,
		first_sync: false,
		tracked: 1,
		restore_unfinished: false,
	};
	assert!(
		guard::test_support::screen(reconciled.actions.clone(), healthy, DeleteGuard::default())
			.held
			.is_empty(),
		"the guard alone lets that one delete through"
	);

	let rows = tree(&baseline);
	let (unknown, never_synced) =
		plan::unknown_remote_paths(&synced_for(&rows, &view.skipped), &view.skipped);
	assert_eq!(
		unknown,
		BTreeMap::from([("doc.txt".to_string(), UnsyncableReason::RemoteUndecodable)])
	);
	assert!(never_synced.is_empty(), "{never_synced:?}");
	assert!(
		drop_blocked(
			reconciled.actions,
			&unknown.keys().cloned().collect(),
			&BTreeSet::new(),
			&FoldedPaths::default(),
		)
		.is_empty(),
		"the unknown path plans nothing"
	);
}

/// What a pass plans and reports once both sides are read: folded and screened exactly as a
/// pass folds and screens them, with a guard that holds nothing back.
fn folded_pass(
	mode: SyncMode,
	baseline: HashMap<String, BaselineEntry>,
	local: Vec<LocalNode>,
	remote_view: RemoteView,
	failures: HashMap<String, PathFailure>,
) -> (Vec<SyncAction>, Vec<UnsyncablePath>) {
	run_prepared(prepared(mode, baseline, local, remote_view, failures))
}

/// Fold and screen `prep` as a pass does.
fn run_prepared(mut prep: Prepared) -> (Vec<SyncAction>, Vec<UnsyncablePath>) {
	prep.fold_dir_moves().unwrap();
	run_folded(prep)
}

/// Screen `prep`, whose directory moves are folded, as a pass does.
fn run_folded(mut prep: Prepared) -> (Vec<SyncAction>, Vec<UnsyncablePath>) {
	prep.release_changed_mismatches();
	let screened = screened_both(&mut prep);
	let mut actions = screened.decision.safe;
	actions.extend(screened.decision.held);
	(actions, prep.unsyncable())
}

/// What a pass makes of `prep`, whose two sides are whole maps, reconciled and screened as a list
/// in memory ([`reconcile_and_screen_resident`]) — and held to what a pass screens in its stage
/// from the same inputs: reconciled in memory, as a change-scoped pass reconciles, and window by
/// window over the same two sides staged, as a whole pass does. Each must come out with the same
/// actions, safe and held, in the same order, the same conflicts, hold, token and counts, and the
/// same folded plan, approved or not (see [`assert_screened_as`]). `prep` is left with its maps.
fn screened_both(prep: &mut Prepared) -> ResidentScreened {
	let resident = reconcile_and_screen_resident(prep, screen_state(prep));
	let (_dir, stage) = Stage::in_temp_dir();
	let in_memory = reconcile_and_screen(prep, screen_state(prep), || Ok(stage)).unwrap();
	assert_screened_as(in_memory, &resident, "reconciled in memory");
	let (_plan_dir, windowed) = screened_in_windows(prep);
	assert_screened_as(windowed, &resident, "reconciled window by window");
	resident
}

/// What a whole pass makes of `prep`, whose two sides are whole maps, with those sides staged. `prep`
/// is left with its maps.
fn screened_in_windows(prep: &mut Prepared) -> (tempfile::TempDir, Screened) {
	let (whole_local, whole_remote) = (
		copied(&prep.local_scan.nodes),
		copied(&prep.remote_view.nodes),
	);
	let (_stages, local, remote) = stage::staged_sides(
		copied(&whole_local).into_whole().into_values(),
		copied(&whole_remote).into_whole().into_values(),
		2,
	);
	prep.local_scan.nodes = local;
	prep.remote_view.nodes = remote;
	let (plan_dir, plan_stage) = Stage::in_temp_dir();
	let windowed = reconcile_and_screen(prep, screen_state(prep), || Ok(plan_stage)).unwrap();
	prep.local_scan.nodes = whole_local;
	prep.remote_view.nodes = whole_remote;
	(plan_dir, windowed)
}

/// Every action of `rows` a screened plan holds, in plan order.
fn read(screened: &Screened, rows: Rows) -> Vec<SyncAction> {
	screened
		.plan
		.as_ref()
		.map_or_else(Vec::new, |plan| plan.read(rows).unwrap())
}

/// What a plan screened in its stage folded into its directory deletions, by directory, sorted.
fn carried(screened: &Screened) -> Vec<(String, String)> {
	let mut carried = Vec::new();
	if let Some(plan) = &screened.plan {
		plan.each_carried(|dir, path| carried.push((dir.to_owned(), path.to_owned())))
			.unwrap();
	}
	carried.sort();
	carried
}

/// `staged`, a plan screened in its stage, is `resident`, the same plan screened as a list:
/// the same actions, safe and held, in the same order, the same conflicts, hold, token and counts
/// — and, folded as a pass folds it once the guard has let it through, the same plan to apply and
/// the same deletions carried. A held plan is folded as an approval releases it.
fn assert_screened_as(mut staged: Screened, resident: &ResidentScreened, how: &str) {
	assert_eq!(
		read(&staged, Rows::Safe),
		resident.decision.safe,
		"{how}: the actions safe to apply"
	);
	assert_eq!(
		read(&staged, Rows::Held),
		resident.decision.held,
		"{how}: the held ones"
	);
	assert_eq!(
		staged.reason, resident.decision.reason,
		"{how}: why they are held"
	);
	assert_eq!(
		staged.pass_token, resident.pass_token,
		"{how}: the held batch's token"
	);
	assert_eq!(staged.conflicts, resident.conflicts, "{how}: the conflicts");
	assert_eq!(
		staged.deferred_paths, resident.deferred_paths,
		"{how}: the deferred paths"
	);
	assert_eq!(
		staged.dropped, resident.dropped,
		"{how}: the dropped actions"
	);
	let released = if staged.reason.is_some() {
		staged.approve(Unread::Nothing).unwrap();
		assert_eq!(
			read(&staged, Rows::Safe),
			resident.all,
			"{how}: what an approval releases"
		);
		resident.all.clone()
	} else {
		resident.decision.safe.clone()
	};
	staged.fold_subsumed().unwrap();
	assert_eq!(
		(read(&staged, Rows::Safe), carried(&staged)),
		folded(released),
		"{how}: what the apply runs, and what its directory deletions carry"
	);
}

/// A random action a reconcile plans — any but a directory move, which only the fold plans —
/// over a namespace small enough that plans flip types, nest, conflict and share prefixes often.
fn random_planned(rng: &mut StdRng) -> SyncAction {
	let path = random_path(rng);
	let kind = if rng.random_bool(0.5) {
		NodeKind::Dir
	} else {
		NodeKind::File
	};
	let remote_uuid = Uuid::from_u128(rng.random_range(0..4));
	match rng.random_range(0..10) {
		0 => SyncAction::CreateLocalDir { rel_path: path },
		1 => SyncAction::DownloadFile {
			rel_path: path,
			remote_uuid,
		},
		2 => SyncAction::DeleteLocal {
			rel_path: path,
			kind,
		},
		3 => SyncAction::CreateRemoteDir { rel_path: path },
		4 => upload(&path),
		5 => SyncAction::TrashRemote {
			rel_path: path,
			kind,
			remote_uuid,
		},
		6 => SyncAction::Conflict { rel_path: path },
		7 => SyncAction::AdoptBaseline { rel_path: path },
		8 => SyncAction::MoveRemote {
			from_path: random_path(rng),
			to_path: path,
			kind: NodeKind::File,
			remote_uuid,
		},
		_ => SyncAction::MoveLocal {
			from_path: random_path(rng),
			to_path: path,
			kind: NodeKind::File,
		},
	}
}

fn random_path(rng: &mut StdRng) -> String {
	(0..rng.random_range(1..=3))
		.map(|_| ["a", "a-b", "b", "e"][rng.random_range(0..4)])
		.collect::<Vec<_>>()
		.join("/")
}

/// A random directory move, as the fold plans one.
fn random_dir_move(rng: &mut StdRng) -> SyncAction {
	let (from_path, to_path) = (random_path(rng), random_path(rng));
	if rng.random_bool(0.5) {
		SyncAction::MoveLocal {
			from_path,
			to_path,
			kind: NodeKind::Dir,
		}
	} else {
		SyncAction::MoveRemote {
			from_path,
			to_path,
			kind: NodeKind::Dir,
			remote_uuid: Uuid::from_u128(9),
		}
	}
}

/// A staged plan as the apply is handed it: each action in apply order, with its run and whether
/// the lock may be let go before it; and what each directory deletion carries, sorted.
fn apply_order(plan: StagedPlan) -> (Vec<(SyncAction, stage::Run, bool)>, Vec<String>) {
	let mut pager = plan.pager();
	let mut order = Vec::new();
	for run in [stage::Run::Before, stage::Run::Transfers, stage::Run::After] {
		while let Some(staged) = pager.next_in(run).unwrap() {
			order.push((staged.entry.action, staged.run, staged.releasable));
		}
	}
	let mut carried = Vec::new();
	for (action, _, _) in &order {
		if let Some(rows) = pager.carried(action) {
			rows.each(&mut |path| {
				carried.push(format!("{} carries {path}", action.rel_path()));
				Ok(())
			})
			.unwrap();
		}
	}
	carried.sort();
	(order, carried)
}

/// The screen a pass runs in its stage — the plan finished and ordered, led by the directory
/// moves and the creates above their destinations, the conflicts split out, the deletions counted
/// and held, the held batch's token streamed, an approval, the fold, and the plan staged for the
/// apply — is the one a pass ran over a list, step for step, over plans of every shape: the same
/// actions in the same order, the same token, and the same order the apply runs them in.
#[test]
fn the_staged_screen_is_the_resident_one_over_generated_plans() {
	for seed in 0..400u64 {
		let mut rng = StdRng::seed_from_u64(seed);
		let actions: Vec<SyncAction> = (0..rng.random_range(0..=40))
			.map(|_| random_planned(&mut rng))
			.collect();
		let dir_moves: Vec<SyncAction> = (0..rng.random_range(0..=3))
			.map(|_| random_dir_move(&mut rng))
			.collect();
		let mut trashed = HashSet::new();
		for action in &actions {
			if let SyncAction::TrashRemote { remote_uuid, .. } = action
				&& rng.random_bool(0.3)
			{
				trashed.insert(*remote_uuid);
			}
		}
		let holds = plan::PassHolds {
			trashed,
			held_remote: BTreeSet::new(),
			marked_exits: BTreeMap::new(),
		};
		// An incomplete scan holds every deletion; a complete one under no limit holds none.
		let state = guard::ScreenState {
			scan_complete: rng.random_bool(0.5),
			remote: guard::RemoteEvidence::Listed,
			first_sync: false,
			tracked: 100,
			restore_unfinished: false,
		};
		let guard = DeleteGuard::unlimited();
		let context = format!("seed {seed}: {dir_moves:?} then {actions:?}");

		// As a list, the way a pass screened its plan before it screened it in its stage.
		let finished = plan::finish_plan(actions.clone(), 0, &holds);
		let mut listed = dir_moves.clone();
		listed.extend(finished.actions);
		let (conflicts, executable): (Vec<_>, Vec<_>) = creates_before_dir_moves(listed)
			.into_iter()
			.partition(|action| matches!(action, SyncAction::Conflict { .. }));
		let decision = guard::test_support::screen(executable.clone(), state, guard);
		let token = decision
			.reason
			.as_ref()
			.map(|reason| deletion_batch_token(&decision.held, reason));

		// In the stage, from the plan as a whole pass's windows write it.
		let (_dir, stage) = Stage::in_temp_dir();
		let (mut screen, deferred) = stage::windows_of(stage, &actions)
			.screen(&holds, &dir_moves)
			.unwrap();
		assert_eq!(deferred, finished.deferred_paths, "{context}");
		screen.lead_creates().unwrap();
		let mut staged_conflicts = Vec::new();
		screen
			.take_conflicts(|path| {
				staged_conflicts.push(SyncAction::Conflict {
					rel_path: path.to_owned(),
				});
			})
			.unwrap();
		assert_eq!(staged_conflicts, conflicts, "{context}");
		assert_eq!(screen.read(Rows::All).unwrap(), executable, "{context}");
		let reason = guard::reason_for(screen.count(Rows::Deletes).unwrap(), state, guard);
		assert_eq!(reason, decision.reason, "{context}");
		if let Some(reason) = &reason {
			screen.hold().unwrap();
			let mut streamed = BatchToken::new(reason);
			screen
				.each_held_by_line(|action| streamed.line(action))
				.unwrap();
			assert_eq!(Some(streamed.finish()), token, "{context}");
		}
		assert_eq!(screen.read(Rows::Held).unwrap(), decision.held, "{context}");
		assert_eq!(screen.read(Rows::Safe).unwrap(), decision.safe, "{context}");

		// Approved, folded and staged for the apply.
		screen.release_held().unwrap();
		screen.fold_subsumed().unwrap();
		let mut released = executable;
		let subsumed = plan::test_support::fold_subsumed_deletes(&mut released);
		assert_eq!(screen.read(Rows::Safe).unwrap(), released, "{context}");
		let staged = screen.stage_plan(PassStart::bare).unwrap();
		let (_dir, stage) = Stage::in_temp_dir();
		let mut writer = stage::PlanWriter::new(stage).unwrap();
		let mut filed = HashSet::new();
		for action in &released {
			writer.push(&PlannedEntry::bare(action.clone())).unwrap();
			if first_dir_deletion(&mut filed, action) {
				writer.carry(action, subsumed.under(action)).unwrap();
			}
		}
		assert_eq!(
			apply_order(staged),
			apply_order(writer.finish().unwrap()),
			"{context}"
		);
	}
}

/// A held batch's token, hashed line by line as the stage reads the held actions out in sorted
/// order, is the token of the same lines sorted in memory: byte for byte, over paths whose bytes
/// sort otherwise than their characters seem to and the create half of a type flip.
#[test]
fn a_streamed_token_is_the_token_of_the_sorted_lines() {
	let mut actions: Vec<SyncAction> = ["Zeta", "zeta", "Äpfel", "a b", "a-b", "a/b", "é", "a"]
		.into_iter()
		.flat_map(|path| {
			[
				SyncAction::DeleteLocal {
					rel_path: path.to_owned(),
					kind: NodeKind::File,
				},
				SyncAction::TrashRemote {
					rel_path: format!("r/{path}"),
					kind: NodeKind::Dir,
					remote_uuid: Uuid::from_u128(1),
				},
			]
		})
		.collect();
	actions.push(SyncAction::CreateRemoteDir {
		rel_path: "r/a".to_owned(),
	});
	actions.push(upload("kept.txt"));
	let reason = GuardReason::ExceededThreshold {
		deletions: 16,
		limit: 10,
	};
	let held: Vec<SyncAction> = actions[..17].to_vec();
	let (_dir, stage) = Stage::in_temp_dir();
	let mut screen = Screen::new(stage, &[], &actions).unwrap();
	assert_eq!(
		screen.hold().unwrap(),
		17,
		"16 deletions and the create a flip pairs"
	);
	assert_eq!(screen.read(Rows::Held).unwrap(), held);
	let mut streamed = BatchToken::new(&reason);
	screen
		.each_held_by_line(|action| streamed.line(action))
		.unwrap();
	let streamed = streamed.finish();
	assert_eq!(streamed, deletion_batch_token(&held, &reason));
	assert_eq!(streamed.len(), 16);
}

/// A batch the guard held is not owed: the hold sends the next pass that runs to a whole read,
/// which reproduces it. Owing its paths as well would keep a pair whose only business is the
/// hold from ever being idle, and every wake would re-read both trees to hold it again.
#[test]
fn a_held_batch_is_not_carried_over() {
	let actions = [
		upload("up.txt"),
		SyncAction::TrashRemote {
			rel_path: "gone.txt".to_owned(),
			kind: NodeKind::File,
			remote_uuid: Uuid::from_u128(8),
		},
	];
	let (_dir, stage) = Stage::in_temp_dir();
	let mut plan = Screen::new(stage, &[], &actions).unwrap();
	assert_eq!(plan.hold().unwrap(), 1);
	let screened = Screened {
		conflicts: Vec::new(),
		plan: Some(plan),
		reason: Some(GuardReason::ExceededThreshold {
			deletions: 1,
			limit: 0,
		}),
		pass_token: None,
		deferred_paths: 0,
		dropped: 0,
		settled: Vec::new(),
	};
	assert_eq!(
		released_paths(&screened).unwrap(),
		BTreeSet::from(["up.txt".to_owned()]),
		"the upload is owed; the held trash is not"
	);
}

/// What the next pass owes is read out of the plan only until it is more than the changelists
/// keep, past which they keep nothing: a first sync's plan of the whole tree costs that many
/// paths, not one per item.
#[test]
fn the_released_paths_are_read_only_up_to_the_cap() {
	let actions: Vec<SyncAction> = (0..DIRTY_CAP * 3)
		.map(|n| upload(&format!("d{:02}/f{n:06}.txt", n % 100)))
		.collect();
	let (_dir, stage) = Stage::in_temp_dir();
	let screened = Screened {
		conflicts: Vec::new(),
		plan: Some(Screen::new(stage, &[], &actions).unwrap()),
		reason: None,
		pass_token: None,
		deferred_paths: 0,
		dropped: 0,
		settled: Vec::new(),
	};
	assert_eq!(released_paths(&screened).unwrap().len(), DIRTY_CAP + 1);
}

/// A local deletion of 100,000 synced files, which the guard holds for the volume, screened as a
/// whole pass screens it: what the pass holds while it plans, counts, holds and names the batch
/// is a page of the plan, not the plan, a copy of it, or a line per deletion for the token.
#[test]
fn a_held_mass_deletion_is_screened_holding_a_page_not_the_plan() {
	const FILES: u128 = 100_000;
	let hash = Blake3Hash::from([1; 32]);
	let files: Vec<(String, Uuid)> = (0..FILES)
		.map(|n| {
			(
				format!("d{:02}/f{n:06}.txt", n % 100),
				Uuid::from_u128(n + 1),
			)
		})
		.collect();
	let baseline = files
		.iter()
		.map(|(path, uuid)| (path.clone(), synced_file(path, *uuid, hash, 4)))
		.collect();
	let remote: Vec<RemoteNode> = files
		.iter()
		.map(|(path, uuid)| remote_file(path, *uuid, hash, 4))
		.collect();
	let mut prep = prepared(
		SyncMode::TwoWay,
		baseline,
		Vec::new(),
		view(Vec::new(), Vec::new(), &[]),
		HashMap::new(),
	);
	prep.record.delete_guard = DeleteGuard::default();
	let (_stages, local, remote) =
		stage::staged_sides(std::iter::empty(), remote, stage::WINDOW.get());
	prep.local_scan.nodes = local;
	prep.remote_view.nodes = remote;
	let (_dir, stage) = Stage::in_temp_dir();
	let (screened, peak) = alloc_meter::peak_bytes(|| {
		reconcile_and_screen(&prep, screen_state(&prep), || Ok(stage)).unwrap()
	});
	assert!(screened.pass_token.is_some(), "the batch is held");
	assert_eq!(
		screened.reason,
		Some(GuardReason::ExceededThreshold {
			deletions: 100_000,
			limit: 50_000,
		})
	);
	assert_eq!(screened.count(Rows::Held).unwrap(), 100_000);
	assert_eq!(screened.count(Rows::Safe).unwrap(), 0);
	// Screened as a list, the same pass held 29,075,796 bytes: the plan, the copy an approval
	// would release, the guard's partition and a line per deletion for the token.
	assert!(
		peak < 4 << 20,
		"screening {FILES} deletions held {peak} bytes at once"
	);
}

/// A pass's inputs before the fold, with a complete scan that found nothing it could not sync.
fn prepared(
	mode: SyncMode,
	baseline: HashMap<String, BaselineEntry>,
	local: Vec<LocalNode>,
	remote_view: RemoteView,
	failures: HashMap<String, PathFailure>,
) -> Prepared {
	let baseline = Baseline::from_rows(baseline.into_values());
	let (unknown_remote, never_synced_remote) = plan::unknown_remote_paths(
		&synced_for(&baseline, &remote_view.skipped),
		&remote_view.skipped,
	);
	Prepared {
		read: PassRead::Whole(Some(FullPassReason::SafetyNet)),
		remote_delta: Vec::new(),
		record: PairRecord {
			id: PAIR,
			local_root: String::new(),
			remote_root: Uuid::nil(),
			mode,
			delete_guard: DeleteGuard::unlimited(),
			paused: false,
			// A pair with rows has completed a pass, as every test written before the marker
			// existed assumed.
			first_pass_completed: !baseline.is_empty(),
		},
		tracked_at_start: baseline.len(),
		baseline,
		dir_moves: Vec::new(),
		local_scan: LocalScan {
			nodes: local
				.into_iter()
				.map(|node| (node.rel_path.clone(), node))
				.collect(),
			complete: true,
			gaps: ScanGaps::default(),
			errors: Vec::new(),
			invalid_names: BTreeMap::new(),
			aliased_dirs: BTreeMap::new(),
			outside_dirs: BTreeSet::new(),
			protected_links: BTreeSet::new(),
			ignored: BTreeMap::new(),
			ignored_default_untracked: 0,
			ignore_blocked: BTreeSet::new(),
			stale_downloads: Vec::new(),
			collisions: BTreeSet::new(),
		},
		holds: plan::PassHolds {
			trashed: HashSet::new(),
			held_remote: remote_view.held_paths.clone(),
			marked_exits: BTreeMap::new(),
		},
		remote_view,
		remote_converged: true,
		remote_emptied: false,
		failures,
		streaks: Vec::new(),
		released_mismatches: Vec::new(),
		edits_over_marks: Vec::new(),
		facts: PairFacts {
			unknown_remote,
			never_synced_remote,
			..PairFacts::default()
		},
		remote_blocked: BTreeSet::new(),
		remote_rule_errors: Vec::new(),
		last_ignored: BTreeSet::new(),
		rechecked: Rechecked::default(),
		known_links: BTreeSet::new(),
		confirmed: Confirmed::default(),
	}
}

/// Plan 3.6's self-check as the pass runs it — [`assembly_bounds`], held against the length of
/// the map that was assembled — for a test holding the observations and the map at once.
fn assembly_accounted(
	baseline: &Baseline,
	derived: &Derived,
	observed: &LocalObservations,
	held: &BTreeSet<String>,
) -> bool {
	assembly_bounds(baseline, observed, held).contains(&derived.local.of(baseline).len())
}

/// The assembly self-check of plan 3.6: a map that accounts for the rows it carried and the
/// nodes its observations found is accepted, and one that lost a path NO observation covered —
/// the bookkeeping error that reads downstream as a deletion — is refused, which sends the
/// pass to a whole read instead.
#[test]
fn the_assembly_check_catches_a_path_no_observation_dropped() {
	let hash = Blake3Hash::from([7u8; 32]);
	let baseline = Baseline::from_rows([
		dir_row("docs", Uuid::new_v4()),
		file_row("docs/a.txt", Uuid::new_v4(), hash),
		file_row("keep.txt", Uuid::new_v4(), hash),
	]);
	let file_node = |rel: &str| LocalNode {
		rel_path: rel.to_string(),
		kind: NodeKind::File,
		size: 4,
		mtime_millis: 1,
		mtime_nanos: 0,
		content_hash: Some(hash),
	};
	// One observation: a COMPLETE walk of `docs`, which found both of its rows again.
	let scan = LocalScan {
		nodes: [local_dir("docs"), file_node("docs/a.txt")]
			.into_iter()
			.map(|node| (node.rel_path.clone(), node))
			.collect(),
		complete: true,
		gaps: ScanGaps::default(),
		errors: Vec::new(),
		invalid_names: BTreeMap::new(),
		aliased_dirs: BTreeMap::new(),
		outside_dirs: BTreeSet::new(),
		protected_links: BTreeSet::new(),
		ignored: BTreeMap::new(),
		ignored_default_untracked: 0,
		ignore_blocked: BTreeSet::new(),
		stale_downloads: Vec::new(),
		collisions: BTreeSet::new(),
	};
	let observed = LocalObservations {
		observed: BTreeMap::from([("docs".to_string(), LocalObservation::Dir(Box::new(scan)))]),
		siblings: BTreeMap::new(),
		ignore_blocked: BTreeSet::new(),
		protected_links: BTreeSet::new(),
		complete: true,
		gaps: ScanGaps::default(),
		errors: Vec::new(),
	};
	let none = BTreeSet::new();
	let held = BTreeSet::from(["keep.txt".to_string()]);
	let assembled = |paths: &[&str]| Derived {
		local: paths
			.iter()
			.map(|rel| ((*rel).to_string(), file_node(rel)))
			.collect(),
		remote: Side::default(),
		dirty: BTreeSet::new(),
		decided: BTreeSet::new(),
		held: BTreeSet::new(),
	};

	assert!(
		assembly_accounted(
			&baseline,
			&assembled(&["docs", "docs/a.txt", "keep.txt"]),
			&observed,
			&none
		),
		"the walk replaced its own two rows and the third was carried: that is the whole tree"
	);
	assert!(
		!assembly_accounted(
			&baseline,
			&assembled(&["docs", "docs/a.txt"]),
			&observed,
			&none
		),
		"a row outside every observation went missing and the check passed it — that is the \
			 shape that reads as a deletion"
	);
	// The same map, with `keep.txt` HELD instead: a held row is in no map on purpose, and the
	// count of them is what tells the two apart. `keep.txt` gets no observation at all — the
	// shape a hidden path or a path with no reading takes — so nothing else accounts for it.
	assert!(
		assembly_accounted(
			&baseline,
			&assembled(&["docs", "docs/a.txt"]),
			&observed,
			&held
		),
		"a row this pass holds is in neither map by design"
	);
	assert!(
		!assembly_accounted(
			&baseline,
			&assembled(&["docs", "docs/a.txt", "keep.txt"]),
			&observed,
			&held
		),
		"a held row that is in the map anyway means the two do not describe the same tree"
	);
	assert!(
		!assembly_accounted(
			&baseline,
			&assembled(&["docs", "docs/a.txt", "keep.txt", "invented.txt"]),
			&observed,
			&none
		),
		"a path no row and no observation named appeared in the map"
	);
}

/// A hidden observation takes its rows out of the local map (`derive::merge_local`), so the
/// check has to expect them gone. Counting a `Hidden` as "replaces nothing" would send every
/// pass that re-observes a hidden path with rows still behind it to a whole read — and would
/// pass a map that kept them, which is the pair of maps that plans a delete there.
#[test]
fn the_assembly_check_expects_a_hidden_path_to_take_its_rows() {
	let hash = Blake3Hash::from([7u8; 32]);
	let baseline = Baseline::from_rows([
		dir_row("logs", Uuid::new_v4()),
		file_row("logs/a.txt", Uuid::new_v4(), hash),
		file_row("keep.txt", Uuid::new_v4(), hash),
	]);
	let observed = LocalObservations {
		observed: BTreeMap::from([(
			"logs".to_string(),
			LocalObservation::Hidden(IgnoreDecision {
				level: IgnoreLevel::User,
				pattern: "logs/".to_string(),
			}),
		)]),
		siblings: BTreeMap::new(),
		ignore_blocked: BTreeSet::new(),
		protected_links: BTreeSet::new(),
		complete: true,
		gaps: ScanGaps::default(),
		errors: Vec::new(),
	};
	let none = BTreeSet::new();
	let assembled = |paths: &[&str]| Derived {
		local: paths
			.iter()
			.map(|rel| ((*rel).to_string(), local_file(rel, hash)))
			.collect(),
		remote: Side::default(),
		dirty: BTreeSet::new(),
		decided: BTreeSet::new(),
		held: BTreeSet::new(),
	};

	assert!(
		assembly_accounted(&baseline, &assembled(&["keep.txt"]), &observed, &none),
		"the hidden root took its own row and the one under it"
	);
	assert!(
		!assembly_accounted(
			&baseline,
			&assembled(&["keep.txt", "logs/a.txt"]),
			&observed,
			&none
		),
		"a row under a hidden root that stayed in the map is a map the view no longer agrees \
			 with"
	);
}

/// A row this pass HOLDS under an observed path is not a row that observation replaced: it was
/// never in the map to be taken out of it. Counting it as both — held, and replaced — puts the
/// bound below the map the derivation legitimately assembled, and the pass falls back to a whole
/// read at every hidden root, dirty directory or absence with a half-written row under it.
#[test]
fn the_assembly_check_does_not_subtract_a_held_row_twice() {
	let hash = Blake3Hash::from([7u8; 32]);
	let baseline = Baseline::from_rows([
		dir_row("logs", Uuid::new_v4()),
		file_row("logs/a.txt", Uuid::new_v4(), hash),
		file_row("keep.txt", Uuid::new_v4(), hash),
	]);
	// `logs/a.txt` records one side only, so `derive::carried` refused it: it is in neither map,
	// it is held — and it sits under the root the observation below covers.
	let held = BTreeSet::from(["logs/a.txt".to_string()]);
	let observed = LocalObservations {
		observed: BTreeMap::from([(
			"logs".to_string(),
			LocalObservation::Hidden(IgnoreDecision {
				level: IgnoreLevel::User,
				pattern: "logs/".to_string(),
			}),
		)]),
		siblings: BTreeMap::new(),
		ignore_blocked: BTreeSet::new(),
		protected_links: BTreeSet::new(),
		complete: true,
		gaps: ScanGaps::default(),
		errors: Vec::new(),
	};
	let assembled = Derived {
		local: [("keep.txt".to_string(), local_file("keep.txt", hash))]
			.into_iter()
			.collect(),
		remote: Side::default(),
		dirty: BTreeSet::new(),
		decided: BTreeSet::new(),
		held: BTreeSet::new(),
	};

	assert!(
		assembly_accounted(&baseline, &assembled, &observed, &held),
		"the hidden root took the one row it had in the map, and the held row was never in one"
	);
}

/// The rows a complete walk replaces are the table's count under it less what it pruned and
/// less the held rows, and the subtractions have to land exactly once each: a root pruned
/// INSIDE another pruned root is in that root's count already, a held row under a pruned root
/// went with the root, and a held row outside every root is taken on its own. A sibling that
/// is a string prefix and no path prefix (`docs b`) is under none of them.
#[test]
fn the_assembly_check_subtracts_nested_pruned_roots_and_held_rows_once() {
	let hash = Blake3Hash::from([7u8; 32]);
	let file = |rel: &str| file_row(rel, Uuid::new_v4(), hash);
	let dir = |rel: &str| dir_row(rel, Uuid::new_v4());
	let baseline = Baseline::from_rows([
		dir("docs"),
		file("docs/a.txt"),
		file("docs/half.txt"),
		dir("docs/build"),
		file("docs/build/out.o"),
		dir("docs/build/cache"),
		file("docs/build/cache/c.bin"),
		file("docs/build/held.o"),
		dir("docs/link"),
		file("docs/link/l.txt"),
		file("docs b"),
		file("keep.txt"),
	]);
	// Rows that record one side only (`derive::carried`): in neither map, one of them under a
	// root the walk pruned.
	let held = BTreeSet::from(["docs/half.txt".to_string(), "docs/build/held.o".to_string()]);
	let ignored = |pattern: &str| IgnoreDecision {
		level: IgnoreLevel::User,
		pattern: pattern.to_string(),
	};
	let scan = LocalScan {
		nodes: [
			local_dir("docs"),
			local_file("docs/a.txt", hash),
			local_file("docs/new.txt", hash),
		]
		.into_iter()
		.map(|node| (node.rel_path.clone(), node))
		.collect(),
		complete: true,
		gaps: ScanGaps::default(),
		errors: Vec::new(),
		invalid_names: BTreeMap::new(),
		aliased_dirs: BTreeMap::from([("docs/link".to_string(), "elsewhere".to_string())]),
		outside_dirs: BTreeSet::new(),
		protected_links: BTreeSet::new(),
		ignored: BTreeMap::from([
			("docs/build".to_string(), ignored("build/")),
			("docs/build/cache".to_string(), ignored("cache/")),
		]),
		ignored_default_untracked: 0,
		ignore_blocked: BTreeSet::new(),
		stale_downloads: Vec::new(),
		collisions: BTreeSet::new(),
	};
	let observed = LocalObservations {
		observed: BTreeMap::from([("docs".to_string(), LocalObservation::Dir(Box::new(scan)))]),
		siblings: BTreeMap::new(),
		ignore_blocked: BTreeSet::new(),
		protected_links: BTreeSet::new(),
		complete: true,
		gaps: ScanGaps::default(),
		errors: Vec::new(),
	};

	// Twelve rows, two held: ten carried. The walk replaces `docs` and `docs/a.txt` — every
	// other row under it is pruned or held — and brings three nodes back. Subtracting the
	// nested root or the held row under `docs/build` a second time, or `docs/half.txt` not at
	// all, moves the one size the map may have.
	assert_eq!(assembly_bounds(&baseline, &observed, &held), 11..=11);
}

/// The check COUNTS the rows an observation replaces rather than reading them. After a
/// directory is renamed away those are every row it held, which `merge_local` walks right
/// after: reading them here as well was a second sweep of the subtree, for a number.
#[test]
fn the_assembly_check_counts_the_rows_it_replaces_without_reading_them() {
	const FILES: usize = 2_000;
	let hash = Blake3Hash::from([7u8; 32]);
	let baseline = Baseline::from_rows(
		std::iter::once(dir_row("logs", Uuid::new_v4()))
			.chain((0..FILES).map(|n| file_row(&format!("logs/{n:05}.txt"), Uuid::new_v4(), hash)))
			.chain([file_row("keep.txt", Uuid::new_v4(), hash)]),
	);
	// A hidden root takes its rows as an absence does, and unlike one it can be written here.
	let observed = LocalObservations {
		observed: BTreeMap::from([(
			"logs".to_string(),
			LocalObservation::Hidden(IgnoreDecision {
				level: IgnoreLevel::User,
				pattern: "logs/".to_string(),
			}),
		)]),
		siblings: BTreeMap::new(),
		ignore_blocked: BTreeSet::new(),
		protected_links: BTreeSet::new(),
		complete: true,
		gaps: ScanGaps::default(),
		errors: Vec::new(),
	};
	let before = baseline.reads_for_test();
	let bounds = assembly_bounds(&baseline, &observed, &BTreeSet::new());
	let after = baseline.reads_for_test();
	assert_eq!(
		bounds,
		1..=1,
		"everything but `keep.txt` went with the hidden root"
	);
	let (statements, rows) = (after.0 - before.0, after.1 - before.1);
	assert!(
		statements <= 2 && rows <= 2,
		"the check read {rows} row(s) in {statements} statement(s) to count the {FILES} \
			 file(s) under the hidden root"
	);
}

/// The decided set's own check. A key in either map that no baseline row put there came from a
/// producer, and a producer that did not record it leaves a key the narrowed reconcile never
/// visits — no action at it, and nothing downstream that can tell that from agreement.
#[test]
fn the_decided_check_catches_a_key_no_producer_recorded() {
	let hash = Blake3Hash::from([9u8; 32]);
	let baseline = Baseline::from_rows([file_row("docs/a.txt", Uuid::new_v4(), hash)]);
	// A local producer's key: the node the observation found, off the path its row records.
	let moved: Side<LocalNode> = Side::from(HashMap::from([(
		"docs/moved.txt".to_string(),
		local_file("docs/moved.txt", hash),
	)]));
	// And a remote one: a path the delta placed that no row names.
	let placed: Side<RemoteNode> = Side::from(HashMap::from([(
		"docs/new".to_string(),
		remote_dir("docs/new", Uuid::new_v4()),
	)]));
	let empty_local: Side<LocalNode> = Side::default();
	let empty_remote: Side<RemoteNode> = Side::default();

	assert_eq!(
		unaccounted_key(&baseline, &moved, &empty_remote, &BTreeSet::new()).as_deref(),
		Some("docs/moved.txt"),
		"a local key nothing recorded"
	);
	assert_eq!(
		unaccounted_key(&baseline, &empty_local, &placed, &BTreeSet::new()).as_deref(),
		Some("docs/new"),
		"and the same on the remote side"
	);
	assert_eq!(
		unaccounted_key(
			&baseline,
			&moved,
			&placed,
			&BTreeSet::from(["docs/moved.txt".to_string(), "docs/new".to_string()])
		),
		None,
		"a producer that records what it moved is what the check is written for"
	);
	assert_eq!(
		unaccounted_key(
			&baseline,
			&Side::from(HashMap::from([(
				"docs/a.txt".to_string(),
				local_file("docs/a.txt", hash)
			)])),
			&empty_remote,
			&BTreeSet::new()
		),
		None,
		"a carried row needs no record: `from_baseline` only ever inserts at a row's path"
	);

	// And the same asked of a CARRIED side, which is where this check now runs. Only the
	// overlay is walked: the rows such a side derives answer for themselves and are no
	// producer's doing, which is what makes the check cost the change and not the tree.
	let mut produced: Side<LocalNode> = Side::carried();
	produced.insert(
		"docs/moved.txt".to_string(),
		local_file("docs/moved.txt", hash),
	);
	assert_eq!(
		unaccounted_key(&baseline, &produced, &empty_remote, &BTreeSet::new()).as_deref(),
		Some("docs/moved.txt"),
		"the overlay is where every producer writes, so that is where an unrecorded key is"
	);
	let mut at_a_row: Side<LocalNode> = Side::carried();
	at_a_row.insert("docs/a.txt".to_string(), local_file("docs/a.txt", hash));
	assert_eq!(
		unaccounted_key(&baseline, &at_a_row, &empty_remote, &BTreeSet::new()),
		None,
		"a key at a row's own path is no invention, whichever side holds it"
	);
}

fn dir_row(rel: &str, uuid: Uuid) -> BaselineEntry {
	BaselineEntry {
		kind: NodeKind::Dir,
		remote_uuid: Some(uuid),
		..synced_shell(rel)
	}
}

/// A synced file in its steady state: both sides agreed on `hash`, lineage id = uuid.
fn file_row(rel: &str, uuid: Uuid, hash: Blake3Hash) -> BaselineEntry {
	BaselineEntry {
		remote_stable_uuid: Some(StableUuid::new_for_test(uuid)),
		agreed_hash: Some(hash),
		..synced_file(rel, uuid, hash, 4)
	}
}

fn remote_dir(rel: &str, uuid: Uuid) -> RemoteNode {
	RemoteNode {
		rel_path: rel.to_string(),
		kind: NodeKind::Dir,
		remote_uuid: uuid,
		stable_uuid: None,
		content_hash: None,
		size: 0,
		modified_millis: 0,
	}
}

fn local_dir(rel: &str) -> LocalNode {
	LocalNode {
		rel_path: rel.to_string(),
		kind: NodeKind::Dir,
		size: 0,
		mtime_millis: 0,
		mtime_nanos: 0,
		content_hash: None,
	}
}

fn local_file(rel: &str, hash: Blake3Hash) -> LocalNode {
	LocalNode {
		rel_path: rel.to_string(),
		kind: NodeKind::File,
		size: 4,
		mtime_millis: 0,
		mtime_nanos: 0,
		content_hash: Some(hash),
	}
}

fn view(nodes: Vec<RemoteNode>, skipped: Vec<plan::SkippedRemote>, held: &[&str]) -> RemoteView {
	RemoteView {
		nodes: nodes
			.into_iter()
			.map(|node| (node.rel_path.clone(), node))
			.collect(),
		collisions: BTreeSet::new(),
		held_paths: held.iter().map(|path| path.to_string()).collect(),
		skipped,
		ignored: BTreeMap::new(),
		ignored_default_untracked: 0,
	}
}

/// Whether `action` deletes `path`, directly or with a directory above it.
fn deletes(action: &SyncAction, path: &str) -> bool {
	action.is_delete() && (action.rel_path() == path || plan::is_under(path, action.rel_path()))
}

/// The uuids of a synced `docs/` holding `a.txt` and `x.bin`, and their contents.
struct Docs {
	dir: Uuid,
	a: Uuid,
	x: Uuid,
	a_hash: Blake3Hash,
	x_hash: Blake3Hash,
}

impl Docs {
	fn new() -> Self {
		Self {
			dir: Uuid::new_v4(),
			a: Uuid::new_v4(),
			x: Uuid::new_v4(),
			a_hash: Blake3Hash::from([1; 32]),
			x_hash: Blake3Hash::from([2; 32]),
		}
	}

	fn baseline(&self) -> HashMap<String, BaselineEntry> {
		HashMap::from([
			("docs".to_string(), dir_row("docs", self.dir)),
			(
				"docs/a.txt".to_string(),
				file_row("docs/a.txt", self.a, self.a_hash),
			),
			(
				"docs/x.bin".to_string(),
				file_row("docs/x.bin", self.x, self.x_hash),
			),
		])
	}

	fn local(&self, at: &str) -> Vec<LocalNode> {
		vec![
			local_dir(at),
			local_file(&format!("{at}/a.txt"), self.a_hash),
			local_file(&format!("{at}/x.bin"), self.x_hash),
		]
	}

	/// `x.bin` undecodable, so only the directory and `a.txt` are placed.
	fn remote_with_undecodable_x(&self, at: &str) -> RemoteView {
		view(
			vec![
				remote_dir(at, self.dir),
				remote_file(&format!("{at}/a.txt"), self.a, self.a_hash, 4),
			],
			vec![plan::SkippedRemote {
				remote_uuid: self.x,
				stable_uuid: Some(StableUuid::new_for_test(self.x)),
				rel_path: at.to_string(),
				path_is_dir: true,
				reason: UnsyncableReason::RemoteUndecodable,
			}],
			&[],
		)
	}
}

/// A synced directory the remote renamed, holding a child whose remote item stopped decoding, is
/// still one local rename: the block on the child follows it into the renamed directory, so the
/// child is neither quarantined as a remote deletion nor pushed back over the item, and it is
/// reported where it now is on both sides.
#[test]
fn a_remote_dir_rename_carries_the_block_on_an_undecodable_child() {
	for mode in [SyncMode::TwoWay, SyncMode::RemoteToLocal] {
		let docs = Docs::new();
		let (actions, unsyncable) = folded_pass(
			mode,
			docs.baseline(),
			docs.local("docs"),
			docs.remote_with_undecodable_x("documents"),
			HashMap::new(),
		);
		assert_eq!(
			actions,
			vec![SyncAction::MoveLocal {
				from_path: "docs".to_string(),
				to_path: "documents".to_string(),
				kind: NodeKind::Dir,
			}],
			"{mode:?}"
		);
		assert_eq!(
			unsyncable,
			vec![UnsyncablePath {
				rel_path: "documents/x.bin".to_string(),
				reason: UnsyncableReason::RemoteUndecodable,
			}],
			"{mode:?}"
		);
	}
}

/// A remote move into a directory the local side does not have yet is still one move: the pass
/// creates the new parent first, and the undecodable child moves with its directory.
#[test]
fn a_remote_dir_move_into_a_new_parent_creates_it_first() {
	for mode in [SyncMode::TwoWay, SyncMode::RemoteToLocal] {
		let docs = Docs::new();
		let mut remote = docs.remote_with_undecodable_x("fresh/documents");
		remote
			.nodes
			.insert("fresh".to_string(), remote_dir("fresh", Uuid::new_v4()));
		let (actions, unsyncable) = folded_pass(
			mode,
			docs.baseline(),
			docs.local("docs"),
			remote,
			HashMap::new(),
		);
		assert_eq!(
			actions,
			vec![
				SyncAction::CreateLocalDir {
					rel_path: "fresh".to_string(),
				},
				SyncAction::MoveLocal {
					from_path: "docs".to_string(),
					to_path: "fresh/documents".to_string(),
					kind: NodeKind::Dir,
				},
			],
			"{mode:?}"
		);
		assert_eq!(
			unsyncable,
			vec![UnsyncablePath {
				rel_path: "fresh/documents/x.bin".to_string(),
				reason: UnsyncableReason::RemoteUndecodable,
			}],
			"{mode:?}"
		);
	}
}

/// The push-side mirror: `mkdir fresh; mv docs fresh/documents` with an undecodable child is one
/// remote move after the create of its new parent, so the child's local copy is not uploaded as a
/// second, readable item.
#[test]
fn a_local_dir_move_into_a_new_parent_creates_it_first() {
	for mode in [SyncMode::TwoWay, SyncMode::LocalToRemote] {
		let docs = Docs::new();
		let mut local = docs.local("fresh/documents");
		local.push(local_dir("fresh"));
		let (actions, unsyncable) = folded_pass(
			mode,
			docs.baseline(),
			local,
			docs.remote_with_undecodable_x("docs"),
			HashMap::new(),
		);
		assert_eq!(
			actions,
			vec![
				SyncAction::CreateRemoteDir {
					rel_path: "fresh".to_string(),
				},
				SyncAction::MoveRemote {
					from_path: "docs".to_string(),
					to_path: "fresh/documents".to_string(),
					kind: NodeKind::Dir,
					remote_uuid: docs.dir,
				},
			],
			"{mode:?}"
		);
		assert_eq!(
			unsyncable,
			vec![UnsyncablePath {
				rel_path: "fresh/documents/x.bin".to_string(),
				reason: UnsyncableReason::RemoteUndecodable,
			}],
			"{mode:?}"
		);
	}
}

/// The same remote move where the fold cannot run (a new local directory already sits at the
/// destination): the per-path plan quarantines the old directory, and that must not take the
/// undecodable child's local copy with it.
#[test]
fn a_directory_delete_never_takes_a_blocked_child_with_it() {
	for mode in [SyncMode::TwoWay, SyncMode::RemoteToLocal] {
		let docs = Docs::new();
		let mut local = docs.local("docs");
		local.push(local_dir("documents"));
		let (actions, unsyncable) = folded_pass(
			mode,
			docs.baseline(),
			local,
			docs.remote_with_undecodable_x("documents"),
			HashMap::new(),
		);
		assert!(
			!actions.iter().any(|action| deletes(action, "docs/x.bin")),
			"{mode:?}: {actions:?}"
		);
		assert_eq!(
			unsyncable,
			vec![UnsyncablePath {
				rel_path: "docs/x.bin".to_string(),
				reason: UnsyncableReason::RemoteUndecodable,
			}],
			"{mode:?}"
		);
	}
}

/// A local rename of a directory holding a parked child is one remote move, and for the pass that
/// makes it the child stays parked and reported at its new path. The streak itself stays at the
/// old path in the store, so from the next pass the child is planned again, as after any rename.
#[test]
fn a_local_dir_rename_carries_the_park_on_a_failing_child() {
	let docs = Docs::new();
	let remote = view(
		vec![
			remote_dir("docs", docs.dir),
			remote_file("docs/a.txt", docs.a, docs.a_hash, 4),
			// A later version of x.bin, the download that keeps failing.
			RemoteNode {
				stable_uuid: Some(StableUuid::new_for_test(docs.x)),
				..remote_file("docs/x.bin", Uuid::new_v4(), Blake3Hash::from([3; 32]), 4)
			},
		],
		Vec::new(),
		&[],
	);
	let now = Utc::now().timestamp_millis();
	let (actions, unsyncable) = folded_pass(
		SyncMode::TwoWay,
		docs.baseline(),
		docs.local("documents"),
		remote,
		HashMap::from([("docs/x.bin".to_string(), failure(MAX_PATH_FAILURES, now))]),
	);
	assert_eq!(
		actions,
		vec![SyncAction::MoveRemote {
			from_path: "docs".to_string(),
			to_path: "documents".to_string(),
			kind: NodeKind::Dir,
			remote_uuid: docs.dir,
		}]
	);
	assert_eq!(
		unsyncable,
		vec![UnsyncablePath {
			rel_path: "documents/x.bin".to_string(),
			reason: UnsyncableReason::RepeatedFailure {
				attempts: MAX_PATH_FAILURES,
				last_error: "boom".to_string(),
				cause: SyncProblemCause::ServerError,
				retries_at_ms: an_hour_after(now),
			},
		}]
	);

	// The next pass: the move committed the rows at the new path, but the stored streak is still
	// keyed at the old one, so the child is planned again instead of being reported as parked. That
	// stale streak is still reported at the old path until `retry_path` clears it.
	let baseline = docs
		.baseline()
		.into_values()
		.map(|mut row| {
			row.rel_path = row.rel_path.replacen("docs", "documents", 1);
			(row.rel_path.clone(), row)
		})
		.collect();
	let remote = view(
		vec![
			remote_dir("documents", docs.dir),
			remote_file("documents/a.txt", docs.a, docs.a_hash, 4),
			RemoteNode {
				stable_uuid: Some(StableUuid::new_for_test(docs.x)),
				..remote_file(
					"documents/x.bin",
					Uuid::new_v4(),
					Blake3Hash::from([3; 32]),
					4,
				)
			},
		],
		Vec::new(),
		&[],
	);
	let (actions, unsyncable) = folded_pass(
		SyncMode::TwoWay,
		baseline,
		docs.local("documents"),
		remote,
		HashMap::from([("docs/x.bin".to_string(), failure(MAX_PATH_FAILURES, now))]),
	);
	assert!(
		actions
			.iter()
			.any(|action| action.rel_path() == "documents/x.bin"),
		"{actions:?}"
	);
	assert_eq!(
		unsyncable,
		vec![UnsyncablePath {
			rel_path: "docs/x.bin".to_string(),
			reason: UnsyncableReason::RepeatedFailure {
				attempts: MAX_PATH_FAILURES,
				last_error: "boom".to_string(),
				cause: SyncProblemCause::ServerError,
				retries_at_ms: an_hour_after(now),
			},
		}],
		"the streak stays reported where the store keeps it"
	);
}

/// A remote rename of `docs/` to `new/` with `b/` moved into it, while a child of `docs/` stopped
/// decoding, folds into both moves in order, so the child follows its directory instead of
/// holding back a deletion of `docs/` the user never made. The same holds for the local mirror.
#[test]
fn a_dir_moved_into_another_moved_dir_carries_an_undecodable_child() {
	let b = Uuid::new_v4();
	let b_file = Uuid::new_v4();
	let b_hash = Blake3Hash::from([7; 32]);
	let b_rows = |at: &str| {
		[
			(at.to_string(), dir_row(at, b)),
			(
				format!("{at}/1.txt"),
				file_row(&format!("{at}/1.txt"), b_file, b_hash),
			),
		]
	};
	let expected_unsyncable = vec![UnsyncablePath {
		rel_path: "new/x.bin".to_string(),
		reason: UnsyncableReason::RemoteUndecodable,
	}];

	for mode in [SyncMode::TwoWay, SyncMode::RemoteToLocal] {
		let docs = Docs::new();
		let mut baseline = docs.baseline();
		baseline.extend(b_rows("b"));
		let mut local = docs.local("docs");
		local.extend([local_dir("b"), local_file("b/1.txt", b_hash)]);
		let mut remote = docs.remote_with_undecodable_x("new");
		remote.nodes.extend([
			("new/b".to_string(), remote_dir("new/b", b)),
			(
				"new/b/1.txt".to_string(),
				remote_file("new/b/1.txt", b_file, b_hash, 4),
			),
		]);
		let (actions, unsyncable) = folded_pass(mode, baseline, local, remote, HashMap::new());
		assert_eq!(
			actions,
			vec![
				SyncAction::MoveLocal {
					from_path: "docs".to_string(),
					to_path: "new".to_string(),
					kind: NodeKind::Dir,
				},
				SyncAction::MoveLocal {
					from_path: "b".to_string(),
					to_path: "new/b".to_string(),
					kind: NodeKind::Dir,
				},
			],
			"pull, {mode:?}"
		);
		assert_eq!(unsyncable, expected_unsyncable, "pull, {mode:?}");
	}

	for mode in [SyncMode::TwoWay, SyncMode::LocalToRemote] {
		let docs = Docs::new();
		let mut baseline = docs.baseline();
		baseline.extend(b_rows("b"));
		let mut local = docs.local("new");
		local.extend([local_dir("new/b"), local_file("new/b/1.txt", b_hash)]);
		let mut remote = docs.remote_with_undecodable_x("docs");
		remote.nodes.extend([
			("b".to_string(), remote_dir("b", b)),
			(
				"b/1.txt".to_string(),
				remote_file("b/1.txt", b_file, b_hash, 4),
			),
		]);
		let (actions, unsyncable) = folded_pass(mode, baseline, local, remote, HashMap::new());
		assert_eq!(
			actions,
			vec![
				SyncAction::MoveRemote {
					from_path: "docs".to_string(),
					to_path: "new".to_string(),
					kind: NodeKind::Dir,
					remote_uuid: docs.dir,
				},
				SyncAction::MoveRemote {
					from_path: "b".to_string(),
					to_path: "new/b".to_string(),
					kind: NodeKind::Dir,
					remote_uuid: b,
				},
			],
			"push, {mode:?}"
		);
		assert_eq!(unsyncable, expected_unsyncable, "push, {mode:?}");
	}
}

/// A directory renamed only by case while the cache lists a child of it twice is not renamed
/// this pass, as a move to another path is not, and the directory at the old spelling is not
/// trashed with the held child in it.
#[test]
fn a_case_only_dir_rename_waits_out_a_held_child() {
	let docs = Docs::new();
	let mut baseline = docs.baseline();
	baseline.remove("docs/x.bin");
	let baseline = baseline
		.into_values()
		.map(|mut row| {
			row.rel_path = row.rel_path.replacen("docs", "Docs", 1);
			(row.rel_path.clone(), row)
		})
		.collect();
	let (actions, _) = folded_pass(
		SyncMode::TwoWay,
		baseline,
		vec![local_dir("docs"), local_file("docs/a.txt", docs.a_hash)],
		view(
			vec![
				remote_dir("Docs", docs.dir),
				remote_file("Docs/a.txt", docs.a, docs.a_hash, 4),
			],
			Vec::new(),
			&["Docs/a.txt"],
		),
		HashMap::new(),
	);
	assert!(
		!actions.iter().any(|action| matches!(
			action,
			SyncAction::MoveRemote {
				kind: NodeKind::Dir,
				..
			} | SyncAction::MoveLocal {
				kind: NodeKind::Dir,
				..
			}
		)),
		"{actions:?}"
	);
	assert!(
		!actions.iter().any(|action| deletes(action, "Docs/a.txt")),
		"{actions:?}"
	);
}

/// Only a LOCAL deletion waits for a child whose remote item is out of reach, because only there
/// is the local copy the one readable copy left. A local `rm -r` still trashes the remote
/// directory (recoverably) around an undecodable child, and a remote deletion around a rejected
/// local name still quarantines the local directory (recoverably) as before.
#[test]
fn only_a_local_deletion_waits_for_an_unreachable_child() {
	let docs = Docs::new();
	let (actions, _) = folded_pass(
		SyncMode::TwoWay,
		docs.baseline(),
		Vec::new(),
		docs.remote_with_undecodable_x("docs"),
		HashMap::new(),
	);
	assert!(
		actions.iter().any(|action| matches!(
			action,
			SyncAction::TrashRemote { rel_path, .. } if rel_path == "docs"
		)),
		"{actions:?}"
	);

	let mut baseline = docs.baseline();
	baseline.remove("docs/x.bin");
	let mut prep = prepared(
		SyncMode::TwoWay,
		baseline,
		vec![local_dir("docs"), local_file("docs/a.txt", docs.a_hash)],
		view(Vec::new(), Vec::new(), &[]),
		HashMap::new(),
	);
	prep.local_scan
		.invalid_names
		.insert("docs/CON".to_string(), "reserved".to_string());
	let (actions, _) = run_prepared(prep);
	assert!(
		actions.iter().any(|action| matches!(
			action,
			SyncAction::DeleteLocal { rel_path, .. } if rel_path == "docs"
		)),
		"{actions:?}"
	);
}

/// The remote replaced a synced directory with a file while an undecodable child of it is still
/// on the server. Withholding the local deletion alone would let the download's own stash take the
/// directory, child and all, so the download waits with it.
#[test]
fn a_type_flip_waits_with_the_deletion_it_replaces() {
	let docs = Docs::new();
	let remote = view(
		vec![remote_file(
			"docs",
			Uuid::new_v4(),
			Blake3Hash::from([9; 32]),
			4,
		)],
		vec![plan::SkippedRemote {
			remote_uuid: docs.x,
			stable_uuid: Some(StableUuid::new_for_test(docs.x)),
			rel_path: "elsewhere".to_string(),
			path_is_dir: false,
			reason: UnsyncableReason::RemoteBrokenParent,
		}],
		&[],
	);
	let (actions, _) = folded_pass(
		SyncMode::TwoWay,
		docs.baseline(),
		docs.local("docs"),
		remote,
		HashMap::new(),
	);
	assert!(
		!actions.iter().any(|action| action.rel_path() == "docs"),
		"{actions:?}"
	);
}

/// A park on the renamed directory itself is cleared by the rename, as any rename clears one: it
/// does not follow the directory and hold back the move that carries it.
#[test]
fn a_park_on_a_renamed_directory_does_not_hold_back_its_move() {
	let docs = Docs::new();
	let remote = view(
		vec![
			remote_dir("documents", docs.dir),
			remote_file("documents/a.txt", docs.a, docs.a_hash, 4),
			remote_file("documents/x.bin", docs.x, docs.x_hash, 4),
		],
		Vec::new(),
		&[],
	);
	let now = Utc::now().timestamp_millis();
	let (actions, unsyncable) = folded_pass(
		SyncMode::TwoWay,
		docs.baseline(),
		docs.local("docs"),
		remote,
		HashMap::from([("docs".to_string(), failure(MAX_PATH_FAILURES, now))]),
	);
	assert_eq!(
		actions,
		vec![SyncAction::MoveLocal {
			from_path: "docs".to_string(),
			to_path: "documents".to_string(),
			kind: NodeKind::Dir,
		}]
	);
	assert!(unsyncable.is_empty(), "{unsyncable:?}");
}

/// A remote rename folded into a local move carries what the local scan could not sync under the
/// directory — a rejected name, a symlink alias and its target — to the new path.
#[test]
fn a_local_move_carries_rejected_names_and_aliases() {
	let docs = Docs::new();
	let sub = Uuid::new_v4();
	let mut baseline = docs.baseline();
	baseline.insert("docs/sub".to_string(), dir_row("docs/sub", sub));
	let mut local = docs.local("docs");
	local.push(local_dir("docs/sub"));
	let remote = view(
		vec![
			remote_dir("documents", docs.dir),
			remote_dir("documents/sub", sub),
			remote_file("documents/a.txt", docs.a, docs.a_hash, 4),
			remote_file("documents/x.bin", docs.x, docs.x_hash, 4),
		],
		Vec::new(),
		&[],
	);
	let mut prep = prepared(SyncMode::TwoWay, baseline, local, remote, HashMap::new());
	prep.facts
		.invalid_names
		.insert("docs/CON".to_string(), "reserved".to_string());
	prep.facts
		.aliased_dirs
		.insert("docs/link".to_string(), "docs/sub".to_string());
	prep.facts.outside_dirs.insert("docs/out".to_string());
	prep.facts.outside_dirs.insert("elsewhere".to_string());
	// What `run_prepared` does, with the facts looked at once the move is folded.
	prep.fold_dir_moves().unwrap();
	assert_eq!(
		prep.facts.outside_dirs,
		BTreeSet::from(["documents/out".to_string(), "elsewhere".to_string()]),
		"the links outside the root a pass walked follow the move as its aliases do"
	);
	let (actions, unsyncable) = run_folded(prep);
	assert_eq!(
		actions,
		vec![SyncAction::MoveLocal {
			from_path: "docs".to_string(),
			to_path: "documents".to_string(),
			kind: NodeKind::Dir,
		}]
	);
	assert_eq!(
		unsyncable,
		vec![
			UnsyncablePath {
				rel_path: "documents/CON".to_string(),
				reason: UnsyncableReason::InvalidName {
					detail: "reserved".to_string(),
				},
			},
			UnsyncablePath {
				rel_path: "documents/link".to_string(),
				reason: UnsyncableReason::LocalAlias {
					target: "documents/sub".to_string(),
				},
			},
		]
	);
}

/// A pass over a synced `docs` holding the protected link `docs/My Music`, where the remote holds a
/// directory of that name no row records.
fn over_a_protected_link(mode: SyncMode, protected: bool) -> Prepared {
	let docs = Uuid::from_u128(1);
	let mut prep = prepared(
		mode,
		HashMap::from([("docs".to_string(), dir_row("docs", docs))]),
		vec![local_dir("docs")],
		view(
			vec![
				remote_dir("docs", docs),
				remote_dir("docs/My Music", Uuid::from_u128(2)),
				remote_file("docs/My Music/a.mp3", Uuid::from_u128(3), hash(1), 4),
			],
			Vec::new(),
			&[],
		),
		HashMap::new(),
	);
	if protected {
		prep.facts
			.protected_links
			.insert("docs/My Music".to_string());
	}
	prep
}

/// Nothing is downloaded through a protected link, and a mirror does not trash the remote directory
/// of its name. Nor is either reported: there is nothing to put right.
#[test]
fn nothing_is_planned_at_or_under_a_protected_link() {
	for mode in [
		SyncMode::TwoWay,
		SyncMode::LocalToRemote,
		SyncMode::RemoteToLocal,
		SyncMode::RemoteBackup,
	] {
		let (unprotected, _) = run_prepared(over_a_protected_link(mode, false));
		assert!(
			unprotected
				.iter()
				.any(|action| action.rel_path() == "docs/My Music"),
			"{mode:?}: {unprotected:?}"
		);
	}
	for mode in [
		SyncMode::TwoWay,
		SyncMode::LocalToRemote,
		SyncMode::LocalBackup,
		SyncMode::RemoteToLocal,
		SyncMode::RemoteBackup,
	] {
		let (actions, unsyncable) = run_prepared(over_a_protected_link(mode, true));
		assert_eq!(actions, [], "{mode:?}");
		assert_eq!(unsyncable, [], "{mode:?}");
	}
}

/// A remote directory spelled otherwise than a protected link is the link's all the same, to the
/// file system and to the server.
#[test]
fn a_protected_link_blocks_every_spelling_of_its_name() {
	for mode in [
		SyncMode::TwoWay,
		SyncMode::LocalToRemote,
		SyncMode::RemoteToLocal,
		SyncMode::RemoteBackup,
	] {
		let mut prep = over_a_protected_link(mode, false);
		prep.facts
			.protected_links
			.insert("docs/my music".to_string());
		let screened = screened_both(&mut prep);
		assert_eq!(screened.decision.safe, [], "{mode:?}");
		assert_eq!(screened.decision.held, [], "{mode:?}");
	}
}

/// What a protected link keeps a pass from doing is planned again by every whole read, so it asks
/// for none.
#[test]
fn what_a_protected_link_blocks_does_not_make_the_next_pass_whole() {
	for mode in [SyncMode::TwoWay, SyncMode::LocalToRemote] {
		let dropped = |protected: bool| {
			let mut prep = over_a_protected_link(mode, protected);
			if !protected {
				// Blocked alike, for another reason.
				prep.facts
					.aliased_dirs
					.insert("docs/My Music".to_string(), "music".to_string());
			}
			screened_both(&mut prep).dropped
		};
		assert_eq!(dropped(false), 2, "{mode:?}");
		assert_eq!(dropped(true), 0, "{mode:?}");
	}
}

/// A switch that adopts what the destination holds adopts what is at and under a protected link as
/// it does anything else (adoption reads no facts), as rows that do not count as synced through the
/// link (`ProtectedLinks::synced_through`), so the link stays one, and that spare it once the link
/// is gone.
#[test]
fn what_is_adopted_at_a_protected_link_stays_once_the_link_is_gone() {
	let before = over_a_protected_link(SyncMode::LocalBackup, true);
	let rows = plan::adopt_destination_rows(
		SyncMode::LocalToRemote,
		&before.baseline,
		&before.local_scan.nodes.of(&before.baseline),
		&before.remote_view.nodes.of(&before.baseline),
	);
	let adopted = |path: &str| {
		rows.iter()
			.find(|row| row.rel_path == path)
			.map(|row| row.state)
	};
	assert_eq!(
		adopted("docs/My Music"),
		Some(BaselineState::Adopted),
		"{rows:?}"
	);
	assert_eq!(
		adopted("docs/My Music/a.mp3"),
		Some(BaselineState::Adopted),
		"{rows:?}"
	);
	let mut after = over_a_protected_link(SyncMode::LocalToRemote, false);
	after.baseline = Baseline::from_rows(after.baseline.iter().chain(rows).collect::<Vec<_>>());
	let (actions, _) = run_prepared(after);
	assert_eq!(actions, []);
}

/// A pass over a pair that synced `docs` with a link in it, `docs/My Music`, which then stopped
/// being readable and was renamed, or lies in a directory that was, to be found at `link`.
fn over_a_renamed_link(mode: SyncMode, docs_at: &str, link: &str) -> Prepared {
	let uuid = Uuid::from_u128;
	let keep = format!("{docs_at}/keep.txt");
	let mut prep = prepared(
		mode,
		HashMap::from([
			("docs".to_string(), dir_row("docs", uuid(1))),
			(
				"docs/keep.txt".to_string(),
				file_row("docs/keep.txt", uuid(2), hash(2)),
			),
			(
				"docs/My Music".to_string(),
				dir_row("docs/My Music", uuid(3)),
			),
			(
				"docs/My Music/a.mp3".to_string(),
				file_row("docs/My Music/a.mp3", uuid(4), hash(4)),
			),
		]),
		vec![local_dir(docs_at), local_file(&keep, hash(2))],
		view(
			vec![
				remote_dir("docs", uuid(1)),
				remote_file("docs/keep.txt", uuid(2), hash(2), 4),
				remote_dir("docs/My Music", uuid(3)),
				remote_file("docs/My Music/a.mp3", uuid(4), hash(4), 4),
			],
			Vec::new(),
			&[],
		),
		HashMap::new(),
	);
	prep.facts.protected_links.insert(link.to_string());
	prep
}

/// What was synced through a link that stopped being readable is not trashed unasked for a rename of
/// the link, or of the directory it lies in. Once a clean pass has met the link where it is, the
/// directories deleted beside it are.
#[test]
fn a_protected_link_no_pass_met_yet_holds_the_directories_that_are_gone() {
	for mode in [SyncMode::TwoWay, SyncMode::LocalToRemote] {
		for (docs_at, link) in [
			("docs2", "docs2/My Music"),
			("docs", "docs/Old Music"),
			("docs", "elsewhere"),
		] {
			let screened = |known: bool| {
				let mut prep = over_a_renamed_link(mode, docs_at, link);
				if known {
					prep.known_links.insert(link.to_string());
				}
				prep.fold_dir_moves().unwrap();
				screened_both(&mut prep).decision
			};
			let trashed = |actions: &[SyncAction]| {
				actions
					.iter()
					.any(|action| deletes(action, "docs/My Music/a.mp3"))
			};
			let new = screened(false);
			assert!(
				matches!(new.reason, Some(GuardReason::FirstSyncWithDeletions { .. })),
				"{mode:?} {link}: {:?}",
				new.reason
			);
			assert!(trashed(&new.held) && !trashed(&new.safe), "{mode:?} {link}");
			let known = screened(true);
			assert_eq!(known.reason, None, "{mode:?} {link}");
			assert!(trashed(&known.safe), "{mode:?} {link}");
		}
	}
}

/// The files of a directory that is gone are held as the directory is, when its own trash waits for
/// the ignored content in it.
#[test]
fn a_protected_link_no_pass_met_yet_holds_the_files_of_a_withheld_directory() {
	for mode in [SyncMode::TwoWay, SyncMode::LocalToRemote] {
		let mut prep = over_a_renamed_link(mode, "docs", "docs/Old Music");
		prep.facts.ignored_remote.insert(
			"docs/My Music/x.tmp".to_string(),
			hidden_by(IgnoreLevel::User, "*.tmp"),
		);
		let screened = screened_both(&mut prep).decision;
		let trashed = |actions: &[SyncAction], path: &str| {
			actions
				.iter()
				.any(|action| action.is_delete() && action.rel_path() == path)
		};
		assert!(!trashed(&screened.safe, "docs/My Music"), "{mode:?}");
		assert!(!trashed(&screened.held, "docs/My Music"), "{mode:?}");
		assert!(!trashed(&screened.safe, "docs/My Music/a.mp3"), "{mode:?}");
		assert!(trashed(&screened.held, "docs/My Music/a.mp3"), "{mode:?}");
	}
}

/// A file deleted from a directory that is still there is not held for a protected link no pass met
/// yet.
#[test]
fn a_protected_link_no_pass_met_yet_does_not_hold_a_file_deleted_beside_it() {
	let mut prep = over_a_protected_link(SyncMode::TwoWay, true);
	prep.baseline = Baseline::from_rows(
		prep.baseline
			.iter()
			.chain([file_row("docs/gone.txt", Uuid::from_u128(90), hash(9))])
			.collect::<Vec<_>>(),
	);
	let whole = copied(&prep.remote_view.nodes).into_whole();
	prep.remote_view.nodes = view(
		whole
			.into_values()
			.chain([remote_file(
				"docs/gone.txt",
				Uuid::from_u128(90),
				hash(9),
				4,
			)])
			.collect(),
		Vec::new(),
		&[],
	)
	.nodes;
	assert!(prep.meets_new_link());
	let screened = screened_both(&mut prep).decision;
	assert_eq!(screened.reason, None);
	assert!(
		screened
			.safe
			.iter()
			.any(|action| deletes(action, "docs/gone.txt"))
	);
}

/// A pass records the protected links it met only if it completed cleanly, holding nothing.
#[tokio::test]
async fn a_clean_pass_records_the_protected_links_it_met() {
	let dir = tempfile::tempdir().unwrap();
	let (engine, pair, _cache) = offline_pair(dir.path(), SyncMode::TwoWay, &[]).await;
	let prep = over_a_renamed_link(SyncMode::TwoWay, "docs", "docs/Old Music");
	let state = screen_state(&prep);
	let recorded = async || {
		locked(&engine.pair_store(pair).await.unwrap())
			.protected_links(pair)
			.unwrap()
	};

	let mut held = SyncReport {
		guard: Some(GuardReason::FirstSyncWithDeletions { deletions: 2 }),
		..SyncReport::default()
	};
	engine
		.note_protected_links(pair, &prep, &state, &mut held)
		.await;
	assert_eq!(recorded().await, BTreeSet::new());

	let mut clean = SyncReport::default();
	engine
		.note_protected_links(pair, &prep, &state, &mut clean)
		.await;
	assert!(clean.failures.is_empty(), "{:?}", clean.failures);
	assert_eq!(
		recorded().await,
		BTreeSet::from(["docs/Old Music".to_string()])
	);
	assert_eq!(
		engine.pass_inputs(pair).await.unwrap().known_links,
		BTreeSet::from(["docs/Old Music".to_string()])
	);
}

/// A remote rename folded into a local move takes the protected links under the directory along.
#[test]
fn a_local_move_carries_protected_links() {
	let docs = Docs::new();
	let remote = view(
		vec![
			remote_dir("documents", docs.dir),
			remote_file("documents/a.txt", docs.a, docs.a_hash, 4),
			remote_file("documents/x.bin", docs.x, docs.x_hash, 4),
			remote_dir("documents/My Music", Uuid::from_u128(9)),
		],
		Vec::new(),
		&[],
	);
	let mut prep = prepared(
		SyncMode::TwoWay,
		docs.baseline(),
		docs.local("docs"),
		remote,
		HashMap::new(),
	);
	prep.facts.protected_links = BTreeSet::from(["docs/My Music".to_string(), "other".to_string()]);

	prep.fold_dir_moves().unwrap();
	assert_eq!(
		prep.facts.protected_links,
		BTreeSet::from(["documents/My Music".to_string(), "other".to_string()])
	);
	let (actions, _) = run_folded(prep);
	assert_eq!(
		actions,
		vec![SyncAction::MoveLocal {
			from_path: "docs".to_string(),
			to_path: "documents".to_string(),
			kind: NodeKind::Dir,
		}]
	);
}

/// A protected link no longer holds the deletions made elsewhere in the pair, as the same link
/// does unmarked.
#[cfg(unix)]
#[test]
fn a_deletion_beside_a_protected_link_is_propagated() {
	let denied = DeniedLink::unlistable();
	let docs = Uuid::from_u128(1);
	let keep = Uuid::from_u128(2);
	let gone = Uuid::from_u128(3);
	let kept_hash: Blake3Hash = blake3::hash(b"keep").into();
	let screened = |link_marks| {
		let rows = HashMap::from([
			("docs".to_string(), dir_row("docs", docs)),
			(
				"docs/keep.txt".to_string(),
				file_row("docs/keep.txt", keep, kept_hash),
			),
			("gone.txt".to_string(), file_row("gone.txt", gone, hash(1))),
		]);
		let (scan, _) = scan::scan_local_marking(
			ScanRoot {
				path: &denied.root,
				pair_root: PairRoot::Directory,
			},
			&tree(&rows),
			IgnoreRules::default(),
			RuleFiles::Read,
			link_marks,
		);
		let mut prep = prepared(
			SyncMode::TwoWay,
			rows,
			Vec::new(),
			view(
				vec![
					remote_dir("docs", docs),
					remote_file("docs/keep.txt", keep, kept_hash, 4),
					remote_file("gone.txt", gone, hash(1), 4),
					remote_dir(LINK, Uuid::from_u128(4)),
				],
				Vec::new(),
				&[],
			),
			HashMap::new(),
		);
		prep.facts.merge_local_scan("", &scan);
		prep.local_scan = scan;
		let decision = screened_both(&mut prep).decision;
		let gone_in =
			|actions: &[SyncAction]| actions.iter().any(|action| deletes(action, "gone.txt"));
		(gone_in(&decision.safe), gone_in(&decision.held))
	};
	assert_eq!(screened(scan::marked_protected), (false, true), "held");
	assert_eq!(screened(every_link), (true, false), "released");
}

/// A local name the SDK's validator refuses, at a path the remote already holds under that very
/// name (a legacy client wrote it, and this file system held it), is no reason to freeze the path:
/// a remote edit is pulled, and nothing is reported.
#[test]
fn a_rejected_local_name_the_remote_holds_still_pulls() {
	let uuid = Uuid::new_v4();
	let (old, new) = (Blake3Hash::from([1; 32]), Blake3Hash::from([2; 32]));
	let baseline = HashMap::from([("a:b".to_string(), file_row("a:b", uuid, old))]);
	let edited = Uuid::new_v4();
	let remote = view(
		vec![RemoteNode {
			stable_uuid: Some(StableUuid::new_for_test(uuid)),
			..remote_file("a:b", edited, new, 4)
		}],
		Vec::new(),
		&[],
	);
	let mut prep = prepared(
		SyncMode::TwoWay,
		baseline,
		vec![local_file("a:b", old)],
		remote,
		HashMap::new(),
	);
	prep.facts
		.invalid_names
		.insert("a:b".to_string(), "forbidden ':'".to_string());
	let (actions, unsyncable) = run_prepared(prep);
	assert_eq!(
		actions,
		vec![SyncAction::DownloadFile {
			rel_path: "a:b".to_string(),
			remote_uuid: edited,
		}]
	);
	assert_eq!(unsyncable, []);
}

/// The same name where the remote holds nothing is still one the SDK will not write: reported, and
/// nothing is pushed.
#[test]
fn a_rejected_local_name_the_remote_lacks_is_reported_and_not_pushed() {
	let mut prep = prepared(
		SyncMode::TwoWay,
		HashMap::new(),
		vec![local_file("a:b", Blake3Hash::from([1; 32]))],
		view(Vec::new(), Vec::new(), &[]),
		HashMap::new(),
	);
	prep.facts
		.invalid_names
		.insert("a:b".to_string(), "forbidden ':'".to_string());
	let (actions, unsyncable) = run_prepared(prep);
	assert_eq!(actions, []);
	assert_eq!(
		unsyncable,
		vec![UnsyncablePath {
			rel_path: "a:b".to_string(),
			reason: UnsyncableReason::InvalidName {
				detail: "forbidden ':'".to_string(),
			},
		}]
	);
}

/// A rejected name under a directory the remote holds by its own rejected name is still one the SDK
/// will not write: the directory syncs, and what is under it is reported and never pushed.
#[test]
fn a_rejected_name_under_one_the_remote_holds_is_still_refused() {
	let dir = Uuid::new_v4();
	let mut prep = prepared(
		SyncMode::TwoWay,
		HashMap::from([("a:b".to_string(), dir_row("a:b", dir))]),
		vec![
			local_dir("a:b"),
			local_file("a:b/c:d", Blake3Hash::from([1; 32])),
			local_dir("a:b/x?y"),
			local_file("a:b/x?y/z.txt", Blake3Hash::from([2; 32])),
		],
		view(vec![remote_dir("a:b", dir)], Vec::new(), &[]),
		HashMap::new(),
	);
	for rel_path in ["a:b", "a:b/c:d", "a:b/x?y"] {
		prep.facts
			.invalid_names
			.insert(rel_path.to_string(), format!("rejected {rel_path}"));
	}
	let (actions, unsyncable) = run_prepared(prep);
	assert_eq!(actions, []);
	assert_eq!(
		unsyncable,
		["a:b/c:d", "a:b/x?y"]
			.map(|rel_path| UnsyncablePath {
				rel_path: rel_path.to_string(),
				reason: UnsyncableReason::InvalidName {
					detail: format!("rejected {rel_path}"),
				},
			})
			.to_vec()
	);
}

/// A rejected name under another the remote lacks is blocked with it, and only the top one is
/// reported.
#[test]
fn a_rejected_name_under_a_refused_one_is_reported_once() {
	let mut prep = prepared(
		SyncMode::TwoWay,
		HashMap::new(),
		vec![
			local_dir("a:b"),
			local_file("a:b/c:d", Blake3Hash::from([1; 32])),
		],
		view(Vec::new(), Vec::new(), &[]),
		HashMap::new(),
	);
	for rel_path in ["a:b", "a:b/c:d"] {
		prep.facts
			.invalid_names
			.insert(rel_path.to_string(), "forbidden ':'".to_string());
	}
	let (actions, unsyncable) = run_prepared(prep);
	assert_eq!(actions, []);
	assert_eq!(
		unsyncable,
		vec![UnsyncablePath {
			rel_path: "a:b".to_string(),
			reason: UnsyncableReason::InvalidName {
				detail: "forbidden ':'".to_string(),
			},
		}]
	);
}

/// A synced directory renamed locally into a name the SDK's validator refuses is reported, and its
/// remote copy stays where it is: neither moved, which would write the name anew, nor trashed. The
/// remote view the pushed move carries to the new name is this pass's plan, not proof the remote
/// holds it.
#[test]
fn a_directory_renamed_into_a_rejected_name_is_reported_and_not_moved() {
	let docs = Docs::new();
	let remote = view(
		vec![
			remote_dir("docs", docs.dir),
			remote_file("docs/a.txt", docs.a, docs.a_hash, 4),
			remote_file("docs/x.bin", docs.x, docs.x_hash, 4),
		],
		Vec::new(),
		&[],
	);
	let mut prep = prepared(
		SyncMode::TwoWay,
		docs.baseline(),
		docs.local("bad."),
		remote,
		HashMap::new(),
	);
	prep.facts
		.invalid_names
		.insert("bad.".to_string(), "trailing dot".to_string());
	let (actions, unsyncable) = run_prepared(prep);
	assert_eq!(actions, []);
	assert_eq!(
		unsyncable,
		vec![UnsyncablePath {
			rel_path: "bad.".to_string(),
			reason: UnsyncableReason::InvalidName {
				detail: "trailing dot".to_string(),
			},
		}]
	);
}

/// A synced directory under a rejected name the remote holds, moved locally into another synced
/// directory under that same name, is moved on the remote too: the move only re-parents it, and
/// writes no name the remote does not already hold.
#[test]
fn a_directory_under_a_held_rejected_name_moved_without_a_rename_is_moved() {
	let (sub, dir, file) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
	let hash = Blake3Hash::from([1; 32]);
	let baseline = HashMap::from([
		("sub".to_string(), dir_row("sub", sub)),
		("a:b".to_string(), dir_row("a:b", dir)),
		("a:b/f.txt".to_string(), file_row("a:b/f.txt", file, hash)),
	]);
	let remote = view(
		vec![
			remote_dir("sub", sub),
			remote_dir("a:b", dir),
			remote_file("a:b/f.txt", file, hash, 4),
		],
		Vec::new(),
		&[],
	);
	let local = vec![
		local_dir("sub"),
		local_dir("sub/a:b"),
		local_file("sub/a:b/f.txt", hash),
	];
	let mut prep = prepared(SyncMode::TwoWay, baseline, local, remote, HashMap::new());
	prep.facts
		.invalid_names
		.insert("sub/a:b".to_string(), "forbidden ':'".to_string());
	let (actions, unsyncable) = run_prepared(prep);
	assert_eq!(
		actions,
		vec![SyncAction::MoveRemote {
			from_path: "a:b".to_string(),
			to_path: "sub/a:b".to_string(),
			kind: NodeKind::Dir,
			remote_uuid: dir,
		}]
	);
	assert_eq!(unsyncable, []);
}

/// The NFC and NFD spellings of one remote name are reported as a collision at the path they share,
/// and nothing is planned there on either side: not the local copy's upload, not its deletion.
#[test]
fn two_unicode_spellings_of_one_remote_name_are_reported_and_left_alone() {
	let root = Uuid::new_v4();
	let item = |name: &str| {
		let uuid = Uuid::new_v4();
		crate::cache::RemoteItem {
			uuid,
			parent: root,
			name: name.to_string(),
			stable_uuid: Some(StableUuid::new_for_test(uuid)),
			hash: Some(Blake3Hash::from([2; 32])),
			size: 4,
			modified_millis: 0,
		}
	};
	let view = plan::build_remote_view(
		root,
		PairRoot::Directory,
		&[],
		&[item("caf\u{e9}.txt"), item("cafe\u{301}.txt")],
		&[],
		None,
	);
	let (actions, unsyncable) = folded_pass(
		SyncMode::TwoWay,
		HashMap::new(),
		vec![local_file("caf\u{e9}.txt", Blake3Hash::from([1; 32]))],
		view,
		HashMap::new(),
	);
	assert_eq!(actions, []);
	assert_eq!(
		unsyncable,
		vec![UnsyncablePath {
			rel_path: "caf\u{e9}.txt".to_string(),
			reason: UnsyncableReason::RemoteNameCollision,
		}]
	);
}

/// A local rename folded into a remote move carries the report of a never-synced remote item
/// under the directory to the new path.
#[test]
fn a_remote_move_carries_never_synced_remote_reports() {
	let docs = Docs::new();
	let remote = view(
		vec![
			remote_dir("docs", docs.dir),
			remote_file("docs/a.txt", docs.a, docs.a_hash, 4),
			remote_file("docs/x.bin", docs.x, docs.x_hash, 4),
		],
		vec![plan::SkippedRemote {
			remote_uuid: Uuid::new_v4(),
			stable_uuid: None,
			rel_path: "docs".to_string(),
			path_is_dir: true,
			reason: UnsyncableReason::RemoteUndecodable,
		}],
		&[],
	);
	let (actions, unsyncable) = folded_pass(
		SyncMode::TwoWay,
		docs.baseline(),
		docs.local("documents"),
		remote,
		HashMap::new(),
	);
	assert_eq!(
		actions,
		vec![SyncAction::MoveRemote {
			from_path: "docs".to_string(),
			to_path: "documents".to_string(),
			kind: NodeKind::Dir,
			remote_uuid: docs.dir,
		}]
	);
	assert_eq!(
		unsyncable,
		vec![UnsyncablePath {
			rel_path: "documents".to_string(),
			reason: UnsyncableReason::RemoteUndecodable,
		}]
	);
}

const MODES: [SyncMode; 5] = [
	SyncMode::TwoWay,
	SyncMode::LocalToRemote,
	SyncMode::RemoteToLocal,
	SyncMode::LocalBackup,
	SyncMode::RemoteBackup,
];

/// An ignore decision at `level` whose deciding line is `pattern`.
fn hidden_by(level: IgnoreLevel, pattern: &str) -> IgnoreDecision {
	IgnoreDecision {
		level,
		pattern: pattern.to_string(),
	}
}

/// A decision by the `pattern` line of the root `.filenignore`.
fn by_root_file(pattern: &str) -> IgnoreDecision {
	hidden_by(IgnoreLevel::File { dir: String::new() }, pattern)
}

/// `docs/` synced and now ignored by the root `.filenignore`, on both sides.
fn ignoring_docs(prep: &mut Prepared) {
	let decision = by_root_file("docs/");
	prep.facts
		.ignored_local
		.insert("docs".to_string(), decision.clone());
	prep.facts
		.ignored_remote
		.insert("docs".to_string(), decision);
}

/// The baseline rows a pass that found `roots` ignored leaves behind.
fn untracked(
	mut baseline: HashMap<String, BaselineEntry>,
	roots: &BTreeSet<String>,
) -> HashMap<String, BaselineEntry> {
	baseline.retain(|path, _| {
		!roots
			.iter()
			.any(|root| path == root || plan::is_under(path, root))
	});
	baseline
}

/// A synced directory that becomes ignored plans nothing in any mode, whether the two sides hide
/// it or still show a change under it: a local deletion and a remote edit are both left alone,
/// and the pass untracks exactly that directory.
#[test]
fn a_synced_directory_that_becomes_ignored_plans_nothing_in_any_mode() {
	let docs = Docs::new();
	let edited_x = remote_file("docs/x.bin", Uuid::new_v4(), Blake3Hash::from([9; 32]), 4);
	for mode in MODES {
		let hidden = prepared(
			mode,
			docs.baseline(),
			Vec::new(),
			view(Vec::new(), Vec::new(), &[]),
			HashMap::new(),
		);
		let changed = prepared(
			mode,
			docs.baseline(),
			vec![local_dir("docs"), local_file("docs/x.bin", docs.x_hash)],
			view(
				vec![
					remote_dir("docs", docs.dir),
					remote_file("docs/a.txt", docs.a, docs.a_hash, 4),
					edited_x.clone(),
				],
				Vec::new(),
				&[],
			),
			HashMap::new(),
		);
		for (what, mut prep) in [("hidden", hidden), ("changed", changed)] {
			ignoring_docs(&mut prep);
			assert_eq!(
				prep.ignored_roots(),
				BTreeSet::from(["docs".to_string()]),
				"{mode:?} {what}"
			);
			let (actions, unsyncable) = run_prepared(prep);
			assert!(actions.is_empty(), "{mode:?} {what}: {actions:?}");
			assert!(unsyncable.is_empty(), "{mode:?} {what}: {unsyncable:?}");
		}
		// Without the rules the same hidden tree reads as deleted from both sides.
		let (actions, _) = run_prepared(prepared(
			mode,
			docs.baseline(),
			Vec::new(),
			view(Vec::new(), Vec::new(), &[]),
			HashMap::new(),
		));
		assert!(!actions.is_empty(), "{mode:?}");
	}
}

/// Once a pass has untracked an ignored directory, removing the rule reads its copies like a first
/// sync: identical ones are adopted with no transfer in every mode, and differing ones are a
/// conflict in a two-way pair.
#[test]
fn an_unignored_directory_reads_like_a_first_sync() {
	let docs = Docs::new();
	let mut ignored = prepared(
		SyncMode::TwoWay,
		docs.baseline(),
		Vec::new(),
		view(Vec::new(), Vec::new(), &[]),
		HashMap::new(),
	);
	ignoring_docs(&mut ignored);
	let baseline = untracked(docs.baseline(), &ignored.ignored_roots());
	assert!(baseline.is_empty(), "{baseline:?}");

	let remote = |x: RemoteNode| {
		view(
			vec![
				remote_dir("docs", docs.dir),
				remote_file("docs/a.txt", docs.a, docs.a_hash, 4),
				x,
			],
			Vec::new(),
			&[],
		)
	};
	for mode in MODES {
		let (actions, _) = folded_pass(
			mode,
			baseline.clone(),
			docs.local("docs"),
			remote(remote_file("docs/x.bin", docs.x, docs.x_hash, 4)),
			HashMap::new(),
		);
		assert!(
			!actions.is_empty()
				&& actions
					.iter()
					.all(|action| matches!(action, SyncAction::AdoptBaseline { .. })),
			"{mode:?}: {actions:?}"
		);
	}

	let mut prep = prepared(
		SyncMode::TwoWay,
		baseline,
		docs.local("docs"),
		remote(remote_file(
			"docs/x.bin",
			Uuid::new_v4(),
			Blake3Hash::from([9; 32]),
			4,
		)),
		HashMap::new(),
	);
	let screened = screened_both(&mut prep);
	assert_eq!(
		screened
			.conflicts
			.iter()
			.map(|conflict| conflict.rel_path.as_str())
			.collect::<Vec<_>>(),
		vec!["docs/x.bin"]
	);
}

/// The report names the top of each ignored subtree once across both sides, with the line that
/// hid it, says whether a baseline row sat at or under it, and leaves out what only the defaults
/// hide unless it was tracked. A sibling that sorts between a directory and its children is still
/// reported. Where the two sides hide one path with different lines, the local one is reported.
#[test]
fn the_report_lists_each_ignored_top_once_and_skips_untracked_defaults() {
	let docs = Docs::new();
	let mut baseline = docs.baseline();
	baseline.insert(
		"old.swp".to_string(),
		file_row("old.swp", Uuid::new_v4(), Blake3Hash::from([3; 32])),
	);
	let mut prep = prepared(
		SyncMode::TwoWay,
		baseline,
		Vec::new(),
		view(Vec::new(), Vec::new(), &[]),
		HashMap::new(),
	);
	prep.facts.ignored_local.extend([
		("docs".to_string(), by_root_file("docs/")),
		("docs b".to_string(), hidden_by(IgnoreLevel::User, "docs ?")),
		(
			"sub/.DS_Store".to_string(),
			hidden_by(IgnoreLevel::Default, ".DS_Store"),
		),
	]);
	prep.facts.ignored_remote.extend([
		// The same path, hidden there by another line: the local side's is the one reported.
		("docs".to_string(), hidden_by(IgnoreLevel::User, "*ocs")),
		(
			"docs/x.bin".to_string(),
			hidden_by(IgnoreLevel::User, "*.bin"),
		),
		("docs b/c".to_string(), hidden_by(IgnoreLevel::User, "c")),
		(
			"old.swp".to_string(),
			hidden_by(IgnoreLevel::Default, "*.swp"),
		),
	]);
	let ignored = |rel_path: &str, decision: IgnoreDecision, tracked: bool| IgnoredPath {
		rel_path: rel_path.to_string(),
		level: decision.level,
		pattern: decision.pattern,
		tracked,
	};
	assert_eq!(
		prep.ignored(),
		vec![
			ignored("docs", by_root_file("docs/"), true),
			ignored("docs b", hidden_by(IgnoreLevel::User, "docs ?"), false),
			ignored("old.swp", hidden_by(IgnoreLevel::Default, "*.swp"), true),
		]
	);
	assert_eq!(
		ignored("docs", by_root_file("docs/"), true).to_string(),
		r#"ignored "docs" (by .filenignore: docs/), no longer synced"#
	);
}

/// A directory deleted on one side keeps its own copy on the other while a user or `.filenignore`
/// rule hides something in it there, and counts that as deferred; its visible children are still
/// deleted. Content only the built-in defaults hide goes with the directory.
#[test]
fn a_deleted_directory_keeps_ignored_children_unless_only_defaults_hide_them() {
	let docs = Docs::new();
	for (level, kept) in [
		(IgnoreLevel::User, true),
		(
			IgnoreLevel::File {
				dir: "docs".to_string(),
			},
			true,
		),
		(IgnoreLevel::Default, false),
	] {
		let remote_side = view(
			vec![
				remote_dir("docs", docs.dir),
				remote_file("docs/a.txt", docs.a, docs.a_hash, 4),
				remote_file("docs/x.bin", docs.x, docs.x_hash, 4),
			],
			Vec::new(),
			&[],
		);
		// Trashed on the remote, ignored content left locally; then deleted locally, ignored
		// content left on the remote.
		let mut pulled = prepared(
			SyncMode::TwoWay,
			docs.baseline(),
			docs.local("docs"),
			view(Vec::new(), Vec::new(), &[]),
			HashMap::new(),
		);
		pulled.facts.ignored_local.insert(
			"docs/node_modules".to_string(),
			hidden_by(level.clone(), "node_modules/"),
		);
		let mut pushed = prepared(
			SyncMode::TwoWay,
			docs.baseline(),
			Vec::new(),
			remote_side,
			HashMap::new(),
		);
		pushed.facts.ignored_remote.insert(
			"docs/node_modules".to_string(),
			hidden_by(level.clone(), "node_modules/"),
		);

		for (side, mut prep) in [("pulled", pulled), ("pushed", pushed)] {
			let screened = screened_both(&mut prep);
			let actions: Vec<&SyncAction> = screened
				.decision
				.safe
				.iter()
				.chain(&screened.decision.held)
				.collect();
			let deletes = |path: &str| {
				actions
					.iter()
					.any(|action| action.is_delete() && action.rel_path() == path)
			};
			assert_eq!(!deletes("docs"), kept, "{level:?} {side}: {actions:?}");
			assert!(
				deletes("docs/a.txt") && deletes("docs/x.bin"),
				"{level:?} {side}: {actions:?}"
			);
			assert_eq!(
				screened.deferred_paths,
				usize::from(kept),
				"{level:?} {side}"
			);
		}
	}
}

/// A path that stops being ignored syncs like a first sync in the one-way modes too: what only the
/// destination holds there has no row, and its deletion is held for approval as a first sync's
/// is, although the pair tracks other rows. A path the previous pass did not ignore gets no such
/// hold, and one a rule still hides plans no deletion at all.
#[test]
fn a_deletion_under_a_path_that_stops_being_ignored_is_held_like_a_first_sync() {
	let docs = Docs::new();
	let psd = Blake3Hash::from([7; 32]);
	let docs_remote = |extra: Option<RemoteNode>| {
		let mut nodes = vec![
			remote_dir("docs", docs.dir),
			remote_file("docs/a.txt", docs.a, docs.a_hash, 4),
			remote_file("docs/x.bin", docs.x, docs.x_hash, 4),
		];
		nodes.extend(extra);
		view(nodes, Vec::new(), &[])
	};
	let pushed = || {
		prepared(
			SyncMode::LocalToRemote,
			docs.baseline(),
			docs.local("docs"),
			docs_remote(Some(remote_file("a.psd", Uuid::new_v4(), psd, 4))),
			HashMap::new(),
		)
	};
	let pulled = || {
		let mut local = docs.local("docs");
		local.push(local_file("a.psd", psd));
		prepared(
			SyncMode::RemoteToLocal,
			docs.baseline(),
			local,
			docs_remote(None),
			HashMap::new(),
		)
	};
	let deletes_psd = |screened: &ResidentScreened| {
		screened
			.decision
			.safe
			.iter()
			.chain(&screened.decision.held)
			.any(|action| action.is_delete() && action.rel_path() == "a.psd")
	};
	for (side, build) in [
		("pushed", &pushed as &dyn Fn() -> Prepared),
		("pulled", &pulled),
	] {
		let mut plain = build();
		let screened = screened_both(&mut plain);
		assert!(
			screened.decision.reason.is_none() && deletes_psd(&screened),
			"{side}: {:?}",
			screened.decision
		);

		let mut unignored = build();
		unignored.last_ignored.insert("a.psd".to_string());
		let screened = screened_both(&mut unignored);
		assert_eq!(
			screened.decision.reason,
			Some(GuardReason::FirstSyncWithDeletions { deletions: 1 }),
			"{side}: {:?}",
			screened.decision
		);
		assert!(
			screened
				.decision
				.held
				.iter()
				.any(|action| action.rel_path() == "a.psd"),
			"{side}"
		);

		let mut still = build();
		still.last_ignored.insert("a.psd".to_string());
		still
			.facts
			.ignored_local
			.insert("a.psd".to_string(), hidden_by(IgnoreLevel::User, "*.psd"));
		still
			.facts
			.ignored_remote
			.insert("a.psd".to_string(), hidden_by(IgnoreLevel::User, "*.psd"));
		let screened = screened_both(&mut still);
		assert!(
			screened.decision.reason.is_none() && !deletes_psd(&screened),
			"{side}: {:?}",
			screened.decision
		);
	}
}

/// A pass records for the next one every root it ignores, a recorded root it still hides (under a
/// hidden root, or under rules it could not read), and an un-ignored root only while a deletion
/// under it is held.
#[test]
fn a_pass_records_the_ignored_roots_the_next_pass_needs() {
	let docs = Docs::new();
	let mut prep = prepared(
		SyncMode::LocalToRemote,
		docs.baseline(),
		Vec::new(),
		view(Vec::new(), Vec::new(), &[]),
		HashMap::new(),
	);
	prep.facts
		.ignored_local
		.insert("build".to_string(), hidden_by(IgnoreLevel::User, "build/"));
	prep.facts.ignore_blocked.insert("locked".to_string());
	prep.last_ignored = ["build/cache", "locked/tmp", "held", "released"]
		.map(String::from)
		.into();
	assert_eq!(prep.unignored(), BTreeSet::from(["held", "released"]));
	assert_eq!(
		prep.ignored_roots_to_record(["held/x.psd"]),
		["build", "build/cache", "locked/tmp", "held"]
			.map(String::from)
			.into()
	);
}

/// The `.filenignore` whose rules keep a withheld directory stays with it, or the next pass would
/// have no rule and take the ignored content down with the directory. A rule file above the
/// directory is not the directory's to keep.
#[test]
fn a_withheld_directory_keeps_the_rule_files_that_keep_it() {
	let file_level = |dir: &str, pattern: &str| {
		hidden_by(
			IgnoreLevel::File {
				dir: dir.to_string(),
			},
			pattern,
		)
	};
	let ignored = BTreeMap::from([
		(
			"proj/node_modules".to_string(),
			file_level("proj", "node_modules/"),
		),
		(
			"proj/sub/cache".to_string(),
			file_level("proj/sub", "cache/"),
		),
		("proj/build".to_string(), file_level("", "proj/build/")),
	]);
	let none = BTreeMap::new();
	let paths = [
		("proj/.filenignore", NodeKind::File),
		("proj/sub/.filenignore", NodeKind::File),
		("proj/a.txt", NodeKind::File),
		("proj/sub", NodeKind::Dir),
		("proj", NodeKind::Dir),
		(".filenignore", NodeKind::File),
	];
	for local in [true, false] {
		let actions = paths
			.iter()
			.map(|&(rel_path, kind)| {
				let rel_path = rel_path.to_string();
				if local {
					SyncAction::DeleteLocal { rel_path, kind }
				} else {
					SyncAction::TrashRemote {
						rel_path,
						kind,
						remote_uuid: Uuid::nil(),
					}
				}
			})
			.collect();
		let sides = if local {
			[&ignored, &none]
		} else {
			[&none, &ignored]
		};
		let (kept, deferred) = withhold_deletions_over_unreachable(
			actions,
			&BTreeMap::new(),
			&BTreeSet::new(),
			sides,
			&BTreeSet::new(),
			&FoldedPaths::default(),
		);
		let kept: Vec<&str> = kept.iter().map(SyncAction::rel_path).collect();
		assert_eq!(kept, vec!["proj/a.txt", ".filenignore"], "local: {local}");
		assert_eq!(deferred, 2, "local: {local}");
	}
}

/// A directory deleted on one side keeps its copy on the other while a subtree in it has rules
/// this pass could not read: what those rules hide cannot be told apart from what they do not.
#[test]
fn a_deleted_directory_keeps_a_subtree_whose_rules_could_not_be_read() {
	let docs = Docs::new();
	let mut pulled = prepared(
		SyncMode::TwoWay,
		docs.baseline(),
		docs.local("docs"),
		view(Vec::new(), Vec::new(), &[]),
		HashMap::new(),
	);
	pulled.facts.ignore_blocked.insert("docs/sub".to_string());
	let mut pushed = prepared(
		SyncMode::TwoWay,
		docs.baseline(),
		Vec::new(),
		view(
			vec![
				remote_dir("docs", docs.dir),
				remote_file("docs/a.txt", docs.a, docs.a_hash, 4),
				remote_file("docs/x.bin", docs.x, docs.x_hash, 4),
			],
			Vec::new(),
			&[],
		),
		HashMap::new(),
	);
	pushed.facts.ignore_blocked.insert("docs/sub".to_string());

	for (side, mut prep) in [("pulled", pulled), ("pushed", pushed)] {
		let screened = screened_both(&mut prep);
		let actions: Vec<&SyncAction> = screened
			.decision
			.safe
			.iter()
			.chain(&screened.decision.held)
			.collect();
		let deletes = |path: &str| {
			actions
				.iter()
				.any(|action| action.is_delete() && action.rel_path() == path)
		};
		assert!(!deletes("docs"), "{side}: {actions:?}");
		assert!(deletes("docs/a.txt"), "{side}: {actions:?}");
		assert_eq!(screened.deferred_paths, 1, "{side}");
		assert!(
			screened.dropped > 0,
			"{side}: the withheld deletion was planned and dropped, so the next pass has to \
				 read everything to plan it again"
		);
	}
}

/// A file moved out of an ignored directory is not paired with its tracked copy there: that copy
/// is neither moved nor deleted, and once the pass has untracked the directory the file at its new
/// path is an ordinary new item.
#[test]
fn a_move_out_of_an_ignored_directory_leaves_the_ignored_copy_alone() {
	let docs = Docs::new();
	let docs_remote = || {
		view(
			vec![
				remote_dir("docs", docs.dir),
				remote_file("docs/a.txt", docs.a, docs.a_hash, 4),
				remote_file("docs/x.bin", docs.x, docs.x_hash, 4),
			],
			Vec::new(),
			&[],
		)
	};
	for mode in [
		SyncMode::TwoWay,
		SyncMode::LocalToRemote,
		SyncMode::LocalBackup,
	] {
		// Moved locally from docs/a.txt to a.txt; the local scan no longer shows docs/.
		let local = vec![local_file("a.txt", docs.a_hash)];
		let mut prep = prepared(
			mode,
			docs.baseline(),
			local.clone(),
			docs_remote(),
			HashMap::new(),
		);
		prep.facts
			.ignored_local
			.insert("docs".to_string(), hidden_by(IgnoreLevel::User, "docs/"));
		let roots = prep.ignored_roots();
		let (actions, _) = run_prepared(prep);
		assert!(actions.is_empty(), "{mode:?}: {actions:?}");

		let (actions, _) = folded_pass(
			mode,
			untracked(docs.baseline(), &roots),
			local,
			view(Vec::new(), Vec::new(), &[]),
			HashMap::new(),
		);
		assert_eq!(actions, vec![upload("a.txt")], "{mode:?}");
	}
	for mode in [
		SyncMode::TwoWay,
		SyncMode::RemoteToLocal,
		SyncMode::RemoteBackup,
	] {
		// Moved on the remote from docs/a.txt to a.txt; the view no longer shows docs/.
		let mut prep = prepared(
			mode,
			docs.baseline(),
			docs.local("docs"),
			view(
				vec![remote_file("a.txt", docs.a, docs.a_hash, 4)],
				Vec::new(),
				&[],
			),
			HashMap::new(),
		);
		prep.facts
			.ignored_remote
			.insert("docs".to_string(), hidden_by(IgnoreLevel::User, "docs/"));
		let (actions, _) = run_prepared(prep);
		assert!(actions.is_empty(), "{mode:?}: {actions:?}");
	}
}

/// A directory move carries the ignored roots under it to the new path, each set keyed like the
/// side it was read from, and the directory of the `.filenignore` that decided one with it. The
/// deciding line moves unchanged: it is reported as it matched, so a path-shaped line keeps
/// naming the pre-move path until the next pass decides again.
#[test]
fn a_dir_move_carries_the_ignored_roots_under_it() {
	let docs = Docs::new();
	let remote_at = |at: &str| {
		view(
			vec![
				remote_dir(at, docs.dir),
				remote_file(&format!("{at}/a.txt"), docs.a, docs.a_hash, 4),
				remote_file(&format!("{at}/x.bin"), docs.x, docs.x_hash, 4),
			],
			Vec::new(),
			&[],
		)
	};
	let in_docs = |dir: &str| {
		hidden_by(
			IgnoreLevel::File {
				dir: dir.to_string(),
			},
			"build/",
		)
	};
	let by_user = || hidden_by(IgnoreLevel::User, "cache/");

	// Renamed on the remote: the local scan is re-keyed, the view already reads the new path.
	let mut prep = prepared(
		SyncMode::TwoWay,
		docs.baseline(),
		docs.local("docs"),
		remote_at("documents"),
		HashMap::new(),
	);
	prep.facts
		.ignored_local
		.insert("docs/build".to_string(), in_docs("docs"));
	prep.facts
		.ignored_remote
		.insert("documents/cache".to_string(), by_user());
	prep.facts
		.ignore_blocked
		.insert("docs/unreadable".to_string());
	prep.fold_dir_moves().unwrap();
	assert_eq!(
		prep.dir_moves,
		vec![SyncAction::MoveLocal {
			from_path: "docs".to_string(),
			to_path: "documents".to_string(),
			kind: NodeKind::Dir,
		}]
	);
	assert_eq!(
		prep.facts.ignored_local,
		BTreeMap::from([("documents/build".to_string(), in_docs("documents"))])
	);
	assert_eq!(
		prep.facts.ignored_remote,
		BTreeMap::from([("documents/cache".to_string(), by_user())])
	);
	assert_eq!(
		prep.facts.ignore_blocked,
		BTreeSet::from(["documents/unreadable".to_string()])
	);

	// Renamed locally: the view is re-keyed, the local scan already reads the new path.
	let mut prep = prepared(
		SyncMode::TwoWay,
		docs.baseline(),
		docs.local("documents"),
		remote_at("docs"),
		HashMap::new(),
	);
	prep.facts
		.ignored_local
		.insert("documents/build".to_string(), by_user());
	prep.facts
		.ignored_remote
		.insert("docs/cache".to_string(), in_docs("docs"));
	prep.facts
		.ignore_blocked
		.insert("docs/unreadable".to_string());
	prep.fold_dir_moves().unwrap();
	assert!(
		matches!(&prep.dir_moves[..], [SyncAction::MoveRemote { to_path, .. }] if to_path == "documents"),
		"{:?}",
		prep.dir_moves
	);
	assert_eq!(
		prep.facts.ignored_local,
		BTreeMap::from([("documents/build".to_string(), by_user())])
	);
	assert_eq!(
		prep.facts.ignored_remote,
		BTreeMap::from([("documents/cache".to_string(), in_docs("documents"))])
	);
	assert_eq!(
		prep.facts.ignore_blocked,
		BTreeSet::from(["documents/unreadable".to_string()])
	);
}

/// A root `.filenignore` of `*` hides every item on both sides. The remote is not read as emptied,
/// because that is decided on the unfiltered view, and no deletion is planned in any mode.
#[test]
fn ignoring_everything_neither_reads_as_an_emptied_remote_nor_deletes() {
	let docs = Docs::new();
	let raw = view(
		vec![
			remote_dir("docs", docs.dir),
			remote_file("docs/a.txt", docs.a, docs.a_hash, 4),
			remote_file("docs/x.bin", docs.x, docs.x_hash, 4),
		],
		Vec::new(),
		&[],
	);
	assert!(!remote_emptied(&raw.nodes.whole(), &tree(&docs.baseline())));
	assert!(
		remote_emptied(&HashMap::new(), &tree(&docs.baseline())),
		"the filtered view alone would read as a vanished remote"
	);
	for mode in MODES {
		let mut prep = prepared(
			mode,
			docs.baseline(),
			Vec::new(),
			view(Vec::new(), Vec::new(), &[]),
			HashMap::new(),
		);
		prep.remote_emptied = remote_emptied(&raw.nodes.whole(), &prep.baseline);
		ignoring_docs(&mut prep);
		assert!(screen_state(&prep).absence_trusted(), "{mode:?}");
		let (actions, _) = run_prepared(prep);
		assert!(actions.is_empty(), "{mode:?}: {actions:?}");
	}
}

/// A mode switch that adopts the destination's standing copies rewrites baseline rows for every
/// path it reads as gone on the source side, so it may only run on evidence a pass would act on.
/// Untrusted, the switch is worse than useless: it adopts nothing and then propagates the whole
/// backlog the caller asked to keep, or adopts a whole pair from whichever side a transient fault
/// left listing something.
#[test]
fn adopting_the_destination_is_refused_on_evidence_a_pass_would_not_act_on() {
	let healthy = guard::ScreenState {
		scan_complete: true,
		remote: guard::RemoteEvidence::Listed,
		first_sync: false,
		tracked: 5,
		restore_unfinished: false,
	};
	assert_eq!(adoption_refusal(None, &healthy), None);

	for (state, expected, line) in [
		(
			guard::ScreenState {
				scan_complete: false,
				..healthy
			},
			UntrustedAbsence::ScanIncomplete,
			"the local scan is incomplete",
		),
		(
			guard::ScreenState {
				remote: guard::RemoteEvidence::Unconverged,
				..healthy
			},
			UntrustedAbsence::RemoteUnconverged,
			"the remote view has never converged",
		),
		(
			guard::ScreenState {
				remote: guard::RemoteEvidence::Emptied,
				..healthy
			},
			UntrustedAbsence::RemoteEmpty,
			"the remote view came back wholly empty",
		),
	] {
		let refusal = adoption_refusal(None, &state);
		assert_eq!(refusal, Some(AdoptionRefusal::Untrusted(expected)));
		assert_eq!(refusal.map(|r| r.to_string()).as_deref(), Some(line));
	}

	// A name collision makes a 1:1 mapping impossible, so it refuses the switch for the same
	// reason it refuses a pass — even with everything else healthy.
	let refusal = adoption_refusal(Some(RefuseReason::LocalCollision), &healthy);
	assert_eq!(
		refusal,
		Some(AdoptionRefusal::Collision(RefuseReason::LocalCollision))
	);
	assert_eq!(
		refusal.map(|r| r.to_string()).as_deref(),
		Some("two local items normalize to the same path")
	);
}

fn scan_root(tag: &str) -> PathBuf {
	let root = std::env::temp_dir().join(format!("filen_engine_{tag}_{}", Uuid::new_v4()));
	std::fs::create_dir_all(&root).unwrap();
	root
}

/// Reconcile a two-way pass over a real local scan, screened exactly as a pass screens it.
fn planned_over_scan(
	root: &Path,
	baseline: &HashMap<String, BaselineEntry>,
	remote: &impl Nodes<Node = RemoteNode>,
) -> Vec<SyncAction> {
	planned_over_scan_of(root, baseline, &Baseline::default(), remote)
}

/// [`planned_over_scan`] with the scan reading `baseline` too, as a pass's does: which link a
/// directory outside the root is synced under depends on the rows.
#[cfg(unix)]
fn planned_over_scan_with_rows(
	root: &Path,
	baseline: &HashMap<String, BaselineEntry>,
	remote: &impl Nodes<Node = RemoteNode>,
) -> Vec<SyncAction> {
	planned_over_scan_of(root, baseline, &tree(baseline), remote)
}

fn planned_over_scan_of(
	root: &Path,
	baseline: &HashMap<String, BaselineEntry>,
	scan_baseline: &Baseline,
	remote: &impl Nodes<Node = RemoteNode>,
) -> Vec<SyncAction> {
	let (scan, _) = scan::scan_local(
		ScanRoot {
			path: root,
			pair_root: PairRoot::Directory,
		},
		scan_baseline,
		IgnoreRules::default(),
		RuleFiles::Read,
	);
	let plan = plan::reconcile(
		SyncMode::TwoWay,
		&tree(baseline),
		&scan.nodes.whole(),
		remote,
		&plan::PassHolds::default(),
		plan::PassPaths::Whole,
	);
	let ignored: BTreeSet<String> = scan.ignored.keys().cloned().collect();
	let blocked = scan
		.invalid_names
		.keys()
		.chain(scan.aliased_dirs.keys())
		.chain(&ignored)
		.chain(&scan.ignore_blocked)
		.cloned()
		.collect();
	drop_blocked(plan.actions, &blocked, &ignored, &FoldedPaths::default())
}

/// A root `.filenignore` that cannot be read blocks the whole tree, not only the items under
/// some directory.
#[cfg(unix)]
#[test]
fn an_unreadable_root_filenignore_blocks_every_action() {
	use std::os::unix::fs::PermissionsExt;

	let root = scan_root("unreadable_rules");
	std::fs::write(root.join("a.txt"), b"a").unwrap();
	std::fs::create_dir(root.join("dir")).unwrap();
	std::fs::write(root.join("dir").join("b.txt"), b"b").unwrap();
	std::fs::write(root.join(".filenignore"), "*.tmp\n").unwrap();
	let readable = planned_over_scan(&root, &HashMap::new(), &HashMap::new());
	assert!(
		!readable.is_empty(),
		"the tree uploads while its rules read"
	);

	let rules = root.join(".filenignore");
	std::fs::set_permissions(&rules, std::fs::Permissions::from_mode(0o000)).unwrap();
	let unreadable = planned_over_scan(&root, &HashMap::new(), &HashMap::new());
	std::fs::set_permissions(&rules, std::fs::Permissions::from_mode(0o644)).unwrap();
	assert!(
		unreadable.is_empty(),
		"nothing may upload past rules that could not be read: {unreadable:?}"
	);

	std::fs::remove_dir_all(&root).ok();
}

fn synced_file(rel: &str, uuid: Uuid, hash: Blake3Hash, size: u64) -> BaselineEntry {
	BaselineEntry {
		remote_uuid: Some(uuid),
		content_hash: Some(hash),
		size: Some(size),
		local_mtime: Some(0),
		..synced_shell(rel)
	}
}

fn remote_file(rel: &str, uuid: Uuid, hash: Blake3Hash, size: u64) -> RemoteNode {
	RemoteNode {
		rel_path: rel.to_string(),
		kind: NodeKind::File,
		remote_uuid: uuid,
		stable_uuid: Some(StableUuid::new_for_test(uuid)),
		content_hash: Some(hash),
		size,
		modified_millis: 0,
	}
}

/// A link to a directory inside the root that an earlier pass synced as a directory of its own:
/// its copy is not trashed, and nothing the remote holds under the link's name is downloaded
/// through the link into the real directory.
#[cfg(unix)]
#[test]
fn a_symlink_to_a_directory_inside_the_root_plans_nothing_under_the_link() {
	let root = scan_root("alias");
	std::fs::create_dir(root.join("real")).unwrap();
	std::fs::write(root.join("real").join("a.txt"), b"payload").unwrap();
	std::os::unix::fs::symlink(root.join("real"), root.join("link")).unwrap();
	let hash: Blake3Hash = blake3::hash(b"payload").into();
	let other: Blake3Hash = blake3::hash(b"remote only").into();

	let mut baseline = HashMap::new();
	let mut remote = Side::default();
	for dir in ["real", "link"] {
		let uuid = Uuid::new_v4();
		baseline.insert(
			dir.to_string(),
			BaselineEntry {
				kind: NodeKind::Dir,
				remote_uuid: Some(uuid),
				..synced_shell(dir)
			},
		);
		remote.insert(
			dir.to_string(),
			RemoteNode {
				rel_path: dir.to_string(),
				kind: NodeKind::Dir,
				remote_uuid: uuid,
				stable_uuid: None,
				content_hash: None,
				size: 0,
				modified_millis: 0,
			},
		);
		let file = format!("{dir}/a.txt");
		let uuid = Uuid::new_v4();
		baseline.insert(file.clone(), synced_file(&file, uuid, hash, 7));
		remote.insert(file.clone(), remote_file(&file, uuid, hash, 7));
	}
	// Something the remote gained under the link's name since.
	remote.insert(
		"link/new.txt".to_string(),
		remote_file("link/new.txt", Uuid::new_v4(), other, 11),
	);

	let actions = planned_over_scan(&root, &baseline, &remote.whole());
	assert!(
		actions.is_empty(),
		"no deletion of the link's synced copy, no download through the link: {actions:?}"
	);

	std::fs::remove_dir_all(&root).ok();
}

/// The synced directory and file rows, and the remote items, of `dirs` each holding `a.txt` as
/// `payload`, as a pass that synced each of them left them.
#[cfg(unix)]
fn synced_dirs_holding_a_file(
	dirs: &[&str],
	payload: &[u8],
) -> (HashMap<String, BaselineEntry>, Side<RemoteNode>) {
	let hash: Blake3Hash = blake3::hash(payload).into();
	let size = u64::try_from(payload.len()).unwrap();
	let mut baseline = HashMap::new();
	let mut remote = Side::default();
	for dir in dirs {
		let uuid = Uuid::new_v4();
		baseline.insert((*dir).to_string(), dir_row(dir, uuid));
		remote.insert((*dir).to_string(), remote_dir(dir, uuid));
		let file = format!("{dir}/a.txt");
		let uuid = Uuid::new_v4();
		baseline.insert(file.clone(), synced_file(&file, uuid, hash, size));
		remote.insert(file.clone(), remote_file(&file, uuid, hash, size));
	}
	(baseline, remote)
}

/// Two links to one directory outside the root that an earlier pass (before the scan walked such
/// a directory once) uploaded twice: the smaller tracked link keeps syncing it, and the other's
/// copy is neither trashed nor fed through the link.
#[cfg(unix)]
#[test]
fn a_second_link_to_a_directory_outside_the_root_plans_nothing_under_the_link() {
	let root = scan_root("outside_alias");
	let outside = scan_root("outside_target");
	std::fs::write(outside.join("a.txt"), b"payload").unwrap();
	std::os::unix::fs::symlink(&outside, root.join("a")).unwrap();
	std::os::unix::fs::symlink(&outside, root.join("b")).unwrap();
	let (baseline, mut remote) = synced_dirs_holding_a_file(&["a", "b"], b"payload");
	// Something the remote gained under the second link's name since.
	let other: Blake3Hash = blake3::hash(b"remote only").into();
	remote.insert(
		"b/new.txt".to_string(),
		remote_file("b/new.txt", Uuid::new_v4(), other, 11),
	);

	let actions = planned_over_scan_with_rows(&root, &baseline, &remote.whole());
	std::fs::remove_dir_all(&root).ok();
	std::fs::remove_dir_all(&outside).ok();

	assert!(
		actions.is_empty(),
		"no deletion of the second link's synced copy, no download through it: {actions:?}"
	);
}

/// A link made to a directory outside the root after another link to it synced: the synced link
/// keeps it, so nothing is uploaded a second time under the new one's smaller name.
#[cfg(unix)]
#[test]
fn a_new_link_to_a_synced_outside_directory_does_not_take_it_over() {
	let root = scan_root("outside_new_link");
	let outside = scan_root("outside_synced");
	std::fs::write(outside.join("a.txt"), b"payload").unwrap();
	std::os::unix::fs::symlink(&outside, root.join("z")).unwrap();
	std::os::unix::fs::symlink(&outside, root.join("a")).unwrap();
	let (baseline, remote) = synced_dirs_holding_a_file(&["z"], b"payload");

	let actions = planned_over_scan_with_rows(&root, &baseline, &remote.whole());
	std::fs::remove_dir_all(&root).ok();
	std::fs::remove_dir_all(&outside).ok();

	assert!(actions.is_empty(), "nothing uploads under `a`: {actions:?}");
}

/// Renaming an already-SYNCED file to a name the remote would reject must not read as a local
/// deletion. Nothing can be pushed under the new name — but the copy the remote already holds
/// is the user's data, and a rename is not a request to destroy it.
#[test]
fn renaming_a_synced_file_into_a_rejected_name_leaves_the_remote_copy_alone() {
	let root = scan_root("rename_file");
	// `report.txt` was synced; the user has just renamed it to ` report.txt`, whose leading
	// space the remote rejects.
	std::fs::write(root.join(" report.txt"), b"payload").unwrap();
	let hash: Blake3Hash = blake3::hash(b"payload").into();
	let uuid = Uuid::new_v4();

	let actions = planned_over_scan(
		&root,
		&HashMap::from([(
			"report.txt".to_string(),
			synced_file("report.txt", uuid, hash, 7),
		)]),
		&HashMap::from([(
			"report.txt".to_string(),
			remote_file("report.txt", uuid, hash, 7),
		)]),
	);
	assert!(
		actions.is_empty(),
		"a rename into a rejected name plans nothing at all — and above all no deletion of the \
			 remote copy: {actions:?}"
	);

	std::fs::remove_dir_all(&root).ok();
}

/// The same for a whole synced DIRECTORY: a remote directory deletion is recursive, so reading
/// the rename as a deletion would take the entire remote subtree with it.
#[test]
fn renaming_a_synced_dir_into_a_rejected_name_leaves_its_remote_subtree_alone() {
	let root = scan_root("rename_dir");
	// `docs/` was synced; the user has just renamed it to ` docs` (a leading space the remote
	// rejects), carrying its contents along.
	std::fs::create_dir_all(root.join(" docs")).unwrap();
	std::fs::write(root.join(" docs").join("a.txt"), b"payload").unwrap();
	let hash: Blake3Hash = blake3::hash(b"payload").into();
	let (dir_uuid, file_uuid) = (Uuid::new_v4(), Uuid::new_v4());

	let actions = planned_over_scan(
		&root,
		&HashMap::from([
			(
				"docs".to_string(),
				BaselineEntry {
					kind: NodeKind::Dir,
					remote_uuid: Some(dir_uuid),
					..synced_shell("docs")
				},
			),
			(
				"docs/a.txt".to_string(),
				synced_file("docs/a.txt", file_uuid, hash, 7),
			),
		]),
		&HashMap::from([
			(
				"docs".to_string(),
				RemoteNode {
					rel_path: "docs".to_string(),
					kind: NodeKind::Dir,
					remote_uuid: dir_uuid,
					stable_uuid: None,
					content_hash: None,
					size: 0,
					modified_millis: 0,
				},
			),
			(
				"docs/a.txt".to_string(),
				remote_file("docs/a.txt", file_uuid, hash, 7),
			),
		]),
	);
	assert!(
		!actions.iter().any(SyncAction::is_delete),
		"the remote subtree of a locally-renamed directory must survive: {actions:?}"
	);

	std::fs::remove_dir_all(&root).ok();
}

/// The streak only blocks once it reaches the threshold. Below the threshold the path is still
/// planned, so a transient failure is retried rather than parked.
#[test]
fn a_failure_streak_blocks_only_at_the_threshold() {
	const NOW: i64 = 1_800_000_000_000;
	for attempts in 0..MAX_PATH_FAILURES {
		assert!(
			!streak_blocks(&failure(attempts, NOW), NOW),
			"{attempts} failure(s) is under the threshold, so the path is still planned"
		);
	}
	assert!(streak_blocks(&failure(MAX_PATH_FAILURES, NOW), NOW));
}

/// An exhausted streak does not park its path for good: once its last failure is a retry
/// interval old the path is planned again, and the failure that attempt records dates the
/// streak anew, so it waits a whole interval more.
#[test]
fn an_exhausted_streak_is_retried_once_its_last_failure_is_an_interval_old() {
	const NOW: i64 = 1_800_000_000_000;
	let interval = i64::try_from(PATH_FAILURE_RETRY_INTERVAL.as_millis()).unwrap();
	let exhausted_at = NOW - interval;

	assert!(
		streak_blocks(&failure(MAX_PATH_FAILURES, exhausted_at), NOW - 1),
		"a millisecond short of the interval, the path is still parked"
	);
	assert!(
		!streak_blocks(&failure(MAX_PATH_FAILURES, exhausted_at), NOW),
		"a whole interval after the last failure, the path is tried again"
	);
	assert!(
		!streak_blocks(&failure(MAX_PATH_FAILURES + 5, exhausted_at - 1), NOW),
		"however long the streak, it is the age of its last failure that releases it"
	);

	// That retry failed: one more attempt, dated now, parks it for another interval.
	let rearmed = failure(MAX_PATH_FAILURES + 1, NOW);
	assert!(streak_blocks(&rearmed, NOW));
	assert!(streak_blocks(&rearmed, NOW + interval - 1));
	assert!(!streak_blocks(&rearmed, NOW + interval));

	assert!(
		streak_blocks(&failure(MAX_PATH_FAILURES, NOW + interval * 10), NOW),
		"a last failure dated after now (the clock stepped back) must not release the path"
	);
}

/// When a path whose streak ran out with a failure at `at` (unix millis) is tried again.
fn an_hour_after(at: i64) -> u64 {
	u64::try_from(at).unwrap() + 3_600_000
}

fn failure(attempts: u32, last_failure_at: i64) -> PathFailure {
	PathFailure {
		attempts,
		last_error: "boom".to_string(),
		last_failure_at,
		cause: SyncProblemCause::ServerError,
		mismatched: None,
	}
}

/// The version a download of the file `uuid` read when its content did not match its hash: the
/// file declaring `[2; 32]`, as every such file in these tests does.
fn bad_version(uuid: Uuid) -> MismatchedVersion {
	MismatchedVersion {
		remote_uuid: uuid,
		declared_hash: Blake3Hash::from([2; 32]),
	}
}

/// The mark a download of the file `uuid` leaves when its content did not match its hash (see
/// [`bad_version`]).
fn mismatch(uuid: Uuid) -> PathFailure {
	PathFailure {
		attempts: 1,
		last_error: "the content does not match its hash".to_string(),
		last_failure_at: 0,
		cause: SyncProblemCause::ContentMismatch,
		mismatched: Some(bad_version(uuid)),
	}
}

/// A two-way pass over a synced `keep.txt` and whatever else is given.
fn pass_beside_a_synced_file(
	rows: Vec<BaselineEntry>,
	mut local: Vec<LocalNode>,
	mut remote: RemoteView,
) -> Prepared {
	let keep = Uuid::from_u128(100);
	local.push(local_file("keep.txt", hash(1)));
	remote.nodes.insert(
		"keep.txt".to_string(),
		remote_file("keep.txt", keep, hash(1), 4),
	);
	let rows = rows
		.into_iter()
		.chain([file_row("keep.txt", keep, hash(1))])
		.map(|row| (row.rel_path.clone(), row))
		.collect();
	prepared(SyncMode::TwoWay, rows, local, remote, HashMap::new())
}

/// The paths of the failure streaks a pass of `prep` forgets, where `streaked` have one each, however
/// it reconciles.
fn forgotten(prep: &mut Prepared, streaked: &[&str]) -> Vec<String> {
	prep.streaks = streaked
		.iter()
		.map(|path| (path.to_string(), failure(3, 0)))
		.collect();
	let paths = |screened: Screened| -> Vec<String> {
		screened.settled.into_iter().map(|(path, _)| path).collect()
	};
	let (_dir, stage) = Stage::in_temp_dir();
	let in_memory = paths(reconcile_and_screen(prep, screen_state(prep), || Ok(stage)).unwrap());
	if !prep.read.is_scoped() {
		let (_plan_dir, windowed) = screened_in_windows(prep);
		assert_eq!(paths(windowed), in_memory);
	}
	in_memory
}

/// A path neither side holds, or both hold alike, has nothing left to fail, whether or not it is
/// blocked, and whether or not that is on record yet. Nor has one the ignore rules hide.
#[test]
fn a_path_that_needs_nothing_any_more_has_its_failures_forgotten() {
	let streaked = [
		"keep.txt",
		"never synced.txt",
		"deleted.txt",
		"alike.txt",
		"hidden/in.txt",
	];
	let alike = Uuid::from_u128(1);
	let mut prep = pass_beside_a_synced_file(
		vec![file_row("deleted.txt", Uuid::from_u128(2), hash(2))],
		vec![local_file("alike.txt", hash(3))],
		view(
			vec![remote_file("alike.txt", alike, hash(3), 4)],
			Vec::new(),
			&[],
		),
	);
	prep.facts
		.ignored_local
		.insert("hidden".to_string(), by_root_file("hidden"));
	assert_eq!(forgotten(&mut prep, &streaked), streaked);

	prep.failures = streaked
		.map(|path| (path.to_string(), failure(3, i64::MAX)))
		.into();
	assert_eq!(forgotten(&mut prep, &streaked), streaked);
}

/// A path the pass plans anything for keeps its failures, though it may not run that: it is blocked
/// for them, or the guard holds it, or it waits for a decision.
#[test]
fn a_path_the_pass_plans_anything_for_keeps_its_failures() {
	let [file, dir] = [1, 2].map(Uuid::from_u128);
	let none = || view(Vec::new(), Vec::new(), &[]);
	let uploads = || pass_beside_a_synced_file(vec![], vec![local_file("a/x", hash(2))], none());
	let blocked = |path: &str| {
		let mut prep = uploads();
		prep.failures.insert(path.to_string(), failure(3, i64::MAX));
		prep
	};
	let deletion = || {
		pass_beside_a_synced_file(
			vec![dir_row("a", dir), file_row("a/x", file, hash(2))],
			vec![],
			view(
				vec![remote_dir("a", dir), remote_file("a/x", file, hash(2), 4)],
				Vec::new(),
				&[],
			),
		)
	};
	let mut held = deletion();
	held.record.first_pass_completed = false;
	let mut trashed = deletion();
	trashed.holds.trashed.extend([file, dir]);
	let mut moved = pass_beside_a_synced_file(
		vec![dir_row("a", dir), file_row("a/y", file, hash(2))],
		vec![local_dir("b"), local_file("b/y", hash(2))],
		view(
			vec![remote_dir("a", dir), remote_file("a/y", file, hash(2), 4)],
			Vec::new(),
			&[],
		),
	);
	moved.fold_dir_moves().unwrap();
	assert_eq!(moved.dir_moves.len(), 1);
	for (why, mut prep) in [
		("an upload", uploads()),
		("an upload its failures block", blocked("a/x")),
		("an upload a failure above it blocks", blocked("a")),
		("a deletion", deletion()),
		("a held deletion", held),
		("a deletion the cache has yet to show", trashed),
		("a directory move", moved),
		(
			"a download",
			pass_beside_a_synced_file(
				vec![],
				vec![],
				view(
					vec![remote_dir("a", dir), remote_file("a/x", file, hash(2), 4)],
					Vec::new(),
					&[],
				),
			),
		),
		(
			"a conflict",
			pass_beside_a_synced_file(
				vec![],
				vec![local_dir("a"), local_file("a/x", hash(2))],
				view(
					vec![remote_dir("a", dir), remote_file("a/x", file, hash(3), 4)],
					Vec::new(),
					&[],
				),
			),
		),
		(
			"a conflict above it",
			pass_beside_a_synced_file(
				vec![],
				vec![local_file("a", hash(2))],
				view(
					vec![remote_dir("a", dir), remote_file("a/x", file, hash(3), 4)],
					Vec::new(),
					&[],
				),
			),
		),
		(
			"an upload under another case",
			pass_beside_a_synced_file(vec![], vec![local_file("A/X", hash(2))], none()),
		),
	] {
		assert_eq!(
			forgotten(&mut prep, &["a/x", "gone.txt"]),
			["gone.txt"],
			"{why}"
		);
	}
}

/// What the pass left undecided may be at the path, so its failures stay.
#[test]
fn a_path_the_pass_leaves_alone_keeps_its_failures() {
	let path = || "a".to_string();
	let empty = || pass_beside_a_synced_file(vec![], vec![], view(Vec::new(), Vec::new(), &[]));
	let with = |change: fn(&mut Prepared, String)| {
		let mut prep = empty();
		change(&mut prep, path());
		prep
	};
	for (why, mut prep) in [
		(
			"a name the cloud rejects",
			with(|prep, at| {
				prep.facts.invalid_names.insert(at, "bad".to_string());
			}),
		),
		(
			"an alias",
			with(|prep, at| {
				prep.facts.aliased_dirs.insert(at, "other".to_string());
			}),
		),
		(
			"a synced item out of the view",
			with(|prep, at| {
				prep.facts
					.unknown_remote
					.insert(at, UnsyncableReason::RemoteUndecodable);
			}),
		),
		(
			"local rules not read",
			with(|prep, at| {
				prep.facts.ignore_blocked.insert(at);
			}),
		),
		(
			"the cloud's rules not read",
			with(|prep, at| {
				prep.remote_blocked.insert(at);
			}),
		),
		(
			"a local collision",
			with(|prep, _| prep.local_scan.collisions.extend(["A".to_string()])),
		),
		(
			"a cloud collision",
			with(|prep, _| prep.remote_view.collisions.extend(["A".to_string()])),
		),
		(
			"a name listed twice",
			with(|prep, at| {
				prep.holds.held_remote.insert(at);
			}),
		),
	] {
		assert_eq!(
			forgotten(&mut prep, &["a/x", "gone.txt"]),
			["gone.txt"],
			"{why}"
		);
	}
	let mut whole_pair = with(|prep, _| {
		prep.remote_blocked.insert(String::new());
	});
	assert!(forgotten(&mut whole_pair, &["a/x"]).is_empty());
}

/// A pass over a synced file beside which the cloud holds an item that cannot be synced for `reason`,
/// named by `rel_path`.
fn pass_beside_a_skipped_item(rel_path: &str, reason: UnsyncableReason) -> Prepared {
	let skipped = plan::SkippedRemote {
		remote_uuid: Uuid::from_u128(1),
		stable_uuid: None,
		rel_path: rel_path.to_string(),
		path_is_dir: true,
		reason,
	};
	pass_beside_a_synced_file(vec![], vec![], view(vec![], vec![skipped], &[]))
}

/// An item of the cloud that cannot be decoded or placed may be at any path, for good, and so is none
/// to wait for.
#[test]
fn an_item_that_may_be_anywhere_keeps_no_failures() {
	for mut prep in [
		pass_beside_a_skipped_item("", UnsyncableReason::RemoteUndecodable),
		pass_beside_a_skipped_item("a", UnsyncableReason::RemoteUndecodable),
		pass_beside_a_skipped_item("gone.txt", UnsyncableReason::RemoteBrokenParent),
	] {
		assert_eq!(prep.facts.never_synced_remote.len(), 1);
		let streaked = ["a/x", "gone.txt"];
		assert_eq!(forgotten(&mut prep, &streaked), streaked);
		let failed = streaked.map(|path| problem_of(Kind::Action, path));
		assert_eq!(found_ended(&prep, &[], &failed).len(), 2);
	}
}

/// A side that is wholly empty is what becomes of one a pair backs up from, and says as much of its
/// paths as any.
#[test]
fn an_emptied_backup_still_has_failures_to_forget() {
	for mode in [SyncMode::LocalBackup, SyncMode::RemoteBackup] {
		let mut prep = pass_beside_a_synced_file(vec![], vec![], view(Vec::new(), Vec::new(), &[]));
		prep.record.mode = mode;
		if mode == SyncMode::LocalBackup {
			prep.local_scan.nodes = Vec::<(String, LocalNode)>::new().into_iter().collect();
		} else {
			prep.remote_view.nodes = Vec::<(String, RemoteNode)>::new().into_iter().collect();
			prep.remote_emptied = true;
		}
		assert_eq!(forgotten(&mut prep, &["d/x"]), ["d/x"], "{mode:?}");
		let failed = [
			problem_of(Kind::Unread, "d/x"),
			problem_of(Kind::Cloud, "e"),
		];
		assert_eq!(found_ended(&prep, &[], &failed).len(), 2, "{mode:?}");
		assert!(read_extent(&prep).checked_at_ms.is_some(), "{mode:?}");
	}
}

/// Only a read of everything that can be believed says that a path needs nothing.
#[test]
fn a_read_that_cannot_be_believed_forgets_no_failures() {
	let with = |change: fn(&mut Prepared)| {
		let mut prep = pass_beside_a_synced_file(vec![], vec![], view(Vec::new(), Vec::new(), &[]));
		change(&mut prep);
		prep
	};
	assert_eq!(forgotten(&mut with(|_| {}), &["d/x"]), ["d/x"]);
	for (why, mut prep) in [
		(
			"change-scoped",
			with(|prep| prep.read = PassRead::Scoped(BTreeSet::from(["d/x".to_string()]))),
		),
		("unconverged", with(|prep| prep.remote_converged = false)),
		("an emptied cloud", with(|prep| prep.remote_emptied = true)),
		(
			"an emptied local root",
			with(|prep| {
				prep.local_scan.nodes = Vec::<(String, LocalNode)>::new().into_iter().collect()
			}),
		),
		("cut short", with(|prep| prep.local_scan.complete = false)),
	] {
		assert!(forgotten(&mut prep, &["d/x"]).is_empty(), "{why}");
	}
	let read = || with(|_| {});
	for (unread, expected) in [
		("", vec![]),
		("d", vec!["other/x"]),
		("D/X", vec!["other/x"]),
		("d/x/in", vec!["other/x"]),
		("d/y", vec!["d/x", "other/x"]),
	] {
		assert_eq!(
			forgotten(&mut incomplete(read(), &[unread]), &["d/x", "other/x"]),
			expected,
			"{unread:?}"
		);
	}
}

/// A pass that did not run to its end, or whose pair is paused, leaves every failure as it was.
#[tokio::test]
async fn a_pass_cut_short_forgets_no_failures() {
	let (_root, engine, pair, path) = engine_with_pair("settled_cut_short").await;
	let store = engine.pair_store(pair).await.unwrap();
	locked(&store)
		.record_failure(pair, "gone.txt", "boom", SyncProblemCause::Unknown, 1_000)
		.unwrap();
	let streaks: Vec<_> = locked(&store).failures(pair).unwrap().into_iter().collect();
	let gate = engine.pass_gate(pair).await.unwrap();
	let halted = SyncReport {
		halted: Some(super::super::HaltReason::RemoteUnavailable),
		halted_by: Some(apply_support::halt_failure(
			crate::sync_engine::HaltReason::RemoteUnavailable,
		)),
		..SyncReport::default()
	};
	let interrupted = SyncReport {
		interrupted: 1,
		..SyncReport::default()
	};
	let lock_failed = SyncReport {
		lock_failed: Some(lock_failure()),
		..SyncReport::default()
	};
	for mut report in [halted, interrupted, lock_failed] {
		engine
			.forget_settled(pair, &store, &gate, streaks.clone(), &mut report)
			.await;
		assert_eq!(
			locked(&store).failures(pair).unwrap().len(),
			1,
			"{report:?}"
		);
	}

	engine.pause_pair(pair).await.unwrap();
	let mut report = SyncReport::default();
	engine
		.forget_settled(pair, &store, &gate, streaks.clone(), &mut report)
		.await;
	assert_eq!(locked(&store).failures(pair).unwrap().len(), 1, "paused");

	engine.resume_pair(pair).await.unwrap();
	engine
		.forget_settled(pair, &store, &gate, streaks, &mut report)
		.await;
	assert_eq!(locked(&store).failures(pair).unwrap(), HashMap::new());

	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// A pair of a synced `reverted.txt`, which failed until it was blocked, as did `deleted.txt` and
/// `never synced.txt`, which neither side holds. Only the cache's `converged` view can be believed.
async fn pair_of_paths_that_failed(
	dir: &Path,
	converged: bool,
) -> (SyncEngine, PairId, SharedStore, Arc<()>) {
	let (engine, pair, cache, _reach, _catch_ups, registered) =
		a_pair_whose_cache_socket_is_down(dir, SyncMode::TwoWay).await;
	let [account, reverted] = [1, 2].map(Uuid::from_u128);
	let synced = Blake3Hash::from(*blake3::hash(b"synced").as_bytes());
	let mut state = CacheState::new_on_path(&cache, account);
	let file = CacheableFile {
		hash: Some(synced),
		..cacheable_file(reverted, account, "reverted.txt")
	};
	state.upsert_files([&file].into_iter()).unwrap();
	state.add_converged_roots(&[account]).unwrap();
	if converged {
		state.set_watermark(1).unwrap();
	}
	drop(state);
	std::fs::write(dir.join("local").join("reverted.txt"), b"synced").unwrap();
	let store = engine.pair_store(pair).await.unwrap();
	{
		let store = locked(&store);
		store
			.upsert_entry(pair, &file_row("reverted.txt", reverted, synced))
			.unwrap();
		let now = Utc::now().timestamp_millis();
		for path in ["reverted.txt", "deleted.txt", "never synced.txt"] {
			for _ in 0..3 {
				store
					.record_failure(pair, path, "no", SyncProblemCause::AccessDenied, now)
					.unwrap();
			}
		}
	}
	(engine, pair, store, registered)
}

/// A pair whose failed paths all need nothing any more is idle after the pass that finds so, with
/// none of them on record or reported.
#[tokio::test]
async fn a_pair_whose_failed_paths_need_nothing_any_more_is_idle() {
	let dir = tempfile::tempdir().unwrap();
	let (engine, pair, store, _registered) = pair_of_paths_that_failed(dir.path(), true).await;
	let changes = engine.pair_changes(pair).await;
	watched(&changes);

	let report = engine.sync_once(pair).await.unwrap();

	assert_eq!(locked(&store).failures(pair).unwrap(), HashMap::new());
	assert_eq!(report.unsyncable, []);
	assert_eq!(report.problems, []);
	assert!(changes.is_idle());
}

/// A synced file that failed until it was blocked, and is gone from both sides, is no longer on record
/// as synced either once its failures are forgotten.
#[tokio::test]
async fn a_blocked_file_deleted_on_both_sides_is_forgotten() {
	let dir = tempfile::tempdir().unwrap();
	let (engine, pair, store, _registered) = pair_of_paths_that_failed(dir.path(), true).await;
	locked(&store)
		.upsert_entry(pair, &file_row("deleted.txt", Uuid::from_u128(3), hash(1)))
		.unwrap();
	let changes = engine.pair_changes(pair).await;
	watched(&changes);

	engine.sync_once(pair).await.unwrap();
	assert_eq!(locked(&store).failures(pair).unwrap(), HashMap::new());
	engine.sync_once(pair).await.unwrap();
	assert!(
		!locked(&store)
			.baseline(pair)
			.unwrap()
			.contains_key("deleted.txt")
	);
	// The pass after one that applied anything looks at that again.
	engine.sync_once(pair).await.unwrap();
	assert!(changes.is_idle());
}

/// The cloud's view has not converged yet, so what it lacks may still come.
#[tokio::test]
async fn failures_stay_while_the_cloud_view_is_not_to_be_believed() {
	let dir = tempfile::tempdir().unwrap();
	let (engine, pair, store, _registered) = pair_of_paths_that_failed(dir.path(), false).await;

	let report = engine.sync_once(pair).await.unwrap();

	assert_eq!(locked(&store).failures(pair).unwrap().len(), 3);
	assert_eq!(report.unsyncable.len(), 3);
}

/// A synced `a.txt` holding `[1; 32]` on both sides, whose remote file is now `remote`: the
/// prepared pass, with `failures` as its marks.
fn edited_remotely(
	mode: SyncMode,
	remote: Vec<RemoteNode>,
	failures: HashMap<String, PathFailure>,
) -> Prepared {
	let (synced, hash) = (Uuid::from_u128(1), Blake3Hash::from([1; 32]));
	prepared(
		mode,
		HashMap::from([("a.txt".to_string(), file_row("a.txt", synced, hash))]),
		vec![local_file("a.txt", hash)],
		view(remote, Vec::new(), &[]),
		failures,
	)
}

/// A remote file whose download did not match its hash is skipped for as long as the remote
/// holds that version: no download, so nothing moves the local copy aside, and the pass reports
/// the path on its own.
#[test]
fn a_remote_file_that_did_not_match_its_hash_is_skipped_while_it_is_that_version() {
	let bad = Uuid::from_u128(2);
	let remote = || vec![remote_file("a.txt", bad, Blake3Hash::from([2; 32]), 4)];
	for mode in [SyncMode::TwoWay, SyncMode::RemoteToLocal] {
		let (unmarked, _) = run_prepared(edited_remotely(mode, remote(), HashMap::new()));
		assert_eq!(
			unmarked,
			vec![SyncAction::DownloadFile {
				rel_path: "a.txt".to_string(),
				remote_uuid: bad,
			}],
			"{mode:?}: without the mark the edit is pulled"
		);

		let mut prep = edited_remotely(
			mode,
			remote(),
			HashMap::from([("a.txt".to_string(), mismatch(bad))]),
		);
		prep.fold_dir_moves().unwrap();
		prep.release_changed_mismatches();
		let screened = screened_both(&mut prep);
		assert!(
			screened.decision.safe.is_empty(),
			"{mode:?}: {:?}",
			screened.decision.safe
		);
		assert!(
			screened.decision.held.is_empty(),
			"{mode:?}: {:?}",
			screened.decision.held
		);
		assert_eq!(
			screened.dropped, 0,
			"{mode:?}: the skipped download is owed by its mark, so it is no drop"
		);
		assert!(prep.released_mismatches.is_empty(), "{mode:?}");
		assert_eq!(
			prep.unsyncable(),
			vec![UnsyncablePath {
				rel_path: "a.txt".to_string(),
				reason: UnsyncableReason::RemoteContentHashMismatch {
					last_error: "the content does not match its hash".to_string(),
				},
			}],
			"{mode:?}"
		);
	}
}

/// A failure streak that blocks a path still counts the action it drops, which is what tells the
/// skip of a hash mismatch apart.
#[test]
fn a_blocking_failure_streak_still_counts_the_action_it_drops() {
	let mut prep = edited_remotely(
		SyncMode::TwoWay,
		vec![remote_file(
			"a.txt",
			Uuid::from_u128(2),
			Blake3Hash::from([2; 32]),
			4,
		)],
		HashMap::from([(
			"a.txt".to_string(),
			failure(MAX_PATH_FAILURES, Utc::now().timestamp_millis()),
		)]),
	);
	prep.fold_dir_moves().unwrap();
	prep.release_changed_mismatches();
	let screened = screened_both(&mut prep);
	assert!(
		screened.decision.safe.is_empty(),
		"{:?}",
		screened.decision.safe
	);
	assert_eq!(screened.dropped, 1);
}

/// A local file the remote one never synced with stays exactly where it is while the remote file
/// is the version that did not match: it is neither uploaded over the remote file, nor moved aside
/// for a download, nor held as a conflict.
#[test]
fn an_unsynced_local_copy_is_left_alone_while_the_remote_file_does_not_match_its_hash() {
	let bad = Uuid::from_u128(2);
	for mode in [
		SyncMode::TwoWay,
		SyncMode::RemoteToLocal,
		SyncMode::RemoteBackup,
	] {
		let mut prep = prepared(
			mode,
			HashMap::new(),
			vec![local_file("a.txt", Blake3Hash::from([1; 32]))],
			view(
				vec![remote_file("a.txt", bad, Blake3Hash::from([2; 32]), 4)],
				Vec::new(),
				&[],
			),
			HashMap::from([("a.txt".to_string(), mismatch(bad))]),
		);
		prep.fold_dir_moves().unwrap();
		prep.release_changed_mismatches();
		let screened = screened_both(&mut prep);
		assert!(
			screened.decision.safe.is_empty(),
			"{mode:?}: {:?}",
			screened.decision.safe
		);
		assert!(
			screened.decision.held.is_empty(),
			"{mode:?}: {:?}",
			screened.decision.held
		);
		assert!(
			screened.conflicts.is_empty(),
			"{mode:?}: {:?}",
			screened.conflicts
		);
	}
}

/// A new version of the remote file ends the skip: the pass plans the path as if it had never
/// been marked, and hands the mark over to be forgotten.
#[test]
fn a_new_version_of_the_remote_file_ends_the_skip() {
	let (bad, fixed) = (Uuid::from_u128(2), Uuid::from_u128(3));
	let remote = || vec![remote_file("a.txt", fixed, Blake3Hash::from([3; 32]), 4)];
	let (unmarked, _) = run_prepared(edited_remotely(SyncMode::TwoWay, remote(), HashMap::new()));
	let mut prep = edited_remotely(
		SyncMode::TwoWay,
		remote(),
		HashMap::from([("a.txt".to_string(), mismatch(bad))]),
	);
	prep.fold_dir_moves().unwrap();
	prep.release_changed_mismatches();
	assert_eq!(
		prep.released_mismatches,
		vec![("a.txt".to_string(), bad_version(bad))]
	);
	assert!(prep.unsyncable().is_empty());
	let screened = screened_both(&mut prep);
	assert_eq!(
		screened.decision.safe,
		vec![SyncAction::DownloadFile {
			rel_path: "a.txt".to_string(),
			remote_uuid: fixed,
		}]
	);
	assert_eq!(screened.decision.safe, unmarked);
}

/// So does a new hash declared for the same file, as a metadata edit declares one without a new
/// uuid: that version may well match its content.
#[test]
fn a_new_declared_hash_for_the_same_remote_file_ends_the_skip() {
	let bad = Uuid::from_u128(2);
	let remote = || vec![remote_file("a.txt", bad, Blake3Hash::from([3; 32]), 4)];
	let (unmarked, _) = run_prepared(edited_remotely(SyncMode::TwoWay, remote(), HashMap::new()));
	let mut prep = edited_remotely(
		SyncMode::TwoWay,
		remote(),
		HashMap::from([("a.txt".to_string(), mismatch(bad))]),
	);
	prep.fold_dir_moves().unwrap();
	prep.release_changed_mismatches();
	assert_eq!(
		prep.released_mismatches,
		vec![("a.txt".to_string(), bad_version(bad))]
	);
	assert!(prep.unsyncable().is_empty());
	let screened = screened_both(&mut prep);
	assert_eq!(
		screened.decision.safe,
		vec![SyncAction::DownloadFile {
			rel_path: "a.txt".to_string(),
			remote_uuid: bad,
		}]
	);
	assert_eq!(screened.decision.safe, unmarked);
}

/// Nothing at the path ends the skip only when the view can be believed about an absence: one
/// that never converged or came back wholly empty, or a path it holds back or knows to be out of
/// it, says nothing about the remote file, so the mark stands and nothing is forgotten.
#[test]
fn a_remote_file_missing_from_a_view_not_trusted_for_absences_keeps_its_mark() {
	let bad = Uuid::from_u128(2);
	for (why, path) in [
		("unconverged", "a.txt"),
		("emptied", "a.txt"),
		("held", "a.txt"),
		("unknown", "a.txt"),
		("under a held directory", "docs/a.txt"),
		("under an unknown directory", "docs/a.txt"),
	] {
		let mut prep = edited_remotely(
			SyncMode::TwoWay,
			Vec::new(),
			HashMap::from([(path.to_string(), mismatch(bad))]),
		);
		match why {
			"unconverged" => prep.remote_converged = false,
			"emptied" => prep.remote_emptied = true,
			"held" => prep.holds.held_remote = BTreeSet::from(["a.txt".to_string()]),
			"unknown" => {
				prep.facts.unknown_remote =
					BTreeMap::from([("a.txt".to_string(), UnsyncableReason::RemoteUndecodable)]);
			}
			"under an unknown directory" => {
				prep.facts.unknown_remote =
					BTreeMap::from([("docs".to_string(), UnsyncableReason::RemoteUndecodable)]);
			}
			_ => prep.holds.held_remote = BTreeSet::from(["docs".to_string()]),
		}
		prep.release_changed_mismatches();
		assert!(prep.released_mismatches.is_empty(), "{why}");
		assert_eq!(
			prep.failures[path].mismatched,
			Some(bad_version(bad)),
			"{why}"
		);
	}

	// The same absence in a view that can be believed ends it.
	let mut prep = edited_remotely(
		SyncMode::TwoWay,
		Vec::new(),
		HashMap::from([("a.txt".to_string(), mismatch(bad))]),
	);
	prep.release_changed_mismatches();
	assert_eq!(
		prep.released_mismatches,
		vec![("a.txt".to_string(), bad_version(bad))]
	);
}

/// A path whose download did not match its hash this pass keeps the mark the download left, even
/// when another action at the path landed and would end its streak (a type flip's deletion of what
/// the download replaces), while an action that landed at any other path ends that path's streak.
#[test]
fn a_streak_is_not_ended_at_a_path_whose_download_did_not_match_its_hash() {
	let bad = Uuid::from_u128(2);
	let report = SyncReport {
		landed: vec!["a.txt".to_string(), "b.txt".to_string(), "docs".to_string()],
		mismatched: vec![MismatchedDownload {
			rel_path: "a.txt".to_string(),
			version: bad_version(bad),
			error: Arc::new(Error::custom(
				ErrorKind::Internal,
				"the content does not match its hash".to_owned(),
			)),
		}],
		..SyncReport::default()
	};
	let ends = vec![
		("a.txt".to_string(), "a.txt".to_string()),
		("b.txt".to_string(), "b.txt".to_string()),
		("docs".to_string(), "a.txt".to_string()),
		("docs".to_string(), "docs/c.txt".to_string()),
	];
	assert_eq!(
		cleared_streaks(ends, &report),
		vec!["b.txt".to_string(), "docs/c.txt".to_string()]
	);
}

/// So does the remote file going away, or becoming a directory: the path is planned as if it had
/// never been marked.
#[test]
fn a_remote_file_that_goes_away_ends_the_skip() {
	let bad = Uuid::from_u128(2);
	for remote in [Vec::new(), vec![remote_dir("a.txt", bad)]] {
		let (unmarked, _) = run_prepared(edited_remotely(
			SyncMode::TwoWay,
			remote.clone(),
			HashMap::new(),
		));
		let (marked, unsyncable) = run_prepared(edited_remotely(
			SyncMode::TwoWay,
			remote.clone(),
			HashMap::from([("a.txt".to_string(), mismatch(bad))]),
		));
		assert_eq!(marked, unmarked, "{remote:?}");
		assert!(!marked.is_empty(), "{remote:?}");
		assert!(unsyncable.is_empty(), "{remote:?}: {unsyncable:?}");
	}
}

/// A change-scoped pass that does not decide the marked path read nothing new of it, so the mark
/// stands, whatever its view derived there.
#[test]
fn a_change_scoped_pass_that_does_not_decide_the_path_keeps_its_mark() {
	let (bad, fixed) = (Uuid::from_u128(2), Uuid::from_u128(3));
	let mut prep = edited_remotely(
		SyncMode::TwoWay,
		vec![remote_file("a.txt", fixed, Blake3Hash::from([3; 32]), 4)],
		HashMap::from([("a.txt".to_string(), mismatch(bad))]),
	);
	prep.read = PassRead::Scoped(BTreeSet::from(["b.txt".to_string()]));
	prep.release_changed_mismatches();
	assert!(prep.released_mismatches.is_empty());
	assert_eq!(prep.failures["a.txt"].mismatched, Some(bad_version(bad)));

	prep.read = PassRead::Scoped(BTreeSet::from(["a.txt".to_string()]));
	prep.release_changed_mismatches();
	assert_eq!(
		prep.released_mismatches,
		vec![("a.txt".to_string(), bad_version(bad))]
	);
	assert!(prep.failures.is_empty());
}

/// A mode that never downloads has no use for the mark: it lets go of it, for a real pass to
/// forget, and plans the path exactly as it would unmarked, whether or not the local file changed
/// and whether or not any pass ever synced it.
#[test]
fn an_upload_only_mode_uploads_over_a_remote_file_that_did_not_match_its_hash() {
	let bad = Uuid::from_u128(2);
	let remote = || vec![remote_file("a.txt", bad, Blake3Hash::from([2; 32]), 4)];
	let synced_row = || {
		HashMap::from([(
			"a.txt".to_string(),
			file_row("a.txt", Uuid::from_u128(1), Blake3Hash::from([1; 32])),
		)])
	};
	for mode in [SyncMode::LocalToRemote, SyncMode::LocalBackup] {
		for (why, rows, content) in [
			("unchanged", synced_row(), [1; 32]),
			("edited", synced_row(), [9; 32]),
			("never synced", HashMap::new(), [9; 32]),
		] {
			let pass = |failures| {
				prepared(
					mode,
					rows.clone(),
					vec![local_file("a.txt", Blake3Hash::from(content))],
					view(remote(), Vec::new(), &[]),
					failures,
				)
			};
			let (unmarked, _) = run_prepared(pass(HashMap::new()));
			let mut prep = pass(HashMap::from([("a.txt".to_string(), mismatch(bad))]));
			prep.fold_dir_moves().unwrap();
			prep.release_changed_mismatches();
			assert_eq!(
				prep.released_mismatches,
				vec![("a.txt".to_string(), bad_version(bad))],
				"{mode:?} {why}"
			);
			assert!(prep.holds.marked_exits.is_empty(), "{mode:?} {why}");
			assert!(prep.unsyncable().is_empty(), "{mode:?} {why}");
			let screened = screened_both(&mut prep);
			assert_eq!(
				screened.decision.safe,
				vec![SyncAction::UploadFile {
					rel_path: "a.txt".to_string(),
				}],
				"{mode:?} {why}"
			);
			assert_eq!(screened.decision.safe, unmarked, "{mode:?} {why}");
			assert_eq!(screened.dropped, 0, "{mode:?} {why}");
		}
	}
}

/// A synced `a.txt` holding `[1; 32]`, whose local file is now `local` and whose remote file is the
/// version [`bad_version`] of `Uuid::from_u128(2)`: the prepared pass, with the mark `failure`.
fn marked_pass(mode: SyncMode, local: Vec<LocalNode>, failure: PathFailure) -> Prepared {
	let (synced, hash) = (Uuid::from_u128(1), Blake3Hash::from([1; 32]));
	prepared(
		mode,
		HashMap::from([("a.txt".to_string(), file_row("a.txt", synced, hash))]),
		local,
		view(
			vec![remote_file(
				"a.txt",
				Uuid::from_u128(2),
				Blake3Hash::from([2; 32]),
				4,
			)],
			Vec::new(),
			&[],
		),
		HashMap::from([("a.txt".to_string(), failure)]),
	)
}

/// In two-way, a local edit made since the last sync goes up over the version that did not match
/// its hash, in the plain and the staged reconcile alike, instead of the conflict the two sides
/// that moved would otherwise make. The path is no longer reported, and its mark stays in the store
/// for the upload's landing to end, so nothing is handed over to be forgotten. A local file that
/// hashes to what the version declares replaces it too.
#[test]
fn a_local_edit_replaces_a_remote_file_that_did_not_match_its_hash() {
	let bad = Uuid::from_u128(2);
	let edited = || vec![local_file("a.txt", Blake3Hash::from([9; 32]))];

	let mut unmarked = marked_pass(SyncMode::TwoWay, edited(), mismatch(bad));
	unmarked.failures.clear();
	assert!(
		screened_both(&mut unmarked)
			.conflicts
			.iter()
			.any(|conflict| conflict.rel_path == "a.txt"),
		"without a mark, two sides that moved are a conflict"
	);

	for local in [
		edited(),
		vec![local_file("a.txt", Blake3Hash::from([2; 32]))],
	] {
		let mut prep = marked_pass(SyncMode::TwoWay, local, mismatch(bad));
		prep.fold_dir_moves().unwrap();
		prep.release_changed_mismatches();
		assert!(prep.released_mismatches.is_empty());
		assert!(prep.holds.marked_exits.contains_key("a.txt"));
		assert!(prep.unsyncable().is_empty());
		let screened = screened_both(&mut prep);
		assert_eq!(
			screened.decision.safe,
			vec![SyncAction::UploadFile {
				rel_path: "a.txt".to_string(),
			}]
		);
		assert!(screened.conflicts.is_empty(), "{:?}", screened.conflicts);
		assert_eq!(screened.dropped, 0);
	}
}

/// The change-scoped pass after the one whose download of `a.txt` (`Uuid::from_u128(2)`, declaring
/// `[2; 32]`) did not match its hash, as `prepare_scoped` builds it: the remote side carried from
/// `rows`, with the marked version placed in it from the cache, and the path decided.
fn scoped_marked_pass(
	mode: SyncMode,
	rows: HashMap<String, BaselineEntry>,
	local: Vec<LocalNode>,
) -> Prepared {
	let (bad, root) = (Uuid::from_u128(2), Uuid::from_u128(1_000));
	let mut prep = unplaced_scoped_marked_pass(mode, rows, local);
	let cached = RemoteItem {
		uuid: bad,
		parent: root,
		name: "a.txt".to_string(),
		stable_uuid: Some(StableUuid::new_for_test(bad)),
		hash: Some(Blake3Hash::from([2; 32])),
		size: 4,
		modified_millis: 0,
	};
	place_marked_versions(
		root,
		&mut prep.remote_view.nodes,
		&[("a.txt".to_string(), bad)],
		&mut |_| Ok(vec![cached.clone()]),
	)
	.unwrap();
	prep
}

/// [`scoped_marked_pass`] where the marked version could not be placed, so that the remote side is
/// only what `rows` record.
fn unplaced_scoped_marked_pass(
	mode: SyncMode,
	rows: HashMap<String, BaselineEntry>,
	local: Vec<LocalNode>,
) -> Prepared {
	let mut prep = prepared(
		mode,
		rows,
		local,
		view(Vec::new(), Vec::new(), &[]),
		HashMap::from([("a.txt".to_string(), mismatch(Uuid::from_u128(2)))]),
	);
	prep.remote_view.nodes = Side::carried();
	prep.read = PassRead::Scoped(BTreeSet::from(["a.txt".to_string()]));
	prep
}

/// A row for `a.txt` holding `[1; 32]`, recording version `Uuid::from_u128(1)`, with every field a
/// change-scoped pass needs to carry it.
fn carried_rows() -> HashMap<String, BaselineEntry> {
	let row = BaselineEntry {
		remote_modified: Some(0),
		..file_row("a.txt", Uuid::from_u128(1), Blake3Hash::from([1; 32]))
	};
	assert!(row.carryable());
	HashMap::from([("a.txt".to_string(), row)])
}

/// The skip a pass keeps at `a.txt`: nothing planned or dropped, nothing to forget, and the path
/// reported.
fn assert_stays_skipped(mut prep: Prepared, why: &str) {
	prep.release_changed_mismatches();
	assert!(prep.released_mismatches.is_empty(), "{why}");
	assert!(prep.holds.marked_exits.is_empty(), "{why}");
	assert_eq!(
		prep.unsyncable(),
		vec![UnsyncablePath {
			rel_path: "a.txt".to_string(),
			reason: UnsyncableReason::RemoteContentHashMismatch {
				last_error: "the content does not match its hash".to_string(),
			},
		}],
		"{why}"
	);
	let screened = reconcile_and_screen_resident(&prep, screen_state(&prep));
	assert!(
		screened.decision.safe.is_empty(),
		"{why}: {:?}",
		screened.decision.safe
	);
	assert!(
		screened.decision.held.is_empty(),
		"{why}: {:?}",
		screened.decision.held
	);
	assert!(
		screened.conflicts.is_empty(),
		"{why}: {:?}",
		screened.conflicts
	);
	assert_eq!(screened.dropped, 0, "{why}");
}

/// A change-scoped pass has no row to read a file with no synced version from, and the local copy
/// no sync recorded is left where it is, in every mode that downloads: not moved to the bin as a
/// file the remote deleted, nor uploaded as a new one over the damaged version.
#[test]
fn a_change_scoped_pass_with_no_row_leaves_an_unsynced_local_copy_alone() {
	for mode in [
		SyncMode::TwoWay,
		SyncMode::RemoteToLocal,
		SyncMode::RemoteBackup,
	] {
		let copy = vec![local_file("a.txt", Blake3Hash::from([9; 32]))];
		assert_stays_skipped(
			scoped_marked_pass(mode, HashMap::new(), copy),
			&format!("{mode:?}"),
		);
	}
}

/// A change-scoped pass over a synced file whose row records the version before the marked one
/// keeps the skip, the same as a pass that read both sides whole: no download of that older version
/// over a local edit, and the path stays reported rather than being downloaded and marked again by
/// each whole pass.
#[test]
fn a_change_scoped_pass_keeps_the_skip_of_a_file_whose_row_records_an_older_version() {
	let unchanged = || vec![local_file("a.txt", Blake3Hash::from([1; 32]))];
	let edited = || vec![local_file("a.txt", Blake3Hash::from([9; 32]))];
	for mode in [
		SyncMode::TwoWay,
		SyncMode::RemoteToLocal,
		SyncMode::RemoteBackup,
	] {
		assert_stays_skipped(
			scoped_marked_pass(mode, carried_rows(), unchanged()),
			&format!("{mode:?} unchanged"),
		);
	}
	for mode in [SyncMode::RemoteToLocal, SyncMode::RemoteBackup] {
		assert_stays_skipped(
			scoped_marked_pass(mode, carried_rows(), edited()),
			&format!("{mode:?} edited"),
		);
	}
}

/// A change-scoped pass and a dry run, which reads whole, decide alike: a two-way local edit goes up
/// over the marked version, replacing that version and not the older one the row records, so the
/// version is not read back as an interleaved edit.
#[test]
fn a_change_scoped_two_way_local_edit_replaces_the_marked_version() {
	let bad = Uuid::from_u128(2);
	let edited = || vec![local_file("a.txt", Blake3Hash::from([9; 32]))];
	let mut prep = scoped_marked_pass(SyncMode::TwoWay, carried_rows(), edited());
	prep.release_changed_mismatches();
	assert!(prep.released_mismatches.is_empty());
	assert_eq!(
		prep.holds.marked_exits.get("a.txt"),
		Some(&plan::MarkedExit::Upload)
	);
	assert!(prep.unsyncable().is_empty());
	assert_eq!(
		prep.remote_view
			.nodes
			.of(&prep.baseline)
			.at("a.txt")
			.map(|node| node.remote_uuid),
		Some(bad),
		"what the upload names as the version it replaces"
	);
	let screened = reconcile_and_screen_resident(&prep, screen_state(&prep));
	assert_eq!(
		screened.decision.safe,
		vec![SyncAction::UploadFile {
			rel_path: "a.txt".to_string(),
		}]
	);
	assert!(screened.conflicts.is_empty(), "{:?}", screened.conflicts);

	let mut dry = marked_pass(SyncMode::TwoWay, edited(), mismatch(bad));
	dry.release_changed_mismatches();
	assert_eq!(dry.holds.marked_exits, prep.holds.marked_exits);
}

/// A change-scoped pass of a mode that never downloads replaces a version that declares its local
/// file, and plans anything else as usual, against the marked version and not the row's.
#[test]
fn a_change_scoped_upload_only_pass_weighs_the_marked_version() {
	for mode in [SyncMode::LocalToRemote, SyncMode::LocalBackup] {
		let mut restoring = scoped_marked_pass(
			mode,
			carried_rows(),
			vec![local_file("a.txt", Blake3Hash::from([2; 32]))],
		);
		restoring.release_changed_mismatches();
		assert_eq!(
			restoring.holds.marked_exits.get("a.txt"),
			Some(&plan::MarkedExit::Upload),
			"{mode:?}"
		);
		assert!(restoring.released_mismatches.is_empty(), "{mode:?}");

		let mut other = scoped_marked_pass(
			mode,
			carried_rows(),
			vec![local_file("a.txt", Blake3Hash::from([9; 32]))],
		);
		other.release_changed_mismatches();
		assert!(other.holds.marked_exits.is_empty(), "{mode:?}");
		assert_eq!(
			other.released_mismatches,
			vec![("a.txt".to_string(), bad_version(Uuid::from_u128(2)))],
			"{mode:?}"
		);
		assert_eq!(
			reconcile_and_screen_resident(&other, screen_state(&other))
				.decision
				.safe,
			vec![SyncAction::UploadFile {
				rel_path: "a.txt".to_string(),
			}],
			"{mode:?}"
		);
	}
}

/// A carried view that could not place the marked version holds only what the row records, which
/// says nothing about the file, in any mode: neither that it changed nor that it is gone.
#[test]
fn a_change_scoped_view_without_the_marked_version_keeps_its_mark() {
	let edited = || vec![local_file("a.txt", Blake3Hash::from([9; 32]))];
	for mode in [
		SyncMode::TwoWay,
		SyncMode::RemoteToLocal,
		SyncMode::RemoteBackup,
		SyncMode::LocalToRemote,
		SyncMode::LocalBackup,
	] {
		for (why, rows) in [("row", carried_rows()), ("no row", HashMap::new())] {
			let mut prep = unplaced_scoped_marked_pass(mode, rows, edited());
			prep.release_changed_mismatches();
			assert!(prep.released_mismatches.is_empty(), "{mode:?} {why}");
			assert!(prep.holds.marked_exits.is_empty(), "{mode:?} {why}");
			assert_eq!(
				prep.failures["a.txt"].mismatched,
				Some(bad_version(Uuid::from_u128(2))),
				"{mode:?} {why}"
			);
			let screened = reconcile_and_screen_resident(&prep, screen_state(&prep));
			assert!(
				screened.decision.safe.is_empty() && screened.decision.held.is_empty(),
				"{mode:?} {why}: {:?} {:?}",
				screened.decision.safe,
				screened.decision.held
			);
			assert!(
				screened.conflicts.is_empty(),
				"{mode:?} {why}: {:?}",
				screened.conflicts
			);
		}
	}
}

/// What the real change-scoped read makes of a two-file pair whose `a.txt` was marked for version
/// `Uuid::from_u128(4)`, declaring `[2; 32]`, reaching the pass through its failure row as owed: the
/// cache lists that version only if `cached`, the store has `a.txt`'s row of version
/// `Uuid::from_u128(3)` only if `row`, and the local file holds `content`.
async fn read_of_a_marked_path(
	mode: SyncMode,
	row: bool,
	content: &[u8],
	cached: bool,
) -> Prepared {
	let dir = tempfile::tempdir().unwrap();
	let synced = b"synced";
	let local = dir.path().join("local");
	std::fs::create_dir(&local).unwrap();
	std::fs::write(local.join("a.txt"), content).unwrap();
	std::fs::write(local.join("keep.txt"), synced).unwrap();
	let (account, remote_root) = (Uuid::from_u128(1), Uuid::from_u128(2));
	let (bad, keep) = (Uuid::from_u128(4), Uuid::from_u128(5));
	let cache = dir.path().join("cache.db");
	let mut state = CacheState::new_on_path(&cache, account);
	state
		.upsert_dirs([&cacheable_dir(remote_root, account, "pair")].into_iter())
		.unwrap();
	let synced_hash = Blake3Hash::from(*blake3::hash(synced).as_bytes());
	let kept = CacheableFile {
		hash: Some(synced_hash),
		..cacheable_file(keep, remote_root, "keep.txt")
	};
	state.upsert_files([&kept].into_iter()).unwrap();
	if cached {
		let marked = CacheableFile {
			hash: Some(Blake3Hash::from([2; 32])),
			..cacheable_file(bad, remote_root, "a.txt")
		};
		state.upsert_files([&marked].into_iter()).unwrap();
	}
	state.add_converged_roots(&[remote_root]).unwrap();
	let client = Arc::new(offline_client());
	client.configure_cache(cache, |_| {}).await.unwrap();
	let engine = SyncEngine::open(client, dir.path().join("sync.db"))
		.await
		.unwrap();
	let (pair, _) = locked(&engine.control)
		.create_pair(local.to_str().unwrap(), remote_root, mode)
		.unwrap();
	let store = engine.pair_store(pair).await.unwrap();
	{
		let store = locked(&store);
		let carried_row = |rel: &str, uuid| BaselineEntry {
			remote_modified: Some(0),
			size: Some(6),
			..file_row(rel, uuid, synced_hash)
		};
		store
			.upsert_entry(pair, &carried_row("keep.txt", keep))
			.unwrap();
		if row {
			store
				.upsert_entry(pair, &carried_row("a.txt", Uuid::from_u128(3)))
				.unwrap();
		}
		store
			.record_mismatch(
				pair,
				"a.txt",
				MismatchedVersion {
					remote_uuid: bad,
					declared_hash: Blake3Hash::from([2; 32]),
				},
				"the content does not match its hash",
				0,
			)
			.unwrap();
	}
	engine.carried.lock().await.insert(
		pair,
		PairCarry {
			facts: PairFacts::default(),
			remote_converged: true,
			scan_complete: true,
			scan_gaps: ScanGaps::default(),
		},
	);
	let changes = engine.pair_changes(pair).await;
	changes.note_tree_size(2);
	watched(&changes);
	changes.note_owed(["a.txt"]);
	let mut scope = changes.take();
	let converged = engine
		.client
		.sync_root_converged(remote_root)
		.await
		.unwrap()
		.unwrap();
	let mut prep = engine
		.read_pass(
			pair,
			Some(ScopedRead {
				scope: &mut scope,
				converged,
			}),
			Seeding::Write,
			&Arc::new(WalkProgress::default()),
		)
		.await
		.unwrap();
	// This cache has taken no drive message, which a whole read of it reads as not converged.
	prep.remote_converged = true;
	prep.release_changed_mismatches();
	prep
}

/// The real read of a change-scoped pass, from the store and a cache file: every shape of a marked
/// path keeps its skip, with the marked version in the view and without reading both sides.
#[tokio::test]
async fn a_change_scoped_read_keeps_the_skip_of_a_marked_path() {
	let synced = b"synced".as_slice();
	for (why, mode, row) in [
		("no row, pulling", SyncMode::RemoteToLocal, false),
		("no row, two-way", SyncMode::TwoWay, false),
		("row, pulling", SyncMode::RemoteToLocal, true),
		("row, two-way", SyncMode::TwoWay, true),
	] {
		let prep = read_of_a_marked_path(mode, row, synced, true).await;
		assert!(prep.read.is_scoped(), "{why}: {:?}", prep.read);
		assert!(prep.released_mismatches.is_empty(), "{why}");
		assert_eq!(
			prep.remote_view
				.nodes
				.of(&prep.baseline)
				.at("a.txt")
				.map(|node| node.remote_uuid),
			Some(Uuid::from_u128(4)),
			"{why}"
		);
		assert_eq!(
			prep.unsyncable()
				.into_iter()
				.map(|path| path.rel_path)
				.collect::<Vec<_>>(),
			["a.txt"],
			"{why}"
		);
		let screened = reconcile_and_screen_resident(&prep, screen_state(&prep));
		assert!(
			screened.decision.safe.is_empty() && screened.decision.held.is_empty(),
			"{why}: {:?} {:?}",
			screened.decision.safe,
			screened.decision.held
		);
		assert!(screened.conflicts.is_empty(), "{why}");
		assert_eq!(screened.dropped, 0, "{why}");
	}
}

/// The real read of a change-scoped pass also reaches a two-way local edit's exit, naming the marked
/// version as what it replaces, and a pulling mode's local edit stays a skip.
#[tokio::test]
async fn a_change_scoped_read_reaches_the_local_edit_exit() {
	let edited = b"edited".as_slice();
	let prep = read_of_a_marked_path(SyncMode::TwoWay, true, edited, true).await;
	assert!(prep.read.is_scoped());
	assert_eq!(
		prep.holds.marked_exits.get("a.txt"),
		Some(&plan::MarkedExit::Upload)
	);
	assert_eq!(
		prep.remote_view
			.nodes
			.of(&prep.baseline)
			.at("a.txt")
			.map(|node| node.remote_uuid),
		Some(Uuid::from_u128(4))
	);

	let pulling = read_of_a_marked_path(SyncMode::RemoteToLocal, true, edited, true).await;
	assert!(pulling.read.is_scoped());
	assert!(pulling.holds.marked_exits.is_empty());
	assert!(
		reconcile_and_screen_resident(&pulling, screen_state(&pulling))
			.decision
			.safe
			.is_empty()
	);
}

/// A marked version the cache no longer lists was deleted or replaced, which no row or delta can say
/// of a version nothing recorded. The pass that finds that reads both sides whole, which ends the
/// mark and plans what is really at the path. That is every pass after the removal was announced.
#[tokio::test]
async fn a_marked_version_gone_from_the_cache_makes_the_pass_read_whole_and_ends_the_skip() {
	let synced = b"synced".as_slice();
	for (why, row) in [("row", true), ("no row", false)] {
		let prep = read_of_a_marked_path(SyncMode::TwoWay, row, synced, false).await;
		assert!(!prep.read.is_scoped(), "{why}");
		assert_eq!(
			prep.released_mismatches,
			vec![(
				"a.txt".to_string(),
				MismatchedVersion {
					remote_uuid: Uuid::from_u128(4),
					declared_hash: Blake3Hash::from([2; 32]),
				}
			)],
			"{why}"
		);
		assert!(prep.unsyncable().is_empty(), "{why}");
	}
}

/// A mode that never downloads replaces a version whose declared hash is what the local file holds,
/// where its plan would otherwise read the two sides as agreeing and leave the damaged version on
/// the server. Its mark stays in the store until that upload lands, as a two-way edit's does.
#[test]
fn an_upload_only_mode_replaces_a_damaged_version_declaring_the_local_content() {
	let bad = Uuid::from_u128(2);
	let declared = Blake3Hash::from([2; 32]);
	let remote = || vec![remote_file("a.txt", bad, declared, 4)];
	let synced_row = || {
		HashMap::from([(
			"a.txt".to_string(),
			file_row("a.txt", Uuid::from_u128(1), Blake3Hash::from([1; 32])),
		)])
	};
	for mode in [SyncMode::LocalToRemote, SyncMode::LocalBackup] {
		for (why, rows) in [("synced", synced_row()), ("never synced", HashMap::new())] {
			let pass = |failures| {
				prepared(
					mode,
					rows.clone(),
					vec![local_file("a.txt", declared)],
					view(remote(), Vec::new(), &[]),
					failures,
				)
			};
			let (unmarked, _) = run_prepared(pass(HashMap::new()));
			assert_eq!(
				unmarked,
				vec![SyncAction::AdoptBaseline {
					rel_path: "a.txt".to_string(),
				}],
				"{mode:?} {why}: unmarked, the two sides agree"
			);

			let mut prep = pass(HashMap::from([("a.txt".to_string(), mismatch(bad))]));
			prep.fold_dir_moves().unwrap();
			prep.release_changed_mismatches();
			assert!(prep.released_mismatches.is_empty(), "{mode:?} {why}");
			assert!(prep.unsyncable().is_empty(), "{mode:?} {why}");
			let screened = screened_both(&mut prep);
			assert_eq!(
				screened.decision.safe,
				vec![SyncAction::UploadFile {
					rel_path: "a.txt".to_string(),
				}],
				"{mode:?} {why}"
			);
			assert_eq!(screened.dropped, 0, "{mode:?} {why}");
		}
	}
}

/// A two-way local edit goes up over a damaged version only while the account's own setting says it
/// keeps old versions. With versioning off the path is held as a conflict for the user, including a
/// local file that hashes to what the version declares, and the mark stays until that conflict is on
/// record.
#[test]
fn a_two_way_local_edit_is_held_as_a_conflict_unless_the_account_keeps_old_versions() {
	let bad = Uuid::from_u128(2);
	for (why, keeps_old) in [("on", true), ("off", false)] {
		for content in [[9; 32], [2; 32]] {
			let mut prep = marked_pass(
				SyncMode::TwoWay,
				vec![local_file("a.txt", Blake3Hash::from(content))],
				mismatch(bad),
			);
			prep.fold_dir_moves().unwrap();
			prep.release_changed_mismatches();
			prep.settle_marked_edits(Ok(keeps_old));
			assert!(prep.released_mismatches.is_empty(), "{why}");
			assert!(prep.unsyncable().is_empty(), "{why}");
			let screened = screened_both(&mut prep);
			if keeps_old {
				assert_eq!(
					screened.decision.safe,
					vec![SyncAction::UploadFile {
						rel_path: "a.txt".to_string(),
					}],
					"{why}"
				);
				assert!(screened.conflicts.is_empty(), "{why}");
			} else {
				assert!(
					screened.decision.safe.is_empty(),
					"{why}: {:?}",
					screened.decision.safe
				);
				assert_eq!(
					screened.conflicts,
					vec![PlannedConflict {
						rel_path: "a.txt".to_string(),
						local: Some(PlannedNodeKind::File),
						remote: Some(PlannedNodeKind::File),
						reason: ConflictReason::Diverged,
					}],
					"{why}"
				);
			}
		}
	}
}

/// The settings read's failure, as the pass is handed it.
fn unreadable_setting() -> Result<bool, Error> {
	Err(Error::custom(
		ErrorKind::Internal,
		"the settings did not load",
	))
}

/// A setting that could not be read decides nothing about a two-way local edit over a damaged
/// version, a file hashing to what it declares included: no upload and no conflict. The path stays
/// skipped with the row it had, whether or not a failure streak had reached its block, is reported
/// as the mismatch, is owed to the next pass, and counts as no dropped action, so that pass needs no
/// whole read for it.
#[test]
fn an_unreadable_versioning_setting_leaves_a_two_way_local_edit_skipped() {
	let bad = Uuid::from_u128(2);
	let streak = PathFailure {
		attempts: MAX_PATH_FAILURES,
		last_failure_at: Utc::now().timestamp_millis(),
		..mismatch(bad)
	};
	for failure in [mismatch(bad), streak] {
		for content in [[9; 32], [2; 32]] {
			let mut prep = marked_pass(
				SyncMode::TwoWay,
				vec![local_file("a.txt", Blake3Hash::from(content))],
				failure.clone(),
			);
			prep.fold_dir_moves().unwrap();
			prep.release_changed_mismatches();
			prep.settle_marked_edits(unreadable_setting());
			assert!(prep.holds.marked_exits.is_empty());
			assert!(prep.released_mismatches.is_empty());
			assert_eq!(prep.failures["a.txt"], failure);
			assert_eq!(
				prep.unsyncable(),
				vec![UnsyncablePath {
					rel_path: "a.txt".to_string(),
					reason: UnsyncableReason::RemoteContentHashMismatch {
						last_error: failure.last_error.clone(),
					},
				}]
			);
			assert_eq!(
				facts::carry_over(
					[],
					&[],
					&BTreeSet::new(),
					prep.failures.keys().map(String::as_str)
				)
				.collect::<Vec<_>>(),
				["a.txt"]
			);
			let screened = screened_both(&mut prep);
			assert!(
				screened.decision.safe.is_empty(),
				"{:?}",
				screened.decision.safe
			);
			assert!(
				screened.decision.held.is_empty(),
				"{:?}",
				screened.decision.held
			);
			assert!(screened.conflicts.is_empty(), "{:?}", screened.conflicts);
			assert_eq!(screened.dropped, 0);
		}
	}
}

/// The pass after a setting that could not be read asks again, and takes the exit the answer names.
#[test]
fn the_pass_after_an_unreadable_versioning_setting_takes_the_exit_the_setting_names() {
	let bad = Uuid::from_u128(2);
	let edited = || vec![local_file("a.txt", Blake3Hash::from([9; 32]))];
	let mut unread = marked_pass(SyncMode::TwoWay, edited(), mismatch(bad));
	unread.fold_dir_moves().unwrap();
	unread.release_changed_mismatches();
	unread.settle_marked_edits(unreadable_setting());
	let row = unread.failures.remove("a.txt").unwrap();

	let next_with = |keeps_old| {
		let mut next = marked_pass(SyncMode::TwoWay, edited(), row.clone());
		next.fold_dir_moves().unwrap();
		next.release_changed_mismatches();
		assert!(next.asks_whether_old_versions_are_kept());
		next.settle_marked_edits(Ok(keeps_old));
		assert!(next.unsyncable().is_empty());
		next
	};
	let uploading = screened_both(&mut next_with(true));
	assert_eq!(
		uploading.decision.safe,
		vec![SyncAction::UploadFile {
			rel_path: "a.txt".to_string(),
		}]
	);
	assert!(uploading.conflicts.is_empty());
	let holding = screened_both(&mut next_with(false));
	assert!(holding.decision.safe.is_empty());
	assert_eq!(
		holding.conflicts,
		vec![PlannedConflict {
			rel_path: "a.txt".to_string(),
			local: Some(PlannedNodeKind::File),
			remote: Some(PlannedNodeKind::File),
			reason: ConflictReason::Diverged,
		}]
	);
}

/// Only two-way asks for the account's versioning setting: an upload-only mode was chosen to
/// overwrite, and a pass with no edit over a damaged version makes no request.
#[test]
fn only_a_two_way_exit_asks_whether_the_account_keeps_old_versions() {
	let bad = Uuid::from_u128(2);
	let mut upload_only = marked_pass(
		SyncMode::LocalToRemote,
		vec![local_file("a.txt", Blake3Hash::from([2; 32]))],
		mismatch(bad),
	);
	upload_only.release_changed_mismatches();
	assert_eq!(
		upload_only.holds.marked_exits.get("a.txt"),
		Some(&plan::MarkedExit::Upload)
	);
	assert!(!upload_only.asks_whether_old_versions_are_kept());

	let mut edited = marked_pass(
		SyncMode::TwoWay,
		vec![local_file("a.txt", Blake3Hash::from([9; 32]))],
		mismatch(bad),
	);
	edited.release_changed_mismatches();
	assert!(edited.asks_whether_old_versions_are_kept());

	let mut unchanged = marked_pass(
		SyncMode::TwoWay,
		vec![local_file("a.txt", Blake3Hash::from([1; 32]))],
		mismatch(bad),
	);
	unchanged.release_changed_mismatches();
	assert!(!unchanged.asks_whether_old_versions_are_kept());
}

/// A conflict on record at the path ends the mark, on a whole and a change-scoped pass alike: the
/// row now says what the path waits for, and the pass reports the conflict rather than the skip.
#[test]
fn a_held_conflict_ends_the_mark_at_its_path() {
	let bad = Uuid::from_u128(2);
	let rows = || {
		HashMap::from([(
			"a.txt".to_string(),
			BaselineEntry {
				state: BaselineState::Conflicted,
				..carried_rows().remove("a.txt").unwrap()
			},
		)])
	};
	let edited = || vec![local_file("a.txt", Blake3Hash::from([9; 32]))];
	let passes = [
		prepared(
			SyncMode::TwoWay,
			rows(),
			edited(),
			view(
				vec![remote_file("a.txt", bad, Blake3Hash::from([2; 32]), 4)],
				Vec::new(),
				&[],
			),
			HashMap::from([("a.txt".to_string(), mismatch(bad))]),
		),
		unplaced_scoped_marked_pass(SyncMode::TwoWay, rows(), edited()),
	];
	for mut prep in passes {
		prep.release_changed_mismatches();
		assert_eq!(
			prep.released_mismatches,
			vec![("a.txt".to_string(), bad_version(bad))]
		);
		assert!(prep.unsyncable().is_empty());
		assert!(
			reconcile_and_screen_resident(&prep, screen_state(&prep))
				.conflicts
				.iter()
				.any(|conflict| conflict.rel_path == "a.txt")
		);
	}
}

/// A two-way pair holding a local edit of `a.txt` as a conflict over a remote version that did not
/// match its hash, as the pass that decided it leaves it on an account that keeps no old versions.
/// Nothing has run since, so the mark is still in the store beside the conflict. The pass's read and
/// its row are run on their own, with the setting's answer handed in: this client cannot read it,
/// and a whole pass starts a cache worker it cannot converge, so no dry run would plan after it.
/// With the directory everything is in and the cache, which must outlive the engine's reads.
async fn conflict_just_held_over_a_damaged_version()
-> (tempfile::TempDir, SyncEngine, PairId, PathBuf, CacheState) {
	let dir = tempfile::tempdir().unwrap();
	let local = dir.path().join("local");
	std::fs::create_dir(&local).unwrap();
	std::fs::write(local.join("a.txt"), DAMAGED_VERSION_EDIT).unwrap();
	let (account, remote_root) = (Uuid::from_u128(1), Uuid::from_u128(2));
	let (synced, bad) = (Uuid::from_u128(3), Uuid::from_u128(4));
	let cache = dir.path().join("cache.db");
	let mut state = CacheState::new_on_path(&cache, account);
	state
		.upsert_dirs([&cacheable_dir(remote_root, account, "pair")].into_iter())
		.unwrap();
	let marked = CacheableFile {
		hash: Some(Blake3Hash::from([2; 32])),
		..cacheable_file(bad, remote_root, "a.txt")
	};
	state.upsert_files([&marked].into_iter()).unwrap();
	state.add_converged_roots(&[remote_root]).unwrap();
	let client = Arc::new(offline_client());
	client.configure_cache(cache, |_| {}).await.unwrap();
	let engine = SyncEngine::open(client, dir.path().join("sync.db"))
		.await
		.unwrap();
	let (pair, _) = locked(&engine.control)
		.create_pair(local.to_str().unwrap(), remote_root, SyncMode::TwoWay)
		.unwrap();
	{
		let store = engine.pair_store(pair).await.unwrap();
		let store = locked(&store);
		let row = BaselineEntry {
			remote_modified: Some(0),
			size: Some(6),
			..file_row(
				"a.txt",
				synced,
				Blake3Hash::from(*blake3::hash(b"synced").as_bytes()),
			)
		};
		store.upsert_entry(pair, &row).unwrap();
		store
			.record_mismatch(pair, "a.txt", bad_version(bad), "does not match", 0)
			.unwrap();
	}

	let mut read = engine
		.read_pass(pair, None, Seeding::Preview, &Arc::default())
		.await
		.unwrap();
	read.release_changed_mismatches();
	read.settle_marked_edits(Ok(false));
	assert_eq!(
		reconcile_and_screen_resident(&read, screen_state(&read))
			.conflicts
			.iter()
			.map(|conflict| conflict.rel_path.as_str())
			.collect::<Vec<_>>(),
		["a.txt"]
	);
	apply::record_conflict(
		&engine.pair_store(pair).await.unwrap(),
		pair,
		"a.txt",
		read.local_scan
			.nodes
			.of(&read.baseline)
			.at("a.txt")
			.as_deref(),
		read.remote_view
			.nodes
			.of(&read.baseline)
			.at("a.txt")
			.as_deref(),
	)
	.await
	.unwrap();
	assert_eq!(
		marked_paths(&engine, pair).await,
		["a.txt"],
		"only the next pass forgets the mark"
	);
	(dir, engine, pair, local, state)
}

/// What the file holds in [`conflict_just_held_over_a_damaged_version`].
const DAMAGED_VERSION_EDIT: &[u8] = b"the edit made since the last sync";

/// The paths `pair`'s failure rows are at that carry a hash mismatch's mark.
async fn marked_paths(engine: &SyncEngine, pair: PairId) -> Vec<String> {
	let store = engine.pair_store(pair).await.unwrap();
	let mut marked: Vec<String> = locked(&store)
		.failures(pair)
		.unwrap()
		.into_iter()
		.filter(|(_, failure)| failure.mismatched.is_some())
		.map(|(path, _)| path)
		.collect();
	marked.sort_unstable();
	marked
}

/// What a dry run of `pair` plans, by kind and path, in path order.
async fn planned(engine: &SyncEngine, pair: PairId) -> Vec<(PlannedActionKind, String)> {
	let outcome = engine.plan_pair(pair).await.unwrap();
	assert_eq!(outcome.conflicts, [], "{outcome:?}");
	let mut planned: Vec<(PlannedActionKind, String)> = outcome
		.actions
		.into_iter()
		.map(|action| (action.kind, action.rel_path))
		.collect();
	planned.sort_by(|a, b| a.1.cmp(&b.1));
	planned
}

/// A pair in `mode` whose two sides hold items of different kinds at `x`, held as a conflict as the
/// first pass over them leaves it. The local side holds `local` there: a file `x` holding
/// [`KIND_MISMATCH_FILE`], with a remote directory `x` holding `a.txt`; or a directory `x` holding
/// `new.txt`, with a remote file `x`. No baseline rows besides the conflict's. With the directory
/// everything is in, the engine, the pair, the local root and the cache, which must outlive the
/// engine's reads.
async fn kind_mismatch_held(
	mode: SyncMode,
	local_kind: PlannedNodeKind,
) -> (tempfile::TempDir, SyncEngine, PairId, PathBuf, CacheState) {
	let dir = tempfile::tempdir().unwrap();
	let local = dir.path().join("local");
	std::fs::create_dir(&local).unwrap();
	let (account, remote_root, x, child) = (
		Uuid::from_u128(1),
		Uuid::from_u128(2),
		Uuid::from_u128(3),
		Uuid::from_u128(4),
	);
	let cache = dir.path().join("cache.db");
	let mut state = CacheState::new_on_path(&cache, account);
	state
		.upsert_dirs([&cacheable_dir(remote_root, account, "pair")].into_iter())
		.unwrap();
	let remote_kind = match local_kind {
		PlannedNodeKind::File => {
			std::fs::write(local.join("x"), KIND_MISMATCH_FILE).unwrap();
			state
				.upsert_dirs([&cacheable_dir(x, remote_root, "x")].into_iter())
				.unwrap();
			let file = CacheableFile {
				hash: Some(Blake3Hash::from([2; 32])),
				..cacheable_file(child, x, "a.txt")
			};
			state.upsert_files([&file].into_iter()).unwrap();
			PlannedNodeKind::Dir
		}
		PlannedNodeKind::Dir => {
			std::fs::create_dir(local.join("x")).unwrap();
			std::fs::write(local.join("x").join("new.txt"), b"new").unwrap();
			let file = CacheableFile {
				hash: Some(Blake3Hash::from([2; 32])),
				..cacheable_file(x, remote_root, "x")
			};
			state.upsert_files([&file].into_iter()).unwrap();
			PlannedNodeKind::File
		}
	};
	state.add_converged_roots(&[remote_root]).unwrap();
	let client = Arc::new(offline_client());
	client.configure_cache(cache, |_| {}).await.unwrap();
	let engine = SyncEngine::open(client, dir.path().join("sync.db"))
		.await
		.unwrap();
	let (pair, _) = locked(&engine.control)
		.create_pair(local.to_str().unwrap(), remote_root, mode)
		.unwrap();

	let read = engine
		.read_pass(pair, None, Seeding::Preview, &Arc::default())
		.await
		.unwrap();
	assert_eq!(
		reconcile_and_screen_resident(&read, screen_state(&read)).conflicts,
		[PlannedConflict::held(
			mode,
			"x".to_string(),
			Some(local_kind),
			Some(remote_kind)
		)]
	);
	apply::record_conflict(
		&engine.pair_store(pair).await.unwrap(),
		pair,
		"x",
		read.local_scan.nodes.of(&read.baseline).at("x").as_deref(),
		read.remote_view.nodes.of(&read.baseline).at("x").as_deref(),
	)
	.await
	.unwrap();
	(dir, engine, pair, local, state)
}

/// What the local file holds in [`kind_mismatch_held`].
const KIND_MISMATCH_FILE: &[u8] = b"local copy";

/// What a dry run of `pair` plans, by kind and path, and the conflicts it reports.
async fn planned_with_conflicts(
	engine: &SyncEngine,
	pair: PairId,
) -> (Vec<(PlannedActionKind, String)>, Vec<PlannedConflict>) {
	let outcome = engine.plan_pair(pair).await.unwrap();
	let planned = outcome
		.actions
		.into_iter()
		.map(|action| (action.kind, action.rel_path))
		.collect();
	(planned, outcome.conflicts)
}

/// Runs two real passes over `pair`, which [`kind_mismatch_held`] left holding `conflict` as its
/// first pass would, and checks each reports it again with its reason and acts on nothing else,
/// and that the pair still holds it: `list_conflicts` lists it, and a dry run plans nothing.
async fn assert_held_by_the_next_passes(
	engine: &SyncEngine,
	pair: PairId,
	mode: SyncMode,
	conflict: PlannedConflict,
) {
	// A live subscription, so the passes ask no server for one.
	let registered = Arc::new(());
	let remote_root = engine.registered_pair(pair).unwrap().remote_root;
	engine.roots.lock().await.insert(
		pair,
		Subscription {
			handle: SyncRootHandle::unregistered_for_test(remote_root),
			registered: Arc::downgrade(&registered),
		},
	);
	let held = vec![conflict];
	for _ in 0..2 {
		let mut events = Vec::new();
		engine
			.sync_once_observed(pair, &mut |event| events.push(event))
			.await
			.unwrap();
		let Some(SyncEvent::PassCompleted { report }) = events.pop() else {
			panic!("a pass ends with its report: {events:?}");
		};
		assert_eq!(
			format!("{:?}", events),
			format!(
				"{:?}",
				[
					SyncEvent::PassStarted { mode },
					SyncEvent::Conflict {
						rel_path: held[0].rel_path.clone(),
						reason: held[0].reason,
					},
					SyncEvent::Planned { actions: 0 },
				]
			)
		);
		assert_eq!(report.conflicts, held);
		assert!(report.failures.is_empty(), "{:?}", report.failures);
	}
	assert_eq!(engine.list_conflicts(pair).await.unwrap(), held);
	assert_eq!(
		planned_with_conflicts(engine, pair).await,
		(Vec::new(), held)
	);
}

/// A row this engine's own upload left is resolved against the file's version history, whatever
/// the two sides hold now, so a local backup reports it as diverged even once the local path holds
/// a directory over the remote file: the pass, `list_conflicts` and the refusal agree.
#[tokio::test]
async fn an_overwritten_row_is_reported_as_diverged_whatever_the_two_sides_hold() {
	let (_dir, engine, pair, _local, _cache) =
		kind_mismatch_held(SyncMode::LocalBackup, PlannedNodeKind::Dir).await;
	let store = engine.pair_store(pair).await.unwrap();
	{
		let store = locked(&store);
		let row = store.entry(pair, "x").unwrap().unwrap();
		let overwritten = BaselineEntry {
			kind: NodeKind::File,
			state: BaselineState::Overwritten,
			local_kind: Some(NodeKind::File),
			remote_kind: Some(NodeKind::File),
			..row
		};
		store.upsert_entry(pair, &overwritten).unwrap();
	}
	assert_eq!(
		planned_with_conflicts(&engine, pair).await,
		(
			Vec::new(),
			vec![PlannedConflict {
				rel_path: "x".to_string(),
				local: Some(PlannedNodeKind::Dir),
				remote: Some(PlannedNodeKind::File),
				reason: ConflictReason::Diverged,
			}]
		)
	);
	assert_eq!(
		engine.list_conflicts(pair).await.unwrap(),
		[PlannedConflict {
			rel_path: "x".to_string(),
			local: Some(PlannedNodeKind::File),
			remote: Some(PlannedNodeKind::File),
			reason: ConflictReason::Diverged,
		}]
	);
}

/// A local backup's directory over a remote file is held by the passes after it too, under its
/// reason, and nothing inside the directory is backed up while it is.
#[tokio::test]
async fn a_local_backup_kind_mismatch_is_reported_with_its_reason_and_holds_its_subtree() {
	let (_dir, engine, pair, _local, _cache) =
		kind_mismatch_held(SyncMode::LocalBackup, PlannedNodeKind::Dir).await;
	assert_held_by_the_next_passes(
		&engine,
		pair,
		SyncMode::LocalBackup,
		PlannedConflict {
			rel_path: "x".to_string(),
			local: Some(PlannedNodeKind::Dir),
			remote: Some(PlannedNodeKind::File),
			reason: ConflictReason::RemoteKeepsFile,
		},
	)
	.await;
}

/// A remote backup's local file under a remote directory is held by the passes after it too, under
/// its reason, and nothing inside the remote directory is pulled while it is.
#[tokio::test]
async fn a_remote_backup_kind_mismatch_is_reported_with_its_reason_and_holds_its_subtree() {
	let (_dir, engine, pair, _local, _cache) =
		kind_mismatch_held(SyncMode::RemoteBackup, PlannedNodeKind::File).await;
	assert_held_by_the_next_passes(
		&engine,
		pair,
		SyncMode::RemoteBackup,
		PlannedConflict {
			rel_path: "x".to_string(),
			local: Some(PlannedNodeKind::File),
			remote: Some(PlannedNodeKind::Dir),
			reason: ConflictReason::LocalKeepsFile,
		},
	)
	.await;
}

/// Asks for `resolution` at the conflict [`kind_mismatch_held`] leaves in `mode` with the local side
/// holding `local_kind`, and checks it is refused for `reason` with nothing changed: the row, both
/// items and the held conflict are as they were, and nothing was renamed aside or binned.
async fn assert_refused(
	mode: SyncMode,
	local_kind: PlannedNodeKind,
	resolution: ConflictResolution,
	reason: ConflictReason,
) {
	let (_dir, engine, pair, local, _cache) = kind_mismatch_held(mode, local_kind).await;
	let store = engine.pair_store(pair).await.unwrap();
	let row = locked(&store).entry(pair, "x").unwrap();
	let conflicts = engine.list_conflicts(pair).await.unwrap();

	let error = engine
		.resolve_conflict(pair, "x", resolution)
		.await
		.unwrap_err();
	assert_eq!(error.kind(), ErrorKind::InvalidState);
	assert_eq!(
		error.downcast_ref::<ResolutionRefused>(),
		Some(&ResolutionRefused {
			rel_path: "x".to_string(),
			resolution,
			reason,
		})
	);
	assert_eq!(locked(&store).entry(pair, "x").unwrap(), row);
	match local_kind {
		PlannedNodeKind::File => {
			assert_eq!(std::fs::read(local.join("x")).unwrap(), KIND_MISMATCH_FILE);
		}
		PlannedNodeKind::Dir => {
			assert_eq!(
				std::fs::read(local.join("x").join("new.txt")).unwrap(),
				b"new"
			);
		}
	}
	assert!(!local.join("x.old").exists());
	assert!(!local.join(QUARANTINE_DIR).exists());
	assert_eq!(engine.list_conflicts(pair).await.unwrap(), conflicts);
}

#[tokio::test]
async fn keeping_the_local_file_against_a_remote_backup_directory_is_refused() {
	assert_refused(
		SyncMode::LocalBackup,
		PlannedNodeKind::File,
		ConflictResolution::KeepLocal,
		ConflictReason::RemoteKeepsDir,
	)
	.await;
}

#[tokio::test]
async fn keeping_the_local_directory_against_a_remote_backup_file_is_refused() {
	assert_refused(
		SyncMode::LocalBackup,
		PlannedNodeKind::Dir,
		ConflictResolution::KeepLocal,
		ConflictReason::RemoteKeepsFile,
	)
	.await;
}

#[tokio::test]
async fn keeping_the_remote_backup_file_against_a_local_directory_is_refused() {
	assert_refused(
		SyncMode::LocalBackup,
		PlannedNodeKind::Dir,
		ConflictResolution::KeepRemote,
		ConflictReason::RemoteKeepsFile,
	)
	.await;
}

#[tokio::test]
async fn keeping_the_local_backup_file_against_a_remote_directory_is_refused() {
	assert_refused(
		SyncMode::RemoteBackup,
		PlannedNodeKind::File,
		ConflictResolution::KeepLocal,
		ConflictReason::LocalKeepsFile,
	)
	.await;
}

#[tokio::test]
async fn keeping_the_local_backup_directory_against_a_remote_file_is_refused() {
	assert_refused(
		SyncMode::RemoteBackup,
		PlannedNodeKind::Dir,
		ConflictResolution::KeepLocal,
		ConflictReason::LocalKeepsDir,
	)
	.await;
}

#[tokio::test]
async fn keeping_the_remote_file_against_a_local_backup_directory_is_refused() {
	assert_refused(
		SyncMode::RemoteBackup,
		PlannedNodeKind::Dir,
		ConflictResolution::KeepRemote,
		ConflictReason::LocalKeepsDir,
	)
	.await;
}

/// Keeping the remote backup's directory bins the local file, and the backup then has nothing to
/// do at the path.
#[tokio::test]
async fn keeping_the_remote_backup_directory_bins_the_local_file() {
	let (_dir, engine, pair, local, _cache) =
		kind_mismatch_held(SyncMode::LocalBackup, PlannedNodeKind::File).await;
	let quarantined = engine
		.resolve_conflict(pair, "x", ConflictResolution::KeepRemote)
		.await
		.unwrap()
		.quarantined
		.expect("the local file goes to the bin");
	assert_eq!(std::fs::read(quarantined).unwrap(), KIND_MISMATCH_FILE);
	assert!(!local.join("x").exists());
	assert_eq!(planned(&engine, pair).await, []);
	assert_eq!(engine.list_conflicts(pair).await.unwrap(), []);
}

/// Keeping both renames the local file aside, and the backup uploads it under that name beside the
/// remote directory.
#[tokio::test]
async fn keeping_both_backs_the_local_file_up_beside_the_remote_directory() {
	let (_dir, engine, pair, local, _cache) =
		kind_mismatch_held(SyncMode::LocalBackup, PlannedNodeKind::File).await;
	let resolved = engine
		.resolve_conflict(pair, "x", ConflictResolution::KeepBoth)
		.await
		.unwrap();
	assert_eq!(resolved.kept_as.as_deref(), Some("x.old"));
	assert_eq!(
		std::fs::read(local.join("x.old")).unwrap(),
		KIND_MISMATCH_FILE
	);
	assert_eq!(
		planned(&engine, pair).await,
		[(PlannedActionKind::UploadFile, "x.old".to_string())]
	);
}

/// Keeping both renames the local directory aside, and the backup creates it under that name beside
/// the remote file, with what it holds.
#[tokio::test]
async fn keeping_both_backs_the_local_directory_up_beside_the_remote_file() {
	let (_dir, engine, pair, _local, _cache) =
		kind_mismatch_held(SyncMode::LocalBackup, PlannedNodeKind::Dir).await;
	let resolved = engine
		.resolve_conflict(pair, "x", ConflictResolution::KeepBoth)
		.await
		.unwrap();
	assert_eq!(resolved.kept_as.as_deref(), Some("x.old"));
	assert_eq!(
		planned(&engine, pair).await,
		[
			(PlannedActionKind::CreateRemoteDir, "x.old".to_string()),
			(PlannedActionKind::UploadFile, "x.old/new.txt".to_string()),
		]
	);
}

/// Keeping the remote directory bins the local backup's file, and the directory is then pulled.
#[tokio::test]
async fn keeping_the_remote_directory_bins_the_local_backup_file_and_pulls_the_directory() {
	let (_dir, engine, pair, local, _cache) =
		kind_mismatch_held(SyncMode::RemoteBackup, PlannedNodeKind::File).await;
	let quarantined = engine
		.resolve_conflict(pair, "x", ConflictResolution::KeepRemote)
		.await
		.unwrap()
		.quarantined
		.expect("the local file goes to the bin");
	assert_eq!(std::fs::read(quarantined).unwrap(), KIND_MISMATCH_FILE);
	assert!(!local.join("x").exists());
	assert_eq!(
		planned(&engine, pair).await,
		[
			(PlannedActionKind::CreateLocalDir, "x".to_string()),
			(PlannedActionKind::DownloadFile, "x/a.txt".to_string()),
		]
	);
}

/// Keeping both renames the local backup's file aside, where it stays, and the remote directory is
/// then pulled.
#[tokio::test]
async fn keeping_both_sets_the_local_backup_file_aside_and_pulls_the_directory() {
	let (_dir, engine, pair, local, _cache) =
		kind_mismatch_held(SyncMode::RemoteBackup, PlannedNodeKind::File).await;
	let resolved = engine
		.resolve_conflict(pair, "x", ConflictResolution::KeepBoth)
		.await
		.unwrap();
	assert_eq!(resolved.kept_as.as_deref(), Some("x.old"));
	assert_eq!(
		std::fs::read(local.join("x.old")).unwrap(),
		KIND_MISMATCH_FILE
	);
	assert_eq!(
		planned(&engine, pair).await,
		[
			(PlannedActionKind::CreateLocalDir, "x".to_string()),
			(PlannedActionKind::DownloadFile, "x/a.txt".to_string()),
		]
	);
}

/// Keeping both renames the local backup's directory aside, where it stays, and the remote file is
/// then pulled.
#[tokio::test]
async fn keeping_both_sets_the_local_backup_directory_aside_and_pulls_the_file() {
	let (_dir, engine, pair, local, _cache) =
		kind_mismatch_held(SyncMode::RemoteBackup, PlannedNodeKind::Dir).await;
	let resolved = engine
		.resolve_conflict(pair, "x", ConflictResolution::KeepBoth)
		.await
		.unwrap();
	assert_eq!(resolved.kept_as.as_deref(), Some("x.old"));
	assert_eq!(
		std::fs::read(local.join("x.old").join("new.txt")).unwrap(),
		b"new"
	);
	assert_eq!(
		planned(&engine, pair).await,
		[(PlannedActionKind::DownloadFile, "x".to_string())]
	);
}

/// Two-way deletes on either side, so even a resolution that keeps the local directory over the
/// remote file clears the conflict: the next pass plans to trash the remote file and back the
/// directory up in its place.
#[tokio::test]
async fn keeping_the_local_directory_in_two_way_clears_the_conflict() {
	let (_dir, engine, pair, _local, _cache) =
		kind_mismatch_held(SyncMode::TwoWay, PlannedNodeKind::Dir).await;
	assert_eq!(
		engine.list_conflicts(pair).await.unwrap()[0].reason,
		ConflictReason::Diverged
	);
	engine
		.resolve_conflict(pair, "x", ConflictResolution::KeepLocal)
		.await
		.unwrap();
	let outcome = engine.plan_pair(pair).await.unwrap();
	assert_eq!(outcome.conflicts, [], "{outcome:?}");
	let kinds = |actions: Vec<PlannedAction>| {
		actions
			.into_iter()
			.map(|action| (action.kind, action.rel_path))
			.collect::<Vec<_>>()
	};
	assert_eq!(
		kinds(outcome.actions),
		[(PlannedActionKind::UploadFile, "x/new.txt".to_string())]
	);
	// The pair has not synced yet, so the guard holds the trash, and the create that replaces it.
	assert_eq!(
		outcome.held_reason,
		Some(GuardReason::FirstSyncWithDeletions { deletions: 1 })
	);
	assert_eq!(
		kinds(outcome.held),
		[
			(PlannedActionKind::TrashRemote, "x".to_string()),
			(PlannedActionKind::CreateRemoteDir, "x".to_string()),
		]
	);
}

/// Keeping the local side before any further pass uploads the edit. The row it writes records no
/// local content, so the mark left in the store would read it as no edit at all and drop the upload.
#[tokio::test]
async fn keeping_local_right_after_the_conflict_over_a_damaged_version_uploads_the_edit() {
	let (_dir, engine, pair, local, _cache) = conflict_just_held_over_a_damaged_version().await;
	let resolved = engine
		.resolve_conflict(pair, "a.txt", ConflictResolution::KeepLocal)
		.await
		.unwrap();
	assert_eq!(resolved, ConflictResolved::default());
	assert_eq!(
		planned(&engine, pair).await,
		[(PlannedActionKind::UploadFile, "a.txt".to_string())]
	);
	assert_eq!(marked_paths(&engine, pair).await, Vec::<String>::new());
	assert_eq!(
		std::fs::read(local.join("a.txt")).unwrap(),
		DAMAGED_VERSION_EDIT
	);
}

/// Keeping the remote side before any further pass moves the edit to the bin and pulls the version,
/// whose download finds the mismatch again.
#[tokio::test]
async fn keeping_remote_right_after_the_conflict_over_a_damaged_version_pulls_the_version() {
	let (_dir, engine, pair, local, _cache) = conflict_just_held_over_a_damaged_version().await;
	let quarantined = engine
		.resolve_conflict(pair, "a.txt", ConflictResolution::KeepRemote)
		.await
		.unwrap()
		.quarantined
		.expect("the edit goes to the bin");
	assert_eq!(std::fs::read(quarantined).unwrap(), DAMAGED_VERSION_EDIT);
	assert!(!local.join("a.txt").exists());
	assert_eq!(
		planned(&engine, pair).await,
		[(PlannedActionKind::DownloadFile, "a.txt".to_string())]
	);
	assert_eq!(marked_paths(&engine, pair).await, Vec::<String>::new());
}

/// Keeping both sides before any further pass uploads the copy renamed aside and pulls the version,
/// whose download finds the mismatch again.
#[tokio::test]
async fn keeping_both_right_after_the_conflict_over_a_damaged_version_uploads_the_aside_copy() {
	let (_dir, engine, pair, local, _cache) = conflict_just_held_over_a_damaged_version().await;
	let resolved = engine
		.resolve_conflict(pair, "a.txt", ConflictResolution::KeepBoth)
		.await
		.unwrap();
	assert_eq!(
		resolved,
		ConflictResolved {
			quarantined: None,
			kept_as: Some("a.old.txt".to_string()),
		}
	);
	assert_eq!(
		std::fs::read(local.join("a.old.txt")).unwrap(),
		DAMAGED_VERSION_EDIT
	);
	assert_eq!(
		planned(&engine, pair).await,
		[
			(PlannedActionKind::UploadFile, "a.old.txt".to_string()),
			(PlannedActionKind::DownloadFile, "a.txt".to_string()),
		]
	);
	assert_eq!(marked_paths(&engine, pair).await, Vec::<String>::new());
}

/// A two-way pair holding a conflict at `a.txt` whose row records `local` on the local side, a
/// remote file and two different contents, with the local side holding a directory `a.txt` (with
/// `inner.txt` in it) since. With the directory everything is in, the engine, the pair, the local
/// root and the row.
async fn conflict_whose_local_side_became_a_directory(
	local: Option<NodeKind>,
) -> (
	tempfile::TempDir,
	SyncEngine,
	PairId,
	PathBuf,
	BaselineEntry,
) {
	let dir = tempfile::tempdir().unwrap();
	let (engine, pair, _cache) = engine_with_a_converged_pair(dir.path()).await;
	let row = BaselineEntry {
		local_kind: local,
		remote_hash: Some(hash(4)),
		..converged_conflict(Uuid::from_u128(3))
	};
	locked(&engine.pair_store(pair).await.unwrap())
		.upsert_entry(pair, &row)
		.unwrap();
	let root = dir.path().join("local");
	std::fs::create_dir(root.join("a.txt")).unwrap();
	std::fs::write(root.join("a.txt").join("inner.txt"), b"inner").unwrap();
	(dir, engine, pair, root, row)
}

/// Asks for `resolution` at the conflict [`conflict_whose_local_side_became_a_directory`] leaves
/// with `local` recorded, and checks it is refused with nothing changed: the directory, the row and
/// the bin are as they were.
async fn assert_refused_over_a_changed_local_side(
	local: Option<NodeKind>,
	resolution: ConflictResolution,
) {
	let (_dir, engine, pair, root, row) = conflict_whose_local_side_became_a_directory(local).await;
	let error = engine
		.resolve_conflict(pair, "a.txt", resolution)
		.await
		.unwrap_err();
	assert_eq!(error.kind(), ErrorKind::InvalidState, "{error}");
	assert_eq!(
		std::fs::read(root.join("a.txt").join("inner.txt")).unwrap(),
		b"inner"
	);
	assert!(!root.join(scan::QUARANTINE_DIR).exists());
	assert!(!root.join("a.old.txt").exists());
	assert_eq!(
		locked(&engine.pair_store(pair).await.unwrap())
			.entry(pair, "a.txt")
			.unwrap(),
		Some(row)
	);
}

/// Keeping the remote version over a local file that has since become a directory would bin the
/// whole directory, so it waits for a pass to read it.
#[tokio::test]
async fn keeping_the_remote_over_a_local_file_since_replaced_by_a_directory_is_refused() {
	assert_refused_over_a_changed_local_side(Some(NodeKind::File), ConflictResolution::KeepRemote)
		.await;
}

/// Keeping both where the row records no local item would leave a directory put there since
/// where the remote file is pulled, so it waits for a pass to read it.
#[tokio::test]
async fn keeping_both_over_a_local_item_that_appeared_since_is_refused() {
	assert_refused_over_a_changed_local_side(None, ConflictResolution::KeepBoth).await;
}

/// The conflict shape this engine's own upload leaves ends the mark the same way: the row goes, so
/// nothing is left that says the path is waiting for anyone.
#[tokio::test]
async fn resolving_an_overwritten_row_ends_the_mark_at_its_path() {
	let dir = tempfile::tempdir().unwrap();
	let (engine, pair, _cache) = engine_with_a_converged_pair(dir.path()).await;
	let store = engine.pair_store(pair).await.unwrap();
	let bad = Uuid::from_u128(4);
	{
		let store = locked(&store);
		let row = BaselineEntry {
			state: BaselineState::Overwritten,
			..converged_conflict(Uuid::from_u128(3))
		};
		store.upsert_entry(pair, &row).unwrap();
		store
			.record_mismatch(pair, "a.txt", bad_version(bad), "does not match", 0)
			.unwrap();
	}
	engine
		.resolve_conflict(pair, "a.txt", ConflictResolution::KeepLocal)
		.await
		.unwrap();
	assert_eq!(locked(&store).entry(pair, "a.txt").unwrap(), None);
	assert_eq!(marked_paths(&engine, pair).await, Vec::<String>::new());
}

/// A remote folder sent to the trash takes a marked file in it along: the file is gone from the
/// view, which ends its mark, and the folder's deletion goes on as any other, into the bin.
#[test]
fn a_parent_folders_remote_trash_takes_a_marked_file_with_it() {
	let (dir, bad) = (Uuid::from_u128(5), Uuid::from_u128(2));
	let hash = Blake3Hash::from([1; 32]);
	let mut prep = prepared(
		SyncMode::RemoteToLocal,
		HashMap::from([
			("docs".to_string(), dir_row("docs", dir)),
			(
				"docs/a.txt".to_string(),
				file_row("docs/a.txt", Uuid::from_u128(1), hash),
			),
			(
				"keep.txt".to_string(),
				file_row("keep.txt", Uuid::from_u128(6), hash),
			),
		]),
		vec![
			local_dir("docs"),
			local_file("docs/a.txt", hash),
			local_file("keep.txt", hash),
		],
		view(
			vec![remote_file("keep.txt", Uuid::from_u128(6), hash, 4)],
			Vec::new(),
			&[],
		),
		HashMap::from([("docs/a.txt".to_string(), mismatch(bad))]),
	);
	prep.fold_dir_moves().unwrap();
	prep.release_changed_mismatches();
	assert_eq!(
		prep.released_mismatches,
		vec![("docs/a.txt".to_string(), bad_version(bad))]
	);
	let screened = screened_both(&mut prep);
	assert_eq!(
		screened.decision.safe,
		vec![
			SyncAction::DeleteLocal {
				rel_path: "docs/a.txt".to_string(),
				kind: NodeKind::File,
			},
			SyncAction::DeleteLocal {
				rel_path: "docs".to_string(),
				kind: NodeKind::Dir,
			},
		]
	);
}

/// Clearing a failure row leaves the next pass nothing narrow to plan a mismatched path from, so it
/// reads both sides whole.
#[tokio::test]
async fn a_retry_makes_the_next_pass_read_both_sides_whole() {
	let dir = tempfile::tempdir().unwrap();
	let (engine, pair, _) = engine_with_a_converged_pair(dir.path()).await;
	let changes = engine.pair_changes(pair).await;
	watched(&changes);
	assert!(!changes.full_pending());

	engine.retry_path(pair, "a.txt").await.unwrap();
	assert!(changes.full_pending());
	changes.take();

	engine.retry_all(pair).await.unwrap();
	assert!(changes.full_pending());
}

/// What is not an edit made since the last sync leaves the skip in place in two-way, and in the
/// modes that pull from the remote nothing is: a file only touched, a local deletion (which must
/// not trash the remote file), a directory at the path, a row that records no content, one adopted
/// at a mode switch, and a local file not hashed.
#[test]
fn what_is_no_local_edit_since_the_last_sync_stays_skipped() {
	let bad = Uuid::from_u128(2);
	let synced_hash = Blake3Hash::from([1; 32]);
	let touched = LocalNode {
		mtime_millis: 5_000,
		..local_file("a.txt", synced_hash)
	};
	let unhashed = LocalNode {
		content_hash: None,
		..local_file("a.txt", Blake3Hash::from([9; 32]))
	};
	let assert_skipped = |mut prep: Prepared, why: &str| {
		prep.fold_dir_moves().unwrap();
		prep.release_changed_mismatches();
		assert!(prep.released_mismatches.is_empty(), "{why}");
		assert!(prep.holds.marked_exits.is_empty(), "{why}");
		assert_eq!(
			prep.failures["a.txt"].mismatched,
			Some(bad_version(bad)),
			"{why}"
		);
		assert_eq!(
			prep.unsyncable(),
			vec![UnsyncablePath {
				rel_path: "a.txt".to_string(),
				reason: UnsyncableReason::RemoteContentHashMismatch {
					last_error: "the content does not match its hash".to_string(),
				},
			}],
			"{why}"
		);
		let screened = screened_both(&mut prep);
		assert!(
			screened.decision.safe.is_empty(),
			"{why}: {:?}",
			screened.decision.safe
		);
		assert!(
			screened.decision.held.is_empty(),
			"{why}: {:?}",
			screened.decision.held
		);
		assert!(
			screened.conflicts.is_empty(),
			"{why}: {:?}",
			screened.conflicts
		);
		assert_eq!(screened.dropped, 0, "{why}");
	};
	for (why, local) in [
		("touched", vec![touched]),
		("deleted", Vec::new()),
		("a directory", vec![local_dir("a.txt")]),
		("unhashed", vec![unhashed]),
	] {
		assert_skipped(marked_pass(SyncMode::TwoWay, local, mismatch(bad)), why);
	}
	let edited = || vec![local_file("a.txt", Blake3Hash::from([9; 32]))];
	for mode in [SyncMode::RemoteToLocal, SyncMode::RemoteBackup] {
		assert_skipped(
			marked_pass(mode, edited(), mismatch(bad)),
			&format!("{mode:?}"),
		);
	}
	for row in [
		BaselineEntry {
			content_hash: None,
			..file_row("a.txt", Uuid::from_u128(1), synced_hash)
		},
		BaselineEntry {
			state: BaselineState::Adopted,
			..file_row("a.txt", Uuid::from_u128(1), synced_hash)
		},
	] {
		let why = format!("{:?} with hash {:?}", row.state, row.content_hash);
		assert_skipped(
			prepared(
				SyncMode::TwoWay,
				HashMap::from([("a.txt".to_string(), row)]),
				edited(),
				view(
					vec![remote_file("a.txt", bad, Blake3Hash::from([2; 32]), 4)],
					Vec::new(),
					&[],
				),
				HashMap::from([("a.txt".to_string(), mismatch(bad))]),
			),
			&why,
		);
	}
}

/// The upload over a damaged version is an ordinary action to the failure streaks: the mark stays
/// until it lands, so one that failed is tried again rather than read as a conflict, and a streak of
/// them blocks the path, reported as what it is and counted as a drop, until its interval runs out.
#[test]
fn failed_uploads_over_a_damaged_remote_file_are_a_failure_streak() {
	let bad = Uuid::from_u128(2);
	let edited = || vec![local_file("a.txt", Blake3Hash::from([9; 32]))];
	let failed = |attempts, last_failure_at| PathFailure {
		attempts,
		last_error: "the upload failed".to_string(),
		last_failure_at,
		cause: SyncProblemCause::FileInUse,
		mismatched: Some(bad_version(bad)),
	};

	let mut retried = marked_pass(SyncMode::TwoWay, edited(), failed(2, 0));
	retried.release_changed_mismatches();
	assert!(retried.unsyncable().is_empty());
	assert_eq!(
		screened_both(&mut retried).decision.safe,
		vec![SyncAction::UploadFile {
			rel_path: "a.txt".to_string(),
		}]
	);

	let now = Utc::now().timestamp_millis();
	let mut blocked = marked_pass(SyncMode::TwoWay, edited(), failed(MAX_PATH_FAILURES, now));
	blocked.release_changed_mismatches();
	assert_eq!(
		blocked.unsyncable(),
		vec![UnsyncablePath {
			rel_path: "a.txt".to_string(),
			reason: UnsyncableReason::RepeatedFailure {
				attempts: MAX_PATH_FAILURES,
				last_error: "the upload failed".to_string(),
				cause: SyncProblemCause::FileInUse,
				retries_at_ms: an_hour_after(now),
			},
		}]
	);
	let screened = screened_both(&mut blocked);
	assert!(
		screened.decision.safe.is_empty(),
		"{:?}",
		screened.decision.safe
	);
	assert!(screened.conflicts.is_empty(), "{:?}", screened.conflicts);
	assert_eq!(screened.dropped, 1);

	let mut expired = marked_pass(SyncMode::TwoWay, edited(), failed(MAX_PATH_FAILURES, 0));
	expired.release_changed_mismatches();
	assert_eq!(
		screened_both(&mut expired).decision.safe,
		vec![SyncAction::UploadFile {
			rel_path: "a.txt".to_string(),
		}]
	);
}

/// An upload that landed ends the path's row, mark and all, and one that failed leaves it.
#[test]
fn the_mark_ends_with_the_upload_that_landed_over_it() {
	let ends = || vec![("a.txt".to_string(), "a.txt".to_string())];
	let landed = SyncReport {
		landed: vec!["a.txt".to_string()],
		..SyncReport::default()
	};
	assert_eq!(cleared_streaks(ends(), &landed), vec!["a.txt".to_string()]);
	let failed = SyncReport {
		failed_paths: vec![failed_path("a.txt", "the upload failed")],
		..SyncReport::default()
	};
	assert!(cleared_streaks(ends(), &failed).is_empty());
}

/// The version an upload over a damaged file meant to replace is no interleaved edit, while one
/// that landed after the pass read the path is, which is what the upload then holds as a conflict.
#[test]
fn an_upload_over_a_damaged_version_accepts_it_and_reports_any_later_one() {
	let (bad, ours, later) = (Uuid::from_u128(2), Uuid::from_u128(3), Uuid::from_u128(4));
	let at = |seconds| chrono::DateTime::from_timestamp(seconds, 0).unwrap();
	assert_eq!(
		plan::interleaved_version(&[(bad, at(10)), (ours, at(20))], ours, bad),
		None
	);
	assert_eq!(
		plan::interleaved_version(&[(bad, at(10)), (later, at(15)), (ours, at(20))], ours, bad),
		Some(later)
	);
}

/// `a.txt` and `b.txt` uploaded, and `docs` trashed with the two files under it folded in,
/// screened in a stage of their own.
fn uploads_and_a_folded_trash() -> (tempfile::TempDir, Screen) {
	let trash = |rel_path: &str, kind| SyncAction::TrashRemote {
		rel_path: rel_path.to_string(),
		kind,
		remote_uuid: Uuid::from_u128(1),
	};
	let actions = [
		upload("a.txt"),
		upload("b.txt"),
		trash("docs", NodeKind::Dir),
		trash("docs/x.txt", NodeKind::File),
		trash("docs/y.txt", NodeKind::File),
	];
	let (dir, stage) = Stage::in_temp_dir();
	let mut screen = Screen::new(stage, &[], &actions).unwrap();
	assert_eq!(screen.fold_subsumed().unwrap(), 2);
	(dir, screen)
}

fn pairs(ends: &[(&str, &str)]) -> Vec<(String, String)> {
	ends.iter()
		.map(|(by, ended)| ((*by).to_string(), (*ended).to_string()))
		.collect()
}

/// Only a path with a streak has one to end: its own action ends it, and so does the directory
/// deletion that carries it out.
#[test]
fn a_pass_ends_only_the_streaks_the_store_has() {
	let (_dir, screen) = uploads_and_a_folded_trash();
	let streaks = HashMap::from([
		("a.txt".to_string(), failure(1, 0)),
		("docs/x.txt".to_string(), failure(2, 0)),
	]);
	assert_eq!(
		endable_streaks(&screen, Some(&streaks)).unwrap(),
		pairs(&[("a.txt", "a.txt"), ("docs", "docs/x.txt")])
	);
}

/// A store that could not say which paths have a streak leaves every path's to be ended, as if
/// each had one.
#[test]
fn a_pass_that_could_not_read_the_streaks_treats_every_path_as_having_one() {
	let (_dir, screen) = uploads_and_a_folded_trash();
	assert_eq!(
		endable_streaks(&screen, None).unwrap(),
		pairs(&[
			("a.txt", "a.txt"),
			("b.txt", "b.txt"),
			("docs", "docs"),
			("docs", "docs/x.txt"),
			("docs", "docs/y.txt"),
		])
	);
}

/// A first sync plans the whole tree and no path of it has failed: what the pass keeps to end
/// failure streaks with is nothing, not an owned path per planned item held until it ends.
#[test]
fn a_pass_with_no_failure_streak_keeps_no_path_to_end_one() {
	let actions: Vec<SyncAction> = (0..10_000)
		.map(|n| upload(&format!("d{:02}/f{n:05}.txt", n % 100)))
		.collect();
	let (_dir, stage) = Stage::in_temp_dir();
	let screen = Screen::new(stage, &[], &actions).unwrap();
	let streaks = HashMap::new();
	let (ends, peak) =
		alloc_meter::peak_bytes(|| endable_streaks(&screen, Some(&streaks)).unwrap());
	assert_eq!(peak, 0, "10_000 successful actions and no streak");
	assert_eq!(ends, Vec::new());
}

/// Once the apply has what its actions read, the pass keeps none of the trees it planned from:
/// a first push of 20_000 files into 100 directories the remote already has hands the apply an
/// entry per upload, and what the pass still holds beside them is a few small sets, not the
/// local scan, the remote view or a row per planned path.
#[tokio::test]
async fn the_apply_inputs_leave_the_pass_none_of_its_trees() {
	const CREATES: u32 = 20_000;
	let hash = Blake3Hash::from([1; 32]);
	let dirs: Vec<String> = (0..100u32).map(|d| format!("d{d:02}")).collect();
	let files: Vec<String> = (0..CREATES)
		.map(|n| format!("d{:02}/f{n:05}.txt", n % 100))
		.collect();
	let local: Vec<LocalNode> = dirs
		.iter()
		.map(|dir| local_dir(dir))
		.chain(files.iter().map(|file| local_file(file, hash)))
		.collect();
	let remote = view(
		(0..100u32)
			.zip(&dirs)
			.map(|(d, dir)| remote_dir(dir, Uuid::from_u128(u128::from(d) + 1)))
			.collect(),
		Vec::new(),
		&[],
	);
	let mut prep = prepared(
		SyncMode::TwoWay,
		HashMap::new(),
		local,
		remote,
		HashMap::new(),
	);
	let actions: Vec<SyncAction> = files.iter().map(|file| upload(file)).collect();
	let (_dir, stage) = Stage::in_temp_dir();
	let screen = Screen::new(stage, &[], &actions).unwrap();
	drop(actions);
	let plan = prep.stage_plan(screen).await.unwrap();
	assert_eq!(plan.pager().len(), 20_000);
	let ((), net) = alloc_meter::net_bytes(|| drop(prep));
	assert!(
		net > -4096,
		"the pass still held {} bytes beside the apply's inputs",
		-net
	);
}

/// Staging the plan ends the pass's read transaction: once the apply has its entries, neither
/// the plan nor what the pass keeps beside it holds a clone of the baseline's snapshot, which
/// would keep that transaction open through the apply and pin the WAL (see `Baseline::close`).
#[tokio::test]
async fn staging_the_plan_leaves_no_clone_of_the_pass_snapshot() {
	let (old, new) = (Blake3Hash::from([1; 32]), Blake3Hash::from([2; 32]));
	let uuid = Uuid::from_u128(1);
	let mut prep = prepared(
		SyncMode::TwoWay,
		HashMap::from([("a.txt".to_string(), synced_file("a.txt", uuid, old, 4))]),
		vec![local_file("a.txt", old), local_file("b.txt", new)],
		view(vec![remote_file("a.txt", uuid, new, 4)], Vec::new(), &[]),
		HashMap::new(),
	);
	let snapshot = prep
		.baseline
		.snapshot_for_test()
		.expect("a stored baseline reads through a snapshot");
	// Each entry takes what the apply reads for it out of the snapshot: the download its row,
	// the upload the absence of one.
	let actions = [
		SyncAction::DownloadFile {
			rel_path: "a.txt".to_string(),
			remote_uuid: uuid,
		},
		upload("b.txt"),
	];
	let (_dir, stage) = Stage::in_temp_dir();
	let screen = Screen::new(stage, &[], &actions).unwrap();
	let plan = prep.stage_plan(screen).await.unwrap();
	assert_eq!(plan.pager().len(), 2);
	assert_eq!(
		snapshot.strong_count(),
		0,
		"a clone of the pass's snapshot outlives its plan"
	);
	drop(prep);
}

#[test]
fn local_roots_overlap_only_when_one_actually_contains_the_other() {
	let existing = Path::new("/sync/data");
	assert!(matches!(
		local_overlap(Path::new("/sync/data"), existing, 1),
		Some(PairOverlap::LocalRootInUse { pair: 1, .. })
	));
	assert!(matches!(
		local_overlap(Path::new("/sync/data/sub/deep"), existing, 1),
		Some(PairOverlap::LocalRootNested { pair: 1, .. })
	));
	assert!(matches!(
		local_overlap(Path::new("/sync"), existing, 1),
		Some(PairOverlap::LocalRootContains { pair: 1, .. })
	));
	// A sibling is disjoint, and so is a name that merely SHARES a prefix with the root: the
	// comparison is per path component, not per byte.
	assert!(local_overlap(Path::new("/sync/other"), existing, 1).is_none());
	assert!(local_overlap(Path::new("/sync/database"), existing, 1).is_none());
	assert!(local_overlap(Path::new("/elsewhere"), existing, 1).is_none());
}

/// A Windows drive root stored with the verbatim prefix overlaps a candidate in the plain
/// spelling as the same directory would, though the two parse to different prefixes.
#[cfg(windows)]
#[test]
fn a_verbatim_root_overlaps_its_plain_spelling() {
	let drive = Path::new(r"\\?\C:\Sync\Data");
	assert!(matches!(
		local_overlap(Path::new(r"C:\Sync\Data"), drive, 1),
		Some(PairOverlap::LocalRootInUse { pair: 1, .. })
	));
	assert!(matches!(
		local_overlap(Path::new(r"C:\Sync\Data\Sub"), drive, 1),
		Some(PairOverlap::LocalRootNested { pair: 1, .. })
	));
	assert!(matches!(
		local_overlap(Path::new(r"C:\Sync"), drive, 1),
		Some(PairOverlap::LocalRootContains { pair: 1, .. })
	));
	assert!(local_overlap(Path::new(r"C:\Sync\Database"), drive, 1).is_none());
}

/// The error a registration refused with.
#[cfg(windows)]
fn refused(result: Result<PairId, Error>) -> Error {
	match result {
		Ok(pair) => panic!("registered as pair {pair} over an overlapping root"),
		Err(error) => error,
	}
}

/// A confirmation stores a Windows root without the verbatim prefix, and either spelling of a
/// registered root finds the same pair again.
#[cfg(windows)]
#[tokio::test]
async fn a_confirmation_stores_a_windows_root_without_the_verbatim_prefix() {
	let dir = tempfile::tempdir().unwrap();
	let root = dir.path().join("root");
	std::fs::create_dir(&root).unwrap();
	let engine = SyncEngine::open(Arc::new(offline_client()), dir.path().join("baseline.db"))
		.await
		.unwrap();
	let remote = engine.client.root().uuid();

	let pair = test_support::prepare_and_confirm(&engine, root.clone(), remote, SyncMode::TwoWay)
		.await
		.unwrap();
	let pairs = engine.list_pairs().await.unwrap();
	assert_eq!(pairs.len(), 1);
	let stored = &pairs[0].local_root;
	assert!(
		!stored.starts_with(r"\\?\"),
		"the stored root keeps the verbatim prefix: {stored}"
	);
	assert_eq!(Path::new(stored), dunce::canonicalize(&root).unwrap());

	let verbatim = std::fs::canonicalize(&root).unwrap();
	assert!(verbatim.to_string_lossy().starts_with(r"\\?\"));
	for spelling in [root.clone(), verbatim, PathBuf::from(stored)] {
		assert_eq!(
			test_support::prepare_and_confirm(&engine, spelling.clone(), remote, SyncMode::TwoWay)
				.await
				.unwrap(),
			pair,
			"{spelling:?} registered another pair"
		);
	}
	assert_eq!(engine.list_pairs().await.unwrap().len(), 1);
}

/// A root an older build stored with the verbatim prefix is the directory it names: a candidate
/// at it, inside it or around it is refused, rather than registered beside it under the plain
/// spelling.
#[cfg(windows)]
#[tokio::test]
async fn a_verbatim_root_an_older_build_stored_is_still_overlapped() {
	let dir = tempfile::tempdir().unwrap();
	let outer = dir.path().join("outer");
	let root = outer.join("root");
	let inner = root.join("inner");
	std::fs::create_dir_all(&inner).unwrap();
	let engine = SyncEngine::open(Arc::new(offline_client()), dir.path().join("baseline.db"))
		.await
		.unwrap();
	// As a registration that stored `std::fs::canonicalize`'s spelling did. Written after the open,
	// so no open has simplified it.
	let verbatim = std::fs::canonicalize(&root).unwrap();
	let verbatim = verbatim.to_string_lossy();
	assert!(verbatim.starts_with(r"\\?\"));
	let remote = Uuid::from_u128(1);
	let (pair, _) = locked(&engine.control)
		.create_pair(&verbatim, remote, SyncMode::TwoWay)
		.unwrap();

	assert!(matches!(
		refused(test_support::register(&engine, &root, remote, SyncMode::TwoWay).await)
			.downcast_ref::<PairOverlap>(),
		Some(PairOverlap::LocalRootInUse { pair: p, .. }) if *p == pair
	));
	assert!(matches!(
		refused(
			test_support::register(&engine, &root, Uuid::from_u128(2), SyncMode::TwoWay).await
		)
		.downcast_ref::<PairOverlap>(),
		Some(PairOverlap::LocalRootInUse { pair: p, .. }) if *p == pair
	));
	assert!(matches!(
		refused(
			test_support::register(&engine, &inner, Uuid::from_u128(3), SyncMode::TwoWay).await
		)
		.downcast_ref::<PairOverlap>(),
		Some(PairOverlap::LocalRootNested { pair: p, .. }) if *p == pair
	));
	assert!(matches!(
		refused(
			test_support::register(&engine, &outer, Uuid::from_u128(4), SyncMode::TwoWay).await
		)
		.downcast_ref::<PairOverlap>(),
		Some(PairOverlap::LocalRootContains { pair: p, .. }) if *p == pair
	));
	assert_eq!(engine.list_pairs().await.unwrap().len(), 1);
}

/// Two pairs whose roots overlap now, however they were registered (here: written past the
/// registration's checks), are each refused by the overlap check, naming the other.
#[tokio::test]
async fn the_overlap_check_refuses_a_pair_whose_roots_overlap_another() {
	let dir = tempfile::tempdir().unwrap();
	let outer = dunce::canonicalize(dir.path()).unwrap().join("outer");
	let inner = outer.join("inner");
	std::fs::create_dir_all(&inner).unwrap();
	let engine = SyncEngine::open(Arc::new(offline_client()), dir.path().join("baseline.db"))
		.await
		.unwrap();
	let (outer_pair, _) = locked(&engine.control)
		.create_pair(
			outer.to_str().unwrap(),
			Uuid::from_u128(1),
			SyncMode::TwoWay,
		)
		.unwrap();
	let (inner_pair, _) = locked(&engine.control)
		.create_pair(
			inner.to_str().unwrap(),
			Uuid::from_u128(2),
			SyncMode::TwoWay,
		)
		.unwrap();

	let nested = engine.check_pair_overlap(inner_pair).await.unwrap_err();
	let contains = engine.check_pair_overlap(outer_pair).await.unwrap_err();

	assert!(matches!(
		nested.downcast_ref::<PairOverlap>(),
		Some(PairOverlap::LocalRootNested { pair, .. }) if *pair == outer_pair
	));
	assert!(matches!(
		contains.downcast_ref::<PairOverlap>(),
		Some(PairOverlap::LocalRootContains { pair, .. }) if *pair == inner_pair
	));
}

/// A pair alone in the registry overlaps nothing, and is checked without a request (the client is
/// offline).
#[tokio::test]
async fn the_overlap_check_passes_a_pair_alone_in_the_registry() {
	let dir = tempfile::tempdir().unwrap();
	let root = dir.path().join("root");
	std::fs::create_dir(&root).unwrap();
	let engine = SyncEngine::open(Arc::new(offline_client()), dir.path().join("baseline.db"))
		.await
		.unwrap();
	let remote = engine.client.root().uuid();
	let pair = test_support::prepare_and_confirm(&engine, root, remote, SyncMode::TwoWay)
		.await
		.unwrap();

	engine.check_pair_overlap(pair).await.unwrap();
}

#[tokio::test]
async fn the_overlap_check_of_an_unknown_pair_is_an_error() {
	let dir = tempfile::tempdir().unwrap();
	let engine = SyncEngine::open(Arc::new(offline_client()), dir.path().join("baseline.db"))
		.await
		.unwrap();

	let error = engine.check_pair_overlap(7).await.unwrap_err();

	assert_eq!(error.kind(), ErrorKind::InvalidState, "{error}");
}

/// The same relation between two REMOTE roots, decided from their ancestor chains. The chains
/// are what a partial cache view used to get wrong: `docs` is an ancestor of `reports` whether
/// or not anything has enumerated it, so the answer must come from a chain that reaches the
/// account root and not from what happens to be cached.
#[test]
fn remote_roots_overlap_only_when_one_chain_carries_the_other_root() {
	let (root, docs, reports, photos) = (
		Uuid::new_v4(),
		Uuid::new_v4(),
		Uuid::new_v4(),
		Uuid::new_v4(),
	);
	// Each chain is the root itself, then every ancestor up to the account root.
	let docs_chain = [docs, root];
	let reports_chain = [reports, docs, root];
	let photos_chain = [photos, root];

	assert!(matches!(
		remote_overlap(docs, &docs_chain, docs, &docs_chain, 1),
		Some(PairOverlap::RemoteRootInUse { pair: 1, .. })
	));
	assert!(matches!(
		remote_overlap(reports, &reports_chain, docs, &docs_chain, 1),
		Some(PairOverlap::RemoteRootNested { pair: 1, .. })
	));
	assert!(matches!(
		remote_overlap(docs, &docs_chain, reports, &reports_chain, 1),
		Some(PairOverlap::RemoteRootContains { pair: 1, .. })
	));
	// Siblings under one parent are disjoint, and sharing an ancestor is not a relation.
	assert!(remote_overlap(photos, &photos_chain, docs, &docs_chain, 1).is_none());
	assert!(remote_overlap(photos, &photos_chain, reports, &reports_chain, 1).is_none());
}

/// The reconciler's own one-line rendering of an action — what these tests assert plans by.
/// (The public [`PlannedAction`] rendering is pinned in `outcome.rs`.)
fn describe(action: &SyncAction) -> String {
	action.describe()
}

fn created(path: &str, replaced: Option<Uuid>) -> PendingKind {
	PendingKind::Created {
		path: path.to_string(),
		replaced,
	}
}

fn moved(from: &str, to: &str) -> PendingKind {
	PendingKind::Moved {
		from: from.to_string(),
		to: to.to_string(),
	}
}

/// A directory this engine renamed in place, which the cache still lists under its old
/// spelling, is shown at the new one — children and all. Leaving the children behind would read
/// them as untracked remote items beside tracked ones gone missing.
#[test]
fn folding_a_directory_rename_carries_its_subtree() {
	let (dir, child) = (Uuid::new_v4(), Uuid::new_v4());
	let node = |path: &str, uuid: Uuid, kind: NodeKind| RemoteNode {
		rel_path: path.to_string(),
		kind,
		remote_uuid: uuid,
		stable_uuid: None,
		content_hash: None,
		size: 0,
		modified_millis: 0,
	};
	let mut nodes: Side<RemoteNode> = [
		("Docs".to_string(), node("Docs", dir, NodeKind::Dir)),
		(
			"Docs/a.txt".to_string(),
			node("Docs/a.txt", child, NodeKind::File),
		),
	]
	.into_iter()
	.collect();
	// The move is the journal's one record, so the index holds the directory at its old path.
	let journal = HashMap::from([(
		dir,
		PendingWrite {
			at: Instant::now(),
			pair: PAIR,
			seq: 0,
			kind: moved("Docs", "docs"),
		},
	)]);
	let mut path_of = ViewIndex::new(&journal);
	// Built BEFORE the fold, as it is for a fold that has already answered one record the two
	// paths it names could not: the assertions below are then about the index being kept in
	// step, which is what they were about when it was built unconditionally.
	assert!(
		path_of
			.at(&nodes, &Baseline::default(), Uuid::new_v4())
			.is_none()
	);
	let mut changed = BTreeSet::new();
	assert!(fold_move(
		&mut nodes,
		&mut path_of,
		&Baseline::default(),
		dir,
		"Docs",
		"docs",
		&mut changed,
	));
	let mut paths: Vec<String> = nodes
		.whole()
		.paths()
		.map(|path| path.into_owned())
		.collect();
	paths.sort_unstable();
	assert_eq!(paths, ["docs", "docs/a.txt"]);
	assert_eq!(
		nodes.whole().at("docs/a.txt").unwrap().rel_path,
		"docs/a.txt"
	);
	assert_eq!(
		path_of.at(&nodes, &Baseline::default(), child).as_deref(),
		Some("docs/a.txt")
	);
	assert_eq!(
		path_of.at(&nodes, &Baseline::default(), dir).as_deref(),
		Some("docs")
	);
	// And every key it moved, BY NAME: both ends for the directory and both for each child it
	// carried. A key the fold leaves out here is a key a change-scoped reconcile never visits,
	// so the re-key would be invisible to the very pass that made it.
	assert_eq!(
		changed.iter().map(String::as_str).collect::<Vec<_>>(),
		["Docs", "Docs/a.txt", "docs", "docs/a.txt"],
		"the fold must record both ends of every key it re-keyed"
	);
}

fn hash(byte: u8) -> Blake3Hash {
	Blake3Hash::from([byte; 32])
}

/// A held conflict row for `a.txt` whose two sides carry the same content evidence — what
/// `record_conflict` writes once both sides have converged while the conflict was held.
fn converged_conflict(uuid: Uuid) -> BaselineEntry {
	BaselineEntry {
		rel_path: "a.txt".to_string(),
		kind: NodeKind::File,
		remote_uuid: Some(uuid),
		content_hash: Some(hash(3)),
		size: Some(5),
		local_mtime: Some(111),
		remote_modified: Some(222),
		state: BaselineState::Conflicted,
		local_kind: Some(NodeKind::File),
		remote_kind: Some(NodeKind::File),
		remote_hash: Some(hash(3)),
		remote_size: Some(5),
		remote_stable_uuid: Some(StableUuid::new_for_test(uuid)),
		agreed_hash: None,
	}
}

fn local_map(hash: Blake3Hash) -> HashMap<String, LocalNode> {
	HashMap::from([(
		"a.txt".to_string(),
		LocalNode {
			rel_path: "a.txt".to_string(),
			kind: NodeKind::File,
			size: 5,
			mtime_millis: 111,
			mtime_nanos: 0,
			content_hash: Some(hash),
		},
	)])
}

fn remote_map(uuid: Uuid, hash: Blake3Hash) -> HashMap<String, RemoteNode> {
	HashMap::from([(
		"a.txt".to_string(),
		RemoteNode {
			rel_path: "a.txt".to_string(),
			kind: NodeKind::File,
			remote_uuid: uuid,
			stable_uuid: Some(StableUuid::new_for_test(uuid)),
			content_hash: Some(hash),
			size: 5,
			modified_millis: 222,
		},
	)])
}

/// Both sides converged while the conflict was held: keeping the local copy has nothing left
/// to push, so the resolution must record the whole synced state rather than a half row the
/// next pass reads as a local modification.
#[test]
fn keeping_local_on_a_converged_conflict_records_a_clean_synced_row() {
	let uuid = Uuid::new_v4();
	let entry = resolution_entry(
		"a.txt",
		&converged_conflict(uuid),
		ConflictResolution::KeepLocal,
	)
	.expect("the remote side had a kind, so a row is written");

	assert_eq!(entry.state, BaselineState::Synced);
	assert_eq!(
		entry.content_hash,
		Some(hash(3)),
		"the converged content is recorded"
	);
	assert_eq!(entry.size, Some(5));
	assert_eq!(entry.local_mtime, Some(111));
	assert_eq!(entry.remote_uuid, Some(uuid));
	assert_eq!(
		entry.agreed_hash, entry.content_hash,
		"resolving records what the two sides now agree on"
	);

	let baseline = HashMap::from([("a.txt".to_string(), entry)]);
	assert!(
		plan::reconcile(
			SyncMode::TwoWay,
			&tree(&baseline),
			&local_map(hash(3)),
			&remote_map(uuid, hash(3)),
			&plan::PassHolds::default(),
			plan::PassPaths::Whole,
		)
		.actions
		.is_empty(),
		"the resolved path is settled: the next pass plans nothing at all"
	);
}

/// The mirror image: keeping the REMOTE copy of a converged conflict also has nothing left to
/// transfer, so it too must record the whole synced state instead of a half row.
#[test]
fn keeping_remote_on_a_converged_conflict_records_a_clean_synced_row() {
	let uuid = Uuid::new_v4();
	let entry = resolution_entry(
		"a.txt",
		&converged_conflict(uuid),
		ConflictResolution::KeepRemote,
	)
	.expect("the local side had a kind, so a row is written");

	assert_eq!(entry.state, BaselineState::Synced);
	assert_eq!(
		entry.remote_uuid,
		Some(uuid),
		"the converged remote version is recorded"
	);
	assert_eq!(entry.remote_modified, Some(222));
	assert_eq!(entry.content_hash, Some(hash(3)));
	assert_eq!(
		entry.agreed_hash, entry.content_hash,
		"resolving records what the two sides now agree on"
	);

	let baseline = HashMap::from([("a.txt".to_string(), entry)]);
	assert!(
		plan::reconcile(
			SyncMode::TwoWay,
			&tree(&baseline),
			&local_map(hash(3)),
			&remote_map(uuid, hash(3)),
			&plan::PassHolds::default(),
			plan::PassPaths::Whole,
		)
		.actions
		.is_empty(),
		"the resolved path is settled: the next pass plans nothing at all"
	);
}

/// And the diverged case still pulls: with the sides genuinely different the row keeps no
/// remote anchor, so the remote copy reads as the change.
#[test]
fn keeping_remote_on_a_diverged_conflict_still_pulls_the_remote_copy() {
	let uuid = Uuid::new_v4();
	let held = BaselineEntry {
		remote_hash: Some(hash(9)),
		..converged_conflict(uuid)
	};
	let entry = resolution_entry("a.txt", &held, ConflictResolution::KeepRemote)
		.expect("the local side had a kind, so a row is written");
	assert_eq!(
		entry.remote_uuid, None,
		"a diverged remote side must still read as changed"
	);
	assert_eq!(
		entry.agreed_hash,
		Some(hash(3)),
		"the resolution settles on the row's content, so the pull below is not re-read as a \
			 concurrent edit and the path does not conflict forever"
	);

	let baseline = HashMap::from([("a.txt".to_string(), entry)]);
	let actions = plan::reconcile(
		SyncMode::TwoWay,
		&tree(&baseline),
		&local_map(hash(3)),
		&remote_map(uuid, hash(9)),
		&plan::PassHolds::default(),
		plan::PassPaths::Whole,
	)
	.actions;
	assert_eq!(
		actions.iter().map(describe).collect::<Vec<_>>(),
		vec!["download file \"a.txt\"".to_string()],
	);
}

/// The ordinary case is unchanged: the sides really do differ, so the row is anchored to the
/// remote alone and the local copy is pushed on the next pass.
#[test]
fn keeping_local_on_a_diverged_conflict_still_pushes_the_local_copy() {
	let uuid = Uuid::new_v4();
	let held = BaselineEntry {
		remote_hash: Some(hash(9)),
		..converged_conflict(uuid)
	};
	let entry = resolution_entry("a.txt", &held, ConflictResolution::KeepLocal)
		.expect("the remote side had a kind, so a row is written");
	assert_eq!(
		entry.content_hash, None,
		"a diverged local side must still read as changed"
	);
	assert_eq!(
		entry.agreed_hash, None,
		"there is nothing agreed yet: the local copy has still to be pushed"
	);

	let baseline = HashMap::from([("a.txt".to_string(), entry)]);
	let actions = plan::reconcile(
		SyncMode::TwoWay,
		&tree(&baseline),
		&local_map(hash(3)),
		&remote_map(uuid, hash(9)),
		&plan::PassHolds::default(),
		plan::PassPaths::Whole,
	)
	.actions;
	assert_eq!(
		actions.iter().map(describe).collect::<Vec<_>>(),
		vec!["upload file \"a.txt\"".to_string()],
	);
}
/// A remote node the snapshot holds at `path`.
fn node_at(path: &str, uuid: Uuid) -> Side<RemoteNode> {
	Side::from(HashMap::from([(
		path.to_string(),
		RemoteNode {
			rel_path: path.to_string(),
			kind: NodeKind::File,
			remote_uuid: uuid,
			stable_uuid: Some(StableUuid::new_for_test(uuid)),
			content_hash: None,
			size: 0,
			modified_millis: 0,
		},
	)]))
}

/// A baseline row as the apply layer writes it straight after a remote write.
fn written_at(path: &str, uuid: Uuid, kind: NodeKind, hash: Option<Blake3Hash>) -> BaselineEntry {
	BaselineEntry {
		rel_path: path.to_string(),
		kind,
		remote_uuid: Some(uuid),
		content_hash: hash,
		size: Some(5),
		local_mtime: Some(111),
		remote_modified: Some(222),
		state: BaselineState::Synced,
		local_kind: None,
		remote_kind: None,
		remote_hash: None,
		remote_size: None,
		remote_stable_uuid: Some(StableUuid::new_for_test(uuid)),
		agreed_hash: None,
	}
}

/// The baseline an upload of `a.txt` leaves behind.
fn written_row(uuid: Uuid, hash: Blake3Hash) -> HashMap<String, BaselineEntry> {
	HashMap::from([(
		"a.txt".to_string(),
		written_at("a.txt", uuid, NodeKind::File, Some(hash)),
	)])
}

/// A pass that panics — a baseline read that failed panics on purpose — comes back as the
/// pass's error, which the watch loop backs off on, instead of unwinding into the loop's task
/// and ending it without a word.
#[tokio::test]
async fn a_panicking_pass_fails_as_a_pass() {
	let failed = pass_panics_as_errors::<()>(7, "the pass", async {
		panic!("reading pair 7's baseline rows failed: disk I/O error")
	})
	.await
	.expect_err("a pass that panicked is a failed pass");
	assert!(
		failed
			.to_string()
			.contains("the pass panicked: reading pair 7's baseline rows failed"),
		"{failed}"
	);
	let owned =
		pass_panics_as_errors::<()>(7, "the pass", async { panic!("{}", String::from("owned")) })
			.await
			.expect_err("a pass that panicked is a failed pass");
	assert!(
		owned.to_string().contains("the pass panicked: owned"),
		"{owned}"
	);
	assert!(
		pass_panics_as_errors(7, "the pass", async { Ok(3) })
			.await
			.is_ok_and(|n| n == 3)
	);
}

/// The restart this journal exists for: the engine that made the write is gone, and the one
/// that reopens its baseline DB seconds later has nothing in memory to fold. Loading the
/// persisted journal is what keeps it from reading the just-uploaded file as absent and
/// uploading it a second time.
#[tokio::test]
async fn a_create_a_previous_engine_journalled_is_folded_after_a_reopen() {
	let path = std::env::temp_dir().join(format!("filen_sync_journal_{}.db", Uuid::new_v4()));
	let uuid = Uuid::new_v4();
	let baseline = written_row(uuid, hash(1));
	let pair = {
		let store = BaselineStore::open(&path).unwrap();
		let (pair, _) = store
			.create_pair("/root", Uuid::new_v4(), SyncMode::LocalToRemote)
			.unwrap();
		store
			.record_pending(
				&PendingRow {
					pair,
					uuid,
					kind: created("a.txt", None),
					recorded_at: Utc::now().timestamp_millis(),
				},
				&[BaselineChange::Upsert(&baseline["a.txt"])],
				&[],
			)
			.unwrap();
		pair
		// The engine "exits" here, taking its in-memory journal with it.
	};

	// The restart itself: a real `open` on the same DB, so what is under test is the wiring
	// the reopened engine actually runs — loading the journal and aging it — not a
	// hand-assembled stand-in for it.
	let engine = SyncEngine::open(Arc::new(offline_client()), path.clone())
		.await
		.unwrap();

	// The cache is still behind: its snapshot has nothing at all under the root yet.
	let mut remote = Side::default();
	let holds = engine
		.pending
		.settle(pair, &engine.observed.snapshot(), &remote.whole());
	assert_eq!(
		engine
			.pending
			.fold_into(pair, &tree(&baseline), &mut remote, &mut BTreeSet::new()),
		1,
		"the reopened engine folds the write its predecessor made"
	);

	let actions = plan::reconcile(
		SyncMode::LocalToRemote,
		&tree(&baseline),
		&local_map(hash(1)),
		&remote.whole(),
		&holds,
		plan::PassPaths::Whole,
	)
	.actions;
	assert!(
		actions.is_empty(),
		"the restart re-does the pass's writes: {:?}",
		actions.iter().map(describe).collect::<Vec<_>>()
	);
	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// `retry_all` clears every failure streak of the pair it names and none of another pair's, and
/// refuses a pair nobody registered.
#[tokio::test]
async fn retry_all_clears_every_streak_of_its_pair_alone() {
	let dir = tempfile::tempdir().unwrap();
	let engine = SyncEngine::open(Arc::new(offline_client()), dir.path().join("baseline.db"))
		.await
		.unwrap();
	let (pair, other) = {
		let control = locked(&engine.control);
		let (pair, _) = control
			.create_pair("/root", Uuid::new_v4(), SyncMode::TwoWay)
			.unwrap();
		let (other, _) = control
			.create_pair("/other", Uuid::new_v4(), SyncMode::TwoWay)
			.unwrap();
		for path in ["a.txt", "b/c.txt"] {
			control
				.record_failure(pair, path, "boom", SyncProblemCause::Unknown, 1_000)
				.unwrap();
			control
				.record_failure(other, path, "boom", SyncProblemCause::Unknown, 1_000)
				.unwrap();
		}
		(pair, other)
	};

	engine.retry_all(pair).await.unwrap();
	{
		let control = locked(&engine.control);
		assert!(control.failures(pair).unwrap().is_empty());
		assert_eq!(control.failures(other).unwrap().len(), 2);
	}

	let unknown = engine.retry_all(pair + 9_999).await.unwrap_err();
	assert!(
		unknown.to_string().contains("unknown sync pair"),
		"{unknown}"
	);
}

/// Watching a paused pair is refused rather than started idle: a handle whose loop runs nothing
/// looks exactly like a broken watch, and the caller who paused the pair is the one who can say
/// whether it should be running.
#[tokio::test]
async fn a_watch_on_a_paused_pair_is_refused() {
	let path = std::env::temp_dir().join(format!("filen_sync_watch_paused_{}.db", Uuid::new_v4()));
	let engine = Arc::new(
		SyncEngine::open(Arc::new(offline_client()), path.clone())
			.await
			.unwrap(),
	);
	let (pair, _) = locked(&engine.control)
		.create_pair("/root", Uuid::new_v4(), SyncMode::TwoWay)
		.unwrap();
	engine.pause_pair(pair).await.unwrap();

	let error = match Arc::clone(&engine).watch(pair).await {
		Ok(_) => panic!("a paused pair must not be watchable"),
		Err(error) => error.to_string(),
	};
	assert!(
		error.contains("paused") && error.contains("resume"),
		"the refusal must say what to do about it: {error}"
	);
	// An id nobody registered is still reported as unknown, not as paused.
	let unknown = match Arc::clone(&engine).watch(pair + 9_999).await {
		Ok(_) => panic!("an unknown pair must not be watchable"),
		Err(error) => error.to_string(),
	};
	assert!(unknown.contains("unknown sync pair"), "{unknown}");

	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// A second engine on a baseline another engine has open is refused, naming the baseline, and
/// opens once the first is dropped; an engine on another baseline opens beside it.
#[tokio::test]
async fn a_second_engine_on_an_open_baseline_is_refused_until_the_first_is_dropped() {
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("baseline.db");
	let first = SyncEngine::open(Arc::new(offline_client()), path.clone())
		.await
		.unwrap();

	let refused = match SyncEngine::open(Arc::new(offline_client()), path.clone()).await {
		Ok(_) => panic!("a second engine opened a baseline the first one has open"),
		Err(error) => error,
	};
	assert_eq!(refused.kind(), ErrorKind::IO, "{refused}");
	assert_eq!(
		refused
			.downcast_ref::<BaselineInUse>()
			.map(|in_use| in_use.path.as_path()),
		Some(path.as_path()),
		"{refused}"
	);

	let other = SyncEngine::open(Arc::new(offline_client()), dir.path().join("other.db"))
		.await
		.unwrap();
	drop(first);
	SyncEngine::open(Arc::new(offline_client()), path)
		.await
		.unwrap();
	drop(other);
}

/// An engine refused a baseline sweeps nothing beside it: what would pass for a crash's leftover
/// stage there is a live pass of the engine that has the baseline open.
#[tokio::test]
async fn an_engine_refused_a_baseline_leaves_the_stages_beside_it_alone() {
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("baseline.db");
	let first = SyncEngine::open(Arc::new(offline_client()), path.clone())
		.await
		.unwrap();
	let live = dir.path().join("baseline.db-stage-1-0");
	std::fs::write(&live, b"a stage of the first engine's pass").unwrap();

	match SyncEngine::open(Arc::new(offline_client()), path).await {
		Ok(_) => panic!("a second engine opened a baseline the first one has open"),
		Err(error) => assert!(error.downcast_ref::<BaselineInUse>().is_some(), "{error}"),
	}
	assert!(
		live.exists(),
		"a refused open swept a stage of the engine that has the baseline open"
	);
	drop(first);
}

/// Where the platform has no file locks (Android's std has no `try_lock`), the engine opens
/// without one rather than refusing every open.
#[test]
fn an_unsupported_file_lock_opens_the_baseline_unlocked() {
	let settled = BaselineLock::settle(
		Err(std::fs::TryLockError::Error(
			std::io::ErrorKind::Unsupported.into(),
		)),
		tempfile::tempfile().unwrap(),
		Path::new("baseline.db"),
		Path::new("baseline.db-lock"),
	);
	assert!(matches!(settled, Ok(None)), "{:?}", settled.err());
}

/// Any other failure to take the lock refuses the open, naming the lock file.
#[test]
fn a_lock_that_fails_otherwise_refuses_the_open() {
	let refused = match BaselineLock::settle(
		Err(std::fs::TryLockError::Error(
			std::io::ErrorKind::PermissionDenied.into(),
		)),
		tempfile::tempfile().unwrap(),
		Path::new("baseline.db"),
		Path::new("baseline.db-lock"),
	) {
		Ok(_) => panic!("a lock that failed opened the baseline"),
		Err(error) => error,
	};
	assert_eq!(refused.kind(), ErrorKind::IO, "{refused}");
	assert!(
		refused
			.to_string()
			.contains("locking the sync engine's lock file baseline.db-lock"),
		"{refused}"
	);
}

/// A pass leaves its pair's writing connection holding the pages it wrote through, and a watch
/// then idles on them; every pass that reads gives that cache back on its way out, so the
/// writer's next read of a page goes to the file again.
#[tokio::test]
async fn a_finished_pass_gives_back_the_pair_writers_page_cache() {
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("baseline.db");
	let local = dir.path().join("local");
	std::fs::create_dir(&local).unwrap();
	let engine = SyncEngine::open(Arc::new(offline_client()), path.clone())
		.await
		.unwrap();
	let (pair, _) = locked(&engine.control)
		.create_pair(local.to_str().unwrap(), Uuid::new_v4(), SyncMode::TwoWay)
		.unwrap();
	let store = cache_a_rewritten_page(&engine, pair, &path).await;

	// Offline, so the pass reads the baseline and then fails at the remote side: the way out is
	// what is under test, and every pass that reads takes the same one.
	engine
		.sync_once(pair)
		.await
		.expect_err("an offline pass reads no remote side");

	assert_eq!(
		writers_page(&store),
		"gone-page",
		"the page cache was given back, so the read went to the file"
	);
}

/// A watch wake with nothing announced runs no pass, so it gives back no page cache: it read
/// nothing.
#[tokio::test]
async fn an_idle_wake_keeps_the_pair_writers_page_cache() {
	let (_root, engine, pair, path) = engine_with_pair("idle_wake_release").await;
	// Watched, with nothing announced on either side: the wake a quiet tree's watch makes.
	let changes = engine.pair_changes(pair).await;
	watched(&changes);
	assert!(changes.is_idle());
	let store = cache_a_rewritten_page(&engine, pair, &path).await;

	// Offline, so a pass that read would fail at the remote side: `Ok` is a pass never started.
	engine
		.sync_pass(pair, &mut |_, _| {}, WhenIdle::Skip)
		.await
		.expect("an idle wake runs no pass");

	assert_eq!(
		writers_page(&store),
		"kept-page",
		"the idle wake gave the page cache back"
	);
	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// A dry run reads what a pass reads and gives back what that cached when it ends, as a pass
/// does, whatever its read came to.
#[tokio::test]
async fn a_dry_run_gives_back_the_pair_writers_page_cache() {
	let (_root, engine, pair, path) = engine_with_pair("plan_release").await;
	let store = cache_a_rewritten_page(&engine, pair, &path).await;

	// Offline, so the read fails before anything is planned: the way out is what is under test.
	engine
		.plan_pair(pair)
		.await
		.expect_err("an offline dry run reads no remote side");

	assert_eq!(
		writers_page(&store),
		"gone-page",
		"the dry run kept the page cache"
	);
	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// So does an adoption, which reads both sides as a dry run does before it writes the rows it
/// adopted.
#[tokio::test]
async fn an_adoption_gives_back_the_pair_writers_page_cache() {
	let (_root, engine, pair, path) = engine_with_pair("adopt_release").await;
	let store = cache_a_rewritten_page(&engine, pair, &path).await;

	// Offline, as the dry run above.
	engine
		.reconfigure_pair(pair, SyncMode::LocalToRemote, Backlog::AdoptDestination)
		.await
		.expect_err("an offline adoption reads no remote side");

	assert_eq!(
		writers_page(&store),
		"gone-page",
		"the adoption kept the page cache"
	);
	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// And so does the confirmation sweep a resume runs, which reads every unconfirmed row.
#[tokio::test]
async fn a_confirmation_sweep_gives_back_the_pair_writers_page_cache() {
	let (_root, engine, pair, path) = engine_with_pair("sweep_release").await;
	// A push no announcement has confirmed, so the sweep reads the rows instead of returning at
	// its first look.
	let pushed = synced_file(
		"pushed.txt",
		Uuid::from_u128(1),
		Blake3Hash::from([1; 32]),
		4,
	);
	locked(&engine.pair_store(pair).await.unwrap())
		.upsert_entry(pair, &pushed)
		.unwrap();
	let store = cache_a_rewritten_page(&engine, pair, &path).await;

	engine.sweep_confirmations(pair).await.unwrap();

	assert_eq!(
		writers_page(&store),
		"gone-page",
		"the sweep kept the page cache"
	);
	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// Leave `pair`'s writing connection holding a page, then change that page's bytes on disk
/// behind SQLite's back: [`writers_page`] answers `"kept-page"` from the writer's cache until
/// that cache is given back, and `"gone-page"` from the file after.
async fn cache_a_rewritten_page(engine: &SyncEngine, pair: PairId, path: &Path) -> SharedStore {
	let store = engine.pair_store(pair).await.unwrap();
	locked(&store)
		.writer()
		.execute_batch(
			"CREATE TABLE probe (v TEXT); INSERT INTO probe VALUES ('kept-page'); \
				 PRAGMA wal_checkpoint(TRUNCATE);",
		)
		.unwrap();
	assert_eq!(writers_page(&store), "kept-page");
	rewrite_behind_sqlite(path, b"kept-page", b"gone-page");
	store
}

/// The page [`cache_a_rewritten_page`] left, read through the pair's writing connection.
fn writers_page(store: &SharedStore) -> String {
	locked(store)
		.writer()
		.query_row("SELECT v FROM probe", [], |row| row.get(0))
		.unwrap()
}

/// Every stage an engine makes for a pair is a file of its own beside the baseline, so a second
/// one — a dry run's, or the next pass's — never opens or truncates a stage that is still being
/// read; each goes when it is dropped, and an engine opening the baseline removes those a crash
/// left behind.
#[tokio::test]
async fn each_stage_of_a_pair_is_a_file_of_its_own() {
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("baseline.db");
	let leftover = dir.path().join("baseline.db-stage-1-0");
	std::fs::write(&leftover, b"a crashed pass's stage").unwrap();
	let engine = SyncEngine::open(Arc::new(offline_client()), path.clone())
		.await
		.unwrap();
	assert!(!leftover.exists(), "the open left a stage behind");
	let (pair, _) = locked(&engine.control)
		.create_pair("/root", Uuid::new_v4(), SyncMode::TwoWay)
		.unwrap();

	let live = engine.stage(pair).unwrap();
	let live_path = live.path().to_owned();
	assert_eq!(
		live_path,
		dir.path().join(format!("baseline.db-stage-{pair}-0"))
	);
	let mut live = stage::PlanWriter::new(live).unwrap();
	live.push(&PlannedEntry::bare(upload("kept.txt"))).unwrap();

	let other = engine.stage(pair).unwrap();
	let other_path = other.path().to_owned();
	assert_eq!(
		other_path,
		dir.path().join(format!("baseline.db-stage-{pair}-1"))
	);
	stage::PlanWriter::new(other).unwrap();
	assert!(!other_path.exists(), "a dropped stage left its file");

	let mut read = Vec::new();
	live.finish()
		.unwrap()
		.pager()
		.sweep(None, |entry| read.push(entry.action))
		.unwrap();
	assert_eq!(read, [upload("kept.txt")]);
	assert!(!live_path.exists(), "a dropped stage left its file");
}

/// A hold leaves a watched pair idle, so an approval has to give the pair its next pass itself:
/// due, whole, and announced on the doorbell its watch waits on — or the approved batch waits
/// for whatever wakes the watch next, often the safety net minutes later.
#[tokio::test]
async fn an_approval_makes_the_next_pass_due_and_wakes_the_watch() {
	let path = std::env::temp_dir().join(format!("filen_sync_approve_{}.db", Uuid::new_v4()));
	let engine = SyncEngine::open(Arc::new(offline_client()), path.clone())
		.await
		.unwrap();
	let (pair, _) = locked(&engine.control)
		.create_pair("/root", Uuid::new_v4(), SyncMode::TwoWay)
		.unwrap();
	let changes = engine.pair_changes(pair).await;
	watched(&changes);
	changes.note_deletion_hold();
	let doorbell = changes.doorbell();
	assert!(changes.is_idle(), "a hold alone wakes nothing");
	assert!(
		doorbell.notified().now_or_never().is_none(),
		"nothing has rung yet"
	);

	engine.approve_deletions(pair, "0123456789abcdef").await;

	assert!(
		doorbell.notified().now_or_never().is_some(),
		"the approval must wake the pair's watch"
	);
	assert!(!changes.is_idle(), "the approved pass is due");
	assert_eq!(
		changes.take().full_pass_reason(10),
		Some(FullPassReason::DeletionHold),
		"and reads whole, the only read that reproduces the batch"
	);
	assert_eq!(
		engine.take_approval(pair, "0123456789abcdef", false).await,
		Some(HeldBatch::Apply),
		"the approval itself is stored for that pass"
	);

	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// A restoration has the approval's shape: stored for the next pass, which it makes due and
/// whole and wakes the watch for. It acts only on the batch its token names — a stale token is
/// never taken for the batch the pass holds — and a later approval or restoration of the pair
/// replaces it.
#[tokio::test]
async fn a_restoration_names_one_batch_and_wakes_the_watch() {
	let path = std::env::temp_dir().join(format!("filen_sync_restore_{}.db", Uuid::new_v4()));
	let engine = SyncEngine::open(Arc::new(offline_client()), path.clone())
		.await
		.unwrap();
	let (pair, _) = locked(&engine.control)
		.create_pair("/root", Uuid::new_v4(), SyncMode::TwoWay)
		.unwrap();
	let changes = engine.pair_changes(pair).await;
	watched(&changes);
	changes.note_deletion_hold();
	let doorbell = changes.doorbell();
	assert!(changes.is_idle(), "a hold alone wakes nothing");

	engine.restore_deletions(pair, "stale").await;
	assert!(
		doorbell.notified().now_or_never().is_some(),
		"the restoration must wake the pair's watch"
	);
	assert_eq!(
		changes.take().full_pass_reason(10),
		Some(FullPassReason::DeletionHold),
		"and reads whole, the only read that reproduces the batch"
	);
	assert_eq!(
		engine.take_approval(pair, "current", false).await,
		None,
		"a stale token restores nothing the pass holds now"
	);

	engine.approve_deletions(pair, "current").await;
	engine.restore_deletions(pair, "current").await;
	assert_eq!(
		engine.take_approval(pair, "current", false).await,
		Some(HeldBatch::Restore),
		"the later decision on the batch is the one the pass acts on"
	);
	assert_eq!(
		engine.take_approval(pair, "current", false).await,
		None,
		"and it is one-shot"
	);

	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// `prep` reconciled and screened as a pass screens it, under a guard that holds every deletion.
fn screened_holding_all(prep: &mut Prepared) -> (tempfile::TempDir, Screened) {
	prep.record.delete_guard = DeleteGuard::new(0, 0.0).unwrap();
	let (dir, stage) = Stage::in_temp_dir();
	let screened = reconcile_and_screen(prep, screen_state(prep), || Ok(stage)).unwrap();
	assert!(screened.pass_token.is_some(), "the batch is held");
	(dir, screened)
}

/// The rows of a tree synced on both sides: `d/`, `d/a.txt`, `d/sub/`, `d/sub/b.txt` and
/// `top.txt`, each file `size` bytes hashing to `hash`, plus `keep.txt`, which neither side
/// deletes.
fn synced_tree(hash: Blake3Hash, size: u64) -> (HashMap<String, BaselineEntry>, Vec<RemoteNode>) {
	let dirs = [("d", 1), ("d/sub", 2)];
	let files = [
		("d/a.txt", 3),
		("d/sub/b.txt", 4),
		("top.txt", 5),
		("keep.txt", 6),
	];
	let mut rows = HashMap::new();
	let mut remote = Vec::new();
	for (path, n) in dirs {
		rows.insert(path.to_string(), dir_row(path, Uuid::from_u128(n)));
		remote.push(remote_dir(path, Uuid::from_u128(n)));
	}
	for (path, n) in files {
		rows.insert(
			path.to_string(),
			synced_file(path, Uuid::from_u128(n), hash, size),
		);
		remote.push(remote_file(path, Uuid::from_u128(n), hash, size));
	}
	(rows, remote)
}

fn download(rel_path: &str, n: u128) -> SyncAction {
	SyncAction::DownloadFile {
		rel_path: rel_path.to_string(),
		remote_uuid: Uuid::from_u128(n),
	}
}

fn create_local_dir(rel_path: &str) -> SyncAction {
	SyncAction::CreateLocalDir {
		rel_path: rel_path.to_string(),
	}
}

/// A change-scoped pass whose local scan is incomplete leaves an approval for the whole pass the
/// approval makes next, rather than consume it with nothing to release; a restoration, which such
/// a pass refuses, it takes.
#[tokio::test]
async fn an_approval_waits_out_a_change_scoped_pass_whose_scan_is_incomplete() {
	let path = std::env::temp_dir().join(format!("filen_sync_approve_{}.db", Uuid::new_v4()));
	let engine = SyncEngine::open(Arc::new(offline_client()), path.clone())
		.await
		.unwrap();
	let (pair, _) = locked(&engine.control)
		.create_pair("/root", Uuid::new_v4(), SyncMode::TwoWay)
		.unwrap();

	engine.approve_deletions(pair, "batch").await;
	assert_eq!(engine.take_approval(pair, "batch", true).await, None);
	assert_eq!(
		engine.take_approval(pair, "batch", false).await,
		Some(HeldBatch::Apply)
	);

	engine.restore_deletions(pair, "batch").await;
	assert_eq!(
		engine.take_approval(pair, "batch", true).await,
		Some(HeldBatch::Restore)
	);

	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// `prep` with a local scan that could not read `unread`.
fn incomplete(mut prep: Prepared, unread: &[&str]) -> Prepared {
	prep.local_scan.complete = false;
	for path in unread {
		prep.local_scan.gaps.unreadable(
			path,
			&std::io::Error::from(std::io::ErrorKind::PermissionDenied),
		);
	}
	prep
}

/// `prep` screened and held for its incomplete scan, then approved as its pass approves it: what
/// that releases past the guard, and what it leaves held, each sorted by path.
fn approved_incomplete(prep: &Prepared) -> (Vec<SyncAction>, Vec<SyncAction>, Screened) {
	let (_dir, stage) = Stage::in_temp_dir();
	let mut screened = reconcile_and_screen(prep, screen_state(prep), || Ok(stage)).unwrap();
	assert_eq!(screened.reason, Some(GuardReason::ScanIncomplete));
	let (safe, held) = (
		screened.count(Rows::Safe).unwrap(),
		screened.count(Rows::Held).unwrap(),
	);
	let Approval::Released(released) = screened.approve_on(prep, &screen_state(prep)).unwrap()
	else {
		panic!("the approval is refused");
	};
	assert_eq!(screened.count(Rows::Safe).unwrap(), safe + released);
	assert_eq!(screened.count(Rows::Held).unwrap(), held - released);
	let sorted = |rows| {
		let mut actions = read(&screened, rows);
		actions.sort_by(|a, b| a.rel_path().cmp(b.rel_path()));
		actions
	};
	let (safe, held) = (sorted(Rows::Safe), sorted(Rows::Held));
	// What is left is a batch of its own, held for the same reason; with nothing left there is none.
	let reason = (!held.is_empty()).then_some(GuardReason::ScanIncomplete);
	assert_eq!(
		screened.pass_token,
		reason
			.as_ref()
			.map(|reason| deletion_batch_token(&held, reason))
	);
	assert_eq!(screened.reason, reason);
	(safe, held, screened)
}

fn trash(rel_path: &str, kind: NodeKind, n: u128) -> SyncAction {
	SyncAction::TrashRemote {
		rel_path: rel_path.to_string(),
		kind,
		remote_uuid: Uuid::from_u128(n),
	}
}

fn delete_local(rel_path: &str, kind: NodeKind) -> SyncAction {
	SyncAction::DeleteLocal {
		rel_path: rel_path.to_string(),
		kind,
	}
}

/// [`synced_tree`] with `d/sub` unreadable, `top.txt` deleted locally and `keep.txt` in the cloud.
fn unreadable_sub_and_real_deletions() -> Prepared {
	let (rows, mut remote) = synced_tree(hash(1), 4);
	remote.retain(|node| node.rel_path != "keep.txt");
	prepared(
		SyncMode::TwoWay,
		rows,
		vec![
			local_dir("d"),
			local_file("d/a.txt", hash(1)),
			local_file("keep.txt", hash(1)),
		],
		view(remote, Vec::new(), &[]),
		HashMap::new(),
	)
}

/// An unreadable directory reads as deleted along with everything in it. Approving the batch held
/// for it applies the real deletions beside it, on either side, and leaves the rest held under the
/// token the next pass holds it under too.
#[test]
fn approving_an_incomplete_scan_applies_only_the_deletions_away_from_what_it_did_not_read() {
	let prep = incomplete(unreadable_sub_and_real_deletions(), &["d/sub"]);
	let (safe, held, screened) = approved_incomplete(&prep);

	assert_eq!(
		safe,
		[
			delete_local("keep.txt", NodeKind::File),
			trash("top.txt", NodeKind::File, 5),
		]
	);
	assert_eq!(
		held,
		[
			trash("d/sub", NodeKind::Dir, 2),
			trash("d/sub/b.txt", NodeKind::File, 4),
		]
	);

	// The next pass: both real deletions landed, and the directory is still unreadable.
	let (mut rows, mut remote) = synced_tree(hash(1), 4);
	for gone in ["keep.txt", "top.txt"] {
		rows.remove(gone);
		remote.retain(|node| node.rel_path != gone);
	}
	let next = incomplete(
		prepared(
			SyncMode::TwoWay,
			rows,
			vec![local_dir("d"), local_file("d/a.txt", hash(1))],
			view(remote, Vec::new(), &[]),
			HashMap::new(),
		),
		&["d/sub"],
	);
	let (_dir, stage) = Stage::in_temp_dir();
	let again = reconcile_and_screen(&next, screen_state(&next), || Ok(stage)).unwrap();
	assert_eq!(again.pass_token, screened.pass_token);
}

/// Deleting a directory deletes everything in it, so one above an unread path stays held whichever
/// side it is deleted from, while what was read in it goes.
#[test]
fn approving_an_incomplete_scan_keeps_a_deleted_directory_above_what_it_did_not_read() {
	let (rows, mut remote) = synced_tree(hash(1), 4);
	remote.retain(|node| !node.rel_path.starts_with('d'));
	let prep = incomplete(
		prepared(
			SyncMode::TwoWay,
			rows,
			vec![
				local_dir("d"),
				local_file("d/a.txt", hash(1)),
				local_file("keep.txt", hash(1)),
			],
			view(remote, Vec::new(), &[]),
			HashMap::new(),
		),
		&["d/sub"],
	);
	let (safe, held, mut screened) = approved_incomplete(&prep);
	let released: Vec<_> = safe.iter().filter(|action| action.is_delete()).collect();
	assert_eq!(
		released,
		[
			&delete_local("d/a.txt", NodeKind::File),
			&trash("top.txt", NodeKind::File, 5),
		]
	);
	assert_eq!(held, [delete_local("d", NodeKind::Dir)]);
	screened.fold_subsumed().unwrap();
	assert_eq!(carried(&screened), [], "a held directory carries nothing");

	// The same on the other side: the local directory is gone, but for a gap still under it.
	let (rows, remote) = synced_tree(hash(1), 4);
	let prep = incomplete(
		prepared(
			SyncMode::TwoWay,
			rows,
			vec![local_file("keep.txt", hash(1))],
			view(remote, Vec::new(), &[]),
			HashMap::new(),
		),
		&["d/sub/b.txt"],
	);
	let (_, held, _) = approved_incomplete(&prep);
	assert_eq!(
		held,
		[
			trash("d", NodeKind::Dir, 1),
			trash("d/sub", NodeKind::Dir, 2),
			trash("d/sub/b.txt", NodeKind::File, 4),
		]
	);
}

/// With what the scan did not read not all known, any deletion may be one it invented, and an
/// approval releases none: more gaps than are kept, an error that named no path, no gap at all, or
/// a change-scoped pass.
#[test]
fn approving_an_incomplete_scan_applies_nothing_where_what_it_did_not_read_is_not_all_known() {
	let many: Vec<String> = (0..101).map(|n| format!("unread/{n}")).collect();
	let many: Vec<&str> = many.iter().map(String::as_str).collect();
	let whole = PassRead::Whole(Some(FullPassReason::SafetyNet));
	let scoped = PassRead::Scoped(
		["d/sub", "d/sub/b.txt", "top.txt", "keep.txt"]
			.map(str::to_owned)
			.into(),
	);
	for (why, unread, read) in [
		("more gaps than are kept", many.as_slice(), whole.clone()),
		("an error with no path", &["d/sub", ""], whole.clone()),
		("no gap", &[], whole),
		("a change-scoped pass", &["d/sub"], scoped),
	] {
		let mut prep = incomplete(unreadable_sub_and_real_deletions(), unread);
		prep.read = read;
		let (safe, held, _) = approved_incomplete(&prep);
		assert_eq!(safe, [], "{why}");
		assert_eq!(held.len(), 4, "{why}: {held:?}");
	}

	// As many gaps as are kept are all known.
	let prep = incomplete(unreadable_sub_and_real_deletions(), &many[..100]);
	let (_, held, _) = approved_incomplete(&prep);
	assert_eq!(held, []);
}

/// The two halves of a type flip go together: both held above an unread path, both released away
/// from one.
#[test]
fn approving_an_incomplete_scan_keeps_the_halves_of_a_type_flip_together() {
	// The cloud replaced the directory `d` with a file.
	let flipped = || {
		let (rows, mut remote) = synced_tree(hash(1), 4);
		remote.retain(|node| !node.rel_path.starts_with('d'));
		remote.push(remote_file("d", Uuid::from_u128(9), hash(2), 4));
		prepared(
			SyncMode::TwoWay,
			rows,
			vec![
				local_dir("d"),
				local_file("d/a.txt", hash(1)),
				local_file("keep.txt", hash(1)),
			],
			view(remote, Vec::new(), &[]),
			HashMap::new(),
		)
	};
	let (safe, held, _) = approved_incomplete(&incomplete(flipped(), &["d/sub"]));
	assert_eq!(held.len(), 2, "{held:?}");
	assert!(held.contains(&delete_local("d", NodeKind::Dir)), "{held:?}");
	assert!(held.contains(&download("d", 9)), "{held:?}");
	assert!(
		safe.contains(&trash("top.txt", NodeKind::File, 5)),
		"{safe:?}"
	);

	let (safe, held, _) = approved_incomplete(&incomplete(flipped(), &["top.txt"]));
	assert_eq!(held, [trash("top.txt", NodeKind::File, 5)]);
	assert!(safe.contains(&delete_local("d", NodeKind::Dir)), "{safe:?}");
	assert!(safe.contains(&download("d", 9)), "{safe:?}");
}

/// A directory moved in the cloud is planned at the path it moves to, and what the scan could not
/// read in it under its local path stays held there.
#[test]
fn approving_an_incomplete_scan_follows_what_it_did_not_read_into_a_moved_directory() {
	let (rows, mut remote) = synced_tree(hash(1), 4);
	for node in &mut remote {
		if let Some(moved) = plan::moved_path(&node.rel_path, "d", "moved") {
			node.rel_path = moved;
		}
	}
	let mut prep = incomplete(
		prepared(
			SyncMode::TwoWay,
			rows,
			vec![
				local_dir("d"),
				local_file("d/a.txt", hash(1)),
				local_file("keep.txt", hash(1)),
			],
			view(remote, Vec::new(), &[]),
			HashMap::new(),
		),
		&["d/sub"],
	);
	prep.fold_dir_moves().unwrap();
	assert_eq!(prep.dir_moves.len(), 1, "{:?}", prep.dir_moves);

	let (safe, held, _) = approved_incomplete(&prep);
	assert_eq!(
		held,
		[
			trash("moved/sub", NodeKind::Dir, 2),
			trash("moved/sub/b.txt", NodeKind::File, 4),
		]
	);
	assert!(
		safe.contains(&trash("top.txt", NodeKind::File, 5)),
		"{safe:?}"
	);
}

/// A directory renamed locally above what the scan could not read in it is no directory move, as
/// not all that moved is known. What was unread in it reads as deleted at its old path, and stays held
/// there by its name, with the directories above it.
#[test]
fn approving_an_incomplete_scan_keeps_what_it_did_not_read_in_a_directory_renamed_locally() {
	let (rows, remote) = synced_tree(hash(1), 4);
	let mut prep = incomplete(
		prepared(
			SyncMode::TwoWay,
			rows,
			vec![
				local_dir("e"),
				local_dir("e/sub"),
				local_file("keep.txt", hash(1)),
			],
			view(remote, Vec::new(), &[]),
			HashMap::new(),
		),
		&["e/sub"],
	);
	prep.fold_dir_moves().unwrap();
	assert_eq!(prep.dir_moves, []);

	let (safe, held, _) = approved_incomplete(&prep);
	assert_eq!(
		held,
		[
			trash("d", NodeKind::Dir, 1),
			trash("d/sub", NodeKind::Dir, 2),
			trash("d/sub/b.txt", NodeKind::File, 4),
		]
	);
	for released in [
		trash("d/a.txt", NodeKind::File, 3),
		trash("top.txt", NodeKind::File, 5),
	] {
		assert!(safe.contains(&released), "{safe:?}");
	}
}

/// A mode that does not pull folds no directory move of the cloud's, and deletes what it moved where
/// it is now. That may be the cloud's only copy of what the scan could not read, and stays held there
/// as the item it is, whatever its name.
#[test]
fn approving_an_incomplete_scan_keeps_what_it_did_not_read_where_the_cloud_moved_it() {
	let (rows, mut remote) = synced_tree(hash(1), 4);
	for node in &mut remote {
		for (from, to) in [("d/sub", "moved/renamed"), ("d", "moved")] {
			if let Some(moved) = plan::moved_path(&node.rel_path, from, to) {
				node.rel_path = moved;
			}
		}
	}
	let mut prep = incomplete(
		prepared(
			SyncMode::LocalToRemote,
			rows,
			vec![local_dir("d"), local_file("keep.txt", hash(1))],
			view(remote, Vec::new(), &[]),
			HashMap::new(),
		),
		&["d/sub"],
	);
	prep.fold_dir_moves().unwrap();
	assert_eq!(prep.dir_moves, []);

	let (safe, held, _) = approved_incomplete(&prep);
	assert_eq!(
		held,
		[
			trash("moved", NodeKind::Dir, 1),
			trash("moved/renamed", NodeKind::Dir, 2),
			trash("moved/renamed/b.txt", NodeKind::File, 4),
		]
	);
	for released in [
		trash("moved/a.txt", NodeKind::File, 3),
		trash("top.txt", NodeKind::File, 5),
	] {
		assert!(safe.contains(&released), "{safe:?}");
	}
}

/// A pass that applies an approval says where an incomplete scan kept some of the batch held, and
/// leaves an unfinished restoration of the pair unfinished: what that left may be in the rest. Approved
/// again, with nothing left to release, the rest stays held under the same token.
#[cfg(unix)]
#[tokio::test]
async fn a_pass_that_cannot_apply_all_of_an_approved_batch_says_so() {
	let dir = tempfile::tempdir().unwrap();
	let (engine, pair, cache, _reach, _catch_ups, _registered) =
		a_pair_whose_cache_socket_is_down(dir.path(), SyncMode::TwoWay).await;
	let [account, locked_dir, in_locked, gone] = [1, 2, 3, 4].map(Uuid::from_u128);
	let mut state = CacheState::new_on_path(&cache, account);
	state
		.upsert_dirs([&cacheable_dir(locked_dir, account, "locked")].into_iter())
		.unwrap();
	state
		.upsert_files([&cacheable_file(in_locked, locked_dir, "in.txt")].into_iter())
		.unwrap();
	state.add_converged_roots(&[account]).unwrap();
	state.set_watermark(1).unwrap();
	drop(state);
	let local = dir.path().join("local");
	std::fs::create_dir(local.join("locked")).unwrap();
	std::fs::write(local.join("gone.txt"), b"7 bytes").unwrap();
	{
		let store = engine.pair_store(pair).await.unwrap();
		let store = locked(&store);
		let hash = Blake3Hash::from(*blake3::hash(b"7 bytes").as_bytes());
		for row in [
			dir_row("locked", locked_dir),
			synced_file("locked/in.txt", in_locked, hash, 7),
			synced_file("gone.txt", gone, hash, 7),
		] {
			store.upsert_entry(pair, &row).unwrap();
		}
	}
	let set_mode = |mode| {
		std::fs::set_permissions(local.join("locked"), std::fs::Permissions::from_mode(mode))
			.unwrap();
	};
	set_mode(0o000);
	let held = engine.sync_once(pair).await;
	let token = held.as_ref().unwrap().deletion_token.clone().unwrap();
	engine.note_restoring(pair, true).await.unwrap();
	engine.approve_deletions(pair, &token).await;
	let approved = engine.sync_once(pair).await;
	let rest = approved.as_ref().unwrap().deletion_token.clone().unwrap();
	engine.approve_deletions(pair, &rest).await;
	let again = engine.sync_once(pair).await;
	set_mode(0o755);
	let (held, approved, again) = (held.unwrap(), approved.unwrap(), again.unwrap());

	let paths = |report: &SyncReport| -> Vec<String> {
		report
			.held
			.iter()
			.map(|held| held.rel_path.clone())
			.collect()
	};
	let not_applied = "the approved deletions were not all applied, since the local scan did not \
	                   complete, so an apparently-deleted item may just be unread; the rest stay held";
	assert_eq!(held.guard, Some(GuardReason::ScanIncomplete));
	assert_eq!(held.held_deletions(), 2, "{:?}", held.held);
	assert_eq!(held.deletion_decision, None);

	assert_eq!(approved.locally_deleted, 1, "{:?}", approved.failures);
	assert!(!local.join("gone.txt").exists());
	assert_eq!(paths(&approved), ["locked/in.txt"]);
	assert_ne!(rest, token);
	assert!(engine.restoring.lock().await.contains(&pair));

	assert_eq!(paths(&again), ["locked/in.txt"]);
	assert_eq!(again.deletion_token, Some(rest));
	for report in [&approved, &again] {
		let decision = report.deletion_decision.as_ref();
		assert_eq!(
			decision,
			Some(&DeletionDecisionOutcome::ApprovalPartial(
				GuardReason::ScanIncomplete
			))
		);
		assert_eq!(
			decision.map(ToString::to_string).as_deref(),
			Some(not_applied)
		);
		assert!(
			report
				.failures
				.iter()
				.all(|failure| failure.to_string() != not_applied),
			"{:?}",
			report.failures
		);
	}
}

/// A pair under `dir` on a cache whose socket is down (see [`a_pair_whose_cache_socket_is_down`]),
/// tracking `one.txt`, `two.txt` and `locked/in.txt`, whose cloud lists nothing and has converged
/// or not (`converged`); `locked` is there locally, with nothing in it, and the files beside it are.
/// What the pair is held by.
#[cfg(unix)]
async fn a_pair_whose_cloud_lists_nothing(
	dir: &Path,
	converged: bool,
) -> (SyncEngine, PairId, PathBuf, Arc<()>) {
	let (engine, pair, cache, _reach, _catch_ups, registered) =
		a_pair_whose_cache_socket_is_down(dir, SyncMode::TwoWay).await;
	let account = Uuid::from_u128(1);
	let state = CacheState::new_on_path(&cache, account);
	state.add_converged_roots(&[account]).unwrap();
	if converged {
		state.set_watermark(1).unwrap();
	}
	drop(state);
	let [locked_dir, in_locked, one, two] = [2, 3, 4, 5].map(Uuid::from_u128);
	let local = dir.join("local");
	std::fs::create_dir(local.join("locked")).unwrap();
	for name in ["one.txt", "two.txt"] {
		std::fs::write(local.join(name), b"7 bytes").unwrap();
	}
	{
		let store = engine.pair_store(pair).await.unwrap();
		let store = locked(&store);
		let hash = Blake3Hash::from(*blake3::hash(b"7 bytes").as_bytes());
		for row in [
			dir_row("locked", locked_dir),
			synced_file("locked/in.txt", in_locked, hash, 7),
			synced_file("one.txt", one, hash, 7),
			synced_file("two.txt", two, hash, 7),
		] {
			store.upsert_entry(pair, &row).unwrap();
		}
	}
	(engine, pair, cache, registered)
}

/// Make `local/locked` under `dir` unreadable, or readable again.
#[cfg(unix)]
fn set_locked_readable(dir: &Path, readable: bool) {
	let mode = if readable { 0o755 } else { 0o000 };
	std::fs::set_permissions(
		dir.join("local").join("locked"),
		std::fs::Permissions::from_mode(mode),
	)
	.unwrap();
}

/// A pass whose cloud view would hold the batch too — one that lists nothing, or one that has never
/// converged — applies none of an approved batch held for its incomplete scan, says why, keeps it
/// held under the same token, leaves an unfinished restoration of the pair unfinished, and keeps
/// the approval for a later pass. An empty cloud is judged by every item the pair tracks, though the
/// scan plans no deletion of the one it could not read.
#[cfg(unix)]
#[tokio::test]
async fn a_pass_whose_cloud_view_is_untrustworthy_applies_none_of_an_approved_batch() {
	for (converged, refusal) in [
		(true, GuardReason::RemoteEmptied { deletions: 4 }),
		(false, GuardReason::RemoteUnconverged { deletions: 3 }),
	] {
		let dir = tempfile::tempdir().unwrap();
		let (engine, pair, _cache, _registered) =
			a_pair_whose_cloud_lists_nothing(dir.path(), converged).await;
		let local = dir.path().join("local");
		set_locked_readable(dir.path(), false);
		let held = engine.sync_once(pair).await;
		let token = held.as_ref().unwrap().deletion_token.clone().unwrap();
		engine.note_restoring(pair, true).await.unwrap();
		engine.approve_deletions(pair, &token).await;
		let approved = engine.sync_once(pair).await;
		set_locked_readable(dir.path(), true);
		let (held, approved) = (held.unwrap(), approved.unwrap());

		let not_applied =
			format!("the approved deletions were not applied, since {refusal}; they stay held");
		assert_eq!(held.guard, Some(GuardReason::ScanIncomplete), "{refusal}");
		assert_eq!(held.held_deletions(), 3, "{refusal}: {:?}", held.held);
		assert_eq!(held.deletion_decision, None, "{refusal}");
		assert_eq!(
			approved.guard,
			Some(GuardReason::ScanIncomplete),
			"{refusal}"
		);
		assert_eq!(approved.held, held.held, "{refusal}");
		assert_eq!(approved.deletion_token.as_ref(), Some(&token), "{refusal}");
		assert_eq!(
			approved.locally_deleted, 0,
			"{refusal}: {:?}",
			approved.failures
		);
		assert_eq!(
			approved.deletion_decision,
			Some(DeletionDecisionOutcome::ApprovalRefused(refusal.clone())),
		);
		assert_eq!(
			approved.deletion_decision.as_ref().map(ToString::to_string),
			Some(not_applied.clone())
		);
		assert!(
			!apply_support::failure_lines(&approved).contains(&not_applied),
			"{:?}",
			approved.failures
		);
		assert!(local.join("one.txt").exists() && local.join("two.txt").exists());
		assert!(engine.restoring.lock().await.contains(&pair), "{refusal}");
		assert_eq!(
			engine.approvals.lock().await.get(&pair),
			Some(&(token, HeldBatch::Apply)),
			"{refusal}"
		);
	}
}

/// A restoration of a batch held for an incomplete scan, whose deletions may be phantoms, is not
/// carried out: the pass says why in its report, not among its failures, and the batch stays held
/// under the same token.
#[cfg(unix)]
#[tokio::test]
async fn a_pass_refuses_to_restore_a_batch_held_for_its_incomplete_scan() {
	let dir = tempfile::tempdir().unwrap();
	let (engine, pair, _cache, _registered) =
		a_pair_whose_cloud_lists_nothing(dir.path(), true).await;
	set_locked_readable(dir.path(), false);
	let held = engine.sync_once(pair).await;
	let token = held.as_ref().unwrap().deletion_token.clone().unwrap();
	engine.restore_deletions(pair, &token).await;
	let refused = engine.sync_once(pair).await;
	set_locked_readable(dir.path(), true);
	let (held, refused) = (held.unwrap(), refused.unwrap());

	let decision = DeletionDecisionOutcome::RestoreRefused(RestoreRefusal::Guard(
		UnverifiedHold::ScanIncomplete,
	));
	assert_eq!(held.deletion_decision, None);
	assert_eq!(refused.deletion_decision.as_ref(), Some(&decision));
	assert_eq!(
		decision.to_string(),
		"the held deletions were not restored, since the local scan did not complete, so an \
		 apparently-deleted item may just be unread; they stay held"
	);
	assert!(
		refused
			.failures
			.iter()
			.all(|failure| failure.step != SyncFailureStep::Restore),
		"{:?}",
		refused.failures
	);
	assert_eq!(refused.held, held.held);
	assert_eq!(refused.deletion_token, Some(token));
}

/// An approval a pass refused for its cloud view is applied by the next pass that holds the same
/// batch on a view it can trust, as far as the scan read it: here the cloud has converged since,
/// and lists a file the pair did not track, which the pair has too.
#[cfg(unix)]
#[tokio::test]
async fn an_approval_refused_for_the_cloud_view_is_applied_once_the_view_can_be_trusted() {
	let dir = tempfile::tempdir().unwrap();
	let (engine, pair, cache, _registered) =
		a_pair_whose_cloud_lists_nothing(dir.path(), false).await;
	let local = dir.path().join("local");
	set_locked_readable(dir.path(), false);
	let held = engine.sync_once(pair).await;
	let token = held.unwrap().deletion_token.unwrap();
	engine.approve_deletions(pair, &token).await;
	let refused = engine.sync_once(pair).await;
	// The same file on both sides: its size and modification time, which is what a pass matches a
	// file the remote holds no hash for by.
	let account = Uuid::from_u128(1);
	let mut state = CacheState::new_on_path(&cache, account);
	state
		.upsert_files([&cacheable_file(Uuid::from_u128(6), account, "cloud.txt")].into_iter())
		.unwrap();
	state.add_converged_roots(&[account]).unwrap();
	state.set_watermark(1).unwrap();
	drop(state);
	std::fs::write(local.join("cloud.txt"), b"7 bytes").unwrap();
	std::fs::File::options()
		.write(true)
		.open(local.join("cloud.txt"))
		.unwrap()
		.set_times(
			std::fs::FileTimes::new()
				.set_modified(std::time::UNIX_EPOCH + Duration::from_millis(1_234)),
		)
		.unwrap();
	let applied = engine.sync_once(pair).await;
	set_locked_readable(dir.path(), true);
	let (refused, applied) = (refused.unwrap(), applied.unwrap());

	assert_eq!(refused.deletion_token.as_ref(), Some(&token));
	assert_eq!(refused.locally_deleted, 0, "{:?}", refused.failures);
	assert_eq!(applied.locally_deleted, 2, "{:?}", applied.failures);
	assert!(!local.join("one.txt").exists() && !local.join("two.txt").exists());
	assert!(local.join("locked").exists());
	assert_eq!(applied.guard, Some(GuardReason::ScanIncomplete));
	assert_eq!(applied.held_deletions(), 1, "{:?}", applied.held);
	assert_ne!(applied.deletion_token, Some(token));
	assert_eq!(engine.approvals.lock().await.get(&pair), None);
}

/// A batch held for any other reason was read whole, and an approval releases all of it.
#[test]
fn approving_a_batch_held_for_another_reason_applies_all_of_it() {
	let mut first_sync = unreadable_sub_and_real_deletions();
	first_sync.record.first_pass_completed = false;
	let mut unconverged = unreadable_sub_and_real_deletions();
	unconverged.remote_converged = false;
	let mut emptied = unreadable_sub_and_real_deletions();
	emptied.remote_emptied = true;
	for (mut prep, kind) in [
		(unreadable_sub_and_real_deletions(), "over-limit"),
		(first_sync, "first-sync"),
		(unconverged, "remote-unconverged"),
		(emptied, "remote-emptied"),
	] {
		let (_dir, mut screened) = screened_holding_all(&mut prep);
		assert_eq!(screened.reason.as_ref().map(token_kind), Some(kind));
		assert_eq!(
			screened.approve_on(&prep, &screen_state(&prep)).unwrap(),
			Approval::Released(4),
			"{kind}"
		);
		assert_eq!(screened.count(Rows::Held).unwrap(), 0, "{kind}");
		assert_eq!(
			(screened.reason, screened.pass_token),
			(None, None),
			"{kind}"
		);
	}
}

/// [`synced_tree`] with `d/sub` unreadable and a cloud that lists nothing: every other item looks
/// deleted in the cloud.
fn unreadable_sub_and_an_empty_cloud() -> Prepared {
	let (rows, _) = synced_tree(hash(1), 4);
	let mut prep = incomplete(
		prepared(
			SyncMode::TwoWay,
			rows,
			vec![
				local_dir("d"),
				local_file("d/a.txt", hash(1)),
				local_file("top.txt", hash(1)),
				local_file("keep.txt", hash(1)),
			],
			view(Vec::new(), Vec::new(), &[]),
			HashMap::new(),
		),
		&["d/sub"],
	);
	prep.remote_emptied = true;
	prep
}

/// A batch held for an incomplete scan, on a pass whose cloud view would hold it too, is one the
/// caller approved for the scan alone: the approval releases none of it, and it stays held for the
/// scan under the same token. An empty cloud is judged by every item the pair tracks.
#[test]
fn approving_an_incomplete_scan_applies_nothing_while_the_cloud_view_would_hold_it_too() {
	let mut unconverged = unreadable_sub_and_an_empty_cloud();
	(unconverged.remote_converged, unconverged.remote_emptied) = (false, false);
	for (prep, refusal) in [
		(
			unreadable_sub_and_an_empty_cloud(),
			GuardReason::RemoteEmptied { deletions: 6 },
		),
		(unconverged, GuardReason::RemoteUnconverged { deletions: 4 }),
	] {
		let (_dir, stage) = Stage::in_temp_dir();
		let mut screened = reconcile_and_screen(&prep, screen_state(&prep), || Ok(stage)).unwrap();
		assert_eq!(screened.reason, Some(GuardReason::ScanIncomplete));
		let token = screened.pass_token.clone();
		let (held, safe) = (read(&screened, Rows::Held), read(&screened, Rows::Safe));
		let mut paths: Vec<_> = held.iter().map(SyncAction::rel_path).collect();
		paths.sort_unstable();
		assert_eq!(paths, ["d", "d/a.txt", "keep.txt", "top.txt"], "{refusal}");

		assert_eq!(
			screened.approve_on(&prep, &screen_state(&prep)).unwrap(),
			Approval::Refused(refusal.clone())
		);
		assert_eq!(read(&screened, Rows::Held), held, "{refusal}");
		assert_eq!(read(&screened, Rows::Safe), safe, "{refusal}");
		assert_eq!(
			screened.reason,
			Some(GuardReason::ScanIncomplete),
			"{refusal}"
		);
		assert_eq!(screened.pass_token, token, "{refusal}");
	}
}

/// A cloud that lists nothing while one tracked item would go is not held for that, and neither is
/// the approval of a batch held for an incomplete scan refused for it: the deletion away from what
/// the scan did not read goes.
#[test]
fn approving_an_incomplete_scan_applies_the_last_deletion_from_an_empty_cloud() {
	let row = synced_file("top.txt", Uuid::from_u128(5), hash(1), 4);
	let mut prep = incomplete(
		prepared(
			SyncMode::TwoWay,
			HashMap::from([(row.rel_path.clone(), row)]),
			vec![local_file("top.txt", hash(1))],
			view(Vec::new(), Vec::new(), &[]),
			HashMap::new(),
		),
		&["unread"],
	);
	prep.remote_emptied = true;
	let (safe, held, _) = approved_incomplete(&prep);
	assert_eq!(safe, [delete_local("top.txt", NodeKind::File)]);
	assert_eq!(held, []);
}

/// An incomplete scan plans no deletion of a tracked item it could not read, so against a cloud that
/// lists nothing, its one deletion may not be the pair's last: the approval releases none of it while
/// the pair tracks another item.
#[test]
fn approving_an_incomplete_scan_applies_nothing_from_an_empty_cloud_while_more_is_tracked() {
	let rows = [("top.txt", 5), ("unread.txt", 6)]
		.map(|(path, uuid)| synced_file(path, Uuid::from_u128(uuid), hash(1), 4))
		.map(|row| (row.rel_path.clone(), row));
	let mut prep = incomplete(
		prepared(
			SyncMode::TwoWay,
			HashMap::from(rows),
			vec![local_file("top.txt", hash(1))],
			view(Vec::new(), Vec::new(), &[]),
			HashMap::new(),
		),
		&["unread.txt"],
	);
	prep.remote_emptied = true;
	let (_dir, stage) = Stage::in_temp_dir();
	let mut screened = reconcile_and_screen(&prep, screen_state(&prep), || Ok(stage)).unwrap();
	assert_eq!(screened.reason, Some(GuardReason::ScanIncomplete));
	let held = [delete_local("top.txt", NodeKind::File)];
	assert_eq!(read(&screened, Rows::Held), held);

	assert_eq!(
		screened.approve_on(&prep, &screen_state(&prep)).unwrap(),
		Approval::Refused(GuardReason::RemoteEmptied { deletions: 2 })
	);
	assert_eq!(read(&screened, Rows::Held), held);
	assert_eq!(screened.reason, Some(GuardReason::ScanIncomplete));
}

/// Restoring a held batch of LOCAL deletions downloads each deleted file again and creates each
/// deleted directory again, parents before what is under them, and clears the hold: the pass
/// reports no held batch and its next pass is not made whole by one.
#[test]
fn restoring_local_deletions_downloads_them_again() {
	let (rows, remote) = synced_tree(hash(1), 4);
	let mut prep = prepared(
		SyncMode::TwoWay,
		rows,
		vec![local_file("keep.txt", hash(1))],
		view(remote, Vec::new(), &[]),
		HashMap::new(),
	);
	let (_dir, mut screened) = screened_holding_all(&mut prep);
	assert_eq!(screened.count(Rows::Held).unwrap(), 5);

	let root = tempfile::tempdir().unwrap();
	let restored = screened
		.restore(&prep.baseline, root.path(), PairRoot::Directory)
		.unwrap();

	assert_eq!(
		restored,
		Restored {
			from_bin: 0,
			actions: 5,
			kept_held: 0,
		}
	);
	assert_eq!(
		(screened.reason.clone(), screened.pass_token.clone()),
		(None, None)
	);
	assert_eq!(screened.count(Rows::Held).unwrap(), 0);
	screened.fold_subsumed().unwrap();
	assert_eq!(
		read(&screened, Rows::Safe),
		[
			create_local_dir("d"),
			download("d/a.txt", 3),
			create_local_dir("d/sub"),
			download("d/sub/b.txt", 4),
			download("top.txt", 5),
		]
	);
	let report = SyncReport {
		full_pass: Some(FullPassReason::DeletionHold),
		guard: screened.reason.clone(),
		..SyncReport::default()
	};
	assert_eq!(next_pass_scope(&report), None, "the hold is cleared");
}

/// Restoring a held batch of CLOUD deletions uploads each deleted file again from the local copy
/// and creates each deleted directory again, parents first.
#[test]
fn restoring_cloud_deletions_uploads_them_again() {
	let (rows, remote) = synced_tree(hash(1), 4);
	let local = ["d", "d/sub"]
		.map(local_dir)
		.into_iter()
		.chain(
			["d/a.txt", "d/sub/b.txt", "top.txt", "keep.txt"].map(|path| local_file(path, hash(1))),
		)
		.collect();
	let kept = remote
		.into_iter()
		.filter(|node| node.rel_path == "keep.txt")
		.collect();
	let mut prep = prepared(
		SyncMode::TwoWay,
		rows,
		local,
		view(kept, Vec::new(), &[]),
		HashMap::new(),
	);
	let (_dir, mut screened) = screened_holding_all(&mut prep);

	let root = tempfile::tempdir().unwrap();
	let restored = screened
		.restore(&prep.baseline, root.path(), PairRoot::Directory)
		.unwrap();

	assert_eq!(restored.actions, 5, "{restored:?}");
	assert_eq!(screened.pass_token, None);
	assert_eq!(
		read(&screened, Rows::Safe),
		[
			SyncAction::CreateRemoteDir {
				rel_path: "d".to_string()
			},
			upload("d/a.txt"),
			SyncAction::CreateRemoteDir {
				rel_path: "d/sub".to_string()
			},
			upload("d/sub/b.txt"),
			upload("top.txt"),
		]
	);
}

/// A locally deleted file the pair's bin holds with the content the remote has is moved back out
/// of the bin rather than downloaded again; one whose binned copy differs is downloaded, and the
/// bin keeps that copy.
#[test]
fn restoring_takes_a_matching_copy_back_out_of_the_bin() {
	let bytes = b"SAME";
	let synced = Blake3Hash::from(*blake3::hash(bytes).as_bytes());
	let (rows, remote) = synced_tree(synced, 4);
	let mut prep = prepared(
		SyncMode::TwoWay,
		rows,
		vec![local_file("keep.txt", synced)],
		view(remote, Vec::new(), &[]),
		HashMap::new(),
	);
	let (_dir, mut screened) = screened_holding_all(&mut prep);
	let root = tempfile::tempdir().unwrap();
	dated_bin(root.path());
	let binned = bucket(root.path(), day());
	std::fs::create_dir_all(binned.join("d/sub")).unwrap();
	std::fs::write(binned.join("d/a.txt"), bytes).unwrap();
	std::fs::write(binned.join("d/sub/b.txt"), b"DIFF").unwrap();

	let restored = screened
		.restore(&prep.baseline, root.path(), PairRoot::Directory)
		.unwrap();

	assert_eq!(
		restored,
		Restored {
			from_bin: 1,
			actions: 4,
			kept_held: 0,
		}
	);
	assert_eq!(std::fs::read(root.path().join("d/a.txt")).unwrap(), bytes);
	assert!(!binned.join("d/a.txt").exists(), "taken out of the bin");
	assert_eq!(std::fs::read(binned.join("d/sub/b.txt")).unwrap(), b"DIFF");
	assert!(!root.path().join("d/sub/b.txt").exists());
	assert_eq!(
		read(&screened, Rows::Safe),
		[
			create_local_dir("d"),
			create_local_dir("d/sub"),
			download("d/sub/b.txt", 4),
			download("top.txt", 5),
		]
	);
}

/// A restoration never puts an item back under a name this device cannot hold: a locally deleted
/// file whose remote item has since taken such a name is left alone with its path, as every pass
/// leaves it, and a never-synced remote item named so is not pulled in with the directory it sits
/// in. Only what the view placed is restored.
#[test]
fn restoring_never_writes_a_name_this_device_cannot_hold() {
	let (rows, remote) = synced_tree(hash(1), 4);
	let renamed = "t".repeat(300);
	let unstorable = |rel_path: String, n: u128| plan::SkippedRemote {
		remote_uuid: Uuid::from_u128(n),
		stable_uuid: Some(StableUuid::new_for_test(Uuid::from_u128(n))),
		reason: UnsyncableReason::RemoteNameNotStorable {
			name: rel_path.rsplit('/').next().unwrap_or_default().to_string(),
			detail: "too long".to_string(),
		},
		rel_path,
		path_is_dir: false,
	};
	let mut prep = prepared(
		SyncMode::TwoWay,
		rows,
		vec![local_file("keep.txt", hash(1))],
		view(
			remote
				.into_iter()
				.filter(|node| node.rel_path != "top.txt")
				.collect(),
			vec![
				unstorable(renamed.clone(), 5),
				unstorable(format!("d/{}", "n".repeat(300)), 7),
			],
			&[],
		),
		HashMap::new(),
	);
	assert!(prep.facts.unknown_remote.contains_key("top.txt"));
	let (_dir, mut screened) = screened_holding_all(&mut prep);
	let root = tempfile::tempdir().unwrap();

	let restored = screened
		.restore(&prep.baseline, root.path(), PairRoot::Directory)
		.unwrap();

	assert_eq!(restored.actions, 4, "{restored:?}");
	let actions = read(&screened, Rows::Safe);
	assert_eq!(
		actions,
		[
			create_local_dir("d"),
			download("d/a.txt", 3),
			create_local_dir("d/sub"),
			download("d/sub/b.txt", 4),
		]
	);
	assert!(
		actions
			.iter()
			.all(|action| action.rel_path().split('/').all(plan::is_placeable_name)),
		"{actions:?}"
	);
}

/// A held type flip cannot be put back without renaming one of the two items: the restoration
/// keeps it held, with everything held under its path, as an unfinished restoration's batch under a
/// token of its own, and restores the rest of the batch. The next pass, which plans the flip alone
/// — far under the volume limit — holds it again under the same token rather than applying it.
#[test]
fn restoring_keeps_a_type_flip_held_through_the_next_pass() {
	let (rows, remote) = synced_tree(hash(1), 4);
	// The directory `d` is a file locally now; `top.txt` is gone locally. `d-x` sorts between `d`
	// and `d/`, under no flip.
	let mut prep = prepared(
		SyncMode::TwoWay,
		rows.clone(),
		vec![local_file("keep.txt", hash(1)), local_file("d", hash(2))],
		view(remote.clone(), Vec::new(), &[]),
		HashMap::new(),
	);
	let (_dir, mut screened) = screened_holding_all(&mut prep);
	let held = read(&screened, Rows::Held);
	assert!(held.contains(&upload("d")), "{held:?}");

	let root = tempfile::tempdir().unwrap();
	let restored = screened
		.restore(&prep.baseline, root.path(), PairRoot::Directory)
		.unwrap();

	assert_eq!(
		restored,
		Restored {
			from_bin: 0,
			actions: 1,
			kept_held: 5,
		}
	);
	assert_eq!(screened.dropped, 0, "nothing is dropped");
	assert_eq!(read(&screened, Rows::Safe), [download("top.txt", 5)]);
	let mut kept = read(&screened, Rows::Held);
	kept.sort_by(|a, b| a.rel_path().cmp(b.rel_path()));
	let kept: Vec<_> = kept.iter().map(|action| action.rel_path()).collect();
	assert_eq!(kept, ["d", "d", "d/a.txt", "d/sub", "d/sub/b.txt"]);
	assert_eq!(
		screened.reason,
		Some(GuardReason::RestoreUnfinished { deletions: 4 })
	);
	let token = screened
		.pass_token
		.clone()
		.expect("the flip is a held batch");

	// The next pass: `top.txt` landed, the flip is all it plans, and the pair's guard is the
	// default one, whose limit four deletions are well under.
	let mut next = prepared(
		SyncMode::TwoWay,
		rows,
		vec![
			local_file("keep.txt", hash(1)),
			local_file("d", hash(2)),
			local_file("top.txt", hash(1)),
		],
		view(remote, Vec::new(), &[]),
		HashMap::new(),
	);
	next.record.delete_guard = DeleteGuard::default();
	let mut state = screen_state(&next);
	let (_free, stage) = Stage::in_temp_dir();
	let unheld = reconcile_and_screen(&next, state, || Ok(stage)).unwrap();
	assert_eq!(
		unheld.reason, None,
		"without the restoration it would apply"
	);

	state.restore_unfinished = true;
	let (_held, stage) = Stage::in_temp_dir();
	let held = reconcile_and_screen(&next, state, || Ok(stage)).unwrap();
	assert_eq!(
		held.reason,
		Some(GuardReason::RestoreUnfinished { deletions: 4 })
	);
	assert_eq!(held.count(Rows::Held).unwrap(), 5);
	assert_eq!(held.count(Rows::Safe).unwrap(), 0);
	assert_eq!(
		held.pass_token.as_deref(),
		Some(token.as_str()),
		"the same batch, so the caller's next decision names it"
	);
	assert_eq!(restore_refusal(held.reason.as_ref(), &state), None);

	// Still the same token on a pass the flip would otherwise hold for another reason: the
	// pair's first sync, or a volume past its limit.
	next.record.delete_guard = DeleteGuard::new(0, 0.0).unwrap();
	state.first_sync = true;
	let (_other, stage) = Stage::in_temp_dir();
	let other = reconcile_and_screen(&next, state, || Ok(stage)).unwrap();
	assert_eq!(
		other.reason,
		Some(GuardReason::RestoreUnfinished { deletions: 4 })
	);
	assert_eq!(other.pass_token.as_deref(), Some(token.as_str()));
}

/// A restoration that does not land whole — here, none of its transfers did — leaves its paths
/// planned as deletions again on the next pass, usually far under the volume limit. Under the
/// pair's unfinished restoration they are held, on either side, rather than trashed in the cloud
/// or moved into the local bin.
#[test]
fn an_unfinished_restoration_holds_what_it_did_not_put_back() {
	let (rows, remote) = synced_tree(hash(1), 4);
	// Deleted locally, restored, the downloads failed: the next pass plans the trashes again.
	let locally = prepared(
		SyncMode::TwoWay,
		rows.clone(),
		vec![
			local_file("keep.txt", hash(1)),
			local_dir("d"),
			local_dir("d/sub"),
			local_file("d/sub/b.txt", hash(1)),
		],
		view(remote.clone(), Vec::new(), &[]),
		HashMap::new(),
	);
	// Deleted in the cloud, restored, the uploads failed: the next pass plans local deletions.
	let local = ["d", "d/sub"]
		.map(local_dir)
		.into_iter()
		.chain(
			["d/a.txt", "d/sub/b.txt", "top.txt", "keep.txt"].map(|path| local_file(path, hash(1))),
		)
		.collect();
	let kept = remote
		.into_iter()
		.filter(|node| node.rel_path != "d/a.txt" && node.rel_path != "top.txt")
		.collect();
	let remotely = prepared(
		SyncMode::TwoWay,
		rows,
		local,
		view(kept, Vec::new(), &[]),
		HashMap::new(),
	);
	for mut prep in [locally, remotely] {
		prep.record.delete_guard = DeleteGuard::default();
		let mut state = screen_state(&prep);
		let (_free, stage) = Stage::in_temp_dir();
		let free = reconcile_and_screen(&prep, state, || Ok(stage)).unwrap();
		assert_eq!(free.reason, None, "two deletions are under the floor");
		assert_eq!(free.count(Rows::Deletes).unwrap(), 2);

		state.restore_unfinished = true;
		let (_held, stage) = Stage::in_temp_dir();
		let held = reconcile_and_screen(&prep, state, || Ok(stage)).unwrap();
		assert_eq!(
			held.reason,
			Some(GuardReason::RestoreUnfinished { deletions: 2 })
		);
		assert_eq!(held.count(Rows::Held).unwrap(), 2);
		assert!(
			read(&held, Rows::Safe)
				.iter()
				.all(|action| !action.is_delete()),
			"nothing is deleted"
		);
		assert!(
			held.pass_token.is_some(),
			"a batch to restore or approve again"
		);
	}
}

/// What ends an unfinished restoration: a pass that read both sides whole on trusted evidence, ran
/// to its end with nothing failed, and planned no deletion. A failed transfer, a pass cut short or
/// paused, a change-scoped read, untrustworthy evidence and a held batch each leave it standing.
#[test]
fn a_restoration_lands_only_on_a_whole_clean_pass_that_deletes_nothing() {
	let (rows, remote) = synced_tree(hash(1), 4);
	let mut prep = prepared(
		SyncMode::TwoWay,
		rows,
		Vec::new(),
		view(remote, Vec::new(), &[]),
		HashMap::new(),
	);
	let state = screen_state(&prep);
	let clean = SyncReport {
		full_pass: Some(FullPassReason::DeletionHold),
		..SyncReport::default()
	};
	assert!(restore_landed(&prep, &state, &clean));

	for (label, report) in [
		(
			"a failed download",
			SyncReport {
				failed_paths: vec![failed_path("top.txt", "404")],
				..clean.clone()
			},
		),
		(
			"a download that did not match its hash",
			SyncReport {
				mismatched: vec![MismatchedDownload {
					rel_path: "top.txt".to_string(),
					version: bad_version(Uuid::from_u128(1)),
					error: Arc::new(Error::custom(ErrorKind::Internal, "mismatch".to_owned())),
				}],
				..clean.clone()
			},
		),
		(
			"a pass cut short",
			SyncReport {
				interrupted: 3,
				..clean.clone()
			},
		),
		(
			"a paused pass",
			SyncReport {
				paused: true,
				..clean.clone()
			},
		),
		(
			"a full side",
			SyncReport {
				halted: Some(crate::sync_engine::HaltReason::LocalStorageFull),
				halted_by: Some(apply_support::halt_failure(
					crate::sync_engine::HaltReason::LocalStorageFull,
				)),
				..clean.clone()
			},
		),
		(
			"a held batch",
			SyncReport {
				guard: Some(GuardReason::RestoreUnfinished { deletions: 1 }),
				..clean.clone()
			},
		),
	] {
		assert!(!restore_landed(&prep, &state, &report), "{label}");
	}
	let unread = guard::ScreenState {
		scan_complete: false,
		..state
	};
	assert!(
		!restore_landed(&prep, &unread, &clean),
		"an incomplete scan"
	);
	prep.read = PassRead::Scoped(BTreeSet::new());
	assert!(
		!restore_landed(&prep, &state, &clean),
		"a change-scoped read"
	);
}

/// A restoration is carried out only for a batch whose deletions are real, read on evidence absence
/// can be trusted on; a batch held for an incomplete scan or an untrustworthy remote view may be
/// deletions that never happened, and stays held with the reason said.
#[test]
fn a_restoration_is_refused_for_a_batch_that_may_be_phantom() {
	let healthy = guard::ScreenState {
		scan_complete: true,
		remote: guard::RemoteEvidence::Listed,
		first_sync: false,
		tracked: 5,
		restore_unfinished: false,
	};
	for reason in [
		GuardReason::ExceededThreshold {
			deletions: 40,
			limit: 10,
		},
		GuardReason::FirstSyncWithDeletions { deletions: 2 },
		GuardReason::RestoreUnfinished { deletions: 1 },
	] {
		assert_eq!(restore_refusal(Some(&reason), &healthy), None, "{reason:?}");
		// A first sync is held before the remote view is weighed, so its batch can stand on a view
		// that has not converged.
		let unconverged = guard::ScreenState {
			remote: guard::RemoteEvidence::Unconverged,
			..healthy
		};
		let refusal = restore_refusal(Some(&reason), &unconverged);
		assert_eq!(
			refusal,
			Some(RestoreRefusal::Untrusted(
				UntrustedAbsence::RemoteUnconverged
			)),
			"{reason:?}"
		);
		assert_eq!(
			refusal.map(|r| r.to_string()).as_deref(),
			Some("the remote view has never converged"),
			"{reason:?}"
		);
	}
	for (reason, hold, line) in [
		(
			GuardReason::ScanIncomplete,
			UnverifiedHold::ScanIncomplete,
			"the local scan did not complete, so an apparently-deleted item may just be unread",
		),
		(
			GuardReason::RemoteUnconverged { deletions: 3 },
			UnverifiedHold::RemoteUnconverged { deletions: 3 },
			"the remote view has never converged, so 3 apparent remote deletion(s) are untrustworthy",
		),
		(
			GuardReason::RemoteEmptied { deletions: 3 },
			UnverifiedHold::RemoteEmptied { deletions: 3 },
			"the remote listed NOTHING at all while 3 item(s) are still tracked",
		),
	] {
		let refusal = restore_refusal(Some(&reason), &healthy);
		assert_eq!(refusal, Some(RestoreRefusal::Guard(hold)));
		assert_eq!(refusal.map(|r| r.to_string()).as_deref(), Some(line));
	}
	let refusal = restore_refusal(None, &healthy);
	assert_eq!(refusal, Some(RestoreRefusal::NoBatch));
	assert_eq!(
		refusal.map(|r| r.to_string()).as_deref(),
		Some("the pass holds no batch")
	);
}

/// An unfinished restoration is persisted with the pair: an engine opened on the same baseline
/// still holds the pair's deletions, a write only happens on a change, and removing the pair
/// ends it.
#[tokio::test]
async fn an_unfinished_restoration_survives_a_restart() {
	let path = std::env::temp_dir().join(format!("filen_sync_restoring_{}.db", Uuid::new_v4()));
	let engine = SyncEngine::open(Arc::new(offline_client()), path.clone())
		.await
		.unwrap();
	let (pair, _) = locked(&engine.control)
		.create_pair("/root", Uuid::new_v4(), SyncMode::TwoWay)
		.unwrap();
	engine.note_restoring(pair, true).await.unwrap();
	engine.note_restoring(pair, true).await.unwrap();
	drop(engine);

	let engine = SyncEngine::open(Arc::new(offline_client()), path.clone())
		.await
		.unwrap();
	assert!(
		engine.restoring.lock().await.contains(&pair),
		"read back at open"
	);
	engine.note_restoring(pair, false).await.unwrap();
	assert!(
		locked(&engine.control)
			.unfinished_restores()
			.unwrap()
			.is_empty()
	);

	engine.note_restoring(pair, true).await.unwrap();
	engine.remove_pair(pair).await.unwrap();
	assert!(!engine.restoring.lock().await.contains(&pair));
	assert!(
		locked(&engine.control)
			.unfinished_restores()
			.unwrap()
			.is_empty()
	);

	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// A requested pass is due, whole, and announced on the request signal the pair's watch waits
/// on, and the request answers with the id of the pass that takes it; an unknown pair, a paused
/// one and one being removed are refused, and the paused one is left exactly as it was.
#[tokio::test]
async fn a_requested_pass_is_due_whole_and_wakes_the_watch() {
	let path = std::env::temp_dir().join(format!("filen_sync_request_{}.db", Uuid::new_v4()));
	let engine = SyncEngine::open(Arc::new(offline_client()), path.clone())
		.await
		.unwrap();
	let (pair, _) = locked(&engine.control)
		.create_pair("/root", Uuid::new_v4(), SyncMode::TwoWay)
		.unwrap();
	let changes = engine.pair_changes(pair).await;
	watched(&changes);
	let requested = changes.request_signal();

	let unknown = engine.request_pass(pair + 9_999).await.unwrap_err();
	assert_eq!(unknown.kind(), ErrorKind::InvalidState);
	assert!(
		unknown.to_string().contains("unknown sync pair"),
		"{unknown}"
	);

	engine.pause_pair(pair).await.unwrap();
	let paused = engine.request_pass(pair).await.unwrap_err();
	assert_eq!(paused.kind(), ErrorKind::InvalidState);
	assert!(
		paused.to_string().contains("paused") && paused.to_string().contains("resume"),
		"the refusal must say what to do about it: {paused}"
	);
	assert!(changes.is_idle(), "a refused request forces nothing");
	assert!(
		requested.notified().now_or_never().is_none(),
		"a refused request rings nothing"
	);
	assert_eq!(
		engine.pass_ids.next(),
		2,
		"`watched` took id 1, and a refused request mints nothing"
	);

	engine.set_control(pair, PassControl::Run).await.unwrap();
	assert_eq!(engine.request_pass(pair).await.unwrap(), 2);
	assert!(
		requested.notified().now_or_never().is_some(),
		"the request must wake the pair's watch"
	);
	let served = changes.take();
	assert_eq!(
		(served.pass_id(), served.full_pass_reason(10)),
		(2, Some(FullPassReason::Requested))
	);

	// A pair whose removal is under way reads as paused, but is refused as what it is.
	engine
		.paused
		.lock()
		.await
		.get(&pair)
		.expect("the pause made the pair's control")
		.send_replace(PassControl::Retired);
	let retired = engine.request_pass(pair).await.unwrap_err();
	assert_eq!(
		retired.to_string(),
		being_removed(pair).to_string(),
		"a pair being removed must not be sent to resume_pair"
	);

	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// A watch starting on a pair while a removal of that same pair is in flight. Registering the
/// watch's stop signal after the existence check — with a cache registration and a filesystem
/// watcher in between — would let the removal land in the gap: it would find no signal to trip,
/// delete the row, and the watch would then subscribe to a fresh signal nobody will ever trip,
/// leaving a loop that fails every pass against a pair that is gone and never stops.
#[tokio::test]
async fn a_removal_racing_a_watchs_setup_is_never_lost() {
	let path = std::env::temp_dir().join(format!("filen_sync_watch_race_{}.db", Uuid::new_v4()));
	let engine = Arc::new(
		SyncEngine::open(Arc::new(offline_client()), path.clone())
			.await
			.unwrap(),
	);
	let (pair, _) = locked(&engine.control)
		.create_pair("/root", Uuid::new_v4(), SyncMode::TwoWay)
		.unwrap();

	// The registry lock fixes the interleaving, as in the pause/removal race above: both verbs
	// queue on it while this guard is held, and tokio hands the mutex out in request order, so
	// the watch's setup runs first and the removal second — the order in which the removal has
	// nothing registered to trip yet.
	let guard = engine.registry.lock().await;
	let watching = tokio::spawn({
		let engine = Arc::clone(&engine);
		async move { engine.watchable_pair(pair).await }
	});
	tokio::task::yield_now().await;
	let removing = tokio::spawn({
		let engine = Arc::clone(&engine);
		async move { engine.remove_pair(pair).await }
	});
	tokio::task::yield_now().await;
	drop(guard);

	removing.await.unwrap().unwrap();
	// The watch either never starts (the removal won the lock) or starts holding a signal the
	// removal has already tripped. What must not happen is a live signal for a dead pair.
	if let Ok((_, removed)) = watching.await.unwrap() {
		assert!(
			*removed.borrow(),
			"the watch subscribed after the removal had already passed by: its loop would \
				 retry a pair that no longer exists forever"
		);
	}

	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// A pause and a removal of the same pair, in flight at once from two callers of one engine. An
/// id left behind in the paused set describes a pair that no longer exists: it makes
/// [`SyncEngine::is_paused`] report a phantom, and the set grows for as long as the engine is
/// open.
#[tokio::test]
async fn a_pause_racing_a_removal_leaves_no_paused_id_behind() {
	let path = std::env::temp_dir().join(format!("filen_sync_pause_race_{}.db", Uuid::new_v4()));
	let engine = Arc::new(
		SyncEngine::open(Arc::new(offline_client()), path.clone())
			.await
			.unwrap(),
	);
	let (pair, _) = locked(&engine.control)
		.create_pair("/root", Uuid::new_v4(), SyncMode::TwoWay)
		.unwrap();

	// The registry lock fixes the interleaving: both verbs queue on it while this guard is held,
	// and tokio's mutex hands it out in request order, so the pause runs first and the removal
	// second — the order in which a pause that persisted its flag can land after the row it
	// describes is already gone.
	let guard = engine.registry.lock().await;
	let pausing = tokio::spawn({
		let engine = Arc::clone(&engine);
		async move { engine.pause_pair(pair).await }
	});
	tokio::task::yield_now().await;
	let removing = tokio::spawn({
		let engine = Arc::clone(&engine);
		async move { engine.remove_pair(pair).await }
	});
	tokio::task::yield_now().await;
	drop(guard);

	// The pause itself may legitimately succeed or be refused, depending on which verb the
	// registry lock served first; what must hold either way is that nothing stays paused.
	let _ = pausing.await.unwrap();
	removing.await.unwrap().unwrap();
	assert!(
		!engine.is_paused(pair).await,
		"the removed pair left its id in the paused set; the next pair sqlite gives that id \
			 would never sync"
	);

	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// Where a test's hold on a pair's store stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hold {
	/// The lock is in hand.
	Held,
	/// The test let go.
	Released,
	/// [`STUCK_AFTER`] ran out before the test let go. Only something waiting on the hold keeps a
	/// test from letting go, and a wait on the runtime's only worker also stops the timers that
	/// would fail the test, so the hold gives up by itself, from its own thread, and says so here.
	TimedOut,
}

/// One pair's store, held the way that pair's whole-tree read holds it, until the test lets go or
/// [`STUCK_AFTER`] runs out, so a test can prove what ran DURING the hold rather than timing
/// anything, and a regression that waits on the hold fails the test instead of hanging it.
struct StoreHold {
	state: Arc<std::sync::Mutex<Hold>>,
	release: mpsc::Sender<()>,
	task: tokio::task::JoinHandle<()>,
}

impl StoreHold {
	/// Take `store`'s lock on a blocking thread, answering once it is in hand.
	async fn take(store: SharedStore) -> Self {
		let (acquired_tx, acquired_rx) = tokio::sync::oneshot::channel();
		let (release, release_rx) = mpsc::channel();
		let state = Arc::new(std::sync::Mutex::new(Hold::Held));
		let task = {
			let state = Arc::clone(&state);
			tokio::task::spawn_blocking(move || {
				let _guard = locked(&store);
				let _ = acquired_tx.send(());
				// A dropped sender releases the hold too, so a failing test never leaves it wedged.
				let ended = match release_rx.recv_timeout(STUCK_AFTER) {
					Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => Hold::Released,
					Err(mpsc::RecvTimeoutError::Timeout) => Hold::TimedOut,
				};
				// Still under the lock, so whatever was waiting on it reads the final state.
				*state.lock().unwrap() = ended;
			})
		};
		acquired_rx.await.unwrap();
		Self {
			state,
			release,
			task,
		}
	}

	fn state(&self) -> Hold {
		*self.state.lock().unwrap()
	}

	async fn release(self) {
		// The hold may have timed out already, and dropped its receiver with it.
		let _ = self.release.send(());
		self.task.await.unwrap();
	}
}

/// How long a step that must not wait on the held store gets before the hold gives up on it.
/// Only a failure bound: a passing run never comes near it.
const STUCK_AFTER: Duration = Duration::from_secs(30);

/// A pass on one pair must not hold up the control verbs of another. The pass's widest step is
/// its baseline read, which holds that pair's store for as long as the tree takes; before the
/// split there was one store for the whole engine, so `list_pairs`, `pause_pair` and
/// `resolve_conflict` on ANY pair queued behind it.
///
/// Pair A's store stays held until the verbs have finished, so they can only finish with the hold
/// still in force if they never wait for that lock at all; that reads the same on a busy machine
/// as on an idle one.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn a_pairs_store_hold_does_not_delay_another_pairs_control_verbs() {
	let (_root, engine, pair_a, path) = engine_with_pair("store_split_control").await;
	let root_b = tempfile::tempdir().unwrap();
	let (pair_b, _) = locked(&engine.control)
		.create_pair(
			root_b.path().to_str().unwrap(),
			Uuid::new_v4(),
			SyncMode::TwoWay,
		)
		.unwrap();
	let store_b = engine.pair_store(pair_b).await.unwrap();
	locked(&store_b)
		.upsert_entry(pair_b, &converged_conflict(Uuid::new_v4()))
		.unwrap();

	let hold = StoreHold::take(engine.pair_store(pair_a).await.unwrap()).await;

	engine.list_pairs().await.unwrap();
	engine.pause_pair(pair_b).await.unwrap();
	let resolved = engine
		.resolve_conflict(pair_b, "a.txt", ConflictResolution::KeepLocal)
		.await
		.unwrap();
	assert_eq!(
		hold.state(),
		Hold::Held,
		"pair B's control verbs finished only once pair A's store hold had ended: they waited on it"
	);
	assert_eq!(
		resolved,
		ConflictResolved::default(),
		"keeping the local side moves no copy into the bin"
	);

	hold.release().await;
	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// And when a verb DOES have to wait for its own pair's store, it waits on a blocking thread:
/// the runtime's worker keeps running other tasks meanwhile. One worker thread here, and the test
/// body itself runs on its own `block_on` thread rather than on that worker, so the proof is a
/// probe task spawned onto the worker once the read is at the lock: it can only run while the
/// hold is still in force if the wait is not on the worker — which is what stops a pass's
/// whole-tree SQLite work from stalling a runtime this engine shares with everything else.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn a_pairs_whole_tree_store_work_waits_off_the_runtime_thread() {
	let (_root, engine, pair, path) = engine_with_pair("store_off_runtime").await;
	let engine = Arc::new(engine);
	let store = engine.pair_store(pair).await.unwrap();
	let hold = StoreHold::take(Arc::clone(&store)).await;
	let reached = test_support::next_store_lock(&store);

	// This reads the pair's conflicts, so it wants the very lock the hold has.
	let mut listing = tokio::spawn({
		let engine = Arc::clone(&engine);
		async move { engine.list_conflicts(pair).await }
	});

	tokio::select! {
		reached = reached => reached.expect("the seam keeps its sender until it fires"),
		finished = &mut listing => {
			assert_eq!(
				hold.state(),
				Hold::TimedOut,
				"the read finished without taking the store lock on a blocking thread, and the \
				 hold it should have waited on is still in force: {finished:?}"
			);
			panic!(
				"the read waited for the store on the runtime's only worker: nothing else ran \
				 until the hold gave up after {STUCK_AFTER:?}"
			);
		}
	}

	// The read is at the lock. If it waits there on the only worker, this probe runs only once
	// the hold has given up by itself, and so reads `TimedOut`.
	let seen = tokio::spawn({
		let state = Arc::clone(&hold.state);
		async move { *state.lock().unwrap() }
	})
	.await
	.unwrap();
	assert_eq!(
		seen,
		Hold::Held,
		"the runtime's only worker ran nothing while the read waited at the store lock: the wait is \
		 on the worker"
	);
	assert!(
		!listing.is_finished(),
		"the read finished while the store lock it reached was still held"
	);
	assert_eq!(hold.state(), Hold::Held);

	hold.release().await;
	listing.await.unwrap().unwrap();
	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// A fresh engine on a throwaway baseline DB, with one pair registered at a fresh empty directory,
/// which lasts as long as the returned guard.
///
/// An offline client is enough to open an engine, here and in every test that opens one:
/// [`SyncEngine::open`] only hands it to the cache to subscribe each pair's remote root, and a
/// subscription the cache refuses leaves that pair on the grace window instead of failing the
/// open (see [`SyncEngine::observe_pair`]) — which is exactly what an unconfigured cache
/// answers.
async fn engine_with_pair(tag: &str) -> (tempfile::TempDir, SyncEngine, PairId, PathBuf) {
	let root = tempfile::tempdir().unwrap();
	let path = std::env::temp_dir().join(format!("filen_sync_{tag}_{}.db", Uuid::new_v4()));
	let engine = SyncEngine::open(Arc::new(offline_client()), path.clone())
		.await
		.unwrap();
	let (pair, _) = locked(&engine.control)
		.create_pair(
			root.path().to_str().unwrap(),
			Uuid::new_v4(),
			SyncMode::TwoWay,
		)
		.unwrap();
	(root, engine, pair, path)
}

/// The user ignore patterns round-trip, and a text with a bad line is refused whole, naming that
/// line and leaving the stored text alone.
#[tokio::test]
async fn user_ignore_patterns_round_trip_and_a_bad_text_is_refused_whole() {
	let (_root, engine, _, path) = engine_with_pair("user_ignore").await;
	assert_eq!(engine.user_ignore().await.unwrap(), "");
	engine.set_user_ignore("*.psd\nbuild/").await.unwrap();
	assert_eq!(engine.user_ignore().await.unwrap(), "*.psd\nbuild/");

	let error = engine
		.set_user_ignore("*.tmp\n{a\n*.log")
		.await
		.unwrap_err()
		.to_string();
	assert!(
		error.contains("user ignore patterns:2:"),
		"the refusal must name the bad line: {error}"
	);
	assert_eq!(
		engine.user_ignore().await.unwrap(),
		"*.psd\nbuild/",
		"a refused text must not replace the stored one"
	);

	// The signal every watch loop waits on fires for a text that was STORED, and not for one
	// that was refused — a wake-up for patterns nothing can read is a pass for nothing.
	let rules = engine.user_ignore_changes();
	assert!(!rules.has_changed().unwrap());
	engine.set_user_ignore("*.tmp\n{a").await.unwrap_err();
	assert!(!rules.has_changed().unwrap());
	engine.set_user_ignore("*.tmp").await.unwrap();
	assert!(rules.has_changed().unwrap());

	// And the setter does not depend on anyone listening: the last watch going away must not
	// turn the next call into an error.
	drop(rules);
	engine.set_user_ignore("*.log").await.unwrap();
	assert_eq!(engine.user_ignore().await.unwrap(), "*.log");

	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// `list_conflicts` returns exactly the rows held for resolution — both flavours, with what each
/// side held — and nothing from a synced row; an unknown pair is an error, not an empty list.
#[tokio::test]
async fn list_conflicts_reads_the_held_rows_only() {
	let (_root, engine, pair, path) = engine_with_pair("list_conflicts").await;
	assert!(engine.list_conflicts(pair).await.unwrap().is_empty());
	let hash = Blake3Hash::from([7; 32]);
	{
		let pair_store = engine.pair_store(pair).await.unwrap();
		let store = locked(&pair_store);
		store
			.upsert_entry(pair, &synced_file("synced.txt", Uuid::new_v4(), hash, 1))
			.unwrap();
		store
			.upsert_entry(
				pair,
				&BaselineEntry {
					state: BaselineState::Conflicted,
					local_kind: Some(NodeKind::File),
					remote_kind: None,
					..synced_file("b/edited.txt", Uuid::new_v4(), hash, 2)
				},
			)
			.unwrap();
		store
			.upsert_entry(
				pair,
				&BaselineEntry {
					state: BaselineState::Overwritten,
					local_kind: Some(NodeKind::File),
					remote_kind: Some(NodeKind::File),
					..synced_file("a.txt", Uuid::new_v4(), hash, 3)
				},
			)
			.unwrap();
	}
	assert_eq!(
		engine.list_conflicts(pair).await.unwrap(),
		vec![
			PlannedConflict {
				rel_path: "a.txt".to_string(),
				local: Some(PlannedNodeKind::File),
				remote: Some(PlannedNodeKind::File),
				reason: ConflictReason::Diverged,
			},
			PlannedConflict {
				rel_path: "b/edited.txt".to_string(),
				local: Some(PlannedNodeKind::File),
				remote: None,
				reason: ConflictReason::Diverged,
			},
		]
	);
	assert!(engine.list_conflicts(pair + 1000).await.is_err());

	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// A pass that fails outright tells its observer, with the error the call returns. Here the pair
/// is gone, so the pass fails before it reads either side and that is its only event.
#[tokio::test]
async fn a_pass_that_fails_outright_reports_pass_failed() {
	let (_root, engine, pair, path) = engine_with_pair("pass_failed").await;
	engine.remove_pair(pair).await.unwrap();

	let mut events = Vec::new();
	let error = engine
		.sync_once_observed(pair, &mut |event| events.push(event))
		.await
		.unwrap_err();
	let [
		SyncEvent::PassFailed {
			error: heard,
			cause,
		},
	] = events.as_slice()
	else {
		panic!("{events:?}");
	};
	assert_eq!(*cause, SyncProblemCause::Unknown);
	assert_eq!(heard.kind(), ErrorKind::InvalidState);
	// The event still holds the error, so the call returns one that reads as it.
	assert_eq!(error.to_string(), heard.to_string());
	assert_eq!(error.kind(), ErrorKind::InvalidState);
	assert!(
		error
			.downcast_ref::<Arc<Error>>()
			.is_some_and(|shared| Arc::ptr_eq(shared, heard)),
		"{error:?}"
	);

	// An observer that lets go of the event leaves the call the error itself.
	let mut cause = None;
	let error = engine
		.sync_once_observed(pair, &mut |event| {
			if let SyncEvent::PassFailed { cause: heard, .. } = event {
				cause = Some(heard);
			}
		})
		.await
		.unwrap_err();
	assert_eq!(cause, Some(SyncProblemCause::Unknown));
	assert_eq!(error.kind(), ErrorKind::InvalidState);
	assert!(error.downcast_ref::<Arc<Error>>().is_none(), "{error:?}");

	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// A stand-in for the pass in flight, shaped like the action loop in [`apply`]: the checkpoint
/// before an action, a transfer that never finishes on its own, the row it would record once it
/// did, and the checkpoint of the action behind it. It resolves to what it got done — which,
/// once the pair it syncs is removed, must be nothing at all.
fn pass_in_flight(gate: PassGate) -> tokio::task::JoinHandle<Vec<&'static str>> {
	tokio::spawn(async move {
		let mut done = Vec::new();
		if !gate.wait_to_start().await {
			return done;
		}
		if gate.guard(std::future::pending::<()>()).await.is_some() {
			done.push("the transfer's baseline row");
		}
		if gate.wait_to_start().await {
			done.push("the action behind it");
		}
		done
	})
}

/// Removing a pair stops the pass in flight instead of letting it run on: the transfer is
/// dropped where it stands, it records nothing, the actions queued behind it never start — and
/// the removal does not return until that has happened, so a completed action is not left
/// racing the delete of the rows it would write into.
#[tokio::test]
async fn removing_a_pair_drops_the_transfer_in_flight_and_waits_for_the_pass() {
	let (_root, engine, pair, path) = engine_with_pair("remove_mid_pass").await;
	let pass = pass_in_flight(engine.pass_gate(pair).await.unwrap());
	tokio::task::yield_now().await;
	assert!(
		!pass.is_finished(),
		"the stand-in pass was supposed to be stuck in its transfer"
	);

	engine.remove_pair(pair).await.unwrap();
	assert!(
		pass.is_finished(),
		"remove_pair returned with the pass it retired the pair under still running"
	);
	assert_eq!(
		pass.await.unwrap(),
		Vec::<&str>::new(),
		"the pass kept working after its pair was removed"
	);

	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// The same, for a pass PARKED on the pair's pause: the removal converts that suspension into a
/// cancel, so the parked action never starts. Nobody is left to resume it — the pair it would
/// sync is gone.
#[tokio::test]
async fn removing_a_paused_pair_never_lets_its_parked_action_start() {
	let (_root, engine, pair, path) = engine_with_pair("remove_parked").await;
	engine.pause_pair(pair).await.unwrap();
	let pass = pass_in_flight(engine.pass_gate(pair).await.unwrap());
	tokio::task::yield_now().await;
	assert!(!pass.is_finished(), "a suspended pass must park, not end");

	engine.remove_pair(pair).await.unwrap();
	assert!(
		pass.is_finished(),
		"remove_pair returned with a pass still parked on the pair it removed"
	);
	assert_eq!(
		pass.await.unwrap(),
		Vec::<&str>::new(),
		"the parked action started after its pair was removed"
	);

	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// Removing a pair the engine does not know is a no-op: it succeeds, and leaves no control state
/// behind that would make the id read as being removed. Removing a known pair twice succeeds both
/// times.
#[tokio::test]
async fn remove_pair_of_an_unknown_pair_is_a_no_op() {
	let (_root, engine, pair, path) = engine_with_pair("remove_unknown").await;
	let unknown = pair + 1000;
	engine.remove_pair(unknown).await.unwrap();
	assert!(!engine.is_paused(unknown).await);
	// Unknown, not "being removed": the removal left no retired control channel behind.
	let refused = engine.pause_pair(unknown).await.unwrap_err();
	assert_eq!(refused.kind(), ErrorKind::InvalidState);
	assert!(
		refused.to_string().contains("unknown sync pair"),
		"{refused}"
	);

	engine.remove_pair(pair).await.unwrap();
	engine.remove_pair(pair).await.unwrap();
	assert!(locked(&engine.control).pair(pair).unwrap().is_none());
	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// The two things that cut a pass loose — a watch being stopped (whose engine-side half is
/// [`SyncEngine::cut_loose_pass`], polled by the loop's unparking for as long as it
/// lives) and the pair being removed — both wait for something, and neither may end up waiting
/// on the other. Nor may a pause that never escalates park the removal.
#[tokio::test]
async fn a_stop_and_a_removal_of_the_same_pair_never_wait_on_each_other() {
	// STOP first: the watch is already gone and has cut the parked pass loose; the removal that
	// follows finds a pass that is cancelled but has not unwound yet.
	let (_root, engine, pair, path) = engine_with_pair("stop_then_remove").await;
	engine.pause_pair(pair).await.unwrap();
	let pass = pass_in_flight(engine.pass_gate(pair).await.unwrap());
	tokio::task::yield_now().await;
	engine.cut_loose_pass(pair).await;
	engine.remove_pair(pair).await.unwrap();
	assert!(
		pass.is_finished(),
		"the removal left the stopped pass behind"
	);
	assert_eq!(pass.await.unwrap(), Vec::<&str>::new());
	drop(engine);
	std::fs::remove_file(&path).ok();

	// REMOVE first: the stopped watch keeps unparking a pair the engine has already forgotten,
	// which must neither block nor resurrect the control state the removal took away.
	let (_root, engine, pair, path) = engine_with_pair("remove_then_stop").await;
	engine.pause_pair(pair).await.unwrap();
	let pass = pass_in_flight(engine.pass_gate(pair).await.unwrap());
	tokio::task::yield_now().await;
	engine.remove_pair(pair).await.unwrap();
	engine.cut_loose_pass(pair).await;
	assert!(
		pass.is_finished(),
		"the removal did not end the parked pass"
	);
	assert_eq!(pass.await.unwrap(), Vec::<&str>::new());
	assert!(
		!engine.is_paused(pair).await,
		"the removed pair kept its control state"
	);
	drop(engine);
	std::fs::remove_file(&path).ok();

	// PAUSE first, with no escalation window at all: nothing but the removal can end this pass,
	// so a removal that waited for the pause to be reversed would wait for ever.
	let (_root, engine, pair, path) = engine_with_pair("pause_then_remove").await;
	let pass = pass_in_flight(engine.pass_gate(pair).await.unwrap());
	tokio::task::yield_now().await;
	engine
		.pause_pair_with(
			pair,
			PauseOptions {
				mode: PauseMode::Suspend,
				cancel_after: None,
			},
		)
		.await
		.unwrap();
	engine.remove_pair(pair).await.unwrap();
	assert!(
		pass.is_finished(),
		"the removal returned while a pass sat on a pause nothing else can end"
	);
	assert_eq!(pass.await.unwrap(), Vec::<&str>::new());
	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// The window the tests below aim at: the removal has cancelled the pass and is waiting for
/// it to end, and a control call lands in the middle of that wait. Reports what the pass got
/// done and how long the removal took.
async fn a_removal_raced_by<F, Fut>(
	engine: &Arc<SyncEngine>,
	pair: PairId,
	interfere: F,
) -> (Vec<&'static str>, Duration)
where
	F: FnOnce() -> Fut,
	Fut: std::future::Future<Output = ()>,
{
	let gate = engine.pass_gate(pair).await.unwrap();
	let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel();
	let (release_tx, release_rx) = tokio::sync::oneshot::channel();
	// The pass in flight, with its bookkeeping held up the way a sibling transfer contending for
	// its pair's store lock holds it up: that is the window the removal spends waiting for it.
	let pass = tokio::spawn(async move {
		let mut done = Vec::new();
		if gate.guard(std::future::pending::<()>()).await.is_some() {
			done.push("the transfer's baseline row");
		}
		dropped_tx.send(()).unwrap();
		release_rx.await.unwrap();
		if gate.wait_to_start().await {
			done.push("the action behind it");
		}
		done
	});

	let started = tokio::time::Instant::now();
	let removing = tokio::spawn({
		let engine = Arc::clone(engine);
		async move { engine.remove_pair(pair).await }
	});
	// The transfer was dropped, so the removal has cancelled the pass and is now waiting for it.
	dropped_rx.await.unwrap();
	interfere().await;
	release_tx.send(()).unwrap();

	removing.await.unwrap().unwrap();
	let elapsed = started.elapsed();
	let done = tokio::time::timeout(Duration::from_secs(60), pass)
		.await
		.expect("the removal left the pass parked on a pair that is gone")
		.unwrap();
	(done, elapsed)
}

/// A pause landing while the removal waits for the pass it cancelled must not put that pass back
/// to sleep. Nothing left in the engine could ever wake it again — the persisted flag, the
/// control channel and the map entry all go with the pair row — so it would park for ever,
/// holding the drive-write lock every other pair's pass queues on. The caller is told so, rather
/// than handed an `Ok` for a pause that took on nothing.
#[tokio::test(start_paused = true)]
async fn a_pause_landing_while_a_removal_waits_cannot_re_park_the_pass() {
	let (_root, engine, pair, path) = engine_with_pair("pause_during_removal").await;
	let engine = Arc::new(engine);
	let (done, elapsed) = a_removal_raced_by(&engine, pair, || async {
		let refused = engine
			.pause_pair_with(
				pair,
				PauseOptions {
					mode: PauseMode::Suspend,
					// Nothing but the removal can end this pass: a suspension that never
					// escalates.
					cancel_after: None,
				},
			)
			.await
			.expect_err("a pause during a removal must not report success");
		assert!(
			refused.to_string().contains("is being removed"),
			"the refusal must say why: {refused}"
		);
	})
	.await;
	assert_eq!(
		done,
		Vec::<&str>::new(),
		"the pass kept working after its pair was removed"
	);
	// The cancel has to keep the last word THROUGHOUT the wait, not merely be re-sent once the
	// grace elapsed: a pass re-parked for those ten seconds sits on the drive-write lock every
	// other pair queues on, and the removal blocks the caller for as long.
	assert!(
		elapsed < REMOVE_CANCEL_GRACE,
		"the removal took {elapsed:?}: the pause re-parked the pass and only the grace \
			 timeout got it out"
	);
	assert!(
		!engine.is_paused(pair).await,
		"the removed pair kept its control state"
	);

	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// The other half: a RESUME landing in the same window must not restart the pass the removal
/// cancelled. It would apply the rest of its plan — uploads, remote trashes, local deletions —
/// against a pair whose rows are deleted moments later. It is refused, for the same reason the
/// pause above is.
#[tokio::test(start_paused = true)]
async fn a_resume_landing_while_a_removal_waits_cannot_restart_the_pass() {
	let (_root, engine, pair, path) = engine_with_pair("resume_during_removal").await;
	let engine = Arc::new(engine);
	let (done, elapsed) = a_removal_raced_by(&engine, pair, || async {
		let refused = engine
			.resume_pair(pair)
			.await
			.expect_err("a resume during a removal must not report success");
		assert!(
			refused.to_string().contains("is being removed"),
			"the refusal must say why: {refused}"
		);
	})
	.await;
	assert_eq!(
		done,
		Vec::<&str>::new(),
		"the resume let the cancelled pass carry on against a pair being removed"
	);
	assert!(
		elapsed < REMOVE_CANCEL_GRACE,
		"the removal took {elapsed:?} instead of ending with the pass it cancelled"
	);
	assert!(
		!engine.is_paused(pair).await,
		"the removed pair kept its control state"
	);

	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// And the third verb: cancelling the paused actions of a pair whose removal is waiting for the
/// pass it cancelled. The pair reads as paused — `Retired` is not `Run` — but there is no pause
/// to convert and no pair to leave paused, so an `Ok` here tells the caller its suspension was
/// given up when nothing of the kind happened. It is refused exactly as the pause and the resume
/// above are.
#[tokio::test(start_paused = true)]
async fn cancelling_the_paused_actions_while_a_removal_waits_is_refused() {
	let (_root, engine, pair, path) = engine_with_pair("cancel_during_removal").await;
	let engine = Arc::new(engine);
	let (done, elapsed) = a_removal_raced_by(&engine, pair, || async {
		let refused = engine
			.cancel_paused_actions(pair)
			.await
			.expect_err("a cancel during a removal must not report success");
		assert!(
			refused.to_string().contains("is being removed"),
			"the refusal must say why, not read as an ordinary pause: {refused}"
		);
	})
	.await;
	assert_eq!(
		done,
		Vec::<&str>::new(),
		"the pass kept working after its pair was removed"
	);
	assert!(
		elapsed < REMOVE_CANCEL_GRACE,
		"the removal took {elapsed:?} instead of ending with the pass it cancelled"
	);

	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// A real pass registers its control channel BEFORE it reads either side: a pass that has read
/// its pair row but holds no gate is one a cancel can neither reach nor wait for, and reading
/// two trees takes as long as writing them, so that window is not a corner case.
#[tokio::test]
async fn a_pass_takes_its_gate_before_it_reads_either_side() {
	let (_root, engine, pair, path) = engine_with_pair("gate_before_read").await;
	// Offline, so the pass fails in its remote enumeration. That it registered a control channel
	// before getting that far is what says the gate came first.
	assert!(
		engine.sync_once(pair).await.is_err(),
		"the offline stand-in was supposed to fail in its remote enumeration"
	);
	assert!(
		engine.paused.lock().await.contains_key(&pair),
		"the pass read the two sides before taking its gate: a cancel landing there would \
			 neither reach it nor wait for it"
	);

	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// A pass that could not take the drive lock ran none of its plan, so it proves nothing about any
/// path it planned: every failure streak must come through it untouched. Clearing them would
/// hand a permanently broken path a fresh set of retries each time the lock is contended.
#[tokio::test]
async fn a_pass_that_could_not_take_the_drive_lock_leaves_every_failure_streak_alone() {
	let (_root, engine, pair, path) = engine_with_pair("lock_failure_streaks").await;
	{
		let pair_store = engine.pair_store(pair).await.unwrap();
		let store = locked(&pair_store);
		let now = Utc::now().timestamp_millis();
		store
			.record_failure(pair, "broken.txt", "boom", SyncProblemCause::Unknown, now)
			.unwrap();
		store
			.record_failure(pair, "broken.txt", "boom", SyncProblemCause::Unknown, now)
			.unwrap();
	}
	let before = locked(&engine.pair_store(pair).await.unwrap())
		.failures(pair)
		.unwrap();

	let attempted = [upload("broken.txt"), upload("fine.txt")];
	let mut report = SyncReport::default();
	let mut events = Vec::new();
	apply::note_lock_failure(
		&mut report,
		attempted.len(),
		&Arc::new(Error::custom(
			ErrorKind::RetryFailed,
			"the drive lock is held elsewhere",
		)),
		&mut |event| events.push(event),
	);
	let (_dir, stage) = Stage::in_temp_dir();
	let screen = Screen::new(stage, &[], &attempted).unwrap();
	let ends = endable_streaks(&screen, Some(&before)).unwrap();
	engine.note_path_outcomes(pair, ends, &mut report).await;

	assert_eq!(
		locked(&engine.pair_store(pair).await.unwrap())
			.failures(pair)
			.unwrap(),
		before,
		"a pass that applied nothing touched a path's failure streak"
	);
	assert_eq!(
		report.interrupted,
		attempted.len(),
		"the pass owes every action it planned"
	);
	assert_eq!(
		format!("{:?}", events),
		format!(
			"{:?}",
			vec![SyncEvent::Interrupted {
				actions: attempted.len()
			}]
		)
	);

	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// A pass with `docs/a.txt`'s earlier failed trash on record, whose plan folded that trash into
/// the trash of `docs`: the engine, the pair, the store's file, and the streaks the folded plan
/// can end.
async fn streak_under_a_folded_directory(
	tag: &str,
) -> (SyncEngine, PairId, PathBuf, Vec<(String, String)>) {
	let (_root, engine, pair, path) = engine_with_pair(tag).await;
	let streaks = {
		let pair_store = engine.pair_store(pair).await.unwrap();
		let store = locked(&pair_store);
		store
			.record_failure(
				pair,
				"docs/a.txt",
				"boom",
				SyncProblemCause::Unknown,
				Utc::now().timestamp_millis(),
			)
			.unwrap();
		store.failures(pair).unwrap()
	};
	let trash = |rel_path: &str, kind| SyncAction::TrashRemote {
		rel_path: rel_path.to_string(),
		kind,
		remote_uuid: Uuid::from_u128(1),
	};
	let actions = [
		trash("docs/a.txt", NodeKind::File),
		trash("docs", NodeKind::Dir),
	];
	let (_dir, stage) = Stage::in_temp_dir();
	let mut screen = Screen::new(stage, &[], &actions).unwrap();
	screen.fold_subsumed().unwrap();
	let ends = endable_streaks(&screen, Some(&streaks)).unwrap();
	(engine, pair, path, ends)
}

/// The deletions a directory deletion carried out happened with it: when it succeeds, their
/// failure streaks end with its own, or a later item at one of those paths would inherit a
/// streak it never earned.
#[tokio::test]
async fn a_directory_deletion_that_succeeds_ends_the_streaks_of_the_deletions_it_carried() {
	let (engine, pair, path, ends) = streak_under_a_folded_directory("folded_streak_cleared").await;

	let mut report = SyncReport {
		landed: vec!["docs".to_string()],
		..SyncReport::default()
	};
	engine.note_path_outcomes(pair, ends, &mut report).await;

	assert!(report.failures.is_empty(), "{:?}", report.failures);
	assert_eq!(
		locked(&engine.pair_store(pair).await.unwrap())
			.failures(pair)
			.unwrap(),
		HashMap::new()
	);

	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// A directory deletion that failed attempted none of the deletions it carried on their own, so
/// their streaks stay exactly as they were, and only the directory's grows.
#[tokio::test]
async fn a_directory_deletion_that_fails_leaves_the_streaks_of_the_deletions_it_carried() {
	let (engine, pair, path, ends) = streak_under_a_folded_directory("folded_streak_kept").await;
	let before = locked(&engine.pair_store(pair).await.unwrap())
		.failures(pair)
		.unwrap();

	let mut report = SyncReport {
		failed_paths: vec![failed_path("docs", "boom")],
		..SyncReport::default()
	};
	engine.note_path_outcomes(pair, ends, &mut report).await;

	let after = locked(&engine.pair_store(pair).await.unwrap())
		.failures(pair)
		.unwrap();
	assert_eq!(after.get("docs/a.txt"), before.get("docs/a.txt"));
	assert_eq!(after.get("docs").map(|failure| failure.attempts), Some(1));

	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// A pass whose actions end no streak still starts one for each path that failed: a first
/// failure has no streak to end, and is the one that begins it.
#[tokio::test]
async fn a_pass_that_ends_no_streak_still_records_its_failures() {
	let (_root, engine, pair, path) = engine_with_pair("first_failure_recorded").await;

	let mut report = SyncReport {
		failed_paths: vec![failed_path("broken.txt", "boom")],
		..SyncReport::default()
	};
	engine
		.note_path_outcomes(pair, Vec::new(), &mut report)
		.await;

	assert!(report.failures.is_empty(), "{:?}", report.failures);
	let after = locked(&engine.pair_store(pair).await.unwrap())
		.failures(pair)
		.unwrap();
	assert_eq!(
		after.get("broken.txt").map(|failure| failure.attempts),
		Some(1)
	);
	assert_eq!(after.len(), 1);

	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// Every kind of failure is recorded with its cause.
#[tokio::test]
async fn a_pass_records_why_each_path_failed() {
	let (_root, engine, pair, path) = engine_with_pair("failure_causes").await;
	let failed = |rel_path: &str, cause| FailedPath {
		cause,
		..failed_path(rel_path, "no")
	};

	let mut report = SyncReport {
		failed_paths: vec![failed("a", SyncProblemCause::AccessDenied)],
		transient_failures: vec![failed("b", SyncProblemCause::ServerUnreachable)],
		mismatched: vec![MismatchedDownload {
			rel_path: "c".to_string(),
			version: bad_version(Uuid::from_u128(2)),
			error: Arc::new(Error::custom(
				ErrorKind::Internal,
				"does not match".to_owned(),
			)),
		}],
		..SyncReport::default()
	};
	engine
		.note_path_outcomes(pair, Vec::new(), &mut report)
		.await;

	assert!(report.failures.is_empty(), "{:?}", report.failures);
	let recorded: BTreeMap<_, _> = locked(&engine.pair_store(pair).await.unwrap())
		.failures(pair)
		.unwrap()
		.into_iter()
		.map(|(path, failure)| (path, failure.cause))
		.collect();
	assert_eq!(
		Vec::from_iter(recorded.into_values()),
		[
			SyncProblemCause::AccessDenied,
			SyncProblemCause::ServerUnreachable,
			SyncProblemCause::ContentMismatch,
		]
	);

	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// A path whose streak ran out, and one skipped for a hash mismatch, are problems of what they last
/// failed on, and the pass says when it tries the first again.
#[tokio::test]
async fn a_path_not_tried_any_more_is_a_problem_of_what_it_last_failed_on() {
	let dir = tempfile::tempdir().unwrap();
	let (engine, pair, _cache, _reach, _catch_ups, _registered) =
		a_pair_whose_cache_socket_is_down(dir.path(), SyncMode::TwoWay).await;
	std::fs::write(dir.path().join("local").join("blocked"), b"new").unwrap();
	let now = Utc::now().timestamp_millis();
	{
		let store = engine.pair_store(pair).await.unwrap();
		let store = locked(&store);
		for cause in [
			SyncProblemCause::ServerError,
			SyncProblemCause::ServerError,
			SyncProblemCause::AccessDenied,
		] {
			store
				.record_failure(pair, "blocked", "no", cause, now)
				.unwrap();
		}
		for path in ["marked", "uploaded over"] {
			store
				.record_mismatch(
					pair,
					path,
					bad_version(Uuid::from_u128(2)),
					"does not match",
					now,
				)
				.unwrap();
		}
		store
			.record_failure(
				pair,
				"uploaded over",
				"in use",
				SyncProblemCause::FileInUse,
				now,
			)
			.unwrap();
	}

	let report = engine.sync_once(pair).await.unwrap();

	assert_eq!(
		report.unsyncable.first().map(|path| &path.reason),
		Some(&UnsyncableReason::RepeatedFailure {
			attempts: 3,
			last_error: "no".to_string(),
			cause: SyncProblemCause::AccessDenied,
			retries_at_ms: an_hour_after(now),
		})
	);
	assert_eq!(report.problems[0].subject, SyncProblemSubject::File);
	assert_eq!(report.problems[0].side, Some(SyncSide::Local));
	let seen: Vec<_> = report
		.problems
		.iter()
		.map(|problem| (problem.rel_path.as_str(), problem.cause, problem.retry))
		.collect();
	assert_eq!(
		seen,
		[
			(
				"blocked",
				SyncProblemCause::AccessDenied,
				SyncProblemRetry::Useful
			),
			(
				"marked",
				SyncProblemCause::ContentMismatch,
				SyncProblemRetry::Pointless
			),
			(
				"uploaded over",
				SyncProblemCause::FileInUse,
				SyncProblemRetry::Useful
			),
		]
	);
}

/// A failure on a remote outage starts the path's streak, but a second one within
/// [`TRANSIENT_FAILURE_SPACING`] does not extend it, while an ordinary failure in the same pass
/// still counts in full.
#[tokio::test]
async fn a_remote_outage_counts_against_its_path_only_once_per_spacing() {
	let (_root, engine, pair, path) = engine_with_pair("transient_spaced").await;

	for _ in 0..2 {
		let mut report = SyncReport {
			failed_paths: vec![failed_path("broken.txt", "refused")],
			transient_failures: vec![failed_path("caught.txt", "unreachable")],
			..SyncReport::default()
		};
		engine
			.note_path_outcomes(pair, Vec::new(), &mut report)
			.await;
		assert!(report.failures.is_empty(), "{:?}", report.failures);
	}

	let after = locked(&engine.pair_store(pair).await.unwrap())
		.failures(pair)
		.unwrap();
	assert_eq!(
		after.get("caught.txt").map(|failure| failure.attempts),
		Some(1)
	);
	assert_eq!(
		after.get("broken.txt").map(|failure| failure.attempts),
		Some(2)
	);

	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// A path the server answers with a 5xx on every pass, while the rest of the drive works, fails
/// each of its passes as an outage. Counted once per [`TRANSIENT_FAILURE_SPACING`] however often
/// the watch retries it, it reaches [`MAX_PATH_FAILURES`] two spacings after its first failure
/// and is blocked from then on, so its passes stop failing.
#[test]
fn a_path_that_always_fails_on_an_outage_is_blocked_after_two_spacings() {
	const START: i64 = 1_800_000_000_000;
	let spacing = i64::try_from(TRANSIENT_FAILURE_SPACING.as_millis()).unwrap();
	// The watch's longest backoff.
	let retry = 300_000;
	let store = BaselineStore::open_in_memory().unwrap();
	let (pair, _) = store
		.create_pair("/root", Uuid::new_v4(), SyncMode::TwoWay)
		.unwrap();
	let blocked_at = |now: i64| streak_blocks(&store.failures(pair).unwrap()["bad.bin"], now);

	let mut now = START;
	while now < START + 2 * spacing {
		store
			.record_spaced_failure(
				pair,
				"bad.bin",
				"HTTP 503",
				SyncProblemCause::Unknown,
				now,
				spacing,
			)
			.unwrap();
		assert!(!blocked_at(now), "blocked {} ms in", now - START);
		now += retry;
	}
	store
		.record_spaced_failure(
			pair,
			"bad.bin",
			"HTTP 503",
			SyncProblemCause::Unknown,
			now,
			spacing,
		)
		.unwrap();
	assert_eq!(
		store.failures(pair).unwrap()["bad.bin"].attempts,
		MAX_PATH_FAILURES
	);
	assert!(blocked_at(now));
}

/// A pair whose cache holds its remote root converged, so a pass gets past its wait for the remote
/// view without asking a server, over an empty local root in `dir`. Answers the cache DB's path.
async fn engine_with_a_converged_pair(dir: &Path) -> (SyncEngine, PairId, PathBuf) {
	engine_with_a_cached_pair(dir, true).await
}

/// [`engine_with_a_converged_pair`], with the cache holding the pair's remote root converged only
/// if `converged`: otherwise a pass waits for the cache to finish listing it, until the test records
/// it converged in the cache DB.
async fn engine_with_a_cached_pair(dir: &Path, converged: bool) -> (SyncEngine, PairId, PathBuf) {
	let local = dir.join("local");
	std::fs::create_dir(&local).unwrap();
	let account = Uuid::from_u128(1);
	let remote_root = Uuid::from_u128(2);
	let cache = dir.join("cache.db");
	let mut state = CacheState::new_on_path(&cache, account);
	state
		.upsert_dirs([&cacheable_dir(remote_root, account, "pair")].into_iter())
		.unwrap();
	if converged {
		state.add_converged_roots(&[remote_root]).unwrap();
	}
	let client = Arc::new(offline_client());
	client.configure_cache(cache.clone(), |_| {}).await.unwrap();
	let engine = SyncEngine::open(client, dir.join("sync.db")).await.unwrap();
	let (pair, _) = locked(&engine.control)
		.create_pair(local.to_str().unwrap(), remote_root, SyncMode::TwoWay)
		.unwrap();
	(engine, pair, cache)
}

/// A REAL pass of a [`engine_with_a_converged_pair`] pair, parked in its read half — under the
/// gate it took first, which is the window the tests below land a control call in — and the
/// client's cache slot it is parked on. The remote enumeration is the first thing in the read
/// that wants the slot, but the wait for the remote view before the read wants it too, so the
/// slot is taken only once the pass is past that wait: while the pass is held at the start of its
/// read by the engine's record of the pairs it looked for filen-sync's trash in.
async fn a_pass_parked_in_its_read(
	engine: &Arc<SyncEngine>,
	pair: PairId,
) -> (
	tokio::task::JoinHandle<Result<SyncReport, Error>>,
	tokio::sync::MutexGuard<'_, CacheSlot>,
) {
	a_pass_reporting_to_parked_in_its_read(engine, pair, |_, _| {}).await
}

/// [`a_pass_parked_in_its_read`], whose events go to `observer` with their pass ids.
async fn a_pass_reporting_to_parked_in_its_read(
	engine: &Arc<SyncEngine>,
	pair: PairId,
	mut observer: impl FnMut(u64, SyncEvent) + Send + 'static,
) -> (
	tokio::task::JoinHandle<Result<SyncReport, Error>>,
	tokio::sync::MutexGuard<'_, CacheSlot>,
) {
	let held = engine.legacy_trash_looked.lock().await;
	let pass = tokio::spawn({
		let engine = Arc::clone(engine);
		async move { engine.sync_once_with_ids(pair, &mut observer).await }
	});
	parked(engine, pair).await;
	let slot = engine.client.cache_slot.lock().await;
	drop(held);
	tokio::time::sleep(SETTLED).await;
	(pass, slot)
}

/// How long a test waits on the paused clock for every task to get as far as it can. The clock
/// stands still while any task can run and while a `spawn_blocking` hop is in flight, so the
/// wait ends only once every task, and every blocking hop it awaits, is waiting on something
/// that will not come. Counting yields instead races those hops, which run on the blocking
/// pool. Short, so that no timer of the engine's fires inside it.
const SETTLED: Duration = Duration::from_millis(1);

/// Wait for that pass to reach its gate — it registers the pair's control channel before it
/// reads either side — and then to park in the read behind it.
async fn parked(engine: &SyncEngine, pair: PairId) {
	tokio::time::sleep(SETTLED).await;
	assert!(
		engine.paused.lock().await.contains_key(&pair),
		"the pass never took its gate"
	);
}

/// What a task a control call just woke ended with, or `None` if it is still waiting once
/// everything has settled (see [`SETTLED`]).
async fn ended<T>(task: &mut tokio::task::JoinHandle<T>) -> Option<T> {
	tokio::time::timeout(SETTLED, task)
		.await
		.ok()
		.map(|joined| joined.unwrap())
}

/// And a removal landing in that window reaches it: the read is dropped where it stands, the
/// pass ends without planning anything, and the removal waits for its gate to close instead of
/// deleting the rows out from under a pass it never saw.
#[tokio::test(start_paused = true)]
async fn a_removal_during_the_read_half_ends_the_pass_before_it_plans() {
	let dir = tempfile::tempdir().unwrap();
	let (engine, pair, _) = engine_with_a_converged_pair(dir.path()).await;
	let engine = Arc::new(engine);
	let (pass, slot) = a_pass_parked_in_its_read(&engine, pair).await;
	assert!(
		!pass.is_finished(),
		"the pass was supposed to be stuck in its read"
	);

	let started = tokio::time::Instant::now();
	engine.remove_pair(pair).await.unwrap();
	let elapsed = started.elapsed();
	// The removal returns once the pass's gate has closed, while its task may still be giving
	// back its page cache on the blocking pool and reporting how it ended; let that tail run.
	tokio::time::sleep(SETTLED).await;
	assert!(
		pass.is_finished(),
		"remove_pair returned with a pass still reading the pair it removed"
	);
	// Waited for the pass rather than giving up on a read it could not reach.
	assert!(
		elapsed < REMOVE_CANCEL_GRACE,
		"the removal took {elapsed:?}: the cancel never reached the pass in its read"
	);

	// Only now, and there is nothing left to let through: the read was dropped where it stood.
	drop(slot);
	let refused = pass.await.unwrap().expect_err(
		"the read survived the removal, so the pass planned against rows that are gone",
	);
	assert!(
		refused.to_string().contains("is being removed"),
		"a pass dropped by a removal must say so, not report a read that failed: {refused}"
	);
}

/// The same window, CANCELLED rather than removed: the pair is still there, so the pass reports
/// the pause instead of an error — the very report a pause landing a moment earlier would have
/// produced, with nothing planned, applied or recorded.
#[tokio::test(start_paused = true)]
async fn a_cancel_during_the_read_half_ends_the_pass_with_the_paused_report() {
	let dir = tempfile::tempdir().unwrap();
	let (engine, pair, _) = engine_with_a_converged_pair(dir.path()).await;
	let engine = Arc::new(engine);
	let (mut pass, slot) = a_pass_parked_in_its_read(&engine, pair).await;
	assert!(
		!pass.is_finished(),
		"the pass was supposed to be stuck in its read"
	);

	engine
		.pause_pair_with(
			pair,
			PauseOptions {
				mode: PauseMode::Cancel,
				cancel_after: None,
			},
		)
		.await
		.unwrap();
	let report = ended(&mut pass)
		.await
		.expect("the cancel never reached the pass reading the two sides")
		.expect("a cancelled read is not a failure: the pair is still there to be reported on");
	drop(slot);
	assert_eq!(
		format!("{:?}", report),
		format!(
			"{:?}",
			SyncReport {
				paused: true,
				..SyncReport::default()
			}
		),
		"a pass dropped in its read must report the pause and nothing else"
	);
	assert!(
		locked(&engine.pair_store(pair).await.unwrap())
			.entries(pair)
			.unwrap()
			.is_empty(),
		"a pass that never had a plan wrote a baseline row"
	);
	assert!(
		engine.is_paused(pair).await,
		"the cancel left the pair running"
	);
}

/// So does a cancel landing while the pass still waits for the cache to finish listing the
/// remote, before either side is read: the wait is under the gate too.
#[tokio::test(start_paused = true)]
async fn a_cancel_during_the_wait_for_the_remote_ends_the_pass_with_the_paused_report() {
	let (_root, engine, pair, path) = engine_with_pair("cancel_during_wait").await;
	let engine = Arc::new(engine);
	// Whether the cache holds the root converged is the first thing a pass asks of the slot.
	let slot = engine.client.cache_slot.lock().await;
	let mut pass = tokio::spawn({
		let engine = Arc::clone(&engine);
		async move { engine.sync_once(pair).await }
	});
	parked(&engine, pair).await;

	engine
		.pause_pair_with(
			pair,
			PauseOptions {
				mode: PauseMode::Cancel,
				cancel_after: None,
			},
		)
		.await
		.unwrap();
	let report = ended(&mut pass)
		.await
		.expect("the cancel never reached the pass waiting for the remote")
		.expect("a cancelled wait is not a failure");
	drop(slot);
	assert_eq!(
		format!("{:?}", report),
		format!(
			"{:?}",
			SyncReport {
				paused: true,
				..SyncReport::default()
			}
		)
	);

	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// A pause that only suspends, and never escalates, ends a pass waiting for the cache to finish
/// listing the remote, rather than parking it: the wait has nothing in flight for a resume to
/// carry on with, and parked it would hold the caller for the whole wait.
#[tokio::test(start_paused = true)]
async fn a_suspension_during_the_wait_for_the_remote_ends_the_pass_with_the_paused_report() {
	let (_root, engine, pair, path) = engine_with_pair("suspend_during_wait").await;
	let engine = Arc::new(engine);
	// Whether the cache holds the root converged is the first thing a pass asks of the slot.
	let slot = engine.client.cache_slot.lock().await;
	let mut pass = tokio::spawn({
		let engine = Arc::clone(&engine);
		async move { engine.sync_once(pair).await }
	});
	parked(&engine, pair).await;

	engine
		.pause_pair_with(
			pair,
			PauseOptions {
				mode: PauseMode::Suspend,
				cancel_after: None,
			},
		)
		.await
		.unwrap();
	let report = ended(&mut pass)
		.await
		.expect("the suspension never reached the pass waiting for the remote")
		.expect("a suspended wait is not a failure");
	drop(slot);
	assert_eq!(
		format!("{:?}", report),
		format!(
			"{:?}",
			SyncReport {
				paused: true,
				..SyncReport::default()
			}
		)
	);

	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// A watch being stopped, or the engine being closed, cuts a pass loose from its wait for the
/// cache to finish listing the remote: it fails at once as a wait that ran out does, and the
/// pair, which nobody paused, stays running.
#[tokio::test(start_paused = true)]
async fn cutting_a_pass_loose_ends_its_wait_for_the_remote() {
	let (_root, engine, pair, path) = engine_with_pair("cut_loose_during_wait").await;
	let engine = Arc::new(engine);
	let slot = engine.client.cache_slot.lock().await;
	let mut pass = tokio::spawn({
		let engine = Arc::clone(&engine);
		async move { engine.sync_once(pair).await }
	});
	parked(&engine, pair).await;

	engine.cut_loose_pass(pair).await;
	let failed = ended(&mut pass)
		.await
		.expect("cutting the pass loose never reached its wait for the remote")
		.expect_err("a wait given up on plans nothing");
	drop(slot);
	assert_eq!(failed.kind(), ErrorKind::StaleState, "{failed}");
	assert!(!engine.is_paused(pair).await);

	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// What a pass reported, with the pass ids it reported under, from the receiving end of the channel
/// its observer sends to.
fn reported(seen: &mut UnboundedReceiver<(u64, SyncEvent)>) -> Vec<(u64, SyncEvent)> {
	std::iter::from_fn(|| seen.try_recv().ok()).collect()
}

/// A pass cancelled while it reads has taken its pair's changelists, and with them an id, but sends
/// nothing: neither its id nor anything else. The next pass is given an id of its own, so whatever
/// waits for a terminal event of the cancelled one never mistakes the next one's for it.
#[tokio::test(start_paused = true)]
async fn a_read_cancelled_after_its_take_leaves_its_id_to_no_pass() {
	let dir = tempfile::tempdir().unwrap();
	let (engine, pair, _) = engine_with_a_converged_pair(dir.path()).await;
	let engine = Arc::new(engine);
	let (sent, mut seen) = unbounded_channel();
	let (mut pass, slot) = a_pass_reporting_to_parked_in_its_read(&engine, pair, {
		let sent = sent.clone();
		move |pass_id, event| sent.send((pass_id, event)).unwrap()
	})
	.await;

	engine
		.pause_pair_with(
			pair,
			PauseOptions {
				mode: PauseMode::Cancel,
				cancel_after: None,
			},
		)
		.await
		.unwrap();
	let report = ended(&mut pass)
		.await
		.expect("the cancel never reached the pass reading the two sides")
		.unwrap();
	drop(slot);
	assert!(report.paused, "{report:?}");
	let events = reported(&mut seen);
	assert!(
		events.is_empty(),
		"a pass cancelled in its read reports nothing: {events:?}"
	);

	engine.resume_pair(pair).await.unwrap();
	let report = engine
		.sync_once_with_ids(pair, &mut |pass_id, event| {
			sent.send((pass_id, event)).unwrap();
		})
		.await
		.unwrap();
	let events = reported(&mut seen);
	// Compared as they read: a report is not comparable.
	assert_eq!(
		format!("{:?}", events.last()),
		format!("{:?}", Some(&(2, SyncEvent::PassCompleted { report }))),
		"{events:?}"
	);
	assert!(
		events.iter().all(|(pass_id, _)| *pass_id == 2),
		"the cancelled pass's id went to an event: {events:?}"
	);
	assert_eq!(
		engine.pass_ids.mint(),
		3,
		"the cancelled pass took its lists under id 1, and the next one under 2"
	);
}

/// A pass whose read a suspension lets run on stays the pass it was: it reports under the id it took
/// its changelists with, up to its terminal event once the pair is resumed.
#[tokio::test(start_paused = true)]
async fn a_suspended_read_runs_on_under_its_own_id() {
	let dir = tempfile::tempdir().unwrap();
	let (engine, pair, _) = engine_with_a_converged_pair(dir.path()).await;
	let engine = Arc::new(engine);
	let (sent, mut seen) = unbounded_channel();
	let (pass, slot) =
		a_pass_reporting_to_parked_in_its_read(&engine, pair, move |pass_id, event| {
			sent.send((pass_id, event)).unwrap();
		})
		.await;

	engine
		.pause_pair_with(
			pair,
			PauseOptions {
				mode: PauseMode::Suspend,
				cancel_after: None,
			},
		)
		.await
		.unwrap();
	drop(slot);
	tokio::time::sleep(SETTLED).await;
	engine.resume_pair(pair).await.unwrap();
	let report = pass.await.unwrap().unwrap();

	let events = reported(&mut seen);
	assert!(
		matches!(
			events.first(),
			Some((
				1,
				SyncEvent::PassStarted {
					mode: SyncMode::TwoWay
				}
			))
		),
		"{events:?}"
	);
	// Compared as they read: a report is not comparable.
	assert_eq!(
		format!("{:?}", events.last()),
		format!("{:?}", Some(&(1, SyncEvent::PassCompleted { report }))),
		"{events:?}"
	);
	assert!(
		events.iter().all(|(pass_id, _)| *pass_id == 1),
		"{events:?}"
	);
}

/// A pass that waits for the cache to finish listing the remote reports the wait before it takes
/// its changelists, so the wait's `AwaitingRemote` stands alone under an id of its own, and the pass
/// it led to reports under the id its take minted.
#[tokio::test(start_paused = true)]
async fn an_awaiting_remote_before_the_take_stands_alone() {
	let dir = tempfile::tempdir().unwrap();
	let (engine, pair, cache) = engine_with_a_cached_pair(dir.path(), false).await;
	// Subscribed already, so the pass asks the cache for no subscription, which would list the
	// root on a server.
	let _subscribed = stand_in_subscription(&engine, pair, Uuid::from_u128(2)).await;
	let engine = Arc::new(engine);
	let (sent, mut seen) = unbounded_channel();
	let pass = tokio::spawn({
		let engine = Arc::clone(&engine);
		async move {
			engine
				.sync_once_with_ids(pair, &mut |pass_id, event| {
					sent.send((pass_id, event)).unwrap();
				})
				.await
		}
	});
	let first = seen.recv().await;
	assert!(
		matches!(first, Some((1, SyncEvent::AwaitingRemote))),
		"{first:?}"
	);

	CacheState::new_on_path(&cache, Uuid::from_u128(1))
		.add_converged_roots(&[Uuid::from_u128(2)])
		.unwrap();
	let report = pass.await.unwrap().unwrap();
	let events = reported(&mut seen);
	assert!(
		matches!(
			events.first(),
			Some((
				2,
				SyncEvent::PassStarted {
					mode: SyncMode::TwoWay
				}
			))
		),
		"{events:?}"
	);
	// Compared as they read: a report is not comparable.
	assert_eq!(
		format!("{:?}", events.last()),
		format!("{:?}", Some(&(2, SyncEvent::PassCompleted { report }))),
		"{events:?}"
	);
	assert!(
		events.iter().all(|(pass_id, _)| *pass_id == 2),
		"{events:?}"
	);
}

/// A pass that fails before it takes its changelists has no id of its own yet: its `PassFailed` is
/// given a fresh one, and so is the next such failure.
#[tokio::test]
async fn a_pass_failing_before_its_take_fails_under_a_fresh_id() {
	let (_root, engine, pair, path) = engine_with_pair("pass_failed_before_take").await;
	engine.remove_pair(pair).await.unwrap();

	for pass_id in [1, 2] {
		let mut events = Vec::new();
		let error = engine
			.sync_once_with_ids(pair, &mut |pass_id, event| events.push((pass_id, event)))
			.await
			.unwrap_err();
		let [
			(
				heard_id,
				SyncEvent::PassFailed {
					error: heard,
					cause,
				},
			),
		] = events.as_slice()
		else {
			panic!("{events:?}");
		};
		assert_eq!(*heard_id, pass_id);
		assert_eq!(*cause, SyncProblemCause::Unknown);
		assert_eq!(heard.kind(), ErrorKind::InvalidState);
		assert_eq!(heard.to_string(), error.to_string());
	}

	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// One pass of `pair`, run to its end with its events sent to `sent`, that has to be one reading
/// the remote as currently as a caller's request wants: over [`stand_in_subscription`]'s cache,
/// whose socket is down, it asks the cache to catch up with [`CatchUp::Now`] before it reads, and
/// nothing else in these tests asks for that.
async fn a_requested_pass(
	engine: &Arc<SyncEngine>,
	pair: PairId,
	catch_ups: &mut UnboundedReceiver<crate::cache::CatchUpRequest>,
	sent: tokio::sync::mpsc::UnboundedSender<(u64, SyncEvent)>,
) -> SyncReport {
	let pass = tokio::spawn({
		let engine = Arc::clone(engine);
		async move {
			engine
				.sync_once_with_ids(pair, &mut |pass_id, event| {
					sent.send((pass_id, event)).unwrap();
				})
				.await
		}
	});
	let request = catch_ups
		.recv()
		.await
		.expect("the pass never asked the cache to catch up");
	assert_eq!(request.wants, CatchUp::Now);
	request.ack.send(Ok(())).unwrap();
	pass.await.unwrap().unwrap()
}

/// A request landing while a pass reads came after that pass took its changelists, so that pass
/// cannot serve it: it ends under an id below the request's bound, and the next pass, which takes
/// the request with the lists, ends under the bound and reads for it.
#[tokio::test(start_paused = true)]
async fn a_request_while_a_pass_reads_is_served_by_the_next_pass() {
	let dir = tempfile::tempdir().unwrap();
	let (engine, pair, _) = engine_with_a_converged_pair(dir.path()).await;
	let (_reach, mut catch_ups, _registered) =
		stand_in_subscription(&engine, pair, Uuid::from_u128(2)).await;
	let engine = Arc::new(engine);
	let (sent, mut seen) = unbounded_channel();
	let (pass, slot) = a_pass_reporting_to_parked_in_its_read(&engine, pair, {
		let sent = sent.clone();
		move |pass_id, event| sent.send((pass_id, event)).unwrap()
	})
	.await;

	assert_eq!(
		engine.request_pass(pair).await.unwrap(),
		2,
		"the pass reading took its lists under id 1"
	);
	drop(slot);
	let report = pass.await.unwrap().unwrap();
	assert_eq!(
		format!("{:?}", reported(&mut seen).last()),
		format!("{:?}", Some(&(1, SyncEvent::PassCompleted { report }))),
		"the pass that was reading ends under its own id, below the request's"
	);
	assert!(
		catch_ups.try_recv().is_err(),
		"the pass that was reading never saw the request"
	);

	let report = a_requested_pass(&engine, pair, &mut catch_ups, sent).await;
	let events = reported(&mut seen);
	assert_eq!(
		format!("{:?}", events.last()),
		format!("{:?}", Some(&(2, SyncEvent::PassCompleted { report }))),
		"{events:?}"
	);
}

/// A pass waiting for the cache to finish listing the remote has not taken its changelists yet,
/// so a request landing in the wait is taken by that pass: its `AwaitingRemote` went out under an
/// id below the bound, and the pass itself runs under the bound, as current as the request asks.
#[tokio::test(start_paused = true)]
async fn a_request_while_a_pass_awaits_the_remote_view_is_served_by_that_pass() {
	let dir = tempfile::tempdir().unwrap();
	let (engine, pair, cache) = engine_with_a_cached_pair(dir.path(), false).await;
	let (_reach, mut catch_ups, _registered) =
		stand_in_subscription(&engine, pair, Uuid::from_u128(2)).await;
	let engine = Arc::new(engine);
	let (sent, mut seen) = unbounded_channel();
	let pass = tokio::spawn({
		let engine = Arc::clone(&engine);
		async move {
			engine
				.sync_once_with_ids(pair, &mut |pass_id, event| {
					sent.send((pass_id, event)).unwrap();
				})
				.await
		}
	});
	let first = seen.recv().await;
	assert!(
		matches!(first, Some((1, SyncEvent::AwaitingRemote))),
		"{first:?}"
	);

	assert_eq!(engine.request_pass(pair).await.unwrap(), 2);
	CacheState::new_on_path(&cache, Uuid::from_u128(1))
		.add_converged_roots(&[Uuid::from_u128(2)])
		.unwrap();
	// The cache's socket is down, so the requested pass has the cache catch up with the server
	// first, as currently as a request wants.
	let request = catch_ups
		.recv()
		.await
		.expect("the requested pass asks the cache to catch up");
	assert_eq!(request.wants, CatchUp::Now);
	request.ack.send(Ok(())).unwrap();
	let report = pass.await.unwrap().unwrap();
	assert_eq!(
		report.full_pass,
		Some(FullPassReason::RemoteEventsDegraded),
		"a pass that had the cache catch up says so"
	);
	let events = reported(&mut seen);
	assert_eq!(
		format!("{:?}", events.last()),
		format!("{:?}", Some(&(2, SyncEvent::PassCompleted { report }))),
		"{events:?}"
	);
	assert!(
		events.iter().all(|(pass_id, _)| *pass_id == 2),
		"{events:?}"
	);
}

/// A pass that fails before it takes its changelists fails under an id minted at the failure, so
/// it ends a wait for a request made before it: a host waiting for the bound hears the failure at
/// once rather than after the backoff. The request itself is still recorded, and the next pass to
/// take the lists reads whole for it.
#[tokio::test(start_paused = true)]
async fn a_pass_failing_before_its_take_after_a_request_ends_at_or_above_it() {
	let dir = tempfile::tempdir().unwrap();
	let (engine, pair, _) = engine_with_a_cached_pair(dir.path(), false).await;
	let _subscribed = stand_in_subscription(&engine, pair, Uuid::from_u128(2)).await;
	let changes = engine.pair_changes(pair).await;
	assert_eq!(engine.request_pass(pair).await.unwrap(), 1);

	let mut events = Vec::new();
	// The cache never finishes listing the root, so the wait for it runs out.
	let failed = engine
		.sync_once_with_ids(pair, &mut |pass_id, event| events.push((pass_id, event)))
		.await
		.unwrap_err();
	assert_eq!(failed.kind(), ErrorKind::StaleState, "{failed}");
	assert_eq!(events.len(), 2, "{events:?}");
	assert!(
		matches!(events[0], (1, SyncEvent::AwaitingRemote)),
		"{events:?}"
	);
	assert!(
		matches!(
			&events[1],
			(
				2,
				SyncEvent::PassFailed { error, .. }
			) if error.kind() == ErrorKind::StaleState
		),
		"{events:?}"
	);

	assert_eq!(
		changes.take().wants_current_remote(),
		Some(CatchUp::Now),
		"the request waits for the next pass to take the lists"
	);
}

/// A pair that has no changelists yet has had no pass in this process: the request records
/// nothing, its bound is the next id the engine mints, and the pair's first pass, which reads
/// everything anyway, ends under it.
#[tokio::test(start_paused = true)]
async fn a_request_on_a_pair_without_changelists_is_served_by_its_first_pass() {
	let dir = tempfile::tempdir().unwrap();
	let (engine, pair, _) = engine_with_a_converged_pair(dir.path()).await;
	assert!(engine.existing_pair_changes(pair).await.is_none());

	assert_eq!(engine.request_pass(pair).await.unwrap(), 1);
	assert!(
		engine.existing_pair_changes(pair).await.is_none(),
		"a request creates no changelists"
	);
	let mut events = Vec::new();
	let report = engine
		.sync_once_with_ids(pair, &mut |pass_id, event| events.push((pass_id, event)))
		.await
		.unwrap();
	assert_eq!(
		format!("{:?}", events.last()),
		format!("{:?}", Some(&(1, SyncEvent::PassCompleted { report }))),
		"{events:?}"
	);
}

/// A request made while a pass reads, after which that pass is cancelled: the cancelled pass sends
/// nothing, and the pass after the resume serves the request under the bound.
#[tokio::test(start_paused = true)]
async fn a_request_cancelled_while_reading_is_served_after_the_resume() {
	let dir = tempfile::tempdir().unwrap();
	let (engine, pair, _) = engine_with_a_converged_pair(dir.path()).await;
	let (_reach, mut catch_ups, _registered) =
		stand_in_subscription(&engine, pair, Uuid::from_u128(2)).await;
	let engine = Arc::new(engine);
	let (sent, mut seen) = unbounded_channel();
	let (mut pass, slot) = a_pass_reporting_to_parked_in_its_read(&engine, pair, {
		let sent = sent.clone();
		move |pass_id, event| sent.send((pass_id, event)).unwrap()
	})
	.await;

	assert_eq!(engine.request_pass(pair).await.unwrap(), 2);
	engine
		.pause_pair_with(
			pair,
			PauseOptions {
				mode: PauseMode::Cancel,
				cancel_after: None,
			},
		)
		.await
		.unwrap();
	let report = ended(&mut pass)
		.await
		.expect("the cancel never reached the pass reading the two sides")
		.unwrap();
	drop(slot);
	assert!(report.paused, "{report:?}");
	let events = reported(&mut seen);
	assert!(events.is_empty(), "{events:?}");

	engine.resume_pair(pair).await.unwrap();
	let report = a_requested_pass(&engine, pair, &mut catch_ups, sent).await;
	let events = reported(&mut seen);
	assert_eq!(
		format!("{:?}", events.last()),
		format!("{:?}", Some(&(2, SyncEvent::PassCompleted { report }))),
		"{events:?}"
	);
}

/// A pass waiting for the remote view that is cut loose fails before its take, under an id at or
/// above a request made during the wait, so a host waiting for that request hears the cut end it.
/// This is the engine's half of a stop: `cut_loose_pass`, which a stopped watch's loop and an
/// engine close call. The pass here is a one-shot one; no watch runs.
#[tokio::test(start_paused = true)]
async fn a_pass_cut_loose_in_its_remote_wait_fails_at_or_above_the_request() {
	let dir = tempfile::tempdir().unwrap();
	let (engine, pair, _) = engine_with_a_cached_pair(dir.path(), false).await;
	let _subscribed = stand_in_subscription(&engine, pair, Uuid::from_u128(2)).await;
	let engine = Arc::new(engine);
	let (sent, mut seen) = unbounded_channel();
	let mut pass = tokio::spawn({
		let engine = Arc::clone(&engine);
		async move {
			engine
				.sync_once_with_ids(pair, &mut |pass_id, event| {
					sent.send((pass_id, event)).unwrap();
				})
				.await
		}
	});
	let first = seen.recv().await;
	assert!(
		matches!(first, Some((1, SyncEvent::AwaitingRemote))),
		"{first:?}"
	);
	assert_eq!(engine.request_pass(pair).await.unwrap(), 2);

	engine.cut_loose_pass(pair).await;
	let failed = ended(&mut pass)
		.await
		.expect("cutting the pass loose never reached its wait for the remote")
		.expect_err("a wait given up on plans nothing");
	assert_eq!(failed.kind(), ErrorKind::StaleState, "{failed}");
	let events = reported(&mut seen);
	assert!(
		matches!(
			events.as_slice(),
			[(2, SyncEvent::PassFailed { error, .. })] if error.kind() == ErrorKind::StaleState
		),
		"{events:?}"
	);
}

/// A resolution landing while a pass reads the pair waits for that pass: the pass records its
/// conflict rows from what it read, so a resolution written in between would be put back to
/// `Conflicted` with nobody told — and, for `KeepBoth`, with the local copy already renamed.
#[tokio::test(start_paused = true)]
async fn a_resolution_waits_for_the_pass_reading_the_pair() {
	let dir = tempfile::tempdir().unwrap();
	let (engine, pair, cache) = engine_with_a_converged_pair(dir.path()).await;
	let engine = Arc::new(engine);
	locked(&engine.pair_store(pair).await.unwrap())
		.upsert_entry(pair, &converged_conflict(Uuid::new_v4()))
		.unwrap();
	let (pass, slot) = a_pass_parked_in_its_read(&engine, pair).await;

	let mut resolving = tokio::spawn({
		let engine = Arc::clone(&engine);
		async move {
			engine
				.resolve_conflict(pair, "a.txt", ConflictResolution::KeepLocal)
				.await
		}
	});
	assert!(
		ended(&mut resolving).await.is_none(),
		"the resolution landed while a pass was still reading the pair it would re-record"
	);
	assert!(
		locked(&engine.pair_store(pair).await.unwrap())
			.entry(pair, "a.txt")
			.unwrap()
			.is_some_and(|row| row.state == BaselineState::Conflicted),
		"the resolution wrote its row under the pass"
	);

	// With its cache gone, the pass fails in its read once it gets the slot, and lets the
	// resolution through.
	std::fs::remove_file(&cache).unwrap();
	drop(slot);
	assert!(pass.await.unwrap().is_err());
	assert_eq!(
		resolving.await.unwrap().unwrap(),
		ConflictResolved::default(),
		"keeping the local side moves no copy into the bin"
	);
	assert_eq!(
		locked(&engine.pair_store(pair).await.unwrap())
			.entry(pair, "a.txt")
			.unwrap()
			.map(|row| row.state),
		Some(BaselineState::Synced)
	);
}

/// A paused pair holds its conflicts like any other, and the caller must be able to settle them
/// before resuming: the pause does not make the resolution wait.
#[tokio::test]
async fn a_paused_pair_is_still_resolvable() {
	let (root, engine, pair, path) = engine_with_pair("resolve_paused").await;
	// The local side the conflict row records, so the resolution finds it unchanged.
	std::fs::write(root.path().join("a.txt"), b"local").unwrap();
	engine
		.pause_pair_with(
			pair,
			PauseOptions {
				mode: PauseMode::Suspend,
				cancel_after: None,
			},
		)
		.await
		.unwrap();
	locked(&engine.pair_store(pair).await.unwrap())
		.upsert_entry(pair, &converged_conflict(Uuid::new_v4()))
		.unwrap();
	assert_eq!(
		engine
			.resolve_conflict(pair, "a.txt", ConflictResolution::KeepLocal)
			.await
			.expect("a paused pair must stay resolvable"),
		ConflictResolved::default()
	);

	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// And the last control verb: a resolution landing while a removal waits for its pass is refused
/// with the words the others use, rather than writing a row the removal is about to take away.
#[tokio::test(start_paused = true)]
async fn resolving_a_conflict_while_a_removal_waits_is_refused() {
	let (_root, engine, pair, path) = engine_with_pair("resolve_during_removal").await;
	let engine = Arc::new(engine);
	let (done, _) = a_removal_raced_by(&engine, pair, || async {
		let refused = engine
			.resolve_conflict(pair, "a.txt", ConflictResolution::KeepBoth)
			.await
			.expect_err("a resolution during a removal must not report success");
		assert!(
			refused.to_string().contains("is being removed"),
			"the refusal must say why: {refused}"
		);
	})
	.await;
	assert_eq!(done, Vec::<&str>::new());

	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// Keeping the remote side of an ordinary conflict moves the losing local edit to the bin, and
/// the call NAMES where it put it: that edit was never uploaded, so the download that follows
/// would otherwise destroy the only copy, and a caller offering it back cannot be left to
/// guess among the bin's ` (N)` siblings. A local copy that already holds the remote's content
/// has nothing to lose, stays put, and there is no path to name.
#[tokio::test]
async fn keeping_remote_quarantines_a_local_edit_the_remote_never_had() {
	let path = std::env::temp_dir().join(format!("filen_sync_keep_remote_{}.db", Uuid::new_v4()));
	let root = std::env::temp_dir().join(format!("filen_sync_keep_remote_{}", Uuid::new_v4()));
	std::fs::create_dir_all(&root).unwrap();
	let engine = SyncEngine::open(Arc::new(offline_client()), path.clone())
		.await
		.unwrap();
	let (pair, _) = locked(&engine.control)
		.create_pair(root.to_str().unwrap(), Uuid::new_v4(), SyncMode::TwoWay)
		.unwrap();

	// Diverged: the local copy's content is not the remote head's.
	std::fs::write(root.join("a.txt"), b"LOCAL").unwrap();
	let diverged = BaselineEntry {
		remote_hash: Some(hash(4)),
		..converged_conflict(Uuid::new_v4())
	};
	locked(&engine.pair_store(pair).await.unwrap())
		.upsert_entry(pair, &diverged)
		.unwrap();
	// The resolution takes its day from the clock: either side of the call brackets it, so the
	// assertion holds across a midnight.
	let before = Utc::now().date_naive();
	let quarantined = engine
		.resolve_conflict(pair, "a.txt", ConflictResolution::KeepRemote)
		.await
		.unwrap()
		.quarantined
		.expect("the resolution has to say where it put the copy it moved aside");
	let after = Utc::now().date_naive();
	let in_bucket = |day| bucket(&root, day).join("a.txt");
	assert!(
		quarantined == in_bucket(before) || quarantined == in_bucket(after),
		"the path it named is not the day's bucket of the bin: {quarantined:?}"
	);
	assert_eq!(
		std::fs::read(&quarantined).unwrap(),
		b"LOCAL",
		"the losing local edit must be recoverable from the bin"
	);
	assert!(!root.join("a.txt").exists());
	assert_eq!(
		locked(&engine.pair_store(pair).await.unwrap())
			.entry(pair, "a.txt")
			.unwrap(),
		None,
		"with the local side moved away, the remote copy must read as a fresh create"
	);

	// Converged: nothing to lose, nothing moved.
	std::fs::write(root.join("b.txt"), b"SAME").unwrap();
	let converged = BaselineEntry {
		rel_path: "b.txt".to_string(),
		..converged_conflict(Uuid::new_v4())
	};
	locked(&engine.pair_store(pair).await.unwrap())
		.upsert_entry(pair, &converged)
		.unwrap();
	assert_eq!(
		engine
			.resolve_conflict(pair, "b.txt", ConflictResolution::KeepRemote)
			.await
			.unwrap(),
		ConflictResolved::default(),
		"nothing was moved aside, so there is no path to name"
	);
	assert!(root.join("b.txt").exists());
	for bucket in std::fs::read_dir(root.join(scan::QUARANTINE_DIR)).unwrap() {
		assert!(!bucket.unwrap().path().join("b.txt").exists());
	}

	drop(engine);
	std::fs::remove_file(&path).ok();
	std::fs::remove_dir_all(&root).ok();
}

/// Keeping both sides of an ordinary conflict renames the local copy aside and NAMES the path it
/// kept it at, so a caller can tell the user where their copy went without searching the
/// directory for the `.old` name; a second keep-both at the same path names the next free name.
/// With the local copy already gone there is nothing to keep, and no path to name.
#[tokio::test]
async fn keeping_both_names_the_path_it_kept_the_local_copy_at() {
	let path = std::env::temp_dir().join(format!("filen_sync_keep_both_{}.db", Uuid::new_v4()));
	let root = tempfile::tempdir().unwrap();
	let engine = SyncEngine::open(Arc::new(offline_client()), path.clone())
		.await
		.unwrap();
	let (pair, _) = locked(&engine.control)
		.create_pair(
			root.path().to_str().unwrap(),
			Uuid::new_v4(),
			SyncMode::TwoWay,
		)
		.unwrap();
	let store = engine.pair_store(pair).await.unwrap();
	let diverged = |rel_path: &str| BaselineEntry {
		rel_path: rel_path.to_string(),
		remote_hash: Some(hash(4)),
		..converged_conflict(Uuid::new_v4())
	};

	std::fs::create_dir(root.path().join("d")).unwrap();
	std::fs::write(root.path().join("d/a.txt"), b"LOCAL").unwrap();
	std::fs::write(root.path().join("d/a.old.txt"), b"TAKEN").unwrap();
	locked(&store)
		.upsert_entry(pair, &diverged("d/a.txt"))
		.unwrap();
	assert_eq!(
		engine
			.resolve_conflict(pair, "d/a.txt", ConflictResolution::KeepBoth)
			.await
			.unwrap(),
		ConflictResolved {
			quarantined: None,
			kept_as: Some("d/a.old.1.txt".to_string()),
		},
		"the copy is named by its relative path, past a name already taken"
	);
	assert_eq!(
		std::fs::read(root.path().join("d/a.old.1.txt")).unwrap(),
		b"LOCAL"
	);
	assert!(!root.path().join("d/a.txt").exists());

	// The local copy went before the resolution: nothing to keep, nothing named.
	locked(&store)
		.upsert_entry(pair, &diverged("gone.txt"))
		.unwrap();
	assert_eq!(
		engine
			.resolve_conflict(pair, "gone.txt", ConflictResolution::KeepBoth)
			.await
			.unwrap(),
		ConflictResolved::default()
	);

	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// A pass prunes its pair's bin at most once a UTC day: the first pass of a day deletes the
/// expired buckets, a second one that day does not look again, and the next day's does.
#[tokio::test]
async fn a_pairs_bin_is_pruned_once_a_day() {
	let (_root, engine, pair, path) = engine_with_pair("bin_prune_daily").await;
	let root = tempfile::tempdir().unwrap();
	dated_bin(root.path());
	let old = bucket(root.path(), NaiveDate::from_ymd_opt(2026, 9, 1).unwrap());
	std::fs::create_dir_all(&old).unwrap();
	let gate = PassGate::default();

	assert_eq!(
		engine
			.prune_bin_daily(pair, root.path(), day(), &gate)
			.await,
		Some(PruneSummary {
			removed: 1,
			adopted: 0,
			errors: 0,
			stopped: false,
		})
	);
	assert!(!old.exists());

	std::fs::create_dir_all(&old).unwrap();
	assert_eq!(
		engine
			.prune_bin_daily(pair, root.path(), day(), &gate)
			.await,
		None,
		"the second pass of the day pruned again"
	);
	assert!(old.exists());

	let next_day = day().succ_opt().unwrap();
	assert_eq!(
		engine
			.prune_bin_daily(pair, root.path(), next_day, &gate)
			.await
			.map(|pruned| pruned.removed),
		Some(1)
	);
	assert!(!old.exists());

	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// A prune a pause stopped does not count as the day's: the pair's next pass prunes again.
#[tokio::test]
async fn a_bin_prune_stopped_by_a_pause_runs_again_on_the_next_pass() {
	let (_root, engine, pair, path) = engine_with_pair("bin_prune_paused").await;
	let root = tempfile::tempdir().unwrap();
	dated_bin(root.path());
	let old = bucket(root.path(), NaiveDate::from_ymd_opt(2026, 9, 1).unwrap());
	std::fs::create_dir_all(&old).unwrap();
	let paused = PassGate::new(tokio::sync::watch::Sender::new(PassControl::Cancelled));

	assert_eq!(
		engine
			.prune_bin_daily(pair, root.path(), day(), &paused)
			.await
			.map(|pruned| pruned.stopped),
		Some(true)
	);
	assert!(old.exists(), "a stopped prune deleted a bucket");

	assert_eq!(
		engine
			.prune_bin_daily(pair, root.path(), day(), &PassGate::default())
			.await
			.map(|pruned| pruned.removed),
		Some(1)
	);
	assert!(!old.exists());

	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// A pair with no baseline row (its first pass) has filen-sync's trash moved into its bin, under
/// the day of the pass.
#[tokio::test]
async fn filen_syncs_trash_is_binned_while_the_pair_has_no_row() {
	let path = std::env::temp_dir().join(format!("filen_sync_legacy_trash_{}.db", Uuid::new_v4()));
	let engine = SyncEngine::open(Arc::new(offline_client()), path.clone())
		.await
		.unwrap();
	let root = tempfile::tempdir().unwrap();
	let (pair, _) = locked(&engine.control)
		.create_pair(
			root.path().to_str().unwrap(),
			Uuid::new_v4(),
			SyncMode::TwoWay,
		)
		.unwrap();
	let trash = root.path().join(scan::LEGACY_TRASH_DIR);
	std::fs::create_dir(&trash).unwrap();
	std::fs::write(trash.join("old.txt"), b"old").unwrap();

	let before = Utc::now().date_naive();
	engine.migrate_legacy_trash(pair, PassGate::default()).await;
	let after = Utc::now().date_naive();

	assert!(!trash.exists());
	let binned = [before, after]
		.into_iter()
		.map(|day| {
			bucket(root.path(), day)
				.join(scan::LEGACY_TRASH_DIR)
				.join("old.txt")
		})
		.find(|binned| binned.exists())
		.expect("the trash was binned under the day of the pass");
	assert_eq!(std::fs::read(binned).unwrap(), b"old");

	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// A suspension does not stop the migration: the read after it runs on through one and can write
/// rows, after which no pass would look again. Only a cancel stops it.
#[tokio::test]
async fn filen_syncs_trash_is_binned_through_a_suspension_but_not_after_a_cancel() {
	let path = std::env::temp_dir().join(format!("filen_sync_legacy_trash_{}.db", Uuid::new_v4()));
	let engine = SyncEngine::open(Arc::new(offline_client()), path.clone())
		.await
		.unwrap();
	let root = tempfile::tempdir().unwrap();
	let (pair, _) = locked(&engine.control)
		.create_pair(
			root.path().to_str().unwrap(),
			Uuid::new_v4(),
			SyncMode::TwoWay,
		)
		.unwrap();
	let trash = root.path().join(scan::LEGACY_TRASH_DIR);
	std::fs::create_dir(&trash).unwrap();

	let (control, _rx) = tokio::sync::watch::channel(PassControl::Cancelled);
	engine
		.migrate_legacy_trash(pair, PassGate::new(control.clone()))
		.await;
	assert!(trash.exists(), "a cancelled pass moved filen-sync's trash");

	control.send_replace(PassControl::Suspended { escalate_at: None });
	engine
		.migrate_legacy_trash(pair, PassGate::new(control))
		.await;
	assert!(
		!trash.exists(),
		"a suspended pass left filen-sync's trash behind"
	);
	assert!(root.path().join(scan::QUARANTINE_DIR).exists());

	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// The walk runs once per pair and engine: a first pass refused or cancelled after it does not walk
/// the tree again, so a folder that appears after the walk stays where it is (and still never
/// synced).
#[tokio::test]
async fn filen_syncs_trash_is_looked_for_once_per_engine() {
	let path = std::env::temp_dir().join(format!("filen_sync_legacy_trash_{}.db", Uuid::new_v4()));
	let engine = SyncEngine::open(Arc::new(offline_client()), path.clone())
		.await
		.unwrap();
	let root = tempfile::tempdir().unwrap();
	let (pair, _) = locked(&engine.control)
		.create_pair(
			root.path().to_str().unwrap(),
			Uuid::new_v4(),
			SyncMode::TwoWay,
		)
		.unwrap();

	engine.migrate_legacy_trash(pair, PassGate::default()).await;
	let trash = root.path().join(scan::LEGACY_TRASH_DIR);
	std::fs::create_dir(&trash).unwrap();
	std::fs::write(trash.join("late.txt"), b"late").unwrap();
	engine.migrate_legacy_trash(pair, PassGate::default()).await;

	assert_eq!(std::fs::read(trash.join("late.txt")).unwrap(), b"late");
	assert!(!root.path().join(scan::QUARANTINE_DIR).exists());

	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// A trash folder the first pass could not move is moved again on a later pass, once the pair has
/// synced as well, and lands there once the cause is gone.
#[tokio::test]
async fn a_failed_move_of_filen_syncs_trash_is_retried_on_later_passes() {
	let path = std::env::temp_dir().join(format!("filen_sync_legacy_trash_{}.db", Uuid::new_v4()));
	let engine = SyncEngine::open(Arc::new(offline_client()), path.clone())
		.await
		.unwrap();
	let root = tempfile::tempdir().unwrap();
	let (pair, _) = locked(&engine.control)
		.create_pair(
			root.path().to_str().unwrap(),
			Uuid::new_v4(),
			SyncMode::TwoWay,
		)
		.unwrap();
	let trash = root.path().join(scan::LEGACY_TRASH_DIR);
	std::fs::create_dir(&trash).unwrap();
	std::fs::write(trash.join("old.txt"), b"old").unwrap();
	// A file where the bin goes: no bucket can be made under it.
	let in_the_way = root.path().join(scan::QUARANTINE_DIR);
	std::fs::write(&in_the_way, b"in the way").unwrap();

	engine.migrate_legacy_trash(pair, PassGate::default()).await;
	assert!(trash.exists());

	// The first pass went on to sync something.
	locked(&engine.control)
		.upsert_entry(
			pair,
			&file_row("b.txt", Uuid::from_u128(5), Blake3Hash::from([1; 32])),
		)
		.unwrap();
	engine.migrate_legacy_trash(pair, PassGate::default()).await;
	assert!(trash.exists(), "the cause is still there");

	std::fs::remove_file(&in_the_way).unwrap();
	let before = Utc::now().date_naive();
	engine.migrate_legacy_trash(pair, PassGate::default()).await;
	let after = Utc::now().date_naive();

	assert!(!trash.exists(), "the failed move was not retried");
	let binned = [before, after]
		.into_iter()
		.map(|day| {
			bucket(root.path(), day)
				.join(scan::LEGACY_TRASH_DIR)
				.join("old.txt")
		})
		.find(|binned| binned.exists())
		.expect("the trash was binned under the day of the retry");
	assert_eq!(std::fs::read(binned).unwrap(), b"old");
	assert_eq!(
		engine.legacy_trash_looked.lock().await.get(&pair),
		Some(&Vec::new()),
		"nothing is owed once the move landed"
	);

	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// Once the pair has a baseline row it has synced, and filen-sync's trash is not looked for: a
/// folder of that name is left where it is (and still never synced).
#[tokio::test]
async fn filen_syncs_trash_is_left_alone_once_the_pair_has_a_row() {
	let path = std::env::temp_dir().join(format!("filen_sync_legacy_trash_{}.db", Uuid::new_v4()));
	let engine = SyncEngine::open(Arc::new(offline_client()), path.clone())
		.await
		.unwrap();
	let root = tempfile::tempdir().unwrap();
	let (pair, _) = locked(&engine.control)
		.create_pair(
			root.path().to_str().unwrap(),
			Uuid::new_v4(),
			SyncMode::TwoWay,
		)
		.unwrap();
	locked(&engine.control)
		.upsert_entry(
			pair,
			&file_row("b.txt", Uuid::from_u128(5), Blake3Hash::from([1; 32])),
		)
		.unwrap();
	let trash = root.path().join(scan::LEGACY_TRASH_DIR);
	std::fs::create_dir(&trash).unwrap();
	std::fs::write(trash.join("new.txt"), b"new").unwrap();

	engine.migrate_legacy_trash(pair, PassGate::default()).await;

	assert_eq!(std::fs::read(trash.join("new.txt")).unwrap(), b"new");
	assert!(!root.path().join(scan::QUARANTINE_DIR).exists());

	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// A dry run stays a pure read: it takes NO pass gate, so it neither leaves control state behind
/// for a pair nobody paused nor makes a removal wait for a call that writes nothing.
#[tokio::test]
async fn a_dry_run_takes_no_pass_gate() {
	let (_root, engine, pair, path) = engine_with_pair("plan_no_gate").await;
	// Offline, so the remote enumeration inside fails; the gate would have been taken before
	// that, which is what this is about.
	let _ = engine.plan_pair(pair).await;
	assert!(
		!engine.paused.lock().await.contains_key(&pair),
		"a dry run took a pass gate"
	);

	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// An engine whose one pair's read gets as far as the baseline — the cache it reads the remote
/// from holds nothing under the pair's root, so no server is asked — and fails there: the index
/// the read asks first, whether a push of ours awaits confirmation, is gone. A baseline read
/// that fails panics on purpose, rather than read as an absent row.
async fn engine_whose_baseline_read_fails() -> (SyncEngine, PairId, tempfile::TempDir) {
	let dir = tempfile::tempdir().unwrap();
	let cache = dir.path().join("cache.db");
	CacheState::new_on_path(&cache, Uuid::from_u128(1))
		.add_converged_roots(&[Uuid::from_u128(2)])
		.unwrap();
	let client = Arc::new(offline_client());
	client.configure_cache(cache, |_| {}).await.unwrap();
	let db = dir.path().join("sync.db");
	let engine = SyncEngine::open(client, db.clone()).await.unwrap();
	let local = dir.path().join("local");
	std::fs::create_dir(&local).unwrap();
	let (pair, _) = locked(&engine.control)
		.create_pair(
			local.to_str().unwrap(),
			Uuid::from_u128(2),
			SyncMode::TwoWay,
		)
		.unwrap();
	// Once the pair's store is open, which creates the index.
	engine.pair_store(pair).await.unwrap();
	open_sqlite(&db)
		.unwrap()
		.execute_batch("DROP INDEX baseline_unconfirmed")
		.unwrap();
	(engine, pair, dir)
}

/// A dry run whose read fails comes back as the call's error, as a pass's does, instead of
/// unwinding into the caller.
#[tokio::test]
async fn a_dry_run_whose_read_fails_returns_the_failure() {
	let (engine, pair, _dir) = engine_whose_baseline_read_fails().await;
	let failed = engine
		.plan_pair(pair)
		.await
		.expect_err("the dry run read no baseline to plan from");
	assert!(
		failed
			.to_string()
			.contains("the dry run panicked: reading pair"),
		"{failed}"
	);
	drop(engine);
}

/// So does the read an adoption makes before it switches the mode, and the mode is left as it
/// was.
#[tokio::test]
async fn an_adoption_whose_read_fails_returns_the_failure_and_keeps_the_mode() {
	let (engine, pair, _dir) = engine_whose_baseline_read_fails().await;
	let failed = engine
		.reconfigure_pair(pair, SyncMode::LocalToRemote, Backlog::AdoptDestination)
		.await
		.expect_err("the adoption read no baseline to adopt into");
	assert!(
		failed
			.to_string()
			.contains("the adoption read panicked: reading pair"),
		"{failed}"
	);
	assert_eq!(
		locked(&engine.control).pair(pair).unwrap().unwrap().mode,
		SyncMode::TwoWay
	);
	drop(engine);
}

/// A control verb refuses the state it cannot act on rather than returning `Ok` for nothing:
/// cancelling the transfers of a pair nobody paused has no parked pass to unwind, and an `Ok`
/// there reads as "the transfers are being given up" while they run happily on.
#[tokio::test]
async fn cancelling_the_actions_of_a_pair_that_is_not_paused_is_refused() {
	let (_root, engine, pair, path) = engine_with_pair("cancel_not_paused").await;

	let running = engine
		.cancel_paused_actions(pair)
		.await
		.expect_err("a pair nobody paused has no actions to cancel");
	assert!(
		running.to_string().contains("is not paused"),
		"the refusal must say what state the pair is in: {running}"
	);
	let unknown = engine
		.cancel_paused_actions(pair + 9_999)
		.await
		.expect_err("an unknown pair must not be cancellable");
	assert!(
		unknown.to_string().contains("unknown sync pair"),
		"an unknown id must still read as unknown, not as unpaused: {unknown}"
	);

	// Paused, it is exactly what the verb is for — and it leaves the pair paused, so a repeat is
	// idempotent rather than a second refusal.
	engine.pause_pair(pair).await.unwrap();
	engine.cancel_paused_actions(pair).await.unwrap();
	assert!(
		engine.is_paused(pair).await,
		"cancelling the paused actions un-paused the pair"
	);
	engine.cancel_paused_actions(pair).await.unwrap();

	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// A pass that was still SCANNING when its pair was removed holds no control channel, so the
/// removal neither reaches it nor waits for it. Asking for its gate afterwards is where it has
/// to learn the pair is gone — otherwise it is handed a fresh RUNNING gate and applies its whole
/// plan (uploads, remote trashes, local deletions) against rows the removal has taken away.
#[tokio::test]
async fn a_pass_that_asks_for_its_gate_after_the_removal_is_refused() {
	let (_root, engine, pair, path) = engine_with_pair("gate_after_removal").await;
	engine.remove_pair(pair).await.unwrap();

	assert!(
		engine.pass_gate(pair).await.is_err(),
		"the pass got a gate for a pair that no longer exists"
	);
	assert!(
		!engine.paused.lock().await.contains_key(&pair),
		"asking for the gate left a control entry behind for a pair that is gone"
	);

	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// The everyday complaint: a second edit within a few seconds of the first. The cache has not
/// listed our upload yet, but the engine knows exactly what it wrote there — so the pass must
/// push the new content rather than leave the path alone until the cache agrees.
#[test]
fn a_local_edit_at_a_path_whose_create_is_pending_is_pushed() {
	let observations = Observations::default();
	let pending = PendingWrites::default();
	let uuid = Uuid::new_v4();
	pending.record(&observations, PAIR, uuid, created("a.txt", None));

	let baseline = written_row(uuid, hash(1));
	// The cache is behind: its snapshot has nothing at all under the root yet.
	let mut remote = Side::default();
	let holds = pending.settle(PAIR, &observations.snapshot(), &remote.whole());
	pending.fold_into(PAIR, &tree(&baseline), &mut remote, &mut BTreeSet::new());

	let actions = plan::reconcile(
		SyncMode::LocalToRemote,
		&tree(&baseline),
		&local_map(hash(2)),
		&remote.whole(),
		&holds,
		plan::PassPaths::Whole,
	)
	.actions;
	assert_eq!(
		actions.iter().map(describe).collect::<Vec<_>>(),
		vec!["upload file \"a.txt\"".to_string()],
		"the edit is pushed against what we wrote, not deferred until the cache catches up"
	);
}

/// The everyday case the snapshot alone cannot settle: the file we uploaded is gone again —
/// trashed by the user, or superseded by another client's re-upload — so its uuid will NEVER
/// appear in a snapshot. Waiting for it to appear froze the path for the whole grace window
/// and every pass in between reported an all-zero no-op. The cache announcing the uuid is the
/// evidence that it has caught up.
#[test]
fn a_write_the_cache_has_announced_retires_even_though_the_item_is_gone() {
	let observations = Observations::default();
	let pending = PendingWrites::default();
	let uuid = Uuid::new_v4();
	pending.record(&observations, PAIR, uuid, created("a.txt", None));

	observations.note_uuids([uuid]);
	let observed = observations.snapshot();

	let mut remote = Side::default();
	pending.settle(PAIR, &observed, &remote.whole());
	assert_eq!(
		pending.fold_into(
			PAIR,
			&tree(&written_row(uuid, hash(1))),
			&mut remote,
			&mut BTreeSet::new()
		),
		0,
		"an announced uuid retires the write even with nothing left at the path"
	);
	assert!(
		remote.whole().is_empty(),
		"and the snapshot is believed again: the item really is gone"
	);
}

/// The race the pre-snapshot copy exists for: an event committed AFTER the snapshot was read
/// describes a state that snapshot predates. Retiring on it would let this very pass go on to
/// read the just-written item as a remote-side deletion.
#[test]
fn an_announcement_made_after_the_snapshot_was_read_does_not_retire_the_write() {
	let observations = Observations::default();
	let pending = PendingWrites::default();
	let uuid = Uuid::new_v4();
	pending.record(&observations, PAIR, uuid, created("a.txt", None));

	// The pass copies the observations, THEN reads the snapshot; the event lands in between.
	let observed = observations.snapshot();
	observations.note_uuids([uuid]);

	let mut remote = Side::default();
	pending.settle(PAIR, &observed, &remote.whole());
	assert_eq!(
		pending.fold_into(
			PAIR,
			&tree(&written_row(uuid, hash(1))),
			&mut remote,
			&mut BTreeSet::new()
		),
		1,
		"only what was known before the snapshot may retire a write against it"
	);
	assert_eq!(remote.whole().at("a.txt").unwrap().remote_uuid, uuid);
}

/// A move's uuid was necessarily announced earlier, when the item was created. Only an
/// announcement made after the move itself proves the cache applied the move.
#[test]
fn an_announcement_predating_a_move_does_not_retire_it() {
	let observations = Observations::default();
	let pending = PendingWrites::default();
	let uuid = Uuid::new_v4();

	observations.note_uuids([uuid]);
	pending.record(&observations, PAIR, uuid, moved("a.txt", "b.txt"));

	let baseline = HashMap::from([(
		"b.txt".to_string(),
		written_at("b.txt", uuid, NodeKind::File, Some(hash(1))),
	)]);
	let mut remote = node_at("a.txt", uuid);
	pending.settle(PAIR, &observations.snapshot(), &remote.whole());
	assert_eq!(
		pending.fold_into(PAIR, &tree(&baseline), &mut remote, &mut BTreeSet::new()),
		1,
		"the snapshot still shows the pre-move path and nothing new has been announced"
	);

	observations.note_uuids([uuid]);
	let mut remote = node_at("a.txt", uuid);
	pending.settle(PAIR, &observations.snapshot(), &remote.whole());
	assert_eq!(
		pending.fold_into(PAIR, &tree(&baseline), &mut remote, &mut BTreeSet::new()),
		0,
		"an announcement made after the move retires it"
	);
}

/// The pass moved the file on; the cache still lists it where it was. The view has to show it
/// where we put it, or the pass reads the move as a remote-side delete plus a local create.
#[test]
fn a_pending_move_is_folded_to_its_destination() {
	let observations = Observations::default();
	let pending = PendingWrites::default();
	let uuid = Uuid::new_v4();
	pending.record(&observations, PAIR, uuid, moved("a.txt", "b.txt"));

	let baseline = HashMap::from([(
		"b.txt".to_string(),
		written_at("b.txt", uuid, NodeKind::File, Some(hash(3))),
	)]);
	let mut remote = node_at("a.txt", uuid);
	let holds = pending.settle(PAIR, &observations.snapshot(), &remote.whole());
	assert_eq!(
		pending.fold_into(PAIR, &tree(&baseline), &mut remote, &mut BTreeSet::new()),
		1
	);

	assert!(
		!remote.whole().holds("a.txt"),
		"the pre-move path is vacated"
	);
	assert_eq!(remote.whole().at("b.txt").unwrap().remote_uuid, uuid);
	let local = HashMap::from([(
		"b.txt".to_string(),
		LocalNode {
			rel_path: "b.txt".to_string(),
			kind: NodeKind::File,
			size: 5,
			mtime_millis: 111,
			mtime_nanos: 0,
			content_hash: Some(hash(3)),
		},
	)]);
	assert!(
		plan::reconcile(
			SyncMode::TwoWay,
			&tree(&baseline),
			&local,
			&remote.whole(),
			&holds,
			plan::PassPaths::Whole
		)
		.actions
		.is_empty(),
		"both sides agree once the move is folded in: the pass has nothing to do"
	);
}

/// The destination was taken while our move was in flight (another client uploaded over it,
/// and the cache learned of that before it learned of the move). We cannot claim `b.txt` — but
/// we know for certain the file is no longer at `a.txt`, and leaving it there hands the
/// reconciler an untracked remote item to trash: the very file we just moved.
#[test]
fn a_move_whose_destination_was_taken_still_vacates_the_pre_move_path() {
	let observations = Observations::default();
	let pending = PendingWrites::default();
	let (uuid, foreign) = (Uuid::new_v4(), Uuid::new_v4());
	pending.record(&observations, PAIR, uuid, moved("a.txt", "b.txt"));

	let baseline = HashMap::from([(
		"b.txt".to_string(),
		written_at("b.txt", uuid, NodeKind::File, Some(hash(3))),
	)]);
	let mut remote = node_at("a.txt", uuid);
	remote.extend(node_at("b.txt", foreign).into_whole());
	let holds = pending.settle(PAIR, &observations.snapshot(), &remote.whole());
	assert_eq!(
		pending.fold_into(PAIR, &tree(&baseline), &mut remote, &mut BTreeSet::new()),
		1
	);

	assert!(
		!remote.whole().holds("a.txt"),
		"the pre-move path is vacated even though the destination is somebody else's"
	);
	assert_eq!(
		remote.whole().at("b.txt").unwrap().remote_uuid,
		foreign,
		"and the destination is left showing what really sits there"
	);
	let local = HashMap::from([(
		"b.txt".to_string(),
		LocalNode {
			rel_path: "b.txt".to_string(),
			kind: NodeKind::File,
			size: 5,
			mtime_millis: 111,
			mtime_nanos: 0,
			content_hash: Some(hash(3)),
		},
	)]);
	let actions = plan::reconcile(
		SyncMode::LocalToRemote,
		&tree(&baseline),
		&local,
		&remote.whole(),
		&holds,
		plan::PassPaths::Whole,
	)
	.actions;
	assert!(
		!actions
			.iter()
			.any(|action| describe(action).contains("\"a.txt\"")),
		"the file we moved is not trashed at the path we moved it off: {:?}",
		actions.iter().map(describe).collect::<Vec<_>>()
	);
}

/// A trash the cache has not applied reads as an untracked remote item with nothing local —
/// a deletion to make all over again. Folding takes it out of the view instead, subtree and
/// all, since the server trashes a directory whole.
#[test]
fn a_pending_trash_takes_the_item_out_of_the_view() {
	let observations = Observations::default();
	let pending = PendingWrites::default();
	let (dir, child) = (Uuid::new_v4(), Uuid::new_v4());
	pending.record(
		&observations,
		PAIR,
		dir,
		PendingKind::Trashed {
			path: "d".to_string(),
		},
	);

	let mut remote = Side::from(HashMap::from([
		(
			"d".to_string(),
			RemoteNode {
				rel_path: "d".to_string(),
				kind: NodeKind::Dir,
				remote_uuid: dir,
				stable_uuid: None,
				content_hash: None,
				size: 0,
				modified_millis: 0,
			},
		),
		(
			"d/x.txt".to_string(),
			RemoteNode {
				rel_path: "d/x.txt".to_string(),
				kind: NodeKind::File,
				remote_uuid: child,
				stable_uuid: Some(StableUuid::new_for_test(child)),
				content_hash: Some(hash(4)),
				size: 5,
				modified_millis: 0,
			},
		),
	]));
	// Trashing dropped both baseline rows, and the local side is gone too.
	let (baseline, local) = (HashMap::new(), HashMap::new());
	let holds = pending.settle(PAIR, &observations.snapshot(), &remote.whole());
	assert_eq!(
		pending.fold_into(PAIR, &tree(&baseline), &mut remote, &mut BTreeSet::new()),
		1
	);
	assert!(
		remote.whole().is_empty(),
		"the trashed directory takes its subtree with it"
	);
	assert!(
		holds.trashed.contains(&dir),
		"the deletion of that uuid is still suppressed, whatever a view shows"
	);
	assert!(
		plan::reconcile(
			SyncMode::LocalToRemote,
			&tree(&baseline),
			&local,
			&remote.whole(),
			&holds,
			plan::PassPaths::Whole,
		)
		.actions
		.is_empty(),
		"nothing is trashed a second time"
	);
}

/// The upload replaced `old` at the path: the cache is simply behind on us, so the view has to
/// show OUR item there — the one the next edit is measured against.
#[test]
fn a_pending_create_is_folded_over_the_uuid_it_replaced() {
	let observations = Observations::default();
	let pending = PendingWrites::default();
	let (old, new) = (Uuid::new_v4(), Uuid::new_v4());
	pending.record(&observations, PAIR, new, created("a.txt", Some(old)));

	let baseline = written_row(new, hash(1));
	let mut remote = node_at("a.txt", old);
	let holds = pending.settle(PAIR, &observations.snapshot(), &remote.whole());
	assert_eq!(
		pending.fold_into(PAIR, &tree(&baseline), &mut remote, &mut BTreeSet::new()),
		1
	);
	assert_eq!(
		remote.whole().at("a.txt").unwrap().remote_uuid,
		new,
		"the pre-write occupant is what a lagging cache shows; ours supersedes it"
	);
	assert_eq!(
		remote.whole().len(),
		1,
		"and does not leave the old one behind"
	);

	// A further local edit is then pushed rather than left alone.
	let actions = plan::reconcile(
		SyncMode::LocalToRemote,
		&tree(&baseline),
		&local_map(hash(2)),
		&remote.whole(),
		&holds,
		plan::PassPaths::Whole,
	)
	.actions;
	assert_eq!(
		actions.iter().map(describe).collect::<Vec<_>>(),
		vec!["upload file \"a.txt\"".to_string()],
	);
}

/// Two uploads to one path inside the window: the second's record is retired by the very lag
/// the fold exists for (the cache still shows the version the FIRST one replaced, which reads
/// as foreign to it), so the view has to be corrected from the surviving record. Left to the
/// snapshot, a two-way pass reads both sides as changed and raises a conflict nobody caused.
#[test]
fn two_writes_to_one_path_inside_the_window_show_the_latest() {
	let observations = Observations::default();
	let pending = PendingWrites::default();
	let (old, first, second) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
	pending.record(&observations, PAIR, first, created("a.txt", Some(old)));
	pending.record(&observations, PAIR, second, created("a.txt", Some(first)));

	let baseline = written_row(second, hash(2));
	let mut remote = node_at("a.txt", old);
	let holds = pending.settle(PAIR, &observations.snapshot(), &remote.whole());
	assert_eq!(
		pending.fold_into(PAIR, &tree(&baseline), &mut remote, &mut BTreeSet::new()),
		1
	);
	assert_eq!(
		remote.whole().at("a.txt").unwrap().remote_uuid,
		second,
		"the latest write is what the path holds"
	);
	assert!(
		plan::reconcile(
			SyncMode::TwoWay,
			&tree(&baseline),
			&local_map(hash(2)),
			&remote.whole(),
			&holds,
			plan::PassPaths::Whole,
		)
		.actions
		.is_empty(),
		"and both sides agree, so there is no conflict to raise"
	);
}

/// The other side of the same-round race, on the client that WON it. Its upload is the remote
/// head, but the cache applied the version that upload superseded and has not announced ours
/// yet — so the path shows a foreign uuid of our own lineage. Reading that as somebody else's
/// write left the winner reconciling against the version it had already replaced: a foreign
/// edit over an unconfirmed push, i.e. a persisted conflict on the client whose copy IS the
/// head. Our write has to stand in the view instead.
#[test]
fn the_version_our_own_upload_superseded_does_not_read_as_a_foreign_write() {
	let observations = Observations::default();
	let pending = PendingWrites::default();
	let (base, ours, theirs) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
	pending.record(&observations, PAIR, ours, created("a.txt", Some(base)));

	// The row our upload left: our bytes under our uuid, the file's lineage, and the shared
	// base still the last content both sides were known to hold.
	let lineage = StableUuid::new_for_test(base);
	let mut baseline = written_row(ours, hash(2));
	let row = baseline.get_mut("a.txt").unwrap();
	row.remote_stable_uuid = Some(lineage);
	row.agreed_hash = Some(hash(0));

	// What the lagging cache shows: the other client's version of the SAME file, which landed
	// first and which our upload went on top of.
	let mut remote = node_at("a.txt", theirs);
	let mut node = remote.whole().at("a.txt").unwrap().into_owned();
	node.stable_uuid = Some(lineage);
	node.content_hash = Some(hash(1));
	remote.insert("a.txt".to_string(), node);

	let holds = pending.settle(PAIR, &observations.snapshot(), &remote.whole());
	assert_eq!(
		pending.fold_into(PAIR, &tree(&baseline), &mut remote, &mut BTreeSet::new()),
		1,
		"the cache has announced nothing of ours, so what it shows is the version we replaced"
	);
	assert_eq!(remote.whole().at("a.txt").unwrap().remote_uuid, ours);
	assert!(
		plan::reconcile(
			SyncMode::TwoWay,
			&tree(&baseline),
			&local_map(hash(2)),
			&remote.whole(),
			&holds,
			plan::PassPaths::Whole,
		)
		.actions
		.is_empty(),
		"the client holding the head must not conflict with the version it superseded"
	);
}

/// The state above is also the ONE the record cannot settle by itself — a version of the same
/// file that is neither ours nor the one we replaced reads the same whether the cache is
/// behind on our write or skipped straight past it. That is what the server is asked about;
/// nothing else is.
#[test]
fn only_a_same_lineage_stranger_at_a_pending_creates_path_is_worth_a_lookup() {
	let observations = Observations::default();
	let pending = PendingWrites::default();
	let (base, ours, theirs) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
	pending.record(&observations, PAIR, ours, created("a.txt", Some(base)));
	let lineage = StableUuid::new_for_test(base);
	let mut baseline = written_row(ours, hash(2));
	baseline.get_mut("a.txt").unwrap().remote_stable_uuid = Some(lineage);

	let same_lineage = |uuid: Uuid| {
		let mut nodes = node_at("a.txt", uuid);
		let mut node = nodes.whole().at("a.txt").unwrap().into_owned();
		node.stable_uuid = Some(lineage);
		nodes.insert("a.txt".to_string(), node);
		nodes
	};
	for settled in [
		// The cache has caught up to our own write.
		same_lineage(ours),
		// It is showing the version our upload superseded.
		same_lineage(base),
		// A different FILE has taken the path over — the fold refuses it outright.
		node_at("a.txt", Uuid::new_v4()),
		// Nothing at the path at all.
		Side::default(),
	] {
		assert!(
			pending
				.strangers(PAIR, &tree(&baseline), &settled.whole())
				.is_empty(),
			"the record answers for this state on its own"
		);
	}

	assert_eq!(
		pending.strangers(PAIR, &tree(&baseline), &same_lineage(theirs).whole()),
		vec![("a.txt".to_string(), ours, theirs)]
			.into_iter()
			.map(|(path, ours_uuid, stranger)| (ours, path, ours_uuid, stranger))
			.collect::<Vec<_>>()
	);
}

/// What the lookup's answer does: with the record retired, the stranger stands and the pass
/// reconciles against it instead of waiting out the grace window.
#[test]
fn retiring_a_superseded_create_lets_the_stranger_stand() {
	let observations = Observations::default();
	let pending = PendingWrites::default();
	let (base, ours, theirs) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
	pending.record(&observations, PAIR, ours, created("a.txt", Some(base)));
	let lineage = StableUuid::new_for_test(base);
	let mut baseline = written_row(ours, hash(2));
	baseline.get_mut("a.txt").unwrap().remote_stable_uuid = Some(lineage);
	let mut remote = node_at("a.txt", theirs);
	let mut node = remote.whole().at("a.txt").unwrap().into_owned();
	node.stable_uuid = Some(lineage);
	remote.insert("a.txt".to_string(), node);

	pending.retire(ours);
	assert_eq!(
		pending.fold_into(PAIR, &tree(&baseline), &mut remote, &mut BTreeSet::new()),
		0,
		"with the record gone there is nothing left to paint over the snapshot"
	);
	assert_eq!(remote.whole().at("a.txt").unwrap().remote_uuid, theirs);
}

/// A superseded write journalled both in memory and in a fresh baseline DB, for the retirement
/// tests below: the store, its pair, the record's uuid and the DB's path.
fn superseded_write_journalled(
	tag: &str,
	pending: &PendingWrites,
) -> (BaselineStore, PairId, Uuid, PathBuf) {
	let path = std::env::temp_dir().join(format!("filen_sync_{tag}_{}.db", Uuid::new_v4()));
	let store = BaselineStore::open(&path).unwrap();
	let (pair, _) = store
		.create_pair("/root", Uuid::new_v4(), SyncMode::TwoWay)
		.unwrap();
	let ours = Uuid::from_u128(1);
	store
		.record_pending(
			&PendingRow {
				pair,
				uuid: ours,
				kind: created("a.txt", None),
				recorded_at: Utc::now().timestamp_millis(),
			},
			&[],
			&[],
		)
		.unwrap();
	pending.record(&Observations::default(), pair, ours, created("a.txt", None));
	(store, pair, ours, path)
}

/// The uuids `store`'s journal still holds.
fn journalled(store: &BaselineStore) -> Vec<Uuid> {
	store
		.load_pending(Utc::now().timestamp_millis(), grace_millis())
		.unwrap()
		.into_iter()
		.map(|row| row.uuid)
		.collect()
}

/// A superseded write whose DELETE fails stays in memory as well: the two must hold the same
/// records, or the next open folds back the write memory had already given up on.
#[test]
fn a_superseded_write_whose_delete_fails_stays_in_memory_too() {
	let pending = PendingWrites::default();
	let (store, pair, ours, path) = superseded_write_journalled("retire_refused", &pending);
	let holder = BaselineStore::open(&path).unwrap();
	store.busy_timeout_for_test(Duration::from_millis(50));

	{
		let _held = holder
			.hold_write_lock(pair, &converged_conflict(Uuid::from_u128(2)))
			.unwrap();
		pending
			.retire_persisted(&store, pair, &[ours])
			.expect_err("a DELETE contended past the busy timeout must fail rather than wait");
	}
	assert_eq!(
		pending.uuids(),
		HashSet::from([ours]),
		"memory gave up a record the DB still holds"
	);
	assert_eq!(journalled(&store), [ours]);

	drop((holder, store));
	for suffix in ["", "-wal", "-shm"] {
		std::fs::remove_file(format!("{}{suffix}", path.display())).ok();
	}
}

/// And one whose DELETE lands is gone from both.
#[test]
fn a_superseded_write_whose_delete_lands_is_retired_from_memory_and_the_db() {
	let pending = PendingWrites::default();
	let (store, pair, ours, path) = superseded_write_journalled("retire_landed", &pending);

	pending.retire_persisted(&store, pair, &[ours]).unwrap();
	assert_eq!(pending.uuids(), HashSet::new());
	assert_eq!(journalled(&store), Vec::<Uuid>::new());

	drop(store);
	for suffix in ["", "-wal", "-shm"] {
		std::fs::remove_file(format!("{}{suffix}", path.display())).ok();
	}
}

/// A third uuid at the path is not our write lagging: somebody else wrote there after us, and
/// the reconciler has to see that immediately rather than wait out the grace window.
#[test]
fn a_foreign_uuid_at_the_path_is_never_painted_over() {
	let observations = Observations::default();
	let pending = PendingWrites::default();
	let (old, new) = (Uuid::new_v4(), Uuid::new_v4());
	pending.record(&observations, PAIR, new, created("a.txt", Some(old)));

	let foreign = Uuid::new_v4();
	let mut remote = node_at("a.txt", foreign);
	pending.settle(PAIR, &observations.snapshot(), &remote.whole());
	assert_eq!(
		pending.fold_into(
			PAIR,
			&tree(&written_row(new, hash(1))),
			&mut remote,
			&mut BTreeSet::new()
		),
		0,
		"a uuid that is neither ours nor the one we replaced is a foreign write"
	);
	assert_eq!(
		remote.whole().at("a.txt").unwrap().remote_uuid,
		foreign,
		"and it must stand, so the pass reconciles against it at once"
	);
}

/// A path held in conflict is re-reported every pass until the caller resolves it, and its
/// subtree stays suppressed — including when this engine has just written there.
#[test]
fn a_conflicted_path_is_re_reported_even_with_a_write_folded_at_it() {
	let observations = Observations::default();
	let pending = PendingWrites::default();
	let uuid = Uuid::new_v4();
	pending.record(&observations, PAIR, uuid, created("d", None));

	let baseline = HashMap::from([(
		"d".to_string(),
		BaselineEntry {
			state: BaselineState::Conflicted,
			..written_at("d", uuid, NodeKind::Dir, None)
		},
	)]);
	// A new local file under the held path: an upload the pass must not attempt while the
	// name itself is unresolved.
	let local = HashMap::from([(
		"d/x.txt".to_string(),
		LocalNode {
			rel_path: "d/x.txt".to_string(),
			kind: NodeKind::File,
			size: 5,
			mtime_millis: 111,
			mtime_nanos: 0,
			content_hash: Some(hash(2)),
		},
	)]);

	let mut remote = Side::default();
	let holds = pending.settle(PAIR, &observations.snapshot(), &remote.whole());
	assert_eq!(
		pending.fold_into(PAIR, &tree(&baseline), &mut remote, &mut BTreeSet::new()),
		1
	);
	let actions = plan::reconcile(
		SyncMode::TwoWay,
		&tree(&baseline),
		&local,
		&remote.whole(),
		&holds,
		plan::PassPaths::Whole,
	)
	.actions;
	assert_eq!(
		actions.iter().map(describe).collect::<Vec<_>>(),
		vec!["conflict \"d\"".to_string()],
		"the held conflict is still reported, and nothing under it is acted on"
	);
}

/// Each pair enumerates its OWN remote subtree, so another pair's snapshot is silent about a
/// write it never covers. Reading that silence as evidence retired the record — and a retired
/// trash is trashed a second time by the owning pair's next pass.
#[test]
fn another_pairs_pass_leaves_a_write_it_cannot_see_alone() {
	let observations = Observations::default();
	let pending = PendingWrites::default();
	let (trashed, created) = (Uuid::new_v4(), Uuid::new_v4());
	pending.record(
		&observations,
		PAIR,
		trashed,
		PendingKind::Trashed {
			path: "t.txt".to_string(),
		},
	);
	pending.record(
		&observations,
		PAIR,
		created,
		PendingKind::Created {
			path: "note.txt".to_string(),
			replaced: None,
		},
	);
	// The other pair happens to hold a path of the same name — its own file, under its own
	// root — and never lists the trashed uuid at all.
	let foreign = node_at("note.txt", Uuid::new_v4());

	let holds = pending.settle(PAIR + 1, &observations.snapshot(), &foreign.whole());
	assert!(
		holds.trashed.is_empty(),
		"a pass holds nothing on behalf of another pair"
	);
	assert_eq!(
		pending.fold_into(
			PAIR + 1,
			&Baseline::default(),
			&mut copied(&foreign),
			&mut BTreeSet::new()
		),
		0,
		"nor does it fold another pair's writes into its own view"
	);

	let mut remote = node_at("gone.txt", trashed);
	let holds = pending.settle(PAIR, &observations.snapshot(), &remote.whole());
	assert_eq!(
		holds.trashed,
		HashSet::from([trashed]),
		"the owning pair's snapshot still shows the item untrashed"
	);
	let baseline = HashMap::from([(
		"note.txt".to_string(),
		written_at("note.txt", created, NodeKind::File, Some(hash(1))),
	)]);
	assert_eq!(
		pending.fold_into(PAIR, &tree(&baseline), &mut remote, &mut BTreeSet::new()),
		2,
		"and still has not caught up to either write"
	);
	assert!(!remote.whole().holds("gone.txt"), "the trash is folded out");
	assert_eq!(remote.whole().at("note.txt").unwrap().remote_uuid, created);
}

/// A pass indexes the snapshot only for writes of its own, and a pair that journalled none
/// indexes nothing. What it must NOT skip is the retirement that reads a record by itself: the
/// cache announcing a uuid retires that record whichever pair's pass happens to see it, or a
/// write nobody passes over again would be folded into the view for ever.
#[test]
fn a_pass_with_no_write_of_its_own_still_retires_an_announced_one() {
	let observations = Observations::default();
	let pending = PendingWrites::default();
	let uuid = Uuid::new_v4();
	pending.record(&observations, PAIR, uuid, created("a.txt", None));
	observations.note_uuids([uuid]);

	let holds = pending.settle(
		PAIR + 1,
		&observations.snapshot(),
		&Side::<RemoteNode>::default().whole(),
	);

	assert!(
		holds.trashed.is_empty(),
		"a pass holds nothing on behalf of another pair"
	);
	assert!(
		pending.uuids().is_empty(),
		"the announcement retires the record even though the passing pair owns no write"
	);
}

/// The oldest surviving write's stamp bounds what still has to be remembered; with nothing
/// pending, nothing does.
#[test]
fn observations_are_pruned_to_the_oldest_live_write() {
	let observations = Observations::default();
	let pending = PendingWrites::default();
	observations.note_uuids([Uuid::new_v4(), Uuid::new_v4()]);

	let uuid = Uuid::new_v4();
	pending.record(&observations, PAIR, uuid, created("a.txt", None));
	observations.prune_before(pending.oldest_stamp());
	assert!(
		observations.snapshot().is_empty(),
		"observations older than every live write are unreachable"
	);

	observations.note_uuids([uuid]);
	pending.settle(
		PAIR,
		&observations.snapshot(),
		&Side::<RemoteNode>::default().whole(),
	);
	observations.prune_before(pending.oldest_stamp());
	assert!(
		observations.snapshot().is_empty(),
		"with no pending write left there is nothing to remember at all"
	);
}

/// A long pass journals one record per remote write, and no settle runs until the next pass.
/// A record past [`PENDING_CREATE_GRACE`] is one no settle would keep, so it goes as the
/// writes after it are journalled: however many writes a pass makes, it holds about one grace
/// window of them.
#[test]
fn a_long_pass_holds_about_one_grace_window_of_its_writes() {
	const WRITES: u32 = 20_000;
	let pending = PendingWrites::default();
	let start = Instant::now();
	let ((), peak) = alloc_meter::peak_bytes(|| {
		// One write a second, so all but the last few minutes' worth are past the grace by the
		// end — journalled the way the apply does it, retiring what has expired first.
		for i in 0..WRITES {
			let at = start + Duration::from_secs(u64::from(i));
			pending.expire_at(at);
			pending.insert(
				PAIR,
				Uuid::from_u128(u128::from(i)),
				created(&format!("dir/file-{i}.txt"), None),
				u64::from(i),
				at,
			);
		}
	});
	assert!(
		peak < 128 * 1024,
		"journalling {WRITES} writes held {peak} bytes at once"
	);
}

/// The pass after a first sync is what retires that sync's push records: it persists what the
/// announcements confirmed and forgets them, and with no pending write left it keeps none of
/// the announcements either. A map keeps its capacity when its entries go, so the journal has
/// to hand that back too, or an idle watch keeps a whole first sync's worth of it allocated.
#[test]
fn a_settled_push_journal_gives_its_memory_back() {
	const PUSHES: u32 = 20_000;
	let observations = Observations::default();
	// On some platforms the lock allocates on first use, which is not what is measured here.
	observations.stamp();
	let uuids: Vec<Uuid> = (0..PUSHES)
		.map(|i| Uuid::from_u128(u128::from(i)))
		.collect();
	let start = Instant::now();
	// One upload every 150 ms, each announced by the cache as it lands.
	let at = |i: u32| start + Duration::from_millis(150) * i;
	let ((), retained) = alloc_meter::net_bytes(|| {
		{
			let mut state = observations.state();
			for (i, uuid) in (0..PUSHES).zip(&uuids) {
				state.see(*uuid, at(i));
				state.watch_push(*uuid, Some(StableUuid::new_for_test(*uuid)), None, at(i));
			}
		}
		// The pass after it, once nothing it uploaded is recent enough to be asked about: every
		// push confirmed and persisted, and every pending write retired.
		let settled = at(PUSHES) + MINTED_TTL;
		observations.forget_pushes(&uuids, settled);
		observations.prune_before(None);
	});
	assert_eq!(
		retained, 0,
		"the journal kept bytes allocated for {PUSHES} pushes it has retired"
	);
}

/// A long pass is announced item by item, and an announcement is only ever consulted by a
/// write inside the grace window. Older ones go as new ones arrive, so however long the pass,
/// the journal holds about one grace window of announcements.
#[test]
fn a_long_stream_of_announcements_holds_about_one_grace_window_of_them() {
	const ANNOUNCED: u32 = 20_000;
	let observations = Observations::default();
	observations.stamp();
	let start = Instant::now();
	let ((), peak) = alloc_meter::peak_bytes(|| {
		let mut state = observations.state();
		for i in 0..ANNOUNCED {
			state.see(
				Uuid::from_u128(u128::from(i)),
				start + Duration::from_millis(150) * i,
			);
		}
	});
	// The window is 1,500 announcements of 40 bytes. The rest is the map: a swept one grows
	// over the slots its removals leave behind, so it briefly holds two tables at twice that.
	assert!(
		peak < 320 * 1024,
		"{ANNOUNCED} announcements held {peak} bytes at once"
	);
}

/// A remote view of `nodes` files, `dir/file-{i}.txt` under uuid `i`.
fn wide_view(nodes: u32) -> Side<RemoteNode> {
	(0..nodes)
		.map(|i| {
			let path = format!("dir/file-{i}.txt");
			let node = RemoteNode {
				rel_path: path.clone(),
				kind: NodeKind::File,
				remote_uuid: Uuid::from_u128(u128::from(i)),
				stable_uuid: None,
				content_hash: None,
				size: 0,
				modified_millis: 0,
			};
			(path, node)
		})
		.collect()
}

/// The pass after a big push settles a handful of records against the whole view. Only the
/// uuids those records name are worth finding in it, so that is all the settle keeps.
#[test]
fn settling_a_few_writes_against_a_wide_view_keeps_only_their_uuids() {
	const NODES: u32 = 100_000;
	let observations = Observations::default();
	let pending = PendingWrites::default();
	let (listed, moved_away, trashed, unlisted) = (
		Uuid::from_u128(7),
		Uuid::from_u128(8),
		Uuid::from_u128(9),
		Uuid::from_u128(u128::from(NODES) + 1),
	);
	pending.record(&observations, PAIR, listed, created("dir/file-7.txt", None));
	pending.record(
		&observations,
		PAIR,
		moved_away,
		moved("dir/file-8.txt", "elsewhere.txt"),
	);
	pending.record(
		&observations,
		PAIR,
		trashed,
		PendingKind::Trashed {
			path: "dir/file-9.txt".to_string(),
		},
	);
	pending.record(&observations, PAIR, unlisted, created("new.txt", None));
	let remote = wide_view(NODES);
	let observed = observations.snapshot();

	let (holds, peak) =
		alloc_meter::peak_bytes(|| pending.settle(PAIR, &observed, &remote.whole()));

	assert_eq!(
		pending.uuids(),
		HashSet::from([moved_away, trashed, unlisted]),
		"the create the view lists is settled; the cache is behind on the other three"
	);
	assert_eq!(holds.trashed, HashSet::from([trashed]));
	assert!(
		peak < 4 * 1024,
		"settling 4 writes against {NODES} nodes held {peak} bytes at once"
	);
}

/// A record whose item a foreign rename put on a path it does not name is looked up by uuid,
/// over the whole view. Only the uuids the journal names are worth indexing for that.
#[test]
fn folding_a_write_its_paths_miss_indexes_only_the_journalled_uuids() {
	const NODES: u32 = 100_000;
	let observations = Observations::default();
	let pending = PendingWrites::default();
	// We trashed it at `gone.txt`; the cache lists it at the path it was renamed to.
	let trashed = Uuid::from_u128(9);
	pending.record(
		&observations,
		PAIR,
		trashed,
		PendingKind::Trashed {
			path: "gone.txt".to_string(),
		},
	);
	let mut remote = wide_view(NODES);
	let baseline = Baseline::default();
	let mut changed = BTreeSet::new();

	let (folded, peak) =
		alloc_meter::peak_bytes(|| pending.fold_into(PAIR, &baseline, &mut remote, &mut changed));

	assert_eq!(folded, 1);
	assert!(
		!remote.whole().holds("dir/file-9.txt"),
		"the trashed item is taken out wherever the view holds it"
	);
	assert_eq!(remote.whole().len(), 99_999);
	assert!(
		peak < 4 * 1024,
		"folding 1 write into {NODES} nodes held {peak} bytes at once"
	);
}

/// [`wide_view`], as a whole pass reads it: staged, under a `dir` directory of its own; with the
/// directory its stage is in.
fn staged_wide_view(nodes: u32) -> (tempfile::TempDir, Side<RemoteNode>) {
	let (root, dir) = (Uuid::from_u128(1 << 64), Uuid::from_u128((1 << 64) + 1));
	let item = |uuid, parent, name: String| crate::cache::RemoteItem {
		uuid,
		parent,
		name,
		stable_uuid: None,
		hash: None,
		size: 0,
		modified_millis: 0,
	};
	let items =
		std::iter::once((true, item(dir, root, "dir".to_owned()))).chain((0..nodes).map(|i| {
			let uuid = Uuid::from_u128(u128::from(i));
			(false, item(uuid, dir, format!("file-{i}.txt")))
		}));
	let (stage_dir, view) = super::stage::staged_view(root, PairRoot::Directory, items, &[]);
	(stage_dir, view.nodes)
}

/// [`settling_a_few_writes_against_a_wide_view_keeps_only_their_uuids`] over a staged view,
/// which seeks the records' uuids in its index instead of walking the tree.
#[test]
fn settling_a_few_writes_against_a_staged_view_seeks_only_their_uuids() {
	const NODES: u32 = 100_000;
	let observations = Observations::default();
	let pending = PendingWrites::default();
	let (listed, moved_away, trashed, unlisted) = (
		Uuid::from_u128(7),
		Uuid::from_u128(8),
		Uuid::from_u128(9),
		Uuid::from_u128(u128::from(NODES) + 1),
	);
	pending.record(&observations, PAIR, listed, created("dir/file-7.txt", None));
	pending.record(
		&observations,
		PAIR,
		moved_away,
		moved("dir/file-8.txt", "elsewhere.txt"),
	);
	pending.record(
		&observations,
		PAIR,
		trashed,
		PendingKind::Trashed {
			path: "dir/file-9.txt".to_string(),
		},
	);
	pending.record(&observations, PAIR, unlisted, created("new.txt", None));
	let (_dir, remote) = staged_wide_view(NODES);
	let observed = observations.snapshot();

	let (holds, peak) =
		alloc_meter::peak_bytes(|| pending.settle(PAIR, &observed, &remote.whole()));

	assert_eq!(
		pending.uuids(),
		HashSet::from([moved_away, trashed, unlisted]),
		"the create the view lists is settled; the cache is behind on the other three"
	);
	assert_eq!(holds.trashed, HashSet::from([trashed]));
	assert!(
		peak < 4 * 1024,
		"settling 4 writes against {NODES} staged nodes held {peak} bytes at once"
	);
}

/// [`folding_a_write_its_paths_miss_indexes_only_the_journalled_uuids`] over a staged view: the
/// item a foreign rename moved is found by its uuid, and taken out where the view holds it.
#[test]
fn folding_a_write_its_paths_miss_over_a_staged_view_seeks_its_uuid() {
	const NODES: u32 = 100_000;
	let observations = Observations::default();
	let pending = PendingWrites::default();
	let trashed = Uuid::from_u128(9);
	pending.record(
		&observations,
		PAIR,
		trashed,
		PendingKind::Trashed {
			path: "gone.txt".to_string(),
		},
	);
	let (_dir, mut remote) = staged_wide_view(NODES);
	let baseline = Baseline::default();
	let mut changed = BTreeSet::new();

	let (folded, peak) =
		alloc_meter::peak_bytes(|| pending.fold_into(PAIR, &baseline, &mut remote, &mut changed));

	assert_eq!(folded, 1);
	assert!(
		!remote.whole().holds("dir/file-9.txt"),
		"the trashed item is taken out wherever the view holds it"
	);
	assert_eq!(
		remote.whole().len(),
		100_000,
		"the directory and 99,999 files"
	);
	assert!(
		peak < 4 * 1024,
		"folding 1 write into {NODES} staged nodes held {peak} bytes at once"
	);
}

/// Comfortably PAST the confirmation window, and comfortably INSIDE it. Both are expressed in
/// terms of [`CONFIRM_TENURE`] so retuning the constant cannot leave a fixture on the wrong side
/// of it while the test still passes for the wrong reason.
fn past_window() -> Duration {
	CONFIRM_TENURE * 2
}

fn inside_window() -> Duration {
	CONFIRM_TENURE / 2
}

/// One push of ours, announced `announced_ago` before "now" and superseded (if at all) that
/// long after the announcement.
fn tenure(
	announced_ago: Option<Duration>,
	superseded_after: Option<Duration>,
) -> (PushTenure, Instant) {
	// Built forwards from a real `Instant`, never backwards: subtracting from `Instant::now()`
	// underflows on a machine that has been up for less than the offset.
	let announced = Instant::now();
	let now = announced + announced_ago.unwrap_or_default();
	(
		PushTenure {
			lineage: None,
			recorded: announced,
			announced: announced_ago.map(|_| announced),
			superseded: superseded_after.map(|after| announced + after),
		},
		now,
	)
}

/// The pass's drive-lock ceiling earns its place only by staying inside the confirmation window:
/// a pass on a connection that announces nothing has to poll again after another client's
/// release, take the lock and upload while the round it queued behind is still a race by the
/// engine's own measure. Two sleeps' worth of room is the whole of it — there is no third poll
/// left inside the window. A pass on a connection that announces is woken by the release instead,
/// and one that misses the announcement polls only once a lock lease, which no ceiling here
/// bounds.
#[test]
fn the_pass_lock_ceiling_polls_again_inside_the_confirmation_window() {
	assert!(
		PASS_LOCK_MAX_SLEEP * 2 <= CONFIRM_TENURE,
		"a missed release costs up to {PASS_LOCK_MAX_SLEEP:?}, which has to leave room inside \
			 CONFIRM_TENURE ({CONFIRM_TENURE:?}) for the round it lets through"
	);
	assert!(
		PASS_LOCK_MAX_SLEEP < MAX_SLEEP_TIME_DEFAULT,
		"the point of the engine's own ceiling is that it is shorter than the shared default \
			 ({MAX_SLEEP_TIME_DEFAULT:?}), which is past the window on its own"
	);
}

/// A pass that lets the drive lock go has to stay away from it long enough for another pass on
/// a connection that announces nothing to poll once on its own schedule, or the release frees
/// nothing for it: the pass would take the lock back before the other one asked. (A pass on an
/// announcing connection polls on the announcement; one whose announcement is lost polls only
/// once a lock lease and usually loses this turn, see `PASS_LOCK_YIELD`.)
#[test]
fn a_released_drive_lock_stays_free_past_one_pass_poll() {
	assert!(
		PASS_LOCK_YIELD >= PASS_LOCK_MAX_SLEEP,
		"a pass asking again after {PASS_LOCK_YIELD:?} can beat a pass polling every \
			 {PASS_LOCK_MAX_SLEEP:?} every time"
	);
	assert!(
		PASS_LOCK_MAX_HOLD > PASS_LOCK_YIELD,
		"a pass that stays away longer than it holds the lock spends most of a large push idle"
	);
}

/// A pass stays away from a drive lock it let go for 5 s after the server answered the release.
#[test]
fn a_released_drive_lock_is_rested_from_for_five_seconds() {
	assert_eq!(PASS_LOCK_YIELD, Duration::from_secs(5));
	assert_eq!(LockBudget::default().rest, Duration::from_secs(5));
}

/// The rest after a release is sized for waiters a release announcement wakes, not for clients
/// that only poll on the default ladder: those can lose their turn while a sync keeps writing, a
/// tradeoff taken so a large push does not idle out a whole default sleep per batch.
#[test]
fn a_released_drive_lock_is_asked_for_again_before_a_default_poll() {
	assert!(
		PASS_LOCK_YIELD < MAX_SLEEP_TIME_DEFAULT,
		"a pass staying away {PASS_LOCK_YIELD:?} sits out a whole default sleep \
			 ({MAX_SLEEP_TIME_DEFAULT:?}) per batch, which the wakes made unnecessary"
	);
}

#[test]
fn a_push_that_stood_as_the_head_long_enough_is_confirmed() {
	let (push, now) = tenure(Some(past_window()), None);
	assert_eq!(push.verdict(now), PushVerdict::Confirmed);
}

#[test]
fn a_push_superseded_inside_the_window_is_not_confirmed() {
	let (push, now) = tenure(Some(past_window()), Some(inside_window()));
	assert_eq!(
		push.verdict(now),
		PushVerdict::Unconfirmed,
		"another client was editing at the same time; its version is not an edit made after ours"
	);
}

#[test]
fn a_push_superseded_after_the_window_is_still_confirmed() {
	let (push, now) = tenure(Some(past_window() * 2), Some(past_window()));
	assert_eq!(
		push.verdict(now),
		PushVerdict::Confirmed,
		"our version stood for the full window before anything landed on it"
	);
}

#[test]
fn a_push_that_is_still_ripening_is_not_confirmed_yet() {
	let (push, now) = tenure(Some(inside_window()), None);
	assert_eq!(push.verdict(now), PushVerdict::Unconfirmed);
}

#[test]
fn a_push_the_cache_never_announced_has_no_verdict() {
	let (push, now) = tenure(None, None);
	assert_eq!(
		push.verdict(now),
		PushVerdict::Unknown,
		"with no observation the server's version chain is the only evidence left"
	);
}

#[test]
fn watching_a_push_picks_up_an_announcement_that_beat_it() {
	let observations = Observations::default();
	let uuid = Uuid::new_v4();
	// The cache can commit our own upload's event before the upload call has returned.
	observations.note_uuids([uuid]);
	observations.watch_push(uuid, None, None);
	assert_eq!(
		observations.push_verdict(uuid, Instant::now() + past_window()),
		PushVerdict::Confirmed,
		"the announcement that arrived first still dates the push"
	);
}

/// A push of ours the cache announced long enough ago to have stood its tenure, and still the
/// remote head.
fn stood(observations: &Observations, uuid: Uuid) {
	let announced = Instant::now()
		.checked_sub(past_window())
		.expect("the monotonic clock has run longer than two confirmation windows");
	observations.state().insert_push(
		uuid,
		PushTenure {
			lineage: None,
			recorded: announced,
			announced: Some(announced),
			superseded: None,
		},
	);
}

/// Every rule a confirmation applies, read a page of rows at a time and staged past its window:
/// the snapshot listing our own version (rule (c), a whole pass's only), the cache's
/// announcements dating a push, and no evidence at all. Then what a real pass makes of it: the
/// rows the store holds once they are persisted, and the push records of exactly those rows
/// retired.
#[tokio::test]
async fn a_confirmation_pages_its_rows_stages_them_past_a_window_and_persists_them() {
	const EACH: u128 = 4;
	let path = std::env::temp_dir().join(format!("filen_sync_confirm_pages_{}.db", Uuid::new_v4()));
	let engine = SyncEngine::open(Arc::new(offline_client()), path.clone())
		.await
		.unwrap();
	let (pair, _) = locked(&engine.control)
		.create_pair("/root", Uuid::new_v4(), SyncMode::TwoWay)
		.unwrap();
	let store = engine.pair_store(pair).await.unwrap();
	let mut remote = Side::<RemoteNode>::default();
	let mut rows = Vec::new();
	// Listed: the snapshot holds our version at the row's path.
	// Stood: a foreign version is there, but the cache dates ours past its tenure.
	// Ripening: the same, but ours has not stood long enough yet.
	// Silent: nothing listed, nothing announced.
	for (kind, at) in [("listed", 0), ("stood", 1), ("ripening", 2), ("silent", 3)] {
		for n in 0..EACH {
			let uuid = Uuid::from_u128(at * 100 + n);
			let rel = format!("{kind}/{n}.txt");
			rows.push(written_at(&rel, uuid, NodeKind::File, Some(hash(1))));
			match kind {
				"listed" => {
					remote.insert(rel.clone(), remote_file(&rel, uuid, hash(1), 5));
				}
				"stood" | "ripening" => {
					let foreign = Uuid::from_u128(1000 + at * 100 + n);
					remote.insert(rel.clone(), remote_file(&rel, foreign, hash(2), 5));
					if kind == "stood" {
						stood(&engine.observed, uuid);
					} else {
						// Announced just now, before the upload call returned.
						engine.observed.note_uuids([uuid]);
						engine.observed.watch_push(uuid, None, None);
					}
				}
				_ => {}
			}
		}
	}
	// Held in conflict, and listed: never confirmed.
	let conflicted = BaselineEntry {
		state: BaselineState::Conflicted,
		..written_at(
			"listed/held.txt",
			Uuid::from_u128(99),
			NodeKind::File,
			Some(hash(1)),
		)
	};
	remote.insert(
		conflicted.rel_path.clone(),
		remote_file(&conflicted.rel_path, Uuid::from_u128(99), hash(1), 5),
	);
	rows.push(conflicted);
	{
		let store = locked(&store);
		let changes: Vec<BaselineChange<'_>> = rows.iter().map(BaselineChange::Upsert).collect();
		store.apply_changes(pair, &changes).unwrap();
	}
	let baseline = locked(&store).baseline(pair).unwrap();
	let window = NonZeroUsize::new(3).unwrap();
	let agreed = |view: &Baseline, kind: &str| {
		(0..EACH)
			.map(|n| view.get(&format!("{kind}/{n}.txt")).unwrap().agreed_hash)
			.collect::<Vec<_>>()
	};

	// A change-scoped pass reads no rule (c): the listed rows wait for the next whole pass.
	let (derived, lent) = engine
		.confirm(
			pair,
			&baseline,
			Evidence::Derived(mem::take(&mut remote)),
			window,
		)
		.await
		.unwrap();
	lent.put_back(&mut remote);
	assert_eq!(derived.len(), 4, "the stood rows alone");

	let (confirmed, _) = engine
		.confirm(pair, &baseline, Evidence::Snapshot(remote), window)
		.await
		.unwrap();
	assert!(
		matches!(confirmed, Confirmed::Staged(_)),
		"{} rows past a window of 3 are held",
		confirmed.len()
	);
	assert_eq!(confirmed.len(), 8, "the listed rows and the stood ones");
	let mut view = baseline.clone();
	view.confirm(&confirmed);
	let confirmed_at = vec![Some(hash(1)); 4];
	assert_eq!(agreed(&view, "listed"), confirmed_at);
	assert_eq!(agreed(&view, "stood"), confirmed_at);
	assert_eq!(agreed(&view, "ripening"), vec![None; 4]);
	assert_eq!(agreed(&view, "silent"), vec![None; 4]);
	assert_eq!(view.get("listed/held.txt").unwrap().agreed_hash, None);
	assert_eq!(
		view.unconfirmed()
			.map(|row| row.rel_path)
			.filter(|rel| !rel.starts_with("ripening/") && !rel.starts_with("silent/"))
			.collect::<Vec<_>>(),
		Vec::<String>::new(),
		"every row it confirmed has left the unconfirmed set"
	);
	drop((view, baseline, derived));

	engine
		.persist_confirmed(pair, &store, confirmed)
		.await
		.unwrap();
	let persisted = locked(&store).baseline(pair).unwrap();
	assert_eq!(agreed(&persisted, "listed"), confirmed_at);
	assert_eq!(agreed(&persisted, "stood"), confirmed_at);
	assert_eq!(agreed(&persisted, "ripening"), vec![None; 4]);
	assert_eq!(persisted.unconfirmed().count(), 8);
	let later = Instant::now() + past_window();
	assert_eq!(
		engine.observed.push_verdict(Uuid::from_u128(100), later),
		PushVerdict::Unknown,
		"a persisted row's push record is retired"
	);
	assert_eq!(
		engine.observed.push_verdict(Uuid::from_u128(200), later),
		PushVerdict::Confirmed,
		"an unconfirmed row's record stays for the pass that confirms it"
	);
	drop((persisted, store, engine));
	std::fs::remove_file(&path).ok();
}

/// The pass after a whole-tree push finds every row unconfirmed and confirms them all. It holds a
/// window of them at a time: the rows it reads, and those it confirmed until they move into a
/// stage, where its view of the rows then reads their markers.
#[test]
fn confirming_twenty_thousand_pushes_holds_a_window_of_them() {
	const ROWS: u128 = 20_000;
	let runtime = tokio::runtime::Builder::new_current_thread()
		.enable_all()
		.build()
		.unwrap();
	let path = std::env::temp_dir().join(format!("filen_sync_confirm_peak_{}.db", Uuid::new_v4()));
	let engine = runtime
		.block_on(SyncEngine::open(Arc::new(offline_client()), path.clone()))
		.unwrap();
	let mut remote = Side::<RemoteNode>::default();
	let rows: Vec<BaselineEntry> = (0..ROWS)
		.map(|n| {
			let uuid = Uuid::from_u128(n);
			let rel = format!("d{:03}/f{n:05}.txt", n % 100);
			remote.insert(rel.clone(), remote_file(&rel, uuid, hash(1), 5));
			written_at(&rel, uuid, NodeKind::File, Some(hash(1)))
		})
		.collect();
	let baseline = Baseline::from_rows(rows);
	// On some platforms the lock allocates on first use, which is not what is measured here.
	engine.observed.stamp();
	// On this thread, which is the thread the meter counts: a pass reads and stages the same
	// pages on blocking threads (see `SyncEngine::confirm`). Nothing here waits on the network —
	// no row has a foreign version to ask the server about. The view's markers are put in inside
	// it too: they are the other half of what is held. The snapshot comes back out, so its nodes
	// are not freed inside the measurement.
	let ((confirmed, view, snapshot), peak) = alloc_meter::peak_bytes(|| {
		let (confirmed, snapshot) = confirm_here(Confirming::new(
			baseline.clone(),
			Evidence::Snapshot(remote),
			Arc::clone(&engine.observed),
			|| engine.stage(PAIR),
			stage::WINDOW,
		))
		.unwrap();
		let mut view = baseline.clone();
		view.confirm(&confirmed);
		(confirmed, view, snapshot)
	});
	assert_eq!(confirmed.len(), 20_000);
	// A window is 1,024 rows of about 250 bytes, read and held once each: half a MiB, and the
	// view reads its markers out of the stage. Read and held whole, with a marker per row held
	// in a map, the same rows came to 18 MiB.
	assert!(
		peak < 1024 * 1024,
		"confirming {ROWS} pushes held {peak} bytes at once"
	);
	assert!(!view.any_unconfirmed());
	assert_eq!(
		view.get("d007/f00007.txt").unwrap().agreed_hash,
		Some(hash(1))
	);
	drop((view, baseline, confirmed, snapshot, engine));
	std::fs::remove_file(&path).ok();
}

#[test]
fn a_push_forgotten_after_a_pass_read_it_has_no_verdict_left() {
	let observations = Observations::default();
	let uuid = Uuid::new_v4();
	observations.note_uuids([uuid]);
	observations.watch_push(uuid, None, None);
	observations.forget_pushes(&[uuid], Instant::now());
	assert_eq!(
		observations.push_verdict(uuid, Instant::now() + past_window()),
		PushVerdict::Unknown
	);
}

/// Reading the verdicts is what `plan_pair` does too, and it persists nothing. If the read
/// retired the records, a dry run inside the confirmation window would leave the pass after it
/// with an unconfirmed row and no evidence left to confirm it — a false conflict against an
/// edit made long after ours.
#[test]
fn reading_the_announcements_leaves_them_for_the_pass_that_persists() {
	let observations = Observations::default();
	let uuid = Uuid::new_v4();
	observations.note_uuids([uuid]);
	observations.watch_push(uuid, None, None);
	let baseline = written_row(uuid, hash(1));
	let ripe = Instant::now() + past_window();

	let unconfirmed: Vec<BaselineEntry> = tree(&baseline).unconfirmed().collect();
	let read = || observed_confirmations(&observations, &unconfirmed, None, ripe).0;
	assert_eq!(read(), std::collections::HashSet::from([uuid]));
	assert_eq!(
		read(),
		std::collections::HashSet::from([uuid]),
		"a dry run that wrote nothing must not have consumed the evidence"
	);

	// The pass that persisted the row is the one that retires it.
	observations.forget_pushes(&[uuid], Instant::now());
	assert!(read().is_empty());
}

/// What the version chain cannot say: which versions came out of THIS engine. Two uploads a
/// second apart carry the same server stamp, so without this the previous one reads as a
/// stranger's edit that our push buried.
#[test]
fn a_version_this_engine_uploaded_is_remembered_as_its_own() {
	let observations = Observations::default();
	let (ours, theirs) = (Uuid::new_v4(), Uuid::new_v4());
	observations.watch_push(ours, None, None);

	assert!(observations.minted(ours));
	assert!(!observations.minted(theirs), "another client's version");

	// Confirming the push retires its tenure record, not the fact that we made it: the pass after
	// it still has to recognise the version as ours.
	observations.forget_pushes(&[ours], Instant::now());
	assert!(observations.minted(ours));

	// Past the window a pass reasons about, it goes.
	observations.forget_pushes(&[], Instant::now() + MINTED_TTL);
	assert!(!observations.minted(ours));
}

/// A push is superseded through the lineage index, so the index has to hold exactly the records
/// being watched: an entry that outlives its record would keep a retired push reachable, and a
/// record missing from it would never learn it was superseded — a push confirmed by a tenure it
/// did not have, which pulls another client's concurrent edit over ours without a word.
#[test]
fn another_version_of_a_file_we_pushed_supersedes_it_through_the_lineage_index() {
	let mut state = ObservationState::default();
	let lineage = StableUuid::new_for_test(Uuid::new_v4());
	let (ours, replaced) = (Uuid::new_v4(), Uuid::new_v4());
	let now = Instant::now();
	let watched = || PushTenure {
		lineage: Some(lineage),
		recorded: now,
		announced: Some(now),
		superseded: None,
	};
	state.insert_push(replaced, watched());
	state.insert_push(ours, watched());

	// The version our own upload replaced is not watched any more, so nothing about the file
	// speaks for it.
	state.drop_push(replaced);
	state.supersede_lineage(lineage, now + inside_window());
	let ripe = now + past_window();
	assert_eq!(
		state.pushes[&ours].verdict(ripe),
		PushVerdict::Unconfirmed,
		"another client's version landed on ours inside the window"
	);

	state.drop_push(ours);
	assert!(
		state.pushes_by_lineage.is_empty(),
		"the index outlived the records it points at"
	);
}

#[test]
fn a_re_push_of_the_same_path_retires_the_version_it_replaced() {
	let observations = Observations::default();
	let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
	observations.note_uuids([first]);
	observations.watch_push(first, None, None);
	observations.watch_push(second, None, Some(first));
	assert_eq!(
		observations.push_verdict(first, Instant::now() + past_window()),
		PushVerdict::Unknown,
		"the row moved on to the new version, so the old record answers for nothing"
	);
}

/// The rows a test spells as a path-keyed map, as the pass's resident baseline.
/// Where the rows record each skipped item, as the engine resolves it off the store.
fn synced_for(baseline: &Baseline, skipped: &[plan::SkippedRemote]) -> SyncedPaths {
	let (uuids, lineages) = plan::skipped_ids(skipped);
	baseline.synced_paths(&uuids, &lineages)
}

fn tree(rows: &HashMap<String, BaselineEntry>) -> Baseline {
	Baseline::from_rows(rows.values().cloned())
}

/// A database already holding a table `t`, with `t`'s DDL.
fn db_with(table: &str) -> rusqlite::Connection {
	let conn = open_sqlite_in_memory().unwrap();
	conn.execute_batch(&format!("CREATE TABLE t ({table});"))
		.unwrap();
	conn
}

#[test]
fn a_full_disk_is_an_io_error_that_keeps_sqlites_answer() {
	let conn = db_with("v BLOB");
	// A file at its page cap answers a write as a full disk does, with `SQLITE_FULL`.
	conn.execute_batch("PRAGMA max_page_count = 2;").unwrap();
	let full = conn
		.execute("INSERT INTO t VALUES (zeroblob(1000000))", [])
		.unwrap_err();
	assert_eq!(
		full.sqlite_error_code(),
		Some(rusqlite::ErrorCode::DiskFull)
	);

	let error = db_error(full, "writing");
	assert_eq!(error.kind(), ErrorKind::IO);
	assert_eq!(
		error
			.downcast_ref::<rusqlite::Error>()
			.and_then(rusqlite::Error::sqlite_error_code),
		Some(rusqlite::ErrorCode::DiskFull)
	);
}

#[test]
fn an_extended_io_error_is_an_io_error() {
	let fsync = rusqlite::Error::SqliteFailure(
		rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_IOERR_FSYNC),
		None,
	);
	assert_eq!(db_error(fsync, "committing").kind(), ErrorKind::IO);
}

#[test]
fn a_database_that_cannot_be_opened_is_an_io_error() {
	let dir = tempfile::tempdir().unwrap();
	let missing = open_sqlite(dir.path().join("missing").join("baseline.db")).unwrap_err();
	assert_eq!(
		missing.sqlite_error_code(),
		Some(rusqlite::ErrorCode::CannotOpen)
	);
	assert_eq!(db_error(missing, "opening").kind(), ErrorKind::IO);
}

#[test]
fn a_constraint_violation_stays_an_internal_error() {
	let conn = db_with("k INTEGER PRIMARY KEY");
	conn.execute("INSERT INTO t VALUES (1)", []).unwrap();
	let duplicate = conn.execute("INSERT INTO t VALUES (1)", []).unwrap_err();
	assert_eq!(
		duplicate.sqlite_error_code(),
		Some(rusqlite::ErrorCode::ConstraintViolation)
	);
	assert_eq!(db_error(duplicate, "writing").kind(), ErrorKind::Internal);
}

#[test]
fn a_write_to_a_database_opened_read_only_is_an_io_error() {
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("baseline.db");
	open_sqlite(&path)
		.unwrap()
		.execute_batch("CREATE TABLE t (k INTEGER);")
		.unwrap();
	// How SQLite opens a file the file system will not let it write; the flag rather than a
	// chmod, so the test holds when run as root too.
	let conn = open_sqlite_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
	let refused = conn.execute("INSERT INTO t VALUES (1)", []).unwrap_err();
	assert_eq!(
		refused.sqlite_error().map(|failure| failure.extended_code),
		Some(rusqlite::ffi::SQLITE_READONLY)
	);
	assert_eq!(db_error(refused, "writing").kind(), ErrorKind::IO);
}

#[test]
fn a_database_file_moved_away_while_open_is_an_io_error() {
	let moved = rusqlite::Error::SqliteFailure(
		rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_READONLY_DBMOVED),
		None,
	);
	assert_eq!(db_error(moved, "writing").kind(), ErrorKind::IO);
}

/// Answers `generations` in turn, one per ask, counting the asks.
fn convergence_answers(
	generations: Vec<Option<u64>>,
	asked: &AtomicUsize,
) -> impl FnMut() -> std::future::Ready<Result<Option<u64>, Error>> + '_ {
	let mut answers = generations.into_iter();
	move || {
		asked.fetch_add(1, Ordering::Relaxed);
		std::future::ready(Ok(answers.next().flatten()))
	}
}

/// The cache's answer while its latest attempt reached the server, or is still waiting on it.
fn reachable() -> std::future::Ready<Option<Error>> {
	std::future::ready(None)
}

/// A root the cache already holds converged is read at once: nothing waits, and nothing is told
/// of a wait.
#[tokio::test(start_paused = true)]
async fn a_converged_root_is_read_without_waiting() {
	let asked = AtomicUsize::new(0);
	let waited = AtomicBool::new(false);
	let started = tokio::time::Instant::now();

	let generation = await_convergence(
		convergence_answers(vec![Some(4)], &asked),
		reachable,
		async {
			waited.store(true, Ordering::Relaxed);
			Ok(())
		},
		CONVERGENCE_POLL,
		CONVERGENCE_WAIT,
		std::future::pending(),
	)
	.await
	.unwrap();

	assert_eq!(generation, Some(4));
	assert_eq!(asked.load(Ordering::Relaxed), 1);
	assert!(!waited.load(Ordering::Relaxed));
	assert_eq!(started.elapsed(), Duration::ZERO);
}

/// A root the cache is still listing is waited for, the wait announced once, until the cache
/// holds it converged.
#[tokio::test(start_paused = true)]
async fn a_root_still_being_listed_is_waited_for_until_it_converges() {
	let asked = AtomicUsize::new(0);
	let announced = AtomicUsize::new(0);
	let started = tokio::time::Instant::now();

	let generation = await_convergence(
		convergence_answers(vec![None, None, Some(9)], &asked),
		reachable,
		async {
			announced.fetch_add(1, Ordering::Relaxed);
			Ok(())
		},
		CONVERGENCE_POLL,
		CONVERGENCE_WAIT,
		std::future::pending(),
	)
	.await
	.unwrap();

	assert_eq!(generation, Some(9));
	assert_eq!(asked.load(Ordering::Relaxed), 3);
	assert_eq!(announced.load(Ordering::Relaxed), 1);
	assert_eq!(started.elapsed(), CONVERGENCE_POLL * 2);
}

/// What fails before the wait — the cache refusing the pair's subscription, which would leave
/// nothing to converge the root — ends it at once, as that error.
#[tokio::test(start_paused = true)]
async fn a_failure_before_the_wait_ends_it_at_once() {
	let asked = AtomicUsize::new(0);
	let started = tokio::time::Instant::now();

	let failed = await_convergence(
		convergence_answers(vec![None, Some(1)], &asked),
		reachable,
		async { Err(Error::custom(ErrorKind::Server, "refused")) },
		CONVERGENCE_POLL,
		CONVERGENCE_WAIT,
		std::future::pending(),
	)
	.await
	.expect_err("the subscription was refused");

	assert_eq!(failed.kind(), ErrorKind::Server);
	assert_eq!(asked.load(Ordering::Relaxed), 1);
	assert_eq!(started.elapsed(), Duration::ZERO);
}

/// A root the cache never converges is given up on once the wait runs out, rather than holding
/// the pass forever.
#[tokio::test(start_paused = true)]
async fn a_root_that_never_converges_is_given_up_on_after_the_wait() {
	let asked = AtomicUsize::new(0);
	let started = tokio::time::Instant::now();

	let generation = await_convergence(
		convergence_answers(Vec::new(), &asked),
		reachable,
		async { Ok(()) },
		Duration::from_secs(1),
		Duration::from_secs(5),
		std::future::pending(),
	)
	.await
	.unwrap();

	assert_eq!(generation, None);
	assert_eq!(started.elapsed(), Duration::from_secs(5));
	assert_eq!(
		asked.load(Ordering::Relaxed),
		6,
		"once, then once a second for five"
	);
}

/// A wait given up on ends where it stands, with the none of a wait that ran out.
#[tokio::test(start_paused = true)]
async fn a_wait_given_up_on_ends_at_once() {
	let asked = AtomicUsize::new(0);
	let started = tokio::time::Instant::now();

	let generation = await_convergence(
		convergence_answers(Vec::new(), &asked),
		reachable,
		async { Ok(()) },
		Duration::from_secs(1),
		Duration::from_secs(60),
		tokio::time::sleep(Duration::from_millis(2500)),
	)
	.await
	.unwrap();

	assert_eq!(generation, None);
	assert_eq!(started.elapsed(), Duration::from_millis(2500));
	assert_eq!(
		asked.load(Ordering::Relaxed),
		3,
		"once, then at one and two seconds"
	);
}

/// Giving up takes nothing from a root already converged: its answer comes first.
#[tokio::test(start_paused = true)]
async fn giving_up_does_not_preempt_a_converged_answer() {
	let asked = AtomicUsize::new(0);

	let generation = await_convergence(
		convergence_answers(vec![Some(7)], &asked),
		reachable,
		async { Ok(()) },
		CONVERGENCE_POLL,
		CONVERGENCE_WAIT,
		std::future::ready(()),
	)
	.await
	.unwrap();

	assert_eq!(generation, Some(7));
}

/// What a pass reads of `reach` while it waits on `remote_root` for `pair`, as
/// [`SyncEngine::await_remote_view`] reads the cache worker's.
fn unreachable_on(
	reach: &ResyncReach,
	pair: PairId,
	remote_root: Uuid,
) -> impl FnMut() -> std::future::Ready<Option<Error>> + '_ {
	move || {
		std::future::ready(
			reach
				.unreachable()
				.map(|failure| remote_unreachable(pair, remote_root, failure)),
		)
	}
}

/// The transport failure an offline cache's resync fails on: its drive lock got no answer.
fn lock_unanswered() -> Error {
	Error::custom(
		ErrorKind::Reqwest,
		"v3/user/lock: error sending request: connection refused",
	)
}

/// A root whose listing the cache could not reach the server for is not waited on: the pass fails
/// at once, before it is told of a wait, as a pass that could not reach the server, carrying the
/// cache's own failure.
#[tokio::test(start_paused = true)]
async fn a_root_the_cache_cannot_reach_the_server_for_fails_the_wait_at_once() {
	let reach = ResyncReach::default();
	reach.failed(reach.mark(), lock_unanswered());
	let asked = AtomicUsize::new(0);
	let announced = AtomicBool::new(false);
	let started = tokio::time::Instant::now();

	let failed = await_convergence(
		convergence_answers(Vec::new(), &asked),
		unreachable_on(&reach, 4, Uuid::from_u128(2)),
		async {
			announced.store(true, Ordering::Relaxed);
			Ok(())
		},
		CONVERGENCE_POLL,
		CONVERGENCE_WAIT,
		std::future::pending(),
	)
	.await
	.expect_err("the cache could not reach the server");

	assert_eq!(failed.kind(), ErrorKind::Reqwest, "{failed}");
	assert_eq!(started.elapsed(), Duration::ZERO);
	assert!(!announced.load(Ordering::Relaxed), "no wait to announce");
	let cause = std::error::Error::source(&failed)
		.and_then(|source| source.downcast_ref::<Arc<Error>>())
		.expect("the cache's failure is the source");
	assert_eq!(cause.kind(), ErrorKind::Reqwest);
	let message = failed.to_string();
	assert!(message.contains("sync pair 4"), "{message}");
	assert!(message.contains("v3/user/lock"), "{message}");
}

/// A resync that fails on the network while a pass waits on it ends the wait at the next ask,
/// not when the wait runs out.
#[tokio::test(start_paused = true)]
async fn a_resync_that_loses_the_network_during_the_wait_ends_it_at_the_next_ask() {
	let reach = ResyncReach::default();
	let since = reach.mark();
	let asked = AtomicUsize::new(0);
	let started = tokio::time::Instant::now();

	let (failed, ()) = tokio::join!(
		await_convergence(
			convergence_answers(Vec::new(), &asked),
			unreachable_on(&reach, 1, Uuid::from_u128(2)),
			async { Ok(()) },
			CONVERGENCE_POLL,
			CONVERGENCE_WAIT,
			std::future::pending(),
		),
		async {
			tokio::time::sleep(Duration::from_millis(2500)).await;
			reach.failed(since, lock_unanswered());
		},
	);

	assert_eq!(failed.unwrap_err().kind(), ErrorKind::Reqwest);
	assert_eq!(started.elapsed(), CONVERGENCE_POLL * 3);
}

/// A listing that is only slow is waited for, however long it takes within the wait: no failure
/// was observed, so the time it takes never reads as the server being unreachable.
#[tokio::test(start_paused = true)]
async fn a_slow_listing_that_reaches_the_server_is_waited_for() {
	let reach = ResyncReach::default();
	// The attempt before the one under way reached the server.
	reach.reached();
	let asked = AtomicUsize::new(0);
	let started = tokio::time::Instant::now();
	let mut answers = vec![None; 600];
	answers.push(Some(3));

	let generation = await_convergence(
		convergence_answers(answers, &asked),
		unreachable_on(&reach, 1, Uuid::from_u128(2)),
		async { Ok(()) },
		CONVERGENCE_POLL,
		CONVERGENCE_WAIT,
		std::future::pending(),
	)
	.await
	.unwrap();

	assert_eq!(generation, Some(3));
	assert_eq!(started.elapsed(), CONVERGENCE_POLL * 600);
}

/// Once a later attempt reaches the server, or the socket connects again, the failure no longer
/// stands, and the next pass waits for the listing as before.
#[tokio::test(start_paused = true)]
async fn a_failure_cleared_by_a_later_attempt_or_connection_is_waited_past() {
	for by_connection in [false, true] {
		let connections = Arc::new(std::sync::atomic::AtomicU64::new(0));
		let reach = ResyncReach::new(Arc::clone(&connections));
		reach.failed(reach.mark(), lock_unanswered());
		let asked = AtomicUsize::new(0);

		let failed = await_convergence(
			convergence_answers(Vec::new(), &asked),
			unreachable_on(&reach, 1, Uuid::from_u128(2)),
			async { Ok(()) },
			CONVERGENCE_POLL,
			CONVERGENCE_WAIT,
			std::future::pending(),
		)
		.await
		.expect_err("the failure stands");
		assert_eq!(failed.kind(), ErrorKind::Reqwest);

		if by_connection {
			connections.fetch_add(1, Ordering::SeqCst);
		} else {
			reach.reached();
		}
		let asked = AtomicUsize::new(0);
		let generation = await_convergence(
			convergence_answers(vec![None, None, Some(8)], &asked),
			unreachable_on(&reach, 1, Uuid::from_u128(2)),
			async { Ok(()) },
			CONVERGENCE_POLL,
			CONVERGENCE_WAIT,
			std::future::pending(),
		)
		.await
		.unwrap();
		assert_eq!(generation, Some(8));
	}
}

/// A failure the server answered, such as a lock another device holds or a server error, is not an
/// unreachable server: the pass waits on.
#[tokio::test(start_paused = true)]
async fn a_failure_the_server_answered_does_not_end_the_wait() {
	for answered in [
		Error::custom(ErrorKind::RetryFailed, "the drive lock is held elsewhere"),
		Error::custom(ErrorKind::Server, "internal error"),
	] {
		let reach = ResyncReach::default();
		reach.failed(reach.mark(), answered);
		let asked = AtomicUsize::new(0);

		let generation = await_convergence(
			convergence_answers(vec![None, Some(2)], &asked),
			unreachable_on(&reach, 1, Uuid::from_u128(2)),
			async { Ok(()) },
			CONVERGENCE_POLL,
			CONVERGENCE_WAIT,
			std::future::pending(),
		)
		.await
		.unwrap();
		assert_eq!(generation, Some(2));
	}
}

/// A dry run over a remote root the cache has not finished listing plans nothing: the file the
/// listing has not reached yet would read as absent, and the plan would upload the local one over
/// it. Once the cache records the root converged, the same rows plan that upload.
#[tokio::test]
async fn a_dry_run_plans_nothing_against_a_remote_root_the_cache_has_not_converged() {
	let dir = tempfile::tempdir().unwrap();
	let root = dir.path().join("local");
	std::fs::create_dir(&root).unwrap();
	std::fs::write(root.join("a.txt"), "local").unwrap();
	let account = Uuid::from_u128(1);
	let remote_root = Uuid::from_u128(2);
	let cache = dir.path().join("cache.db");
	let mut state = CacheState::new_on_path(&cache, account);
	state
		.upsert_dirs([&cacheable_dir(remote_root, account, "pair")].into_iter())
		.unwrap();
	let client = Arc::new(offline_client());
	client.configure_cache(cache, |_| {}).await.unwrap();
	let engine = SyncEngine::open(client, dir.path().join("sync.db"))
		.await
		.unwrap();
	let (pair, _) = locked(&engine.control)
		.create_pair(root.to_str().unwrap(), remote_root, SyncMode::TwoWay)
		.unwrap();

	let refused = engine
		.plan_pair(pair)
		.await
		.expect_err("the cache has not converged the remote root");
	assert_eq!(refused.kind(), ErrorKind::StaleState, "{refused}");

	state.add_converged_roots(&[remote_root]).unwrap();
	let outcome = engine.plan_pair(pair).await.unwrap();
	assert_eq!(
		outcome
			.actions
			.iter()
			.map(|action| (action.kind.clone(), action.rel_path.as_str()))
			.collect::<Vec<_>>(),
		vec![(PlannedActionKind::UploadFile, "a.txt")]
	);
	drop((engine, state));
}

/// The remote root's `.filenignore` in [`dry_run_over_a_remote_rule_file`]'s cache.
const REMOTE_RULE_FILE: Uuid = Uuid::from_u128(3);

/// A dry run of a pair in `mode`, offline: the local tree is `local` (paths and contents), the
/// remote root holds the files `remote` names, `rule_body` is the body of the one among them that
/// is [`REMOTE_RULE_FILE`], handed over as the one the pair's last pass read so no server is asked
/// for it, and `rows` are the baseline. Answers the outcome, and how many stage numbers the read
/// took: the snapshot's, the plan's, one per walk of the tree, and the confirmation's where a row
/// awaits one.
async fn offline_dry_run(
	mode: SyncMode,
	local: &[(&str, &[u8])],
	remote: &[(Uuid, &str)],
	rule_body: Option<&str>,
	rows: &[BaselineEntry],
) -> (PlanOutcome, u64) {
	let dir = tempfile::tempdir().unwrap();
	let root = dir.path().join("local");
	std::fs::create_dir(&root).unwrap();
	for (path, contents) in local {
		std::fs::write(root.join(path), contents).unwrap();
	}
	let account = Uuid::from_u128(1);
	let remote_root = Uuid::from_u128(2);
	let cache = dir.path().join("cache.db");
	let mut state = CacheState::new_on_path(&cache, account);
	state
		.upsert_dirs([&cacheable_dir(remote_root, account, "pair")].into_iter())
		.unwrap();
	let files: Vec<_> = remote
		.iter()
		.map(|(uuid, name)| cacheable_file(*uuid, remote_root, name))
		.collect();
	state.upsert_files(files.iter()).unwrap();
	state.add_converged_roots(&[remote_root]).unwrap();
	let client = Arc::new(offline_client());
	client.configure_cache(cache, |_| {}).await.unwrap();
	let engine = SyncEngine::open(client, dir.path().join("sync.db"))
		.await
		.unwrap();
	let (pair, _) = locked(&engine.control)
		.create_pair(root.to_str().unwrap(), remote_root, mode)
		.unwrap();
	let store = engine.pair_store(pair).await.unwrap();
	let changes: Vec<BaselineChange<'_>> = rows.iter().map(BaselineChange::Upsert).collect();
	locked(&store).apply_changes(pair, &changes).unwrap();
	if let Some(body) = rule_body {
		engine
			.remote_rule_bodies
			.lock()
			.await
			.insert(pair, HashMap::from([(REMOTE_RULE_FILE, Arc::from(body))]));
	}

	let before = engine.stages.load(Ordering::Relaxed);
	let outcome = engine.plan_pair(pair).await.unwrap();
	let stages = engine.stages.load(Ordering::Relaxed) - before;
	drop((engine, store, state));
	(outcome, stages)
}

/// The ignored paths of `outcome`, each with its deciding line.
fn ignored_lines(outcome: PlanOutcome) -> Vec<(String, String)> {
	outcome
		.ignored
		.into_iter()
		.map(|ignored| (ignored.rel_path, ignored.pattern))
		.collect()
}

/// An [`offline_dry_run`] over a local tree holding `a.tmp`, `b.txt` and `local`, whose remote
/// root holds a `.filenignore` reading `*.tmp` and nothing else. Answers the paths the pass ignores,
/// each with its deciding line, and the stage numbers the read took.
async fn dry_run_over_a_remote_rule_file(
	mode: SyncMode,
	local: &[(&str, &str)],
	rows: &[BaselineEntry],
) -> (Vec<(String, String)>, u64) {
	let local: Vec<(&str, &[u8])> = [("a.tmp", "scratch"), ("b.txt", "kept")]
		.iter()
		.chain(local)
		.map(|(path, contents)| (*path, contents.as_bytes()))
		.collect();
	let (outcome, stages) = offline_dry_run(
		mode,
		&local,
		&[(REMOTE_RULE_FILE, FILENIGNORE)],
		Some("*.tmp\n"),
		rows,
	)
	.await;
	(ignored_lines(outcome), stages)
}

/// A two-way pair whose only `.filenignore` is the remote's walks its tree with that file's
/// rules: the walk a pushing pair starts before the remote is read matched with the user's
/// rules alone, so it is given up and the tree walked again.
#[tokio::test]
async fn a_two_way_walk_matches_with_a_rule_file_only_the_remote_holds() {
	let (ignored, stages) = dry_run_over_a_remote_rule_file(SyncMode::TwoWay, &[], &[]).await;
	assert_eq!(ignored, vec![("a.tmp".to_owned(), "*.tmp".to_owned())]);
	assert_eq!(stages, 4, "the snapshot, the plan and two walks");
}

/// So does a pair that only pushes, whose synced `.filenignore` the disk has lost: its rules
/// govern until that loss propagates.
#[tokio::test]
async fn a_push_only_walk_matches_with_a_synced_rule_file_the_disk_lost() {
	let synced = synced_file(
		".filenignore",
		REMOTE_RULE_FILE,
		Blake3Hash::from([1; 32]),
		6,
	);
	let (ignored, stages) =
		dry_run_over_a_remote_rule_file(SyncMode::LocalToRemote, &[], &[synced]).await;
	assert_eq!(ignored, vec![("a.tmp".to_owned(), "*.tmp".to_owned())]);
	// The row is a push the pass has yet to confirm, and the confirmation takes a number for
	// the stage it would make past a window.
	assert_eq!(
		stages, 5,
		"the confirmation, the snapshot, the plan and two walks"
	);
}

/// A pair whose `.filenignore` is on disk reads no remote copy, so the walk started before the
/// remote was read stands: the tree is walked once, with the rules on disk.
#[tokio::test]
async fn a_walk_with_its_rule_file_on_disk_walks_the_tree_once() {
	let (ignored, stages) =
		dry_run_over_a_remote_rule_file(SyncMode::TwoWay, &[(".filenignore", "b.*\n")], &[]).await;
	assert_eq!(ignored, vec![("b.txt".to_owned(), "b.*".to_owned())]);
	assert_eq!(stages, 3, "the snapshot, the plan and one walk");
}

/// The rules a migrated `excludeDotFiles` pair is given at its local root.
const DOT_FILES_RULES: &str = ".*\n!/.filenignore\n";

/// An [`offline_dry_run`] over a local tree of `local`, whose remote root holds `.env` and `a.txt`,
/// plus a `.filenignore` reading `remote_rules` where that is set. Answers the planned actions and
/// the ignored paths, each as a path and what was planned or which line hid it.
async fn dry_run_with_local_root_rules(
	mode: SyncMode,
	local: &[(&str, &[u8])],
	remote_rules: Option<&str>,
	rows: &[BaselineEntry],
) -> (Vec<String>, Vec<(String, String)>) {
	let mut remote = vec![
		(Uuid::from_u128(10), ".env"),
		(Uuid::from_u128(11), "a.txt"),
	];
	if remote_rules.is_some() {
		remote.push((REMOTE_RULE_FILE, FILENIGNORE));
	}
	let (outcome, _) = offline_dry_run(mode, local, &remote, remote_rules, rows).await;
	assert_eq!(outcome.refused, None);
	let actions = outcome
		.actions
		.iter()
		.chain(&outcome.held)
		.map(ToString::to_string)
		.collect();
	(actions, ignored_lines(outcome))
}

/// A pair that only pulls honours the local root `.filenignore` the remote does not hold: the dot
/// files it names stay on the remote, and the file itself is local configuration — a mirror does
/// not bin it as an extra, and nothing uploads it.
#[tokio::test]
async fn a_pull_only_pair_honours_a_local_root_rule_file_the_remote_lacks() {
	for mode in [SyncMode::RemoteToLocal, SyncMode::RemoteBackup] {
		let (actions, ignored) = dry_run_with_local_root_rules(
			mode,
			&[(FILENIGNORE, DOT_FILES_RULES.as_bytes())],
			None,
			&[],
		)
		.await;
		assert_eq!(actions, vec![r#"download file "a.txt""#], "{mode:?}");
		assert_eq!(
			ignored,
			vec![(".env".to_owned(), ".*".to_owned())],
			"{mode:?}"
		);
	}
}

/// Where the remote holds a root `.filenignore` too, both apply, the local one's lines deciding
/// first, and the remote one is not downloaded over the local one.
#[tokio::test]
async fn a_pull_only_pair_keeps_its_local_root_rule_file_beside_the_remote_one() {
	for mode in [SyncMode::RemoteToLocal, SyncMode::RemoteBackup] {
		let (actions, ignored) = dry_run_with_local_root_rules(
			mode,
			&[(FILENIGNORE, DOT_FILES_RULES.as_bytes())],
			Some("a.*\n!.env\n"),
			&[],
		)
		.await;
		assert_eq!(actions, Vec::<String>::new(), "{mode:?}");
		assert_eq!(
			ignored,
			vec![
				(".env".to_owned(), ".*".to_owned()),
				("a.txt".to_owned(), "a.*".to_owned()),
			],
			"{mode:?}"
		);
	}
}

/// A root `.filenignore` no row records that holds exactly the remote one's bytes — a pair migrated
/// from filen-sync, or removed and added again — is the remote file's copy, not local
/// configuration: it syncs as an ordinary file both sides hold, so a later edit of the remote rules
/// reaches it. Here the fixture's remote file is hashless and of another size, so no evidence
/// seeds a row and the remote copy is pulled over the local one.
#[tokio::test]
async fn a_pull_only_pair_syncs_an_unrecorded_root_rule_file_identical_to_the_remote_one() {
	for mode in [SyncMode::RemoteToLocal, SyncMode::RemoteBackup] {
		let (actions, ignored) = dry_run_with_local_root_rules(
			mode,
			&[(FILENIGNORE, DOT_FILES_RULES.as_bytes())],
			Some(DOT_FILES_RULES),
			&[],
		)
		.await;
		assert_eq!(
			actions,
			vec![
				r#"download file ".filenignore""#,
				r#"download file "a.txt""#
			],
			"{mode:?}"
		);
		assert_eq!(
			ignored,
			vec![(".env".to_owned(), ".*".to_owned())],
			"{mode:?}"
		);
	}
}

/// A root `.filenignore` a row records is the synced copy of the remote's, as before: the remote
/// copy's rules apply, and the copy on disk is no local configuration.
#[tokio::test]
async fn a_synced_root_rule_file_stays_the_remote_copy_in_a_pull_only_pair() {
	let synced = synced_file(FILENIGNORE, REMOTE_RULE_FILE, Blake3Hash::from([1; 32]), 6);
	let (actions, ignored) = dry_run_with_local_root_rules(
		SyncMode::RemoteBackup,
		&[(FILENIGNORE, DOT_FILES_RULES.as_bytes())],
		Some("a.*\n"),
		&[synced],
	)
	.await;
	assert!(
		actions.contains(&r#"download file ".env""#.to_owned()),
		"{actions:?}"
	);
	assert_eq!(ignored, vec![("a.txt".to_owned(), "a.*".to_owned())]);
}

/// A pair switched to a mode that pushes reads the same file as its root rule file, and uploads it
/// as an ordinary file.
#[tokio::test]
async fn a_pair_that_pushes_uploads_the_local_root_rule_file() {
	let (actions, ignored) = dry_run_with_local_root_rules(
		SyncMode::TwoWay,
		&[(FILENIGNORE, DOT_FILES_RULES.as_bytes())],
		None,
		&[],
	)
	.await;
	assert_eq!(
		actions,
		vec![r#"upload file ".filenignore""#, r#"download file "a.txt""#]
	);
	assert_eq!(ignored, vec![(".env".to_owned(), ".*".to_owned())]);
}

/// A local root rule file a pull-only pair cannot use blocks the whole tree, as any root rule file
/// does: nothing is pulled past rules that could not be read, and the file is not binned.
#[tokio::test]
async fn an_unusable_local_root_rule_file_blocks_a_pull_only_pair() {
	for mode in [SyncMode::RemoteToLocal, SyncMode::RemoteBackup] {
		let (actions, _) =
			dry_run_with_local_root_rules(mode, &[(FILENIGNORE, b".*\n\xff\n")], None, &[]).await;
		assert_eq!(actions, Vec::<String>::new(), "{mode:?}");
	}
}

/// The stamp a hashless remote file and its local copy share to the millisecond.
const SEED_STAMP: i64 = 1_700_000_000_123;

/// A hashed local file of 5 bytes, stamped [`SEED_STAMP`].
fn seed_local(rel: &str) -> LocalNode {
	LocalNode {
		rel_path: rel.to_string(),
		kind: NodeKind::File,
		size: 5,
		mtime_millis: SEED_STAMP,
		mtime_nanos: 0,
		content_hash: Some(hash(7)),
	}
}

/// What another client uploaded at `rel` with no BLAKE3: the size and stamp of [`seed_local`].
fn seed_remote(rel: &str, uuid: u128) -> RemoteNode {
	RemoteNode {
		content_hash: None,
		size: 5,
		modified_millis: SEED_STAMP,
		..remote_file(rel, Uuid::from_u128(uuid), hash(7), 5)
	}
}

/// [`prepared`] over `rows` as a store of its own holds them, read as a pass reads its rows, so its
/// seeding stage has somewhere to write; with that store.
fn prepared_on_store(
	mode: SyncMode,
	rows: Vec<BaselineEntry>,
	local: Vec<LocalNode>,
	remote: Vec<RemoteNode>,
) -> (BaselineStore, Prepared) {
	let store = BaselineStore::open_in_memory().unwrap();
	let (pair, _) = store.create_pair("/local", Uuid::nil(), mode).unwrap();
	for row in &rows {
		store.upsert_entry(pair, row).unwrap();
	}
	let mut prep = prepared(
		mode,
		rows.into_iter()
			.map(|row| (row.rel_path.clone(), row))
			.collect(),
		local,
		view(remote, Vec::new(), &[]),
		HashMap::new(),
	);
	prep.record.id = pair;
	prep.baseline = store.baseline(pair).unwrap();
	prep.tracked_at_start = prep.baseline.len();
	(store, prep)
}

/// Every action and conflict a screened pass plans at `path`.
fn planned_at(screened: &ResidentScreened, path: &str) -> Vec<String> {
	screened
		.decision
		.safe
		.iter()
		.chain(&screened.decision.held)
		.filter(|action| action.rel_path() == path)
		.map(|action| format!("{action:?}"))
		.chain(
			screened
				.conflicts
				.iter()
				.filter(|conflict| conflict.rel_path == path)
				.map(|conflict| format!("{conflict:?}")),
		)
		.collect()
}

/// A hashless remote file with the local copy's size and stamp is recorded as synced before the
/// pass plans, and then nothing is planned at it in any mode, where without the row every mode
/// plans a conflict or a transfer there. Seeded over a whole pass's staged sides, read off the
/// stage's index of hashless files; a second seeding finds nothing left to write.
#[test]
fn a_seeded_hashless_file_plans_nothing_in_every_mode() {
	for mode in MODES {
		let (store, mut unseeded) = prepared_on_store(
			mode,
			Vec::new(),
			vec![seed_local("a.bin")],
			vec![seed_remote("a.bin", 1)],
		);
		let control = reconcile_and_screen_resident(&unseeded, screen_state(&unseeded));
		assert!(
			!planned_at(&control, "a.bin").is_empty(),
			"{mode:?}: without a row the path is planned"
		);

		let (_stages, local, remote) =
			stage::staged_sides([seed_local("a.bin")], [seed_remote("a.bin", 1)], 2);
		unseeded.local_scan.nodes = local;
		unseeded.remote_view.nodes = remote;
		let mut prep = unseeded;
		let seeded = prep.seed_unhashed(&store).unwrap();
		assert_eq!(seeded.size_and_mtime, 1, "{mode:?}");
		assert!(prep.baseline.contains_key("a.bin"), "{mode:?}");
		let screened = reconcile_and_screen_resident(&prep, screen_state(&prep));
		assert_eq!(
			planned_at(&screened, "a.bin"),
			Vec::<String>::new(),
			"{mode:?}"
		);

		assert_eq!(
			prep.seed_unhashed(&store).unwrap(),
			SeedCounts::default(),
			"{mode:?}"
		);
		assert_eq!(store.entries(prep.record.id).unwrap().len(), 1, "{mode:?}");
	}
}

/// The rows a pass seeds are no history: the pass that writes its pair's first rows is still a
/// first sync, and the deletion it plans is still held for approval.
#[test]
fn seeding_a_first_sync_keeps_its_deletions_held() {
	let (store, mut prep) = prepared_on_store(
		SyncMode::LocalToRemote,
		Vec::new(),
		vec![seed_local("a.bin")],
		vec![
			seed_remote("a.bin", 1),
			remote_file("gone.bin", Uuid::from_u128(2), hash(3), 4),
		],
	);
	prep.record.delete_guard = DeleteGuard::default();
	assert_eq!(prep.seed_unhashed(&store).unwrap().total(), 1);
	assert!(!prep.baseline.is_empty());
	let state = screen_state(&prep);
	assert!(state.first_sync);
	assert_eq!(state.tracked, 0);
	let screened = reconcile_and_screen_resident(&prep, state);
	assert_eq!(
		screened.decision.reason,
		Some(GuardReason::FirstSyncWithDeletions { deletions: 1 })
	);
	assert_eq!(
		screened.decision.held,
		[SyncAction::TrashRemote {
			rel_path: "gone.bin".to_string(),
			kind: NodeKind::File,
			remote_uuid: Uuid::from_u128(2),
		}]
	);
}

/// A mirror pair whose first pass wrote one row before it stopped: `kept.bin` has its row, and
/// `gone.bin`, on the remote alone, is what a first sync must not delete unasked. The record is the
/// store's own, so it says whether a pass of the pair has completed.
fn after_a_first_pass_wrote_a_row() -> (BaselineStore, Prepared) {
	let (store, mut prep) = prepared_on_store(
		SyncMode::LocalToRemote,
		vec![file_row("kept.bin", Uuid::from_u128(1), hash(1))],
		vec![local_file("kept.bin", hash(1))],
		vec![
			remote_file("kept.bin", Uuid::from_u128(1), hash(1), 4),
			remote_file("gone.bin", Uuid::from_u128(2), hash(3), 4),
		],
	);
	prep.record = store.pair(prep.record.id).unwrap().unwrap();
	(store, prep)
}

/// What the next pass's guard does with the deletion `after_a_first_pass_wrote_a_row` plans.
fn next_pass_reason(store: &BaselineStore, mut prep: Prepared) -> Option<GuardReason> {
	prep.record = store.pair(prep.record.id).unwrap().unwrap();
	reconcile_and_screen_resident(&prep, screen_state(&prep))
		.decision
		.reason
}

/// A first pass cut short after it committed a row has not completed, so the pass after it is
/// still a first sync and still holds the deletion for approval, where reading "no rows" as the
/// first sync let it through under the guard's limit.
#[test]
fn an_interrupted_first_pass_keeps_the_next_pass_holding_its_deletions() {
	let (store, prep) = after_a_first_pass_wrote_a_row();
	let interrupted = SyncReport {
		interrupted: 1,
		..SyncReport::default()
	};
	assert!(!completes_first_pass(
		&prep,
		&screen_state(&prep),
		&interrupted
	));
	assert_eq!(
		next_pass_reason(&store, prep),
		Some(GuardReason::FirstSyncWithDeletions { deletions: 1 })
	);
}

/// A first pass whose deletions the guard held has not completed, however clean the rest of it
/// was: the pass after it plans the same deletion, and without approval it is still a first sync
/// and still holds it, where completing would have let it through under the guard's limit.
#[test]
fn a_first_pass_that_held_its_deletions_keeps_the_next_pass_holding_them() {
	let (store, prep) = after_a_first_pass_wrote_a_row();
	let state = screen_state(&prep);
	let first = reconcile_and_screen_resident(&prep, state);
	let reason = Some(GuardReason::FirstSyncWithDeletions { deletions: 1 });
	assert_eq!(first.decision.reason, reason);
	let held = SyncReport {
		guard: first.decision.reason,
		..SyncReport::default()
	};
	assert!(!completes_first_pass(&prep, &state, &held));
	assert_eq!(next_pass_reason(&store, prep), reason);
}

/// A first pass that completed cleanly and held nothing is recorded as such, and the pass after it
/// is no first sync: a deletion it plans (of an item the first pass did not see) is under the
/// default guard's limit and runs.
#[test]
fn a_clean_first_pass_that_held_nothing_lifts_the_hold_from_the_next_pass() {
	let (store, prep) = after_a_first_pass_wrote_a_row();
	assert!(completes_first_pass(
		&prep,
		&screen_state(&prep),
		&SyncReport::default()
	));
	store.mark_first_pass_completed(prep.record.id).unwrap();
	assert_eq!(next_pass_reason(&store, prep), None);
}

/// A pair that tracks nothing at the start of a pass has no established relationship to read a
/// deletion against, whatever its record says: a mirror whose source is empty, or whose first pass
/// found both sides empty, still holds every deletion it plans for approval.
#[test]
fn a_pair_that_tracks_nothing_stays_a_first_sync_past_its_first_pass() {
	let (store, mut prep) = prepared_on_store(
		SyncMode::RemoteToLocal,
		Vec::new(),
		vec![local_file("kept.bin", hash(1))],
		Vec::new(),
	);
	store.mark_first_pass_completed(prep.record.id).unwrap();
	prep.record = store.pair(prep.record.id).unwrap().unwrap();
	prep.record.delete_guard = DeleteGuard::default();
	assert!(prep.record.first_pass_completed);
	let state = screen_state(&prep);
	assert!(state.first_sync);
	assert_eq!(
		reconcile_and_screen_resident(&prep, state).decision.reason,
		Some(GuardReason::FirstSyncWithDeletions { deletions: 1 })
	);
}

/// Which passes complete a first pass. Each of the shortfalls below leaves it a first sync, and so
/// do held first-sync deletions; conflicts and failed paths do not, since either can stand for as
/// long as the pair does.
#[test]
fn a_first_pass_completes_only_when_nothing_cut_it_short_or_made_its_read_untrustworthy() {
	let (_store, prep) = after_a_first_pass_wrote_a_row();
	let state = screen_state(&prep);
	for (label, report) in [
		(
			"refused",
			SyncReport {
				refused: Some(RefuseReason::LocalCollision),
				..SyncReport::default()
			},
		),
		(
			"paused",
			SyncReport {
				paused: true,
				..SyncReport::default()
			},
		),
		(
			"interrupted",
			SyncReport {
				interrupted: 2,
				..SyncReport::default()
			},
		),
		(
			"no drive lock",
			SyncReport {
				lock_failed: Some(lock_failure()),
				..SyncReport::default()
			},
		),
		(
			"a full side",
			SyncReport {
				halted: Some(crate::sync_engine::HaltReason::LocalStorageFull),
				halted_by: Some(apply_support::halt_failure(
					crate::sync_engine::HaltReason::LocalStorageFull,
				)),
				..SyncReport::default()
			},
		),
		(
			"a record not written",
			SyncReport {
				store_failed: Some(apply::StoreFailure::record_not_written(
					&apply_support::failure(
						"a.txt",
						SyncFailureStep::Upload,
						ErrorKind::IO,
						"disk I/O error",
					),
				)),
				..SyncReport::default()
			},
		),
	] {
		assert!(
			!completes_first_pass(&prep, &state, &report),
			"{label} completed the first pass"
		);
	}

	for (label, state) in [
		(
			"an incomplete scan",
			guard::ScreenState {
				scan_complete: false,
				..state
			},
		),
		(
			"an unconverged remote",
			guard::ScreenState {
				remote: guard::RemoteEvidence::Unconverged,
				..state
			},
		),
		(
			"an emptied remote",
			guard::ScreenState {
				remote: guard::RemoteEvidence::Emptied,
				..state
			},
		),
	] {
		assert!(
			!completes_first_pass(&prep, &state, &SyncReport::default()),
			"{label} completed the first pass"
		);
	}

	let mut scoped = after_a_first_pass_wrote_a_row().1;
	scoped.read = PassRead::Scoped(BTreeSet::from(["kept.bin".to_string()]));
	assert!(
		!completes_first_pass(&scoped, &state, &SyncReport::default()),
		"a change-scoped read completed the first pass"
	);

	let settled = SyncReport {
		held: vec![PlannedAction {
			kind: PlannedActionKind::TrashRemote,
			rel_path: "gone.bin".to_string(),
			node: PlannedNodeKind::File,
			size: Some(4),
			transfer: None,
		}],
		guard: Some(GuardReason::FirstSyncWithDeletions { deletions: 1 }),
		conflicts: vec![PlannedConflict {
			rel_path: "c.bin".to_string(),
			local: None,
			remote: None,
			reason: ConflictReason::Diverged,
		}],
		failed_paths: vec![failed_path("a.bin", "boom")],
		failures: vec![apply_support::failure(
			"a.bin",
			SyncFailureStep::Upload,
			ErrorKind::Internal,
			"boom",
		)],
		..SyncReport::default()
	};
	assert!(
		!completes_first_pass(&prep, &state, &settled),
		"a pass holding first-sync deletions completed the first pass"
	);
	let settled = SyncReport {
		held: Vec::new(),
		guard: None,
		..settled
	};
	assert!(completes_first_pass(&prep, &state, &settled));
}

/// A mirror whose source is empty: every item of its destination is a deletion the pair never
/// saw propagate. Its first pass holds them, so it completes no first pass, and every pass after it
/// holds them again, unapproved, where completing would have let the second delete all eight under
/// the guard's floor of 10.
#[test]
fn a_mirror_with_an_empty_source_holds_its_destination_on_every_pass() {
	let local: Vec<_> = (0..8)
		.map(|n| local_file(&format!("mine-{n}.bin"), hash(1)))
		.collect();
	let (store, mut prep) =
		prepared_on_store(SyncMode::RemoteToLocal, Vec::new(), local, Vec::new());
	let held = Some(GuardReason::FirstSyncWithDeletions { deletions: 8 });
	for pass in 1..=3 {
		prep.record = store.pair(prep.record.id).unwrap().unwrap();
		prep.record.delete_guard = DeleteGuard::default();
		let state = screen_state(&prep);
		let screened = reconcile_and_screen_resident(&prep, state);
		assert_eq!(screened.decision.reason, held, "pass {pass}");
		assert_eq!(screened.decision.held.len(), 8, "pass {pass}");
		let report = SyncReport {
			guard: screened.decision.reason,
			..SyncReport::default()
		};
		if completes_first_pass(&prep, &state, &report) {
			store.mark_first_pass_completed(prep.record.id).unwrap();
		}
	}
	assert!(
		!store
			.pair(prep.record.id)
			.unwrap()
			.unwrap()
			.first_pass_completed
	);
}

/// The remote root of an [`offline_pair`].
const OFFLINE_ROOT: Uuid = Uuid::from_u128(2);

/// A pair in `mode` that ONE pass runs on offline: its local root (in `dir`) holds the files
/// `local` names, and its remote root, which the cache holds converged at a watermark, is empty.
/// The pass gets as far as applying nothing without asking a server, under the default delete
/// guard `create_pair` starts it on; one that applies anything resolves the remote root first,
/// which an offline client cannot. Only one: the pass asks the cache to subscribe the root, and
/// the cache worker that spawns to answer starts a resync, which stops it holding the root
/// converged.
async fn offline_pair(
	dir: &Path,
	mode: SyncMode,
	local: &[&str],
) -> (SyncEngine, PairId, CacheState) {
	let root = dir.join("local");
	std::fs::create_dir(&root).unwrap();
	for path in local {
		std::fs::write(root.join(path), "local").unwrap();
	}
	let account = Uuid::from_u128(1);
	let cache = dir.join("cache.db");
	let mut state = CacheState::new_on_path(&cache, account);
	state
		.upsert_dirs([&cacheable_dir(OFFLINE_ROOT, account, "pair")].into_iter())
		.unwrap();
	state.add_converged_roots(&[OFFLINE_ROOT]).unwrap();
	state.set_watermark(1).unwrap();
	let client = Arc::new(offline_client());
	client.configure_cache(cache, |_| {}).await.unwrap();
	let engine = SyncEngine::open(client, dir.join("sync.db")).await.unwrap();
	let (pair, _) = locked(&engine.control)
		.create_pair(root.to_str().unwrap(), OFFLINE_ROOT, mode)
		.unwrap();
	(engine, pair, state)
}

/// Whether the engine's record of `pair` says a pass of it has completed.
fn first_pass_recorded(engine: &SyncEngine, pair: PairId) -> bool {
	locked(&engine.control)
		.pair(pair)
		.unwrap()
		.unwrap()
		.first_pass_completed
}

/// Eight local files a mirror from an empty remote would delete.
const EIGHT: [&str; 8] = [
	"mine-0.bin",
	"mine-1.bin",
	"mine-2.bin",
	"mine-3.bin",
	"mine-4.bin",
	"mine-5.bin",
	"mine-6.bin",
	"mine-7.bin",
];

/// What the guard held a pass of `pair` for, the pass run to its end: the reason and the number
/// of held deletions.
async fn held_by_a_pass(engine: &SyncEngine, pair: PairId) -> (Option<GuardReason>, usize) {
	let report = engine
		.sync_once(pair)
		.await
		.expect("a pass that applies nothing needs no server");
	(report.guard.clone(), report.held_deletions())
}

/// A real pass whose first-sync deletions the guard held records no completed first pass.
#[tokio::test]
async fn a_pass_holding_first_sync_deletions_records_no_first_pass() {
	let dir = tempfile::tempdir().unwrap();
	let (engine, pair, _cache) = offline_pair(dir.path(), SyncMode::RemoteToLocal, &EIGHT).await;

	assert_eq!(
		held_by_a_pass(&engine, pair).await,
		(
			Some(GuardReason::FirstSyncWithDeletions { deletions: 8 }),
			8
		)
	);
	assert!(!first_pass_recorded(&engine, pair));
}

/// A real pass of a pair recorded past its first pass, which tracks nothing (both sides were
/// empty), is still a first sync: the destination populated since is held, not deleted.
#[tokio::test]
async fn a_pair_that_tracks_nothing_holds_its_destination_after_its_first_pass() {
	let dir = tempfile::tempdir().unwrap();
	let (engine, pair, _cache) = offline_pair(dir.path(), SyncMode::RemoteToLocal, &EIGHT).await;
	locked(&engine.control)
		.mark_first_pass_completed(pair)
		.unwrap();

	assert_eq!(
		held_by_a_pass(&engine, pair).await,
		(
			Some(GuardReason::FirstSyncWithDeletions { deletions: 8 }),
			8
		)
	);
}

/// The marker is the engine's record of a pass: a dry run plans without passing and a paused pair
/// runs no pass, so neither records one, and the clean pass after them does.
#[tokio::test]
async fn only_a_clean_pass_records_the_first_pass() {
	let dir = tempfile::tempdir().unwrap();
	let (engine, pair, _cache) = offline_pair(dir.path(), SyncMode::TwoWay, &[]).await;

	engine.plan_pair(pair).await.unwrap();
	assert!(!first_pass_recorded(&engine, pair), "a dry run recorded it");

	engine.pause_pair(pair).await.unwrap();
	assert!(engine.sync_once(pair).await.unwrap().paused);
	assert!(
		!first_pass_recorded(&engine, pair),
		"a paused pass recorded it"
	);

	engine.resume_pair(pair).await.unwrap();
	assert_eq!(held_by_a_pass(&engine, pair).await, (None, 0));
	assert!(
		first_pass_recorded(&engine, pair),
		"the clean pass did not record it"
	);
}

/// The rows are read again once seeded, and the confirmation the pass made of a push of its own is
/// put back on them: the confirmed row still reads as agreed, which the store's rows alone do not
/// say until the pass persists it.
#[test]
fn the_confirmations_a_pass_made_survive_its_seeding() {
	let pushed = BaselineEntry {
		agreed_hash: None,
		..file_row("pushed.bin", Uuid::from_u128(5), hash(4))
	};
	let (store, mut prep) = prepared_on_store(
		SyncMode::TwoWay,
		vec![pushed.clone()],
		vec![seed_local("a.bin"), local_file("pushed.bin", hash(4))],
		vec![
			seed_remote("a.bin", 1),
			remote_file("pushed.bin", Uuid::from_u128(5), hash(4), 4),
		],
	);
	let confirmed = Confirmed::Held(vec![BaselineEntry {
		agreed_hash: Some(hash(4)),
		..pushed
	}]);
	prep.baseline.confirm(&confirmed);
	prep.confirmed = confirmed;
	assert!(!prep.baseline.any_unconfirmed());

	assert_eq!(prep.seed_unhashed(&store).unwrap().total(), 1);
	assert!(prep.baseline.contains_key("a.bin"));
	assert_eq!(
		prep.baseline.get("pushed.bin").unwrap().agreed_hash,
		Some(hash(4))
	);
	assert!(!prep.baseline.any_unconfirmed());
	assert!(
		store.baseline(prep.record.id).unwrap().any_unconfirmed(),
		"the store's own rows still await the confirmation"
	);
}

/// A pass seeds no path of a name collision, on either side, nor one folding like one; the plain
/// file beside them is recorded as before.
#[test]
fn a_pass_seeds_no_colliding_path() {
	let paths = ["a.bin", "B.bin", "plain.bin"];
	let (store, mut prep) = prepared_on_store(
		SyncMode::TwoWay,
		Vec::new(),
		paths.iter().map(|path| seed_local(path)).collect(),
		paths
			.iter()
			.zip(1..)
			.map(|(path, uuid)| seed_remote(path, uuid))
			.collect(),
	);
	prep.local_scan.collisions = BTreeSet::from(["A.bin".to_string(), "a.bin".to_string()]);
	prep.remote_view.collisions = BTreeSet::from(["b.bin".to_string(), "b.BIN".to_string()]);
	assert_eq!(prep.seed_unhashed(&store).unwrap().total(), 1);
	let seeded: Vec<String> = store
		.entries(prep.record.id)
		.unwrap()
		.into_iter()
		.map(|row| row.rel_path)
		.collect();
	assert_eq!(seeded, ["plain.bin"]);
}

/// A change-scoped pass seeds the paths it decides, and leaves a rowless path it does not decide to
/// the pass that does.
#[test]
fn a_scoped_pass_seeds_only_the_paths_it_decides() {
	let (store, mut prep) = prepared_on_store(
		SyncMode::TwoWay,
		vec![file_row("kept.bin", Uuid::from_u128(9), hash(1))],
		vec![seed_local("a.bin"), seed_local("b.bin")],
		vec![seed_remote("a.bin", 1), seed_remote("b.bin", 2)],
	);
	prep.read = PassRead::Scoped(BTreeSet::from(["a.bin".to_string()]));
	assert_eq!(prep.seed_unhashed(&store).unwrap().total(), 1);
	assert!(prep.baseline.contains_key("a.bin"));
	assert!(!prep.baseline.contains_key("b.bin"));
	assert_eq!(prep.tracked_at_start, 1);
	assert_eq!(screen_state(&prep).tracked, 1);
}

/// A pass seeds only a path it acts on: not one under a remote path the cache shows mid-transition,
/// one with a failure streak, one under a directory whose ignore rules it could not read, or a
/// remote item it cannot sync. Only the plain file beside them is recorded.
#[test]
fn a_pass_seeds_no_path_it_holds_or_blocks() {
	let paths = [
		"held/a.bin",
		"failing.bin",
		"blocked/c.bin",
		"unknown.bin",
		"plain.bin",
	];
	let (store, mut prep) = prepared_on_store(
		SyncMode::TwoWay,
		Vec::new(),
		paths.iter().map(|path| seed_local(path)).collect(),
		paths
			.iter()
			.zip(1..)
			.map(|(path, uuid)| seed_remote(path, uuid))
			.collect(),
	);
	prep.holds.held_remote = BTreeSet::from(["held".to_string()]);
	prep.failures = HashMap::from([("failing.bin".to_string(), failure(9, 0))]);
	prep.facts.ignore_blocked = BTreeSet::from(["blocked".to_string()]);
	prep.facts.unknown_remote = BTreeMap::from([(
		"unknown.bin".to_string(),
		UnsyncableReason::RemoteUndecodable,
	)]);
	assert_eq!(prep.seed_unhashed(&store).unwrap().total(), 1);
	let seeded: Vec<String> = store
		.entries(prep.record.id)
		.unwrap()
		.into_iter()
		.map(|row| row.rel_path)
		.collect();
	assert_eq!(seeded, ["plain.bin"]);
}

/// A pass whose remote ignore rules for the whole pair could not be used acts on nothing, and seeds
/// nothing either.
#[test]
fn a_pass_with_the_whole_pair_ignore_blocked_seeds_nothing() {
	let (store, mut prep) = prepared_on_store(
		SyncMode::TwoWay,
		Vec::new(),
		vec![seed_local("a.bin"), seed_local("dir/b.bin")],
		vec![seed_remote("a.bin", 1), seed_remote("dir/b.bin", 2)],
	);
	prep.remote_blocked = BTreeSet::from([String::new()]);
	assert_eq!(prep.seed_unhashed(&store).unwrap(), SeedCounts::default());
	assert_eq!(store.entries(prep.record.id).unwrap(), []);
}

/// Every transfer a screened pass plans, safe or held.
fn transfers(screened: &ResidentScreened) -> Vec<&SyncAction> {
	screened
		.decision
		.safe
		.iter()
		.chain(&screened.decision.held)
		.filter(|action| {
			matches!(
				action,
				SyncAction::UploadFile { .. } | SyncAction::DownloadFile { .. }
			)
		})
		.collect()
}

/// The path of every conflict a screened pass holds.
fn conflict_paths(screened: &ResidentScreened) -> Vec<&str> {
	screened
		.conflicts
		.iter()
		.map(|conflict| conflict.rel_path.as_str())
		.collect()
}

/// Whether two of `pair`'s rows in `store` record one remote uuid or one lineage.
fn rows_share_a_remote_item(store: &BaselineStore, pair: PairId) -> bool {
	let rows = store.entries(pair).unwrap();
	let uuids: HashSet<Uuid> = rows.iter().filter_map(|row| row.remote_uuid).collect();
	let lineages: HashSet<StableUuid> = rows
		.iter()
		.filter_map(|row| row.remote_stable_uuid)
		.collect();
	uuids.len() != rows.iter().filter(|row| row.remote_uuid.is_some()).count()
		|| lineages.len()
			!= rows
				.iter()
				.filter(|row| row.remote_stable_uuid.is_some())
				.count()
}

/// A directory renamed the same way on both sides, holding a hashless file: the file's row under
/// the old name still records its remote item, so nothing is seeded under the new name. The pass
/// plans what it planned before the seeding stage existed: no transfer, and the file under the new
/// name held as a conflict, the planner pairing no rename of a hashless file made on both sides.
#[test]
fn seeding_under_a_directory_renamed_on_both_sides_transfers_nothing() {
	let (dir, file) = (Uuid::from_u128(20), Uuid::from_u128(21));
	let (store, mut prep) = prepared_on_store(
		SyncMode::TwoWay,
		vec![
			dir_row("old", dir),
			BaselineEntry {
				size: Some(5),
				local_mtime: Some(SEED_STAMP),
				remote_modified: Some(SEED_STAMP),
				..file_row("old/f.bin", file, hash(7))
			},
		],
		vec![local_dir("new"), seed_local("new/f.bin")],
		vec![remote_dir("new", dir), seed_remote("new/f.bin", 21)],
	);
	assert_eq!(prep.seed_unhashed(&store).unwrap(), SeedCounts::default());
	assert!(!rows_share_a_remote_item(&store, prep.record.id));
	prep.fold_dir_moves().unwrap();
	let screened = reconcile_and_screen_resident(&prep, screen_state(&prep));
	assert_eq!(transfers(&screened), Vec::<&SyncAction>::new());
	assert_eq!(conflict_paths(&screened), ["new/f.bin"]);
}

/// A hashless file renamed the same way on both sides, read by a change-scoped pass that decides
/// both names: the row at the old name still records the file's remote item, so the new name is
/// not seeded as a second row for it — the shape the directory-move fold refuses to read — and the
/// rename is left to the planner, which holds the new name as a conflict and transfers nothing, as
/// it did before the seeding stage existed.
#[test]
fn a_scoped_pass_does_not_seed_a_file_renamed_on_both_sides() {
	let file = Uuid::from_u128(21);
	let (store, mut prep) = prepared_on_store(
		SyncMode::TwoWay,
		vec![BaselineEntry {
			size: Some(5),
			local_mtime: Some(SEED_STAMP),
			remote_modified: Some(SEED_STAMP),
			..file_row("a.bin", file, hash(7))
		}],
		vec![seed_local("b.bin")],
		vec![seed_remote("b.bin", 21)],
	);
	prep.read = PassRead::Scoped(BTreeSet::from(["a.bin".to_string(), "b.bin".to_string()]));
	assert_eq!(prep.seed_unhashed(&store).unwrap(), SeedCounts::default());
	assert!(!rows_share_a_remote_item(&store, prep.record.id));
	prep.fold_dir_moves().unwrap();
	let screened = reconcile_and_screen_resident(&prep, screen_state(&prep));
	assert_eq!(transfers(&screened), Vec::<&SyncAction>::new());
	assert_eq!(conflict_paths(&screened), ["b.bin"]);
}

/// A [`seed_local`] touched after its remote was stamped, so the stamps alone are no evidence.
fn touched_local(rel: &str) -> LocalNode {
	LocalNode {
		mtime_millis: SEED_STAMP + 5000,
		..seed_local(rel)
	}
}

/// Import a filen-sync state into `pair` that lists each of `files` — path and remote version — as
/// synced at the size and mtime of [`touched_local`].
fn import_touched(store: &BaselineStore, pair: PairId, files: &[(&str, u128)]) {
	store
		.replace_legacy_synced::<rusqlite::Error>(pair, |put| {
			for &(rel_path, uuid) in files {
				let raw = format!("/{rel_path}");
				let item = |side| LegacyItem {
					rel_path,
					raw: &raw,
					is_file: true,
					size: Some(5),
					side,
				};
				put(&item(LegacySide::Remote {
					uuid: Some(Uuid::from_u128(uuid)),
				}))?;
				put(&item(LegacySide::Local {
					mtime: Some(SEED_STAMP + 5000),
				}))?;
			}
			Ok(())
		})
		.unwrap();
}

/// A hashless remote file whose local copy was touched after the remote was stamped, so the stamps
/// alone are no evidence: planned in every mode without more, and recorded as synced, with nothing
/// planned at it, once the pair's imported filen-sync state lists that version at the local size
/// and mtime.
#[test]
fn a_hashless_file_the_imported_state_lists_plans_nothing_in_every_mode() {
	let touched = touched_local("a.bin");
	for mode in MODES {
		let (store, mut prep) = prepared_on_store(
			mode,
			Vec::new(),
			vec![touched.clone()],
			vec![seed_remote("a.bin", 1)],
		);
		assert_eq!(
			prep.seed_unhashed(&store).unwrap(),
			SeedCounts::default(),
			"{mode:?}"
		);
		assert!(
			!planned_at(
				&reconcile_and_screen_resident(&prep, screen_state(&prep)),
				"a.bin"
			)
			.is_empty(),
			"{mode:?}: without the import the path is planned"
		);

		import_touched(&store, prep.record.id, &[("a.bin", 1)]);
		let seeded = prep.seed_unhashed(&store).unwrap();
		assert_eq!(seeded.imported, 1, "{mode:?}");
		assert_eq!(seeded.total(), 1, "{mode:?}");
		let row = prep.baseline.get("a.bin").unwrap();
		assert_eq!(row.local_mtime, Some(SEED_STAMP + 5000), "{mode:?}");
		assert_eq!(row.remote_modified, Some(SEED_STAMP), "{mode:?}");
		let screened = reconcile_and_screen_resident(&prep, screen_state(&prep));
		assert_eq!(
			planned_at(&screened, "a.bin"),
			Vec::<String>::new(),
			"{mode:?}"
		);
	}
}

/// A change-scoped pass weighs the imported state at the paths it decides: the one it decides is
/// recorded as synced and planned nothing, and the one it does not decide is left without a row
/// for the pass that does.
#[test]
fn a_scoped_pass_seeds_from_the_imported_state_only_the_paths_it_decides() {
	let (store, mut prep) = prepared_on_store(
		SyncMode::TwoWay,
		Vec::new(),
		vec![touched_local("a.bin"), touched_local("b.bin")],
		vec![seed_remote("a.bin", 1), seed_remote("b.bin", 2)],
	);
	import_touched(&store, prep.record.id, &[("a.bin", 1), ("b.bin", 2)]);
	prep.read = PassRead::Scoped(BTreeSet::from(["a.bin".to_string()]));
	assert_eq!(
		prep.seed_unhashed(&store).unwrap(),
		SeedCounts {
			imported: 1,
			empty: 0,
			size_and_mtime: 0,
		}
	);
	assert!(prep.baseline.contains_key("a.bin"));
	assert!(!prep.baseline.contains_key("b.bin"));
	assert_eq!(store.entry(prep.record.id, "b.bin").unwrap(), None);
	let screened = reconcile_and_screen_resident(&prep, screen_state(&prep));
	assert_eq!(planned_at(&screened, "a.bin"), Vec::<String>::new());
}

/// [`prepared_on_store`] over a whole read of `local` and `remote` as a pass stages them, so the
/// seeding stage reads its candidates off the stage's index of hashless files; with that store
/// and the directory holding the stages.
fn staged_on_store(
	mode: SyncMode,
	local: Vec<LocalNode>,
	remote: Vec<RemoteNode>,
) -> (BaselineStore, Prepared, tempfile::TempDir) {
	let (store, mut prep) = prepared_on_store(mode, Vec::new(), local.clone(), remote.clone());
	let (stages, local, remote) = stage::staged_sides(local, remote, 2);
	prep.local_scan.nodes = local;
	prep.remote_view.nodes = remote;
	(store, prep, stages)
}

/// A dry run weighs a hashless file by the evidence a pass weighs it by, and plans nothing at one a
/// pass would record as synced, in every mode — from the row the pass would write, held in the dry
/// run's own view of the rows: the store gains none, and the read is still a first sync.
#[test]
fn a_dry_run_plans_nothing_at_a_hashless_file_a_pass_would_seed_and_writes_no_row() {
	for mode in MODES {
		let (store, mut prep, _stages) = staged_on_store(
			mode,
			vec![seed_local("a.bin")],
			vec![seed_remote("a.bin", 1)],
		);
		assert_eq!(
			prep.preview_unhashed(&store).unwrap(),
			SeedCounts {
				imported: 0,
				empty: 0,
				size_and_mtime: 1,
			},
			"{mode:?}"
		);
		assert_eq!(
			prep.baseline.get("a.bin"),
			Some(seed::seeded_row(
				"a.bin",
				&seed_local("a.bin"),
				&seed_remote("a.bin", 1)
			)),
			"{mode:?}"
		);
		let state = screen_state(&prep);
		assert!(state.first_sync, "{mode:?}");
		assert_eq!(state.tracked, 0, "{mode:?}");
		assert_eq!(
			planned_at(&reconcile_and_screen_resident(&prep, state), "a.bin"),
			Vec::<String>::new(),
			"{mode:?}"
		);
		assert_eq!(store.entries(prep.record.id).unwrap(), [], "{mode:?}");
	}
}

/// A dry run weighs the pair's imported filen-sync state too: a hashless file whose stamps say
/// nothing, but which that state lists at the remote's version and the local size and mtime, is
/// planned nothing, and neither the store's rows nor the imported state change.
#[test]
fn a_dry_run_plans_nothing_at_a_hashless_file_the_imported_state_lists() {
	for mode in MODES {
		let (store, mut prep, _stages) = staged_on_store(
			mode,
			vec![touched_local("a.bin")],
			vec![seed_remote("a.bin", 1)],
		);
		import_touched(&store, prep.record.id, &[("a.bin", 1)]);
		assert_eq!(
			prep.preview_unhashed(&store).unwrap(),
			SeedCounts {
				imported: 1,
				empty: 0,
				size_and_mtime: 0,
			},
			"{mode:?}"
		);
		assert_eq!(
			planned_at(
				&reconcile_and_screen_resident(&prep, screen_state(&prep)),
				"a.bin"
			),
			Vec::<String>::new(),
			"{mode:?}"
		);
		assert_eq!(store.entries(prep.record.id).unwrap(), [], "{mode:?}");
		assert_eq!(
			store.legacy_synced_count(prep.record.id).unwrap(),
			1,
			"{mode:?}"
		);
	}
}

/// Where the evidence does not hold — the stamps differ and the imported state lists another
/// remote version — a dry run still plans the path, as the pass after it will: a conflict in
/// two-way, a transfer in the one-way modes.
#[test]
fn a_dry_run_still_plans_a_hashless_file_the_evidence_does_not_hold_for() {
	for mode in MODES {
		let (store, mut prep, _stages) = staged_on_store(
			mode,
			vec![touched_local("a.bin")],
			vec![seed_remote("a.bin", 1)],
		);
		import_touched(&store, prep.record.id, &[("a.bin", 2)]);
		assert_eq!(
			prep.preview_unhashed(&store).unwrap(),
			SeedCounts::default(),
			"{mode:?}"
		);
		assert!(!prep.baseline.contains_key("a.bin"), "{mode:?}");
		let screened = reconcile_and_screen_resident(&prep, screen_state(&prep));
		if mode == SyncMode::TwoWay {
			assert_eq!(conflict_paths(&screened), ["a.bin"]);
		} else {
			assert_eq!(transfers(&screened).len(), 1, "{mode:?}");
		}
	}
}

/// A dry run weighs nothing at a path whose name collides with a twin, as the pass seeds nothing
/// there.
#[test]
fn a_dry_run_weighs_nothing_at_a_colliding_path() {
	let (store, mut prep, _stages) = staged_on_store(
		SyncMode::TwoWay,
		vec![seed_local("a.bin")],
		vec![seed_remote("a.bin", 1)],
	);
	prep.local_scan.collisions = BTreeSet::from(["A.bin".to_string(), "a.bin".to_string()]);
	assert_eq!(
		prep.preview_unhashed(&store).unwrap(),
		SeedCounts::default()
	);
	assert!(prep.baseline.is_empty());
}

/// A dry run reads the rows it would seed over the confirmations the pass made, which stay on the
/// rows it already had.
#[test]
fn the_confirmations_a_dry_run_made_survive_its_seeding() {
	let pushed = BaselineEntry {
		agreed_hash: None,
		..file_row("pushed.bin", Uuid::from_u128(5), hash(4))
	};
	let (store, mut prep) = prepared_on_store(
		SyncMode::TwoWay,
		vec![pushed.clone()],
		vec![seed_local("a.bin"), local_file("pushed.bin", hash(4))],
		vec![
			seed_remote("a.bin", 1),
			remote_file("pushed.bin", Uuid::from_u128(5), hash(4), 4),
		],
	);
	prep.baseline.confirm(&Confirmed::Held(vec![BaselineEntry {
		agreed_hash: Some(hash(4)),
		..pushed
	}]));
	assert_eq!(prep.preview_unhashed(&store).unwrap().total(), 1);
	assert!(prep.baseline.contains_key("a.bin"));
	assert_eq!(
		prep.baseline.get("pushed.bin").unwrap().agreed_hash,
		Some(hash(4))
	);
	assert_eq!(prep.baseline.len(), 2);
	assert_eq!(store.entries(prep.record.id).unwrap().len(), 1);
}

/// A remote file's size and `lastModified` as [`cacheable_file`] caches one, with no BLAKE3.
const CACHED_SIZE: u64 = 7;
const CACHED_STAMP: i64 = 1_234;

/// An engine with a fresh two-way pair and no rows, whose local root holds `a.bin`, [`CACHED_SIZE`]
/// bytes stamped `local_mtime` past the epoch, and whose remote root holds a hashless `a.bin` as
/// [`cacheable_file`] caches one: what a pair migrated from filen-sync reads first. Offline: the
/// remote is the cache's rows. With the directory everything is in and the cache, which must
/// outlive the engine's reads.
async fn engine_over_a_hashless_file(
	local_mtime: Duration,
) -> (tempfile::TempDir, SyncEngine, PairId, CacheState) {
	let dir = tempfile::tempdir().unwrap();
	let root = dir.path().join("local");
	std::fs::create_dir(&root).unwrap();
	let file = root.join("a.bin");
	std::fs::write(&file, [b'x'; 7]).unwrap();
	std::fs::File::options()
		.write(true)
		.open(&file)
		.unwrap()
		.set_modified(std::time::UNIX_EPOCH + local_mtime)
		.unwrap();
	let account = Uuid::from_u128(1);
	let remote_root = Uuid::from_u128(2);
	let cache = dir.path().join("cache.db");
	let mut state = CacheState::new_on_path(&cache, account);
	state
		.upsert_dirs([&cacheable_dir(remote_root, account, "pair")].into_iter())
		.unwrap();
	let remote = cacheable_file(Uuid::from_u128(3), remote_root, "a.bin");
	assert_eq!(
		(remote.size, remote.last_modified.timestamp_millis()),
		(CACHED_SIZE, CACHED_STAMP)
	);
	state.upsert_files([&remote].into_iter()).unwrap();
	state.add_converged_roots(&[remote_root]).unwrap();
	let client = Arc::new(offline_client());
	client.configure_cache(cache, |_| {}).await.unwrap();
	let engine = SyncEngine::open(client, dir.path().join("sync.db"))
		.await
		.unwrap();
	let (pair, _) = locked(&engine.control)
		.create_pair(root.to_str().unwrap(), remote_root, SyncMode::TwoWay)
		.unwrap();
	(dir, engine, pair, state)
}

/// The paths `pair`'s rows are at, as its store holds them.
async fn stored_paths(engine: &SyncEngine, pair: PairId) -> Vec<String> {
	let store = engine.pair_store(pair).await.unwrap();
	locked(&store)
		.entries(pair)
		.unwrap()
		.into_iter()
		.map(|row| row.rel_path)
		.collect()
}

/// [`CACHED_STAMP`] plus `millis`, as a time past the epoch.
fn cached_stamp_plus(millis: u64) -> Duration {
	Duration::from_millis(u64::try_from(CACHED_STAMP).unwrap() + millis)
}

/// `plan_pair` over [`engine_over_a_hashless_file`] with the local copy stamped `local_mtime`
/// plans nothing and writes no row, and the pass after it records the row.
async fn assert_dry_run_plans_what_the_first_pass_records(local_mtime: Duration) {
	let (_dir, engine, pair, _cache) = engine_over_a_hashless_file(local_mtime).await;
	let outcome = engine.plan_pair(pair).await.unwrap();
	assert_eq!(outcome.refused, None);
	assert_eq!(outcome.conflicts, []);
	assert_eq!(outcome.actions, []);
	assert_eq!(outcome.held, []);
	assert_eq!(stored_paths(&engine, pair).await, Vec::<String>::new());

	drop(
		engine
			.prepare(pair, None, Seeding::Write, &Arc::default())
			.await
			.unwrap(),
	);
	assert_eq!(stored_paths(&engine, pair).await, ["a.bin"]);
}

/// `plan_pair` on a pair that has never synced plans nothing at a hashless file whose size and
/// stamp match the local one, and writes no row; the pass after it records the row as before.
#[tokio::test]
async fn a_dry_run_of_a_never_synced_pair_plans_what_its_first_pass_will() {
	assert_dry_run_plans_what_the_first_pass_records(cached_stamp_plus(0)).await;
}

/// The same for a local copy 0.6 ms past the remote stamp, which this engine reads at the next
/// millisecond on Unix: filen-sync stamped it `Math.floor` of Node's `mtimeMs`, the stamp's own
/// millisecond.
#[tokio::test]
async fn a_dry_run_plans_nothing_at_a_file_filen_sync_stamped_from_its_local_copy() {
	assert_dry_run_plans_what_the_first_pass_records(
		cached_stamp_plus(0) + Duration::from_micros(600),
	)
	.await;
}

/// The same for a local copy in whole seconds, as a file system that keeps no more holds it, at
/// the second the remote stamp falls in.
#[tokio::test]
async fn a_dry_run_plans_nothing_at_a_file_stamped_in_the_whole_second_its_local_copy_holds() {
	assert_dry_run_plans_what_the_first_pass_records(Duration::from_secs(1)).await;
}

/// The same for a file only the imported filen-sync state vouches for: its local copy was touched
/// since the hashless upload, and that state lists it at the local size and mtime.
#[tokio::test]
async fn a_dry_run_plans_nothing_at_a_file_the_imported_state_lists() {
	let touched = CACHED_STAMP + 5000;
	let (_dir, engine, pair, _cache) = engine_over_a_hashless_file(cached_stamp_plus(5000)).await;
	let state = tempfile::tempdir().unwrap();
	std::fs::write(
		state.path().join("previousLocalTree"),
		format!(
			"{{\"prop\":\"/a.bin\",\"data\":{{\"type\":\"file\",\"size\":{CACHED_SIZE},\"lastModified\":{touched}}}}}\n"
		),
	)
	.unwrap();
	std::fs::write(
		state.path().join("previousRemoteTree"),
		format!(
			"{{\"prop\":\"/a.bin\",\"data\":{{\"type\":\"file\",\"uuid\":\"{}\",\"size\":{CACHED_SIZE}}}}}\n",
			Uuid::from_u128(3)
		),
	)
	.unwrap();
	assert_eq!(
		engine
			.import_legacy_state(pair, state.path().to_path_buf())
			.await
			.unwrap()
			.imported,
		1
	);

	let outcome = engine.plan_pair(pair).await.unwrap();
	assert_eq!(outcome.conflicts, []);
	assert_eq!(outcome.actions, []);
	assert_eq!(stored_paths(&engine, pair).await, Vec::<String>::new());

	drop(
		engine
			.prepare(pair, None, Seeding::Write, &Arc::default())
			.await
			.unwrap(),
	);
	assert_eq!(stored_paths(&engine, pair).await, ["a.bin"]);
}

/// Without evidence — the local copy was touched, a millisecond into the stamp's second, and
/// nothing was imported — the dry run still shows the conflict the pass will hold: a local mtime
/// with a sub-second part is never compared at seconds.
#[tokio::test]
async fn a_dry_run_still_shows_the_conflict_where_no_evidence_holds() {
	let (_dir, engine, pair, _cache) = engine_over_a_hashless_file(cached_stamp_plus(1)).await;
	let outcome = engine.plan_pair(pair).await.unwrap();
	let conflicts: Vec<&str> = outcome
		.conflicts
		.iter()
		.map(|conflict| conflict.rel_path.as_str())
		.collect();
	assert_eq!(conflicts, ["a.bin"]);
	assert_eq!(stored_paths(&engine, pair).await, Vec::<String>::new());
}

/// Only a pair whose remote root is the drive root holds the account's data directory.
#[tokio::test]
async fn only_a_pair_rooted_at_the_drive_root_is_drive_rooted() {
	let (_root, engine, _, path) = engine_with_pair("pair_root").await;
	assert_eq!(
		engine.pair_root(engine.client.root().uuid()),
		PairRoot::Drive
	);
	assert_eq!(engine.pair_root(Uuid::from_u128(7)), PairRoot::Directory);
	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// A dry run of a pair rooted at the drive plans nothing in the account's data directory on
/// either side — neither the remote one's file nor a local one's — while everything beside it
/// plans as usual. Offline: the remote is the cache's rows.
#[tokio::test]
async fn a_drive_rooted_dry_run_plans_nothing_in_the_account_data_directory() {
	let dir = tempfile::tempdir().unwrap();
	let root = dir.path().join("local");
	std::fs::create_dir_all(root.join(".filen")).unwrap();
	std::fs::write(root.join(".filen").join("local.bin"), b"l").unwrap();
	std::fs::write(root.join("kept.txt"), b"k").unwrap();
	let client = Arc::new(offline_client());
	let drive = client.root().uuid();
	let account_data = Uuid::from_u128(2);
	let cache = dir.path().join("cache.db");
	let mut state = CacheState::new_on_path(&cache, drive);
	state
		.upsert_dirs([&cacheable_dir(account_data, drive, ".filen")].into_iter())
		.unwrap();
	state
		.upsert_files(
			[
				&cacheable_file(Uuid::from_u128(3), account_data, "chat.bin"),
				&cacheable_file(Uuid::from_u128(4), drive, "docs.txt"),
			]
			.into_iter(),
		)
		.unwrap();
	state.add_converged_roots(&[drive]).unwrap();
	client.configure_cache(cache, |_| {}).await.unwrap();
	let engine = SyncEngine::open(client, dir.path().join("sync.db"))
		.await
		.unwrap();
	let (pair, _) = locked(&engine.control)
		.create_pair(root.to_str().unwrap(), drive, SyncMode::TwoWay)
		.unwrap();

	let outcome = engine.plan_pair(pair).await.unwrap();
	assert_eq!(outcome.refused, None);
	let mut planned: Vec<&str> = outcome
		.actions
		.iter()
		.chain(&outcome.held)
		.map(|action| action.rel_path.as_str())
		.collect();
	planned.sort_unstable();
	assert_eq!(planned, ["docs.txt", "kept.txt"]);
	assert_eq!(outcome.conflicts, []);
	assert_eq!(outcome.unsyncable, []);
	assert_eq!(outcome.ignored, []);
	drop((engine, state));
}

/// A filen-sync state directory whose two trees list one file alike.
fn filen_sync_state() -> tempfile::TempDir {
	let dir = tempfile::tempdir().unwrap();
	std::fs::write(
		dir.path().join("previousLocalTree"),
		"{\"prop\":\"/a.txt\",\"data\":{\"type\":\"file\",\"size\":5,\"lastModified\":1700000000123}}\n",
	)
	.unwrap();
	std::fs::write(
		dir.path().join("previousRemoteTree"),
		format!(
			"{{\"prop\":\"/a.txt\",\"data\":{{\"type\":\"file\",\"uuid\":\"{}\",\"size\":5}}}}\n",
			Uuid::from_u128(10)
		),
	)
	.unwrap();
	dir
}

#[tokio::test]
async fn filen_sync_state_imports_into_a_pair_that_has_not_synced() {
	let (_root, engine, pair, path) = engine_with_pair("legacy_import").await;
	let state = filen_sync_state();
	let import = engine
		.import_legacy_state(pair, state.path().to_path_buf())
		.await
		.unwrap();
	assert_eq!(
		import,
		LegacyImport {
			imported: 1,
			skipped: 0
		}
	);
	assert_eq!(
		locked(&engine.control).legacy_synced_count(pair).unwrap(),
		1
	);
	drop(engine);
	std::fs::remove_file(&path).ok();
}

#[tokio::test]
async fn filen_sync_state_is_refused_once_the_pair_has_a_row() {
	let (_root, engine, pair, path) = engine_with_pair("legacy_import_synced").await;
	locked(&engine.control)
		.upsert_entry(
			pair,
			&file_row("b.txt", Uuid::from_u128(5), Blake3Hash::from([1; 32])),
		)
		.unwrap();
	let state = filen_sync_state();
	let error = engine
		.import_legacy_state(pair, state.path().to_path_buf())
		.await
		.unwrap_err();
	assert_eq!(error.kind(), ErrorKind::InvalidState);
	assert!(error.to_string().contains("has already synced"), "{error}");
	assert_eq!(
		locked(&engine.control).legacy_synced_count(pair).unwrap(),
		0
	);
	drop(engine);
	std::fs::remove_file(&path).ok();
}

#[tokio::test]
async fn filen_sync_state_is_refused_for_an_unknown_pair() {
	let (_root, engine, pair, path) = engine_with_pair("legacy_import_unknown").await;
	let state = filen_sync_state();
	let error = engine
		.import_legacy_state(pair + 1, state.path().to_path_buf())
		.await
		.unwrap_err();
	assert_eq!(error.kind(), ErrorKind::InvalidState);
	assert!(error.to_string().contains("unknown sync pair"), "{error}");
	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// A subscription the cache ended under its handle — a root the server deleted, or a cache that
/// shut down — counts as none: it is dropped and asked for again, so a deleted root fails as it does
/// for an engine opened after the deletion rather than as a wait for a root the cache no longer
/// tracks.
#[tokio::test]
async fn a_subscription_the_cache_ended_is_asked_for_again() {
	let dir = tempfile::tempdir().unwrap();
	// No cache configured: the cache refuses every subscription without asking a server.
	let engine = SyncEngine::open(Arc::new(offline_client()), dir.path().join("sync.db"))
		.await
		.unwrap();
	let remote_root = Uuid::from_u128(2);
	let (pair, _) = locked(&engine.control)
		.create_pair("/root", remote_root, SyncMode::TwoWay)
		.unwrap();
	engine.roots.lock().await.insert(
		pair,
		Subscription {
			handle: SyncRootHandle::unregistered_for_test(remote_root),
			registered: Weak::new(),
		},
	);

	let refused = engine
		.resubscribe(pair)
		.await
		.expect_err("the ended subscription was taken for a live one");
	assert_eq!(refused.kind(), ErrorKind::InvalidState, "{refused}");
	assert!(!engine.roots.lock().await.contains_key(&pair));
}

/// A subscription the cache still holds is left alone: nothing is asked of the cache.
#[tokio::test]
async fn a_live_subscription_is_not_asked_for_again() {
	let dir = tempfile::tempdir().unwrap();
	let engine = SyncEngine::open(Arc::new(offline_client()), dir.path().join("sync.db"))
		.await
		.unwrap();
	let remote_root = Uuid::from_u128(2);
	let (pair, _) = locked(&engine.control)
		.create_pair("/root", remote_root, SyncMode::TwoWay)
		.unwrap();
	let registered = Arc::new(());
	engine.roots.lock().await.insert(
		pair,
		Subscription {
			handle: SyncRootHandle::unregistered_for_test(remote_root),
			registered: Arc::downgrade(&registered),
		},
	);

	engine.resubscribe(pair).await.unwrap();
	assert!(engine.roots.lock().await[&pair].live());
}

/// A pair served by a stand-in cache whose socket is NOT connected — what a firewall that blocks
/// the socket leaves — and whose catch-ups arrive on the returned receiver. Answers the cache DB's
/// path, the cache's socket liveness, and the registration the stand-in subscription lives by.
async fn a_pair_whose_cache_socket_is_down(
	dir: &Path,
	mode: SyncMode,
) -> (
	SyncEngine,
	PairId,
	PathBuf,
	Arc<crate::cache::ResyncReach>,
	tokio::sync::mpsc::UnboundedReceiver<crate::cache::CatchUpRequest>,
	Arc<()>,
) {
	// Rooted at the drive, whose root is the client's own: a pass resolves it without a server.
	let local = dir.join("local");
	std::fs::create_dir(&local).unwrap();
	let account = Uuid::from_u128(1);
	let cache = dir.join("cache.db");
	CacheState::new_on_path(&cache, account)
		.add_converged_roots(&[account])
		.unwrap();
	let client = Arc::new(offline_client_with_root(&account.to_string()));
	client.configure_cache(cache.clone(), |_| {}).await.unwrap();
	let engine = SyncEngine::open(client, dir.join("sync.db")).await.unwrap();
	let (pair, _) = locked(&engine.control)
		.create_pair(local.to_str().unwrap(), account, mode)
		.unwrap();
	engine.problems.add_pair(pair, mode);
	let (reach, catch_ups, registered) = stand_in_subscription(&engine, pair, account).await;
	(engine, pair, cache, reach, catch_ups, registered)
}

/// Have `pair`, rooted at `root`, subscribed to a cache whose socket is down, with what the cache is
/// asked. The subscription lasts as long as the last of these.
async fn stand_in_subscription(
	engine: &SyncEngine,
	pair: PairId,
	root: Uuid,
) -> (
	Arc<crate::cache::ResyncReach>,
	tokio::sync::mpsc::UnboundedReceiver<crate::cache::CatchUpRequest>,
	Arc<()>,
) {
	let reach = Arc::new(crate::cache::ResyncReach::default());
	let (catch_up, catch_ups) = tokio::sync::mpsc::unbounded_channel();
	let registered = Arc::new(());
	engine.roots.lock().await.insert(
		pair,
		Subscription {
			handle: SyncRootHandle::unregistered_for_test_with(root, Arc::clone(&reach), catch_up),
			registered: Arc::downgrade(&registered),
		},
	);
	(reach, catch_ups, registered)
}

/// While the cache's socket is not connected nothing announces a cloud change, so the cache holds
/// the remote as of its last listing. A safety-net pass then has the cache catch up with the server
/// BEFORE it reads the remote — here the stand-in cache relists and finds a file uploaded from
/// elsewhere — so the pass finds the change and says why it read the remote that way. The same file
/// written locally meanwhile is how the test sees it without a server: against the relisted remote
/// the two agree and the pass records them synced, where against the stale cache it would have
/// planned an upload. A whole pass for any other reason asks nothing, and neither does a
/// safety-net pass once the socket is back.
#[tokio::test]
async fn a_safety_net_pass_has_a_disconnected_cache_catch_up_and_finds_the_cloud_change() {
	// Bounded, so a pass whose catch-up is never answered fails here instead of hanging.
	tokio::time::timeout(Duration::from_secs(60), async move {
		let dir = tempfile::tempdir().unwrap();
		let (engine, pair, cache, reach, mut catch_ups, _registered) =
			a_pair_whose_cache_socket_is_down(dir.path(), SyncMode::TwoWay).await;

		let first = engine.sync_once(pair).await.unwrap();
		assert_ne!(
			first.full_pass,
			Some(FullPassReason::RemoteEventsDegraded),
			"a first pass reads whole for its own reason"
		);
		assert!(catch_ups.try_recv().is_err(), "and asks the cache nothing");

		// A file uploaded from elsewhere while the socket is down: only a relist shows it.
		let remote_root = Uuid::from_u128(1);
		let cloud = Uuid::from_u128(3);
		let relisted = tokio::spawn(async move {
			let request = catch_ups
				.recv()
				.await
				.expect("the pass asks the cache to catch up");
			assert_eq!(
				request.wants,
				CatchUp::Recent,
				"the safety net takes a catch-up of moments ago"
			);
			let ack = request.ack;
			// What the relist commits: the file, and the root converged again.
			let mut state = CacheState::new_on_path(&cache, Uuid::from_u128(1));
			state
				.upsert_files([&cacheable_file(cloud, remote_root, "cloud.txt")].into_iter())
				.unwrap();
			state.add_converged_roots(&[remote_root]).unwrap();
			ack.send(Ok(())).unwrap();
			catch_ups
		});
		// The same file here: its size and modification time, which is what a pass matches a file the
		// remote holds no hash for by.
		let local = dir.path().join("local").join("cloud.txt");
		std::fs::write(&local, b"7 bytes").unwrap();
		std::fs::File::options()
			.write(true)
			.open(&local)
			.unwrap()
			.set_times(
				std::fs::FileTimes::new()
					.set_modified(std::time::UNIX_EPOCH + Duration::from_millis(1_234)),
			)
			.unwrap();
		engine
			.force_full_pass(pair, FullPassReason::SafetyNet)
			.await;
		let caught_up = engine.sync_once(pair).await.unwrap();
		let mut catch_ups = relisted.await.unwrap();
		assert_eq!(
			caught_up.full_pass,
			Some(FullPassReason::RemoteEventsDegraded),
			"the pass says nothing announced the remote it read"
		);
		assert_eq!(caught_up.uploaded, 0, "{caught_up:?}");
		let store = engine.pair_store(pair).await.unwrap();
		let baseline = locked(&store).baseline(pair).unwrap();
		assert_eq!(
			baseline.get("cloud.txt").and_then(|row| row.remote_uuid),
			Some(cloud),
			"the pass found the cloud change"
		);

		let other = engine.sync_once(pair).await.unwrap();
		assert!(other.full_pass.is_some(), "this pass reads whole too");
		assert_ne!(other.full_pass, Some(FullPassReason::RemoteEventsDegraded));
		assert!(
			catch_ups.try_recv().is_err(),
			"a whole pass for another reason asks nothing"
		);

		reach.set_live(true);
		engine
			.force_full_pass(pair, FullPassReason::SafetyNet)
			.await;
		let connected = engine.sync_once(pair).await.unwrap();
		assert_ne!(
			connected.full_pass,
			Some(FullPassReason::RemoteEventsDegraded)
		);
		assert!(
			catch_ups.try_recv().is_err(),
			"with the socket connected the cache is current and nothing is asked"
		);
	})
	.await
	.expect("the passes ended");
}

/// A requested pass ("sync now") does the same, and a catch-up that cannot reach the server fails
/// the pass as one that could not reach it — never a pass planned against the stale cache — and
/// leaves the next pass owing the catch-up.
#[tokio::test]
async fn a_requested_pass_whose_catch_up_cannot_reach_the_server_fails_offline() {
	let dir = tempfile::tempdir().unwrap();
	let (engine, pair, _cache, _reach, mut catch_ups, _registered) =
		a_pair_whose_cache_socket_is_down(dir.path(), SyncMode::TwoWay).await;
	engine.sync_once(pair).await.unwrap();

	let answering = tokio::spawn(async move {
		let request = catch_ups
			.recv()
			.await
			.expect("the pass asks the cache to catch up");
		assert_eq!(
			request.wants,
			CatchUp::Now,
			"a requested pass has the cache read the server, whatever it read moments ago"
		);
		request
			.ack
			.send(Err(Arc::new(Error::custom(
				ErrorKind::Reqwest,
				"error sending request",
			))))
			.unwrap();
		catch_ups
	});
	engine.request_pass(pair).await.unwrap();
	let failed = engine
		.sync_once(pair)
		.await
		.expect_err("the remote could not be brought up to date");
	assert_eq!(failed.kind(), ErrorKind::Reqwest, "{failed}");
	let mut catch_ups = answering.await.unwrap();

	let changes = engine.pair_changes(pair).await;
	assert_eq!(
		changes.take().wants_current_remote(),
		Some(CatchUp::Now),
		"the next pass asks the cache again, as currently"
	);
	assert!(catch_ups.try_recv().is_err());
}

/// A catch-up the cache answered with the server's own failure — an API error, not a transport
/// one — fails the pass with it, never a pass planned against the stale cache, and not as offline;
/// the next pass asks again.
#[tokio::test]
async fn a_catch_up_the_server_answered_with_an_error_fails_the_pass() {
	let dir = tempfile::tempdir().unwrap();
	let (engine, pair, _cache, _reach, mut catch_ups, _registered) =
		a_pair_whose_cache_socket_is_down(dir.path(), SyncMode::TwoWay).await;
	engine.sync_once(pair).await.unwrap();

	let answering = tokio::spawn(async move {
		let ack = catch_ups
			.recv()
			.await
			.expect("the pass asks the cache to catch up")
			.ack;
		ack.send(Err(Arc::new(Error::from(
			filen_types::error::ResponseError::ApiError {
				message: None,
				code: Some("internal_error".to_string()),
			},
		))))
		.unwrap();
	});
	engine
		.force_full_pass(pair, FullPassReason::SafetyNet)
		.await;
	let failed = engine
		.sync_once(pair)
		.await
		.expect_err("the remote could not be brought up to date");
	answering.await.unwrap();
	assert_ne!(failed.kind(), ErrorKind::Reqwest, "{failed}");
	assert!(
		failed.to_string().contains("could not catch up"),
		"{failed}"
	);
	assert!(
		engine
			.pair_changes(pair)
			.await
			.take()
			.wants_current_remote()
			.is_some(),
		"the next pass asks the cache again"
	);
}

/// A stop or a close cuts loose a pass whose cache is still catching up — a socket a firewall
/// blocks while another device holds the drive lock the relist waits for — and a pause ends it as
/// a pass cancelled while reading: neither waits for the cache's answer.
#[tokio::test(start_paused = true)]
async fn a_pass_waiting_for_a_catch_up_ends_at_a_stop_or_a_pause() {
	let dir = tempfile::tempdir().unwrap();
	let (engine, pair, _cache, _reach, mut catch_ups, _registered) =
		a_pair_whose_cache_socket_is_down(dir.path(), SyncMode::TwoWay).await;
	let engine = Arc::new(engine);
	engine.sync_once(pair).await.unwrap();
	let pass = |engine: &Arc<SyncEngine>| {
		let engine = Arc::clone(engine);
		tokio::spawn(async move {
			engine
				.force_full_pass(pair, FullPassReason::SafetyNet)
				.await;
			engine.sync_once(pair).await
		})
	};

	let mut stopped = pass(&engine);
	let _unanswered = catch_ups
		.recv()
		.await
		.expect("the pass asks the cache to catch up");
	engine.cut_loose_pass(pair).await;
	let failed = ended(&mut stopped)
		.await
		.expect("the stop never reached the pass waiting for the catch-up")
		.expect_err("a pass cut loose plans nothing");
	assert_eq!(failed.kind(), ErrorKind::StaleState, "{failed}");

	let mut paused = pass(&engine);
	let _unanswered = catch_ups
		.recv()
		.await
		.expect("the pass asks the cache to catch up");
	engine.pause_pair(pair).await.unwrap();
	let report = ended(&mut paused)
		.await
		.expect("the pause never reached the pass waiting for the catch-up")
		.expect("a pause is not a failure");
	assert!(report.paused, "{report:?}");
}

/// A catch-up the cache never answers — a request that hangs — fails the pass once
/// [`CONVERGENCE_WAIT`] runs out, as a view that never converged, rather than holding it forever.
#[tokio::test(start_paused = true)]
async fn a_catch_up_the_cache_never_answers_fails_the_pass_in_time() {
	let dir = tempfile::tempdir().unwrap();
	let (engine, pair, _cache, _reach, mut catch_ups, _registered) =
		a_pair_whose_cache_socket_is_down(dir.path(), SyncMode::TwoWay).await;
	engine.sync_once(pair).await.unwrap();

	engine
		.force_full_pass(pair, FullPassReason::SafetyNet)
		.await;
	let started = tokio::time::Instant::now();
	let failed = tokio::time::timeout(CONVERGENCE_WAIT * 2, engine.sync_once(pair))
		.await
		.expect("the pass waited on past its bound")
		.expect_err("a catch-up never answered plans nothing");
	assert_eq!(failed.kind(), ErrorKind::StaleState, "{failed}");
	assert!(started.elapsed() >= CONVERGENCE_WAIT);
	assert!(
		catch_ups.try_recv().is_ok(),
		"the pass asked, and nobody answered"
	);
}

/// The cache ending a subscription is dropping its callback, and that is what the subscription
/// reads as ended.
#[test]
fn a_subscription_ends_with_its_callback() {
	let registered = Arc::new(());
	let subscription = Arc::downgrade(&registered);
	let callback = observation_callback(
		Arc::new(Observations::default()),
		Arc::new(PairChanges::new()),
		registered,
	);
	assert_eq!(subscription.strong_count(), 1, "the callback holds it");

	drop(callback);
	assert_eq!(subscription.strong_count(), 0);
}

/// A pair the cache refused to subscribe is asked for again by the next pass rather than left
/// unsubscribed for the engine's life, and a refusal that repeats is answered each time; the pair
/// reads the remote whole for as long as it is refused.
#[tokio::test]
async fn a_refused_subscription_is_asked_for_again() {
	let dir = tempfile::tempdir().unwrap();
	// No cache configured: the cache refuses every subscription without asking a server.
	let engine = SyncEngine::open(Arc::new(offline_client()), dir.path().join("sync.db"))
		.await
		.unwrap();
	let (pair, _) = locked(&engine.control)
		.create_pair("/root", Uuid::from_u128(2), SyncMode::TwoWay)
		.unwrap();

	for attempt in 0..2 {
		let refused = engine
			.resubscribe(pair)
			.await
			.expect_err("the cache is not configured");
		assert_eq!(
			refused.kind(),
			ErrorKind::InvalidState,
			"attempt {attempt}: {refused}"
		);
		assert!(!engine.roots.lock().await.contains_key(&pair));
	}
	assert_eq!(
		engine.pair_changes(pair).await.take().full_pass_reason(10),
		Some(FullPassReason::RemoteEventsDegraded),
		"a pass reads the remote whole while nothing announces it"
	);
}

/// A subscription the cache refused and later granted ends the remote degrade: the pass after the
/// grant reads the remote whole for the stretch nothing announced, and the passes after it no
/// longer read it whole for want of announcements.
#[tokio::test]
async fn a_subscription_granted_after_a_refusal_ends_the_remote_degrade() {
	let dir = tempfile::tempdir().unwrap();
	let client = Arc::new(offline_client());
	// Rooted at the drive, which the cache takes without asking a server.
	let drive = client.root().uuid();
	let engine = SyncEngine::open(Arc::clone(&client), dir.path().join("sync.db"))
		.await
		.unwrap();
	let (pair, _) = locked(&engine.control)
		.create_pair("/root", drive, SyncMode::TwoWay)
		.unwrap();
	let changes = engine.pair_changes(pair).await;
	watched(&changes);
	let refused = engine
		.resubscribe(pair)
		.await
		.expect_err("no cache is configured yet");
	assert_eq!(refused.kind(), ErrorKind::InvalidState, "{refused}");
	assert_eq!(
		changes.take().full_pass_reason(10),
		Some(FullPassReason::RemoteEventsDegraded)
	);

	let cache = dir.path().join("cache.db");
	CacheState::new_on_path(&cache, drive)
		.add_converged_roots(&[drive])
		.unwrap();
	client.configure_cache(cache, |_| {}).await.unwrap();
	engine.resubscribe(pair).await.unwrap();
	assert!(engine.roots.lock().await.contains_key(&pair));
	assert_eq!(
		changes.take().full_pass_reason(10),
		Some(FullPassReason::RemoteEventsDegraded),
		"the pass after the grant reads the stretch nothing announced"
	);
	assert_eq!(
		changes.take().full_pass_reason(10),
		None,
		"the remote is announced again"
	);
}

/// An engine opened while the server cannot be reached: a cache whose check of the pair's root
/// gets no answer, over a local root that exists.
async fn engine_that_cannot_reach_the_server(dir: &Path) -> (SyncEngine, PairId, Uuid) {
	let local = dir.join("local");
	std::fs::create_dir(&local).unwrap();
	let client = Arc::new(unauth::test_support::offline_client());
	// A cache a previous session left, which has never listed the root.
	let cache = dir.join("cache.db");
	drop(CacheState::new_on_path(&cache, client.root().uuid()));
	client.configure_cache(cache, |_| {}).await.unwrap();
	let engine = SyncEngine::open(client, dir.join("sync.db")).await.unwrap();
	let remote_root = Uuid::from_u128(2);
	let (pair, _) = locked(&engine.control)
		.create_pair(local.to_str().unwrap(), remote_root, SyncMode::TwoWay)
		.unwrap();
	(engine, pair, remote_root)
}

/// The cache refusing a subscription because it could not reach the server to check the root is
/// the server being out of reach, not a refused root: the error reads as `Reqwest`, which a host
/// shows as offline, and is still the cache's refusal underneath.
#[tokio::test]
async fn a_subscription_the_server_could_not_be_reached_for_fails_as_offline() {
	let dir = tempfile::tempdir().unwrap();
	let (engine, pair, remote_root) = engine_that_cannot_reach_the_server(dir.path()).await;

	let refused = engine
		.resubscribe(pair)
		.await
		.expect_err("the cache cannot check the root");
	assert_eq!(refused.kind(), ErrorKind::Reqwest, "{refused}");
	assert!(
		matches!(
			refused.downcast_ref::<CacheError>(),
			Some(CacheError::SyncRootUnavailable { uuid, .. }) if *uuid == remote_root
		),
		"{refused}"
	);
	assert!(!engine.roots.lock().await.contains_key(&pair));
}

/// A pass of a pair the engine opened offline fails as offline: its wait for the remote view asks
/// the cache for the subscription it never got, and that refusal is the pass's error.
#[tokio::test]
async fn a_pass_opened_offline_fails_as_offline() {
	let dir = tempfile::tempdir().unwrap();
	let (engine, pair, remote_root) = engine_that_cannot_reach_the_server(dir.path()).await;

	let failed = engine
		.sync_once(pair)
		.await
		.expect_err("nothing can reach the server");
	assert_eq!(failed.kind(), ErrorKind::Reqwest, "{failed}");
	assert!(
		matches!(
			failed.downcast_ref::<CacheError>(),
			Some(CacheError::SyncRootUnavailable { uuid, .. }) if *uuid == remote_root
		),
		"the pass fails on its subscription: {failed}"
	);
}

/// What a two-way pass plans and reports over `rows`, `local` and `remote` when the local scan found
/// `local_twins` colliding and the remote view `remote_twins`, folded and screened as a pass does.
fn colliding_pass(
	mode: SyncMode,
	rows: Vec<BaselineEntry>,
	(local, local_twins): (Vec<LocalNode>, &[&str]),
	(remote, remote_twins): (Vec<RemoteNode>, &[&str]),
) -> (Vec<SyncAction>, Vec<UnsyncablePath>) {
	let mut remote_view = view(remote, Vec::new(), &[]);
	remote_view.collisions = remote_twins.iter().map(|path| path.to_string()).collect();
	let mut prep = prepared(
		mode,
		rows.into_iter()
			.map(|row| (row.rel_path.clone(), row))
			.collect(),
		local,
		remote_view,
		HashMap::new(),
	);
	prep.local_scan.collisions = local_twins.iter().map(|path| path.to_string()).collect();
	run_prepared(prep)
}

/// One unsyncable report per path, each for `reason`.
fn collision_reports(paths: &[&str], reason: &UnsyncableReason) -> Vec<UnsyncablePath> {
	paths
		.iter()
		.map(|path| UnsyncablePath {
			rel_path: path.to_string(),
			reason: reason.clone(),
		})
		.collect()
}

/// Local case twins are left alone on both sides — the synced spelling the scan left out of its
/// side is not trashed, the new one is not uploaded over it — and reported, while the rest of the
/// pair syncs.
#[test]
fn local_case_twins_are_left_alone_and_the_rest_of_the_pair_syncs() {
	let (dir, report) = (Uuid::from_u128(1), Uuid::from_u128(2));
	let (actions, unsyncable) = colliding_pass(
		SyncMode::TwoWay,
		vec![
			dir_row("docs", dir),
			file_row("docs/report.txt", report, hash(1)),
		],
		(
			// `Report.txt` took the folded name, so `report.txt` is not a node.
			vec![
				local_dir("docs"),
				local_file("docs/Report.txt", hash(2)),
				local_file("new.txt", hash(3)),
			],
			&["docs/Report.txt", "docs/report.txt"],
		),
		(
			vec![
				remote_dir("docs", dir),
				remote_file("docs/report.txt", report, hash(1), 4),
			],
			&[],
		),
	);
	assert_eq!(
		actions,
		vec![SyncAction::UploadFile {
			rel_path: "new.txt".to_string()
		}]
	);
	assert_eq!(
		unsyncable,
		collision_reports(
			&["docs/Report.txt", "docs/report.txt"],
			&UnsyncableReason::LocalNameCollision
		)
	);
}

/// NFC and NFD spellings of one name share their key, so one path stands for the pair: nothing is
/// pushed there, whichever of the two the scan read, and the rest of the pair syncs.
#[test]
fn nfc_and_nfd_twins_are_left_alone_and_the_rest_of_the_pair_syncs() {
	let (cafe, other) = (Uuid::from_u128(1), Uuid::from_u128(2));
	let (actions, unsyncable) = colliding_pass(
		SyncMode::TwoWay,
		vec![
			file_row("caf\u{e9}.txt", cafe, hash(1)),
			file_row("other.txt", other, hash(4)),
		],
		(
			vec![
				local_file("caf\u{e9}.txt", hash(2)),
				local_file("other.txt", hash(5)),
			],
			&["caf\u{e9}.txt"],
		),
		(
			vec![
				remote_file("caf\u{e9}.txt", cafe, hash(1), 4),
				remote_file("other.txt", other, hash(4), 4),
			],
			&[],
		),
	);
	assert_eq!(
		actions,
		vec![SyncAction::UploadFile {
			rel_path: "other.txt".to_string()
		}]
	);
	assert_eq!(
		unsyncable,
		collision_reports(&["caf\u{e9}.txt"], &UnsyncableReason::LocalNameCollision)
	);
}

/// A directory the remote trashed while it holds local twins is not deleted locally: one of the
/// twins was never synced, and the directory is not empty.
#[test]
fn a_remote_trash_of_a_directory_holding_local_twins_deletes_nothing() {
	for mode in [SyncMode::TwoWay, SyncMode::RemoteToLocal] {
		let (actions, _) = colliding_pass(
			mode,
			vec![
				dir_row("docs", Uuid::from_u128(1)),
				file_row("docs/report.txt", Uuid::from_u128(2), hash(1)),
			],
			(
				vec![local_dir("docs"), local_file("docs/Report.txt", hash(2))],
				&["docs/Report.txt", "docs/report.txt"],
			),
			(Vec::new(), &[]),
		);
		assert_eq!(actions, [], "{mode:?}");
	}
}

/// A directory deleted locally while the remote holds twins in it is not trashed: the twin the
/// view left out of its side is still there.
#[test]
fn a_local_deletion_of_a_directory_holding_remote_twins_trashes_nothing() {
	for mode in [SyncMode::TwoWay, SyncMode::LocalToRemote] {
		let (dir, a) = (Uuid::from_u128(1), Uuid::from_u128(2));
		let (actions, unsyncable) = colliding_pass(
			mode,
			vec![dir_row("docs", dir), file_row("docs/a.txt", a, hash(1))],
			(Vec::new(), &[]),
			(
				// `A.txt` left the view as the loser of the pair.
				vec![
					remote_dir("docs", dir),
					remote_file("docs/a.txt", a, hash(1), 4),
				],
				&["docs/A.txt", "docs/a.txt"],
			),
		);
		assert_eq!(actions, [], "{mode:?}");
		assert_eq!(
			unsyncable,
			collision_reports(
				&["docs/A.txt", "docs/a.txt"],
				&UnsyncableReason::RemoteNameCollision
			),
			"{mode:?}"
		);
	}
}

/// A synced file renamed onto a twin's name is not moved there, and its remote copy is not
/// trashed either: the move is the only thing that relocates it, and it waits with the twins.
#[test]
fn a_file_renamed_onto_a_twins_name_keeps_its_remote_copy() {
	let (x, a) = (Uuid::from_u128(1), Uuid::from_u128(2));
	let (actions, _) = colliding_pass(
		SyncMode::TwoWay,
		vec![file_row("x.txt", x, hash(1)), file_row("a.txt", a, hash(2))],
		(
			// `x.txt` renamed to `A.txt`, which took the name before `a.txt`.
			vec![local_file("A.txt", hash(1))],
			&["A.txt", "a.txt"],
		),
		(
			vec![
				remote_file("x.txt", x, hash(1), 4),
				remote_file("a.txt", a, hash(2), 4),
			],
			&[],
		),
	);
	assert_eq!(actions, []);
}

/// A twin the scan left out of its side is still there, so its row is no move source: a copy of its
/// content elsewhere does not carry the remote item away. The copy waits with the twins, as the
/// move it was planned as does.
#[test]
fn a_twins_absence_is_no_move_away() {
	let a = Uuid::from_u128(1);
	let (actions, _) = colliding_pass(
		SyncMode::TwoWay,
		vec![file_row("a.txt", a, hash(1))],
		(
			vec![
				local_file("A.txt", hash(2)),
				local_file("copy.txt", hash(1)),
			],
			&["A.txt", "a.txt"],
		),
		(vec![remote_file("a.txt", a, hash(1), 4)], &[]),
	);
	assert!(
		!actions
			.iter()
			.any(|action| action.is_delete() || action.endpoints().0 == "a.txt"),
		"{actions:?}"
	);
}

/// Nothing is pushed under any spelling of a remote twin's name — the server's dedup would land
/// it on one of the twins — and neither twin is pulled, while the rest of the pair syncs.
#[test]
fn nothing_lands_on_a_remote_twins_name() {
	let (actions, unsyncable) = colliding_pass(
		SyncMode::TwoWay,
		Vec::new(),
		(
			vec![
				local_file("R.TXT", hash(1)),
				local_file("plain.txt", hash(2)),
			],
			&[],
		),
		(
			vec![remote_file("R.txt", Uuid::from_u128(1), hash(3), 4)],
			&["R.txt", "r.txt"],
		),
	);
	assert_eq!(
		actions,
		vec![SyncAction::UploadFile {
			rel_path: "plain.txt".to_string()
		}]
	);
	assert_eq!(
		unsyncable,
		collision_reports(&["R.txt", "r.txt"], &UnsyncableReason::RemoteNameCollision)
	);
}

/// Once the user renames one twin apart, the next pass finds no collision and syncs both: the
/// edited synced spelling and the renamed one.
#[test]
fn twins_renamed_apart_both_sync() {
	let (dir, report) = (Uuid::from_u128(1), Uuid::from_u128(2));
	let (actions, unsyncable) = colliding_pass(
		SyncMode::TwoWay,
		vec![
			dir_row("docs", dir),
			file_row("docs/report.txt", report, hash(1)),
		],
		(
			vec![
				local_dir("docs"),
				local_file("docs/report.txt", hash(3)),
				local_file("docs/Report 2.txt", hash(2)),
			],
			&[],
		),
		(
			vec![
				remote_dir("docs", dir),
				remote_file("docs/report.txt", report, hash(1), 4),
			],
			&[],
		),
	);
	let mut uploaded: Vec<&str> = actions
		.iter()
		.filter(|action| matches!(action, SyncAction::UploadFile { .. }))
		.map(SyncAction::rel_path)
		.collect();
	uploaded.sort_unstable();
	assert_eq!(
		uploaded,
		["docs/Report 2.txt", "docs/report.txt"],
		"{actions:?}"
	);
	assert_eq!(actions.len(), 2, "{actions:?}");
	assert_eq!(unsyncable, []);
}

/// What a change-scoped two-way pass makes of `observations` over `rows` and `remote`: the
/// observations merged into the carried rows as `prepare_scoped` merges them, the collisions
/// gathered from both with [`scoped_collisions`], and the pass reconciled over what it decided on
/// that carried local side, folded and screened in memory, as a change-scoped pass is.
fn scoped_colliding_pass(
	rows: Vec<BaselineEntry>,
	mut observations: LocalObservations,
	remote: Vec<RemoteNode>,
) -> (BTreeSet<String>, Vec<SyncAction>, Vec<UnsyncablePath>) {
	let mut prep = prepared(
		SyncMode::TwoWay,
		rows.into_iter()
			.map(|row| (row.rel_path.clone(), row))
			.collect(),
		Vec::new(),
		view(remote, Vec::new(), &[]),
		HashMap::new(),
	);
	let mut derived = derive::from_baseline(
		&prep.baseline,
		observations.observed.keys().cloned().collect(),
	);
	derive::merge_local(&mut derived, &prep.baseline, &mut observations);
	assert_eq!(
		derived.held,
		BTreeSet::new(),
		"every row of the fixture is carried, as a synced row is"
	);
	let collisions = scoped_collisions(&observations, &derived.local.of(&prep.baseline));
	prep.local_scan.nodes = derived.local;
	prep.local_scan.collisions = collisions.clone();
	prep.read = PassRead::Scoped(derived.decided);
	prep.fold_dir_moves().unwrap();
	let resident = reconcile_and_screen_resident(&prep, screen_state(&prep));
	let (_dir, stage) = Stage::in_temp_dir();
	let in_memory = reconcile_and_screen(&prep, screen_state(&prep), || Ok(stage)).unwrap();
	assert_screened_as(in_memory, &resident, "reconciled in memory");
	let mut actions = resident.decision.safe;
	actions.extend(resident.decision.held);
	(collisions, actions, prep.unsyncable())
}

/// Observations of `observed` alone, complete, with `siblings` as the folded names of the
/// directories they sit in.
fn observations(
	observed: Vec<(&str, LocalObservation)>,
	siblings: Vec<(&str, FoldedNames)>,
) -> LocalObservations {
	LocalObservations {
		observed: observed
			.into_iter()
			.map(|(at, observation)| (at.to_string(), observation))
			.collect(),
		siblings: siblings
			.into_iter()
			.map(|(dir, folded)| (dir.to_string(), folded))
			.collect(),
		ignore_blocked: BTreeSet::new(),
		protected_links: BTreeSet::new(),
		complete: true,
		gaps: ScanGaps::default(),
		errors: Vec::new(),
	}
}

/// The folded names one directory holds, grouped as `read_siblings` groups them.
fn folded_names(names: &[&str]) -> FoldedNames {
	let mut folded = FoldedNames::new();
	for name in names {
		folded
			.entry(scan::collision_key(name))
			.or_default()
			.insert((*name).to_string());
	}
	folded
}

/// A synced `docs/report.txt`, on both sides, in a synced `docs`, with rows a change-scoped pass
/// carries rather than holds.
fn synced_report() -> (Vec<BaselineEntry>, Vec<RemoteNode>) {
	let (dir, report) = (Uuid::from_u128(1), Uuid::from_u128(2));
	(
		vec![
			dir_row("docs", dir),
			BaselineEntry {
				remote_modified: Some(0),
				..file_row("docs/report.txt", report, hash(1))
			},
		],
		vec![
			remote_dir("docs", dir),
			remote_file("docs/report.txt", report, hash(1), 4),
		],
	)
}

/// A case twin of a synced file that a watched pass sees appear on its own is a collision with
/// the carried row of the synced spelling: both are held back and reported, and nothing is pushed
/// onto the remote copy the server would fold the new name into.
#[test]
fn a_twin_a_scoped_pass_observes_beside_a_carried_row_is_held_back() {
	let (rows, remote) = synced_report();
	let (collisions, actions, unsyncable) = scoped_colliding_pass(
		rows,
		observations(
			vec![(
				"docs/Report.txt",
				LocalObservation::File {
					node: local_file("docs/Report.txt", hash(2)),
					name_rejection: None,
				},
			)],
			vec![("docs", folded_names(&["Report.txt", "report.txt"]))],
		),
		remote,
	);
	let twins = ["docs/Report.txt", "docs/report.txt"];
	assert_eq!(collisions, twins.map(str::to_string).into());
	assert_eq!(actions, []);
	assert_eq!(
		unsyncable,
		collision_reports(&twins, &UnsyncableReason::LocalNameCollision)
	);
}

/// A watched pass that walks a directory whose walk found case twins holds both back, the synced
/// spelling the walk left out of its nodes included: that spelling is no local deletion, so its
/// remote copy is not trashed, and the new one is not uploaded over it.
#[test]
fn a_twin_a_scoped_walk_finds_keeps_the_synced_spellings_remote_copy() {
	let (rows, remote) = synced_report();
	let twins = ["docs/Report.txt", "docs/report.txt"];
	// `Report.txt` took the folded name, so `report.txt` is not one of the walk's nodes.
	let walk = LocalScan {
		nodes: [local_dir("docs"), local_file("docs/Report.txt", hash(2))]
			.into_iter()
			.map(|node| (node.rel_path.clone(), node))
			.collect(),
		complete: true,
		gaps: ScanGaps::default(),
		errors: Vec::new(),
		invalid_names: BTreeMap::new(),
		aliased_dirs: BTreeMap::new(),
		outside_dirs: BTreeSet::new(),
		protected_links: BTreeSet::new(),
		ignored: BTreeMap::new(),
		ignored_default_untracked: 0,
		ignore_blocked: BTreeSet::new(),
		stale_downloads: Vec::new(),
		collisions: twins.map(str::to_string).into(),
	};
	let (collisions, actions, unsyncable) = scoped_colliding_pass(
		rows,
		observations(
			vec![("docs", LocalObservation::Dir(Box::new(walk)))],
			Vec::new(),
		),
		remote,
	);
	assert_eq!(collisions, twins.map(str::to_string).into());
	assert_eq!(actions, []);
	assert_eq!(
		unsyncable,
		collision_reports(&twins, &UnsyncableReason::LocalNameCollision)
	);
}

/// Only names the pass holds a node for collide: a twin on disk that the pass has no row and no
/// observation for holds nothing back in a pass that is not touching it, and the observed file
/// beside it syncs.
#[test]
fn a_twin_a_scoped_pass_holds_no_node_for_is_no_collision() {
	let (collisions, actions, unsyncable) = scoped_colliding_pass(
		Vec::new(),
		observations(
			vec![(
				"Notes.txt",
				LocalObservation::File {
					node: local_file("Notes.txt", hash(1)),
					name_rejection: None,
				},
			)],
			vec![("", folded_names(&["Notes.txt", "notes.txt"]))],
		),
		Vec::new(),
	);
	assert_eq!(collisions, BTreeSet::new());
	assert_eq!(
		actions,
		vec![SyncAction::UploadFile {
			rel_path: "Notes.txt".to_string()
		}]
	);
	assert_eq!(unsyncable, []);
}

/// A path whose action landed has synced, whatever else the pass ran into: its streak ends even in
/// a pass that halted, while one of an action the halt held back, which never ran, keeps its own.
#[tokio::test]
async fn a_success_in_a_halted_pass_ends_its_streak_and_a_held_action_keeps_its_own() {
	let (_root, engine, pair, path) = engine_with_pair("halted_pass_streaks").await;
	{
		let pair_store = engine.pair_store(pair).await.unwrap();
		let store = locked(&pair_store);
		let now = Utc::now().timestamp_millis();
		for streaked in ["landed.txt", "held.txt"] {
			store
				.record_failure(pair, streaked, "boom", SyncProblemCause::Unknown, now)
				.unwrap();
		}
	}
	let ends = ["landed.txt", "held.txt"]
		.map(|path| (path.to_string(), path.to_string()))
		.to_vec();
	let mut report = SyncReport {
		halted: Some(super::super::HaltReason::RemoteUnavailable),
		halted_by: Some(apply_support::halt_failure(
			crate::sync_engine::HaltReason::RemoteUnavailable,
		)),
		transient_failures: vec![failed_path("caught.txt", "unreachable")],
		landed: vec!["landed.txt".to_string()],
		..SyncReport::default()
	};
	engine.note_path_outcomes(pair, ends, &mut report).await;

	assert!(report.failures.is_empty(), "{:?}", report.failures);
	let after = locked(&engine.pair_store(pair).await.unwrap())
		.failures(pair)
		.unwrap();
	assert!(!after.contains_key("landed.txt"), "{after:?}");
	assert_eq!(
		after.get("held.txt").map(|failure| failure.attempts),
		Some(1)
	);

	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// An action that neither landed nor failed never ran — held back under a directory the pass
/// could not make or move there — even in a pass that did not halt: its streak stays as it was.
#[tokio::test]
async fn an_action_that_never_ran_keeps_its_streak_in_a_pass_that_went_on() {
	let (_root, engine, pair, path) = engine_with_pair("held_subtree_streaks").await;
	{
		let pair_store = engine.pair_store(pair).await.unwrap();
		locked(&pair_store)
			.record_failure(
				pair,
				"a/f.txt",
				"boom",
				SyncProblemCause::Unknown,
				Utc::now().timestamp_millis(),
			)
			.unwrap();
	}
	let ends = vec![("a/f.txt".to_string(), "a/f.txt".to_string())];
	let mut report = SyncReport {
		failed_paths: vec![failed_path("a", "HTTP 503")],
		..SyncReport::default()
	};
	engine.note_path_outcomes(pair, ends, &mut report).await;

	let after = locked(&engine.pair_store(pair).await.unwrap())
		.failures(pair)
		.unwrap();
	assert_eq!(
		after.get("a/f.txt").map(|failure| failure.attempts),
		Some(1)
	);

	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// Only a pass after one that found the local disk full measures the local volume before its
/// downloads: a pair's first pass relies on the filesystem's own refusal, a pass that found room
/// again stops the measuring, and the record goes with its pair.
#[tokio::test]
async fn only_a_pass_after_a_full_local_disk_measures_the_volume() {
	let dir = tempfile::tempdir().unwrap();
	let root = dir.path().join("root");
	std::fs::create_dir(&root).unwrap();
	let engine = SyncEngine::open(Arc::new(offline_client()), dir.path().join("baseline.db"))
		.await
		.unwrap();
	let pair = test_support::register(&engine, &root, Uuid::from_u128(1), SyncMode::TwoWay)
		.await
		.unwrap();

	assert!(engine.free_space_check(pair).await.is_none());
	engine.note_local_full(pair, true).await;
	assert!(engine.free_space_check(pair).await.is_some());
	engine.note_local_full(pair, false).await;
	assert!(engine.free_space_check(pair).await.is_none());

	engine.note_local_full(pair, true).await;
	engine.remove_pair(pair).await.unwrap();
	assert!(engine.local_full.lock().await.is_empty());
}

/// A pair of two files, `a.txt` and `keep.txt`, synced on both sides in `dir`, whose watch covers
/// its local root and has had its first pass, and which owes `a.txt` a look: the next take narrows
/// its local half to that one path. Returns the engine, the pair, its local root and the receiving
/// end of the watch's status.
async fn watched_pair_owing_a_look(
	dir: &Path,
) -> (
	SyncEngine,
	PairId,
	PathBuf,
	tokio::sync::watch::Receiver<WatchStatus>,
) {
	let synced = b"synced";
	let local = dir.join("local");
	std::fs::create_dir(&local).unwrap();
	std::fs::write(local.join("a.txt"), synced).unwrap();
	std::fs::write(local.join("keep.txt"), synced).unwrap();
	let (account, remote_root) = (Uuid::from_u128(1), Uuid::from_u128(2));
	let (a, keep) = (Uuid::from_u128(3), Uuid::from_u128(4));
	let cache = dir.join("cache.db");
	let mut state = CacheState::new_on_path(&cache, account);
	state
		.upsert_dirs([&cacheable_dir(remote_root, account, "pair")].into_iter())
		.unwrap();
	let synced_hash = Blake3Hash::from(*blake3::hash(synced).as_bytes());
	for (uuid, name) in [(a, "a.txt"), (keep, "keep.txt")] {
		let file = CacheableFile {
			hash: Some(synced_hash),
			..cacheable_file(uuid, remote_root, name)
		};
		state.upsert_files([&file].into_iter()).unwrap();
	}
	state.add_converged_roots(&[remote_root]).unwrap();
	let client = Arc::new(offline_client());
	client.configure_cache(cache, |_| {}).await.unwrap();
	let engine = SyncEngine::open(client, dir.join("sync.db")).await.unwrap();
	let (pair, _) = locked(&engine.control)
		.create_pair(local.to_str().unwrap(), remote_root, SyncMode::TwoWay)
		.unwrap();
	let store = engine.pair_store(pair).await.unwrap();
	for (rel, uuid) in [("a.txt", a), ("keep.txt", keep)] {
		locked(&store)
			.upsert_entry(
				pair,
				&BaselineEntry {
					remote_modified: Some(0),
					size: Some(6),
					..file_row(rel, uuid, synced_hash)
				},
			)
			.unwrap();
	}
	engine.carried.lock().await.insert(
		pair,
		PairCarry {
			facts: PairFacts::default(),
			remote_converged: true,
			scan_complete: true,
			scan_gaps: ScanGaps::default(),
		},
	);
	let changes = engine.pair_changes(pair).await;
	changes.note_tree_size(2);
	// A watch started as `watch` starts one, its root's identity taken first.
	let watch = changes.begin_watch();
	let (status, health) = tokio::sync::watch::channel(WatchStatus::default());
	changes.watch_root(WatchedRoot::open(pair, watch, local.clone(), status).unwrap());
	changes.cover_local(watch);
	let _gap = changes.take();
	changes.note_owed(["a.txt"]);
	(engine, pair, local, health)
}

/// Rename the local root away and put a directory holding only `keep.txt` at its path: the
/// narrowed read would find `a.txt` absent there.
fn replace_local_root(local: &Path) {
	std::fs::rename(local, local.with_file_name("moved")).unwrap();
	std::fs::create_dir(local).unwrap();
	std::fs::write(local.join("keep.txt"), b"synced").unwrap();
}

/// The read a pass makes of `pair` with what it takes from its changelists.
async fn read_with_taken_scope(engine: &SyncEngine, pair: PairId) -> Prepared {
	let mut scope = engine.pair_changes(pair).await.take();
	let remote_root = engine.registered_pair(pair).unwrap().remote_root;
	let converged = engine
		.client
		.sync_root_converged(remote_root)
		.await
		.unwrap()
		.unwrap();
	engine
		.read_pass(
			pair,
			Some(ScopedRead {
				scope: &mut scope,
				converged,
			}),
			Seeding::Write,
			&Arc::new(WalkProgress::default()),
		)
		.await
		.unwrap()
}

/// A watched pair whose local root was replaced by another directory at its path, which no event
/// of the watcher announces (a Windows rename or move of the root), does not narrow its next pass
/// to what the watcher reported: that pass reads the local side whole, as degraded, and the watch
/// is degraded for the passes after it, with the root change on its status. Narrowed, it would read
/// `a.txt` as absent in the new directory and trash it on the server.
#[tokio::test]
async fn a_replaced_watch_root_makes_the_next_pass_read_the_local_side_whole() {
	let dir = tempfile::tempdir().unwrap();
	let (engine, pair, local, health) = watched_pair_owing_a_look(dir.path()).await;
	replace_local_root(&local);

	let prep = read_with_taken_scope(&engine, pair).await;
	assert!(
		matches!(
			prep.read,
			PassRead::Whole(Some(FullPassReason::LocalEventsDegraded))
		),
		"{:?}",
		prep.read
	);
	assert_eq!(
		engine.pair_changes(pair).await.take().full_pass_reason(2),
		Some(FullPassReason::LocalEventsDegraded)
	);
	assert_eq!(
		health.borrow().local_events_degraded.as_deref(),
		Some("the watch root itself was renamed or removed")
	);
}

/// The same pair with its root left alone still narrows its pass to the path it owes.
#[tokio::test]
async fn an_unchanged_watch_root_leaves_the_pass_narrowed() {
	let dir = tempfile::tempdir().unwrap();
	let (engine, pair, _local, health) = watched_pair_owing_a_look(dir.path()).await;

	let prep = read_with_taken_scope(&engine, pair).await;
	assert!(prep.read.is_scoped(), "{:?}", prep.read);
	assert_eq!(health.borrow().local_events_degraded, None);
}

/// A root replaced after the pass checked it, while it observed the local side, is caught by the
/// check after the observation: the pass gives up its narrowed maps, which hold `a.txt` as absent
/// in the new directory, for a whole read, before anything is planned from them.
#[tokio::test]
async fn a_root_replaced_during_the_observation_abandons_the_narrowed_read() {
	let dir = tempfile::tempdir().unwrap();
	let (engine, pair, local, health) = watched_pair_owing_a_look(dir.path()).await;
	let mut scope = engine.pair_changes(pair).await.take();
	let remote_root = engine.registered_pair(pair).unwrap().remote_root;
	let converged = engine
		.client
		.sync_root_converged(remote_root)
		.await
		.unwrap()
		.unwrap();
	// Past the check before the pass narrows: what `read_pass` hands `prepare_scoped` after it.
	let inputs = engine.pass_inputs(pair).await.unwrap();
	replace_local_root(&local);

	let scoped = engine
		.prepare_scoped(
			inputs,
			ScopedRead {
				scope: &mut scope,
				converged,
			},
			Seeding::Write,
		)
		.await
		.unwrap();
	match scoped {
		Scoped::Whole(_, reason) => assert_eq!(reason, FullPassReason::LocalEventsDegraded),
		Scoped::Prepared(prep) => panic!("planned from a narrowed read: {:?}", prep.read),
	}
	assert_eq!(
		health.borrow().local_events_degraded.as_deref(),
		Some("the watch root itself was renamed or removed")
	);
}

/// A pass lists what is wrong with the pair, each thing once, and its gaps say the same causes. In
/// the mode a pair backs up in there are no deletions to hold.
#[cfg(unix)]
#[tokio::test]
async fn a_pass_lists_what_is_wrong_with_its_pair() {
	for (mode, holds_deletions) in [
		(SyncMode::RemoteToLocal, true),
		(SyncMode::RemoteBackup, false),
	] {
		let dir = tempfile::tempdir().unwrap();
		let (engine, pair, _cache, _reach, _catch_ups, _registered) =
			a_pair_whose_cache_socket_is_down(dir.path(), mode).await;
		let local = dir.path().join("local");
		let healthy = engine.sync_once(pair).await.unwrap();
		assert_eq!((healthy.problems, healthy.problems_total), (vec![], 0));

		let locked_dir = local.join("locked");
		std::fs::create_dir(&locked_dir).unwrap();
		std::fs::set_permissions(&locked_dir, std::fs::Permissions::from_mode(0o000)).unwrap();
		std::os::unix::fs::symlink(local.join("nowhere"), local.join("dangling")).unwrap();
		let mut completed = None;
		let report = engine
			.sync_once_observed(pair, &mut |event| {
				if let SyncEvent::PassCompleted { report } = event {
					completed = Some(report);
				}
			})
			.await
			.unwrap();
		std::fs::set_permissions(&locked_dir, std::fs::Permissions::from_mode(0o755)).unwrap();

		let seen: Vec<_> = report
			.problems
			.iter()
			.map(|problem| {
				(
					problem.rel_path.as_str(),
					problem.subject,
					problem.cause,
					problem.holds_deletions,
				)
			})
			.collect();
		let mut expected = vec![
			(
				"locked",
				SyncProblemSubject::Directory,
				SyncProblemCause::AccessDenied,
				holds_deletions,
			),
			(
				"dangling",
				SyncProblemSubject::Item,
				SyncProblemCause::LinkUnusable,
				false,
			),
		];
		if !holds_deletions {
			// Neither before the other but by its path.
			expected.reverse();
		}
		assert_eq!(seen, expected, "{mode:?}: {:?}", report.failures);
		assert_eq!(report.problems_total, 2);
		assert!(matches!(
			report.scan_gaps.as_slice(),
			[gap] if gap.rel_path == "locked"
				&& matches!(
					gap.cause,
					ScanGapCause::Unreadable { cause: SyncProblemCause::AccessDenied, .. }
				)
		));
		assert_eq!(
			format!("{:?}", completed),
			format!("{:?}", Some(report)),
			"the event says what the call does"
		);
	}
}

/// A pass that cannot plan yet, as the cache has not listed the cloud, fails for that.
#[test]
fn a_cloud_not_listed_yet_is_one_that_is_loading() {
	let error = remote_not_converged(PAIR, Uuid::from_u128(1));
	assert_eq!(problem::of_pass(&error), SyncProblemCause::CloudLoading);
	assert_eq!(
		problem::of_pass(&error.with_context("preparing")),
		SyncProblemCause::CloudLoading
	);
}

/// A local folder that is gone is one problem of the pair, which holds its deletions.
#[tokio::test]
async fn a_missing_local_folder_is_a_problem_of_the_pair() {
	let dir = tempfile::tempdir().unwrap();
	let (engine, pair, _cache, _reach, _catch_ups, _registered) =
		a_pair_whose_cache_socket_is_down(dir.path(), SyncMode::TwoWay).await;
	std::fs::remove_dir(dir.path().join("local")).unwrap();

	let report = engine.sync_once(pair).await.unwrap();

	assert_eq!(report.problems_total, 1, "{:?}", report.problems);
	let [problem] = report.problems.as_slice() else {
		panic!("{:?}", report.problems);
	};
	assert_eq!(problem.cause, SyncProblemCause::SyncFolderUnavailable);
	assert_eq!(problem.subject, SyncProblemSubject::Pair);
	assert!(problem.holds_deletions);
	assert!(
		report.scan_gaps.iter().any(|gap| matches!(
			gap.cause,
			ScanGapCause::Unreadable {
				cause: SyncProblemCause::SyncFolderUnavailable,
				..
			}
		)),
		"{:?}",
		report.scan_gaps
	);
}

/// Which of `remembered` a pass of `prep` finds ended, however it reconciles, each as its kind and
/// path.
fn found_ended(
	prep: &Prepared,
	errors: &[ScanError],
	remembered: &[Remembered],
) -> Vec<(Kind, String)> {
	let (_dir, stage) = Stage::in_temp_dir();
	let questions = Questions {
		remembered: remembered.to_vec(),
		unread: Unread::by_errors(prep, errors),
		root_unavailable: false,
	};
	let (_, evidence) = reconcile_screen_and_show(
		prep,
		screen_state(prep),
		|| Ok(stage),
		|plan| questions.weigh(prep, plan).unwrap(),
	)
	.unwrap();
	evidence
		.ended
		.into_iter()
		.map(|ended| (ended.kind, ended.rel_path))
		.collect()
}

fn read_extent(prep: &Prepared) -> ReadExtent {
	ReadExtent::of(prep, false, Utc::now())
}

fn problem_of(kind: Kind, rel_path: &str) -> Remembered {
	remembered(kind, rel_path, SyncProblemCause::Unknown, None)
}

/// A pass that read everything, and can be believed, ends all that it did not meet again.
#[test]
fn a_whole_read_ends_what_it_covers() {
	let read = || pass_beside_a_synced_file(vec![], vec![], view(Vec::new(), Vec::new(), &[]));
	let items = [Kind::Unread, Kind::Checked, Kind::Cloud, Kind::Action];
	let mut problems: Vec<Remembered> = items
		.iter()
		.flat_map(|kind| ["d", "d/x", "e"].map(|path| problem_of(*kind, path)))
		.collect();
	problems.push(remembered(
		Kind::Root,
		"",
		SyncProblemCause::SyncFolderUnavailable,
		None,
	));
	problems.push(problem_of(Kind::UserIgnore, ""));

	let stays = |prep: &Prepared| -> Vec<(Kind, String)> {
		let ended = found_ended(prep, &[], &problems);
		problems
			.iter()
			.map(|problem| (problem.kind, problem.rel_path.clone()))
			.filter(|problem| !ended.contains(problem))
			.collect()
	};
	let at = |kinds: &[Kind], paths: &[&str]| -> Vec<(Kind, String)> {
		kinds
			.iter()
			.flat_map(|kind| paths.iter().map(|path| (*kind, path.to_string())))
			.collect()
	};
	let everywhere = ["d", "d/x", "e"];
	let with_root = |mut stays: Vec<(Kind, String)>| {
		stays.push((Kind::Root, String::new()));
		stays
	};
	assert_eq!(stays(&read()), []);

	// What it could not read it says nothing of, nor of what is in there.
	assert_eq!(
		stays(&incomplete(read(), &["d"])),
		at(&[Kind::Unread, Kind::Checked, Kind::Action], &["d", "d/x"])
	);
	// A directory it read is read, though not all that is in it.
	let mut in_d = at(&[Kind::Unread, Kind::Checked], &["d/x"]);
	in_d.extend(at(&[Kind::Action], &["d", "d/x"]));
	assert_eq!(stays(&incomplete(read(), &["d/x"])), in_d);
	// The root, or no telling what.
	for unread in [&[""] as &[&str], &[]] {
		assert_eq!(
			stays(&incomplete(read(), unread)),
			at(&[Kind::Unread, Kind::Checked, Kind::Action], &everywhere)
		);
	}

	let mut scoped = read();
	scoped.read = PassRead::Scoped(BTreeSet::from(["d".to_string()]));
	assert_eq!(stays(&scoped), with_root(at(&items, &everywhere)));

	for change in [
		(|prep| prep.remote_converged = false) as fn(&mut Prepared),
		|prep| prep.remote_emptied = true,
	] {
		let mut prep = read();
		change(&mut prep);
		assert_eq!(stays(&prep), at(&[Kind::Cloud, Kind::Action], &everywhere));
	}

	// As on a volume that is not mounted.
	let mut emptied = read();
	emptied.local_scan.nodes = Vec::<(String, LocalNode)>::new().into_iter().collect();
	assert_eq!(
		stays(&emptied),
		with_root(at(
			&[Kind::Unread, Kind::Checked, Kind::Action],
			&everywhere
		))
	);
}

/// What is ignored is nobody's problem any more, whatever else the read could not see.
#[test]
fn an_ignored_path_is_no_problem() {
	let mut prep = incomplete(
		pass_beside_a_synced_file(vec![], vec![], view(Vec::new(), Vec::new(), &[])),
		&[""],
	);
	prep.remote_converged = false;
	prep.facts
		.ignored_local
		.insert("hidden".to_string(), by_root_file("hidden"));
	let kinds = [Kind::Unread, Kind::Checked, Kind::Cloud, Kind::Action];
	let problems: Vec<Remembered> = kinds
		.iter()
		.flat_map(|kind| ["hidden", "hidden/x", "hid"].map(|path| problem_of(*kind, path)))
		.collect();
	let mut ended = found_ended(&prep, &[], &problems);
	ended.sort();
	let expected: Vec<(Kind, String)> = kinds
		.iter()
		.flat_map(|kind| ["hidden", "hidden/x"].map(|path| (*kind, path.to_string())))
		.collect();
	assert_eq!(ended, expected);
}

/// A change-scoped pass ends the local problems it looked at again. One that finds nothing at a path
/// may have found a link that still leads nowhere.
#[test]
fn a_change_scoped_pass_ends_what_it_looked_at_again() {
	let mut prep = pass_beside_a_synced_file(vec![], vec![], view(Vec::new(), Vec::new(), &[]));
	prep.read = PassRead::Scoped(BTreeSet::new());
	let walked = |complete| {
		let walk = pass_beside_a_synced_file(vec![], vec![], view(Vec::new(), Vec::new(), &[]));
		LocalObservation::Dir(Box::new(LocalScan {
			complete,
			..walk.local_scan
		}))
	};
	prep.rechecked = Rechecked::of(&LocalObservations {
		observed: [
			("walked".to_string(), walked(true)),
			("half".to_string(), walked(false)),
			(
				"hidden".to_string(),
				LocalObservation::Hidden(by_root_file("hidden")),
			),
		]
		.into(),
		siblings: BTreeMap::new(),
		ignore_blocked: BTreeSet::new(),
		protected_links: BTreeSet::new(),
		complete: false,
		gaps: ScanGaps::default(),
		errors: Vec::new(),
	});
	let problems = ["walked", "walked/x", "half/x", "hidden", "other"]
		.map(|path| problem_of(Kind::Checked, path));
	assert_eq!(
		found_ended(&prep, &[], &problems),
		["walked", "walked/x", "hidden"].map(|path| (Kind::Checked, path.to_string()))
	);
}

/// What a change-scoped pass knows of the cloud it carries from a whole read, and loses where anything
/// changes. The rule files it has rows of it reads again.
#[test]
fn a_change_scoped_pass_ends_no_problem_of_the_cloud_but_a_rule_files() {
	let mut prep = pass_beside_a_synced_file(
		vec![file_row("d/.filenignore", Uuid::from_u128(1), hash(2))],
		vec![],
		view(Vec::new(), Vec::new(), &[]),
	);
	prep.read = PassRead::Scoped(BTreeSet::new());
	let rule_file = |path| {
		let mut problem = problem_of(Kind::Cloud, path);
		problem.subject = SyncProblemSubject::IgnoreFile;
		problem
	};
	let problems = [
		problem_of(Kind::Cloud, "d"),
		// An item that cannot be decoded, say.
		problem_of(Kind::Cloud, "d/.filenignore"),
		rule_file("d/.filenignore"),
		rule_file("e/.filenignore"),
	];
	assert_eq!(
		found_ended(&prep, &[], &problems),
		[(Kind::Cloud, "d/.filenignore".to_string())]
	);
	prep.remote_converged = false;
	assert_eq!(found_ended(&prep, &[], &problems), []);
}

/// Only a pass that could read everything has checked it, and one that looked at what changed says
/// nothing of the rest of the local folder.
#[test]
fn a_pass_says_how_far_it_read() {
	let read = || pass_beside_a_synced_file(vec![], vec![], view(Vec::new(), Vec::new(), &[]));
	let scoped = |mut prep: Prepared| {
		prep.read = PassRead::Scoped(BTreeSet::new());
		prep
	};
	let says = |prep: &Prepared| {
		let extent = read_extent(prep);
		(extent.checked_at_ms.is_some(), extent.scan_incomplete)
	};
	assert_eq!(says(&read()), (true, Some(false)));
	assert_eq!(says(&incomplete(read(), &["d"])), (true, Some(true)));
	assert_eq!(says(&incomplete(read(), &[])), (true, Some(true)));
	assert_eq!(says(&scoped(read())), (false, Some(false)));
	assert_eq!(
		says(&scoped(incomplete(read(), &["d"]))),
		(false, Some(true))
	);
	// As where a whole read is due.
	assert_eq!(says(&scoped(incomplete(read(), &[]))), (false, None));

	assert_eq!(
		ReadExtent::of(&read(), true, Utc::now()).checked_at_ms,
		None
	);
	for change in [
		(|prep| prep.remote_converged = false) as fn(&mut Prepared),
		|prep| prep.remote_emptied = true,
		|prep| prep.local_scan.nodes = Vec::<(String, LocalNode)>::new().into_iter().collect(),
	] {
		let mut prep = read();
		change(&mut prep);
		assert_eq!(says(&prep), (false, Some(false)));
	}
}

/// What cannot be weighed ends nothing, and fails no pass.
#[test]
fn a_problem_that_cannot_be_weighed_is_none_of_the_passs() {
	assert_eq!(weighed(PAIR, || Ok(1)), Some(1));
	assert_eq!(
		weighed::<()>(PAIR, || Err(rusqlite::Error::QueryReturnedNoRows)),
		None
	);
	assert_eq!(weighed::<()>(PAIR, || panic!("a bug")), None);
}

/// More than a read keeps the gaps of, all of which its errors name.
#[test]
fn a_read_with_many_gaps_still_covers_the_rest() {
	let paths: Vec<String> = (0..150).map(|n| format!("d/{n}")).collect();
	let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
	let mut prep = incomplete(
		pass_beside_a_synced_file(vec![], vec![], view(Vec::new(), Vec::new(), &[])),
		&paths,
	);
	let errors: Vec<ScanError> = paths
		.iter()
		.map(|path| ScanError::Io {
			rel_path: path.to_string(),
			source: std::io::ErrorKind::PermissionDenied.into(),
			failed: ReadFailure::Item { kind: None },
		})
		.collect();
	let problems = ["d/149", "d/150"].map(|path| problem_of(Kind::Unread, path));
	let covered = [(Kind::Unread, "d/150".to_string())];
	assert_eq!(found_ended(&prep, &errors, &problems), covered);

	// One it does not name.
	prep.local_scan
		.gaps
		.note("e", ScanGapCause::ChangedDuringScan);
	assert_eq!(found_ended(&prep, &errors, &problems), []);
}

/// A failed action is over once no such thing is planned for its path, whatever else is.
#[test]
fn a_failed_action_is_over_once_its_like_is_not_planned() {
	let [file, dir] = [1, 2].map(Uuid::from_u128);
	let none = || view(Vec::new(), Vec::new(), &[]);
	let in_cloud = |hash| {
		view(
			vec![remote_dir("a", dir), remote_file("a/x", file, hash, 4)],
			Vec::new(),
			&[],
		)
	};
	let here = || vec![local_dir("a"), local_file("a/x", hash(2))];
	let rows = || vec![dir_row("a", dir), file_row("a/x", file, hash(2))];
	let effects = [
		None,
		Some(Effect::WritesLocal),
		Some(Effect::WritesRemote),
		Some(Effect::DeletesLocal),
		Some(Effect::DeletesRemote),
	];
	let problems =
		effects.map(|effect| remembered(Kind::Action, "a/x", SyncProblemCause::Unknown, effect));
	for (what, prep, stay) in [
		(
			"an upload",
			pass_beside_a_synced_file(vec![], here(), none()),
			vec![None, Some(Effect::WritesRemote)],
		),
		(
			"a download",
			pass_beside_a_synced_file(vec![], vec![], in_cloud(hash(2))),
			vec![None, Some(Effect::WritesLocal)],
		),
		(
			"a deletion in the cloud",
			pass_beside_a_synced_file(rows(), vec![], in_cloud(hash(2))),
			vec![None, Some(Effect::DeletesRemote)],
		),
		(
			"a local deletion",
			pass_beside_a_synced_file(rows(), here(), none()),
			vec![None, Some(Effect::DeletesLocal)],
		),
		(
			"a conflict",
			pass_beside_a_synced_file(vec![], here(), in_cloud(hash(3))),
			vec![None],
		),
		(
			"a conflict above it",
			pass_beside_a_synced_file(vec![], vec![local_file("a", hash(2))], in_cloud(hash(3))),
			effects.to_vec(),
		),
		(
			"nothing",
			pass_beside_a_synced_file(rows(), here(), in_cloud(hash(2))),
			vec![],
		),
	] {
		let (_dir, stage) = Stage::in_temp_dir();
		let questions = Questions {
			remembered: problems.to_vec(),
			unread: Unread::Nothing,
			root_unavailable: false,
		};
		let (_, evidence) = reconcile_screen_and_show(
			&prep,
			screen_state(&prep),
			|| Ok(stage),
			|plan| questions.weigh(&prep, plan).unwrap(),
		)
		.unwrap();
		let ended: Vec<Option<Effect>> = evidence.ended.iter().map(|ended| ended.effect).collect();
		let stayed: Vec<Option<Effect>> = effects
			.into_iter()
			.filter(|effect| !ended.contains(effect))
			.collect();
		assert_eq!(stayed, stay, "{what}");
	}
}

/// A pass that was cancelled, or whose pair is paused, says nothing of what ended. One that could not
/// get all its work done does, but not that all is well.
#[tokio::test]
async fn only_a_pass_that_ran_to_its_end_says_what_ended() {
	let (_root, engine, pair, path) = engine_with_pair("pass_end").await;
	let gate = engine.pass_gate(pair).await.unwrap();
	let prep = pass_beside_a_synced_file(vec![], vec![], view(Vec::new(), Vec::new(), &[]));
	let end = |report: &SyncReport| {
		let evidence = ReadEvidence {
			ended: vec![problem_of(Kind::Unread, "a")],
			both_sides: true,
		};
		let mended = vec!["b".to_string()];
		pass_end(read_extent(&prep), &gate, report, Some(evidence), mended)
			.ran
			.map(|ran| (ran.ended.len(), ran.settled, ran.pair.clean))
	};
	let all_well = Some((1, vec!["b".to_string()], true));
	let not_all_well = Some((1, vec!["b".to_string()], false));
	let interrupted = SyncReport {
		interrupted: 1,
		..SyncReport::default()
	};
	let locked_out = SyncReport {
		lock_failed: Some(lock_failure()),
		..interrupted.clone()
	};
	let halted = SyncReport {
		halted: Some(super::super::HaltReason::RemoteUnavailable),
		halted_by: Some(apply_support::halt_failure(
			crate::sync_engine::HaltReason::RemoteUnavailable,
		)),
		..SyncReport::default()
	};
	let failed_again = SyncReport {
		transient_failures: vec![failed_path("b", "no")],
		..halted.clone()
	};
	assert_eq!(end(&SyncReport::default()), all_well);
	assert_eq!(end(&halted), not_all_well);
	assert_eq!(end(&locked_out), not_all_well);
	assert_eq!(end(&failed_again), Some((1, vec![], false)));
	assert_eq!(end(&interrupted), None);
	engine.pause_pair(pair).await.unwrap();
	assert_eq!(end(&SyncReport::default()), None);

	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// The keys of `pair`'s problems, in the order they are listed.
fn problem_keys(engine: &SyncEngine, pair: PairId) -> Vec<String> {
	engine
		.list_problems(pair, None, 0, usize::MAX)
		.unwrap()
		.problems
		.into_iter()
		.map(|known| known.key)
		.collect()
}

/// Those of `pair`'s problems that are as old as [`backdate`] made them.
#[cfg(unix)]
fn old_problem_keys(engine: &SyncEngine, pair: PairId) -> Vec<String> {
	engine
		.list_problems(pair, None, 0, usize::MAX)
		.unwrap()
		.problems
		.into_iter()
		.filter(|known| known.first_seen_ms == LONG_AGO_MS)
		.map(|known| known.key)
		.collect()
}

fn backdate_problems(engine: &SyncEngine, pair: PairId) {
	backdate(&engine.problems.of(pair).unwrap());
}

/// Have `pair`'s account found full.
fn fill_account(engine: &SyncEngine, pair: PairId) {
	engine
		.problems
		.begin_pass(pair)
		.fail(&Error::custom(ErrorKind::MaxStorageReached, "full"));
}

/// A pair of a synced `keep.txt` and a problem of each kind, none of which any pass acts on.
#[cfg(unix)]
async fn pair_with_problems(dir: &Path) -> (SyncEngine, PairId, PathBuf, Arc<()>) {
	let (engine, pair, cache, _reach, _catch_ups, registered) =
		a_pair_whose_cache_socket_is_down(dir, SyncMode::TwoWay).await;
	let [account, keep, bad, unreadable] = [1, 2, 3, 4].map(Uuid::from_u128);
	let synced = Blake3Hash::from(*blake3::hash(b"synced").as_bytes());
	let mut state = CacheState::new_on_path(&cache, account);
	// Synced, or the pass would create it in the cloud.
	state
		.upsert_dirs([&cacheable_dir(unreadable, account, "locked")].into_iter())
		.unwrap();
	let file = CacheableFile {
		hash: Some(synced),
		..cacheable_file(keep, account, "keep.txt")
	};
	let misnamed = cacheable_file(bad, account, "not/a name");
	state.upsert_files([&file, &misnamed].into_iter()).unwrap();
	state.add_converged_roots(&[account]).unwrap();
	state.set_watermark(1).unwrap();
	drop(state);
	let local = dir.join("local");
	std::fs::write(local.join("keep.txt"), b"synced").unwrap();
	std::fs::write(local.join("blocked.txt"), b"blocked").unwrap();
	std::fs::write(local.join("a?b"), b"misnamed").unwrap();
	std::os::unix::fs::symlink("nowhere", local.join("link")).unwrap();
	std::fs::create_dir(local.join("locked")).unwrap();
	std::fs::set_permissions(local.join("locked"), std::fs::Permissions::from_mode(0o000)).unwrap();
	// No pass of a test deletes anything from the cloud.
	engine
		.set_delete_guard(pair, DeleteGuard::new(0, 0.0).unwrap())
		.await
		.unwrap();
	let store = engine.pair_store(pair).await.unwrap();
	{
		let store = locked(&store);
		for row in [
			file_row("keep.txt", keep, synced),
			dir_row("locked", unreadable),
		] {
			store.upsert_entry(pair, &row).unwrap();
		}
		let now = Utc::now().timestamp_millis();
		for _ in 0..3 {
			store
				.record_failure(
					pair,
					"blocked.txt",
					"no",
					SyncProblemCause::AccessDenied,
					now,
				)
				.unwrap();
		}
	}
	engine.sync_once(pair).await.unwrap();
	assert_eq!(problem_keys(&engine, pair), PROBLEMS);
	backdate_problems(&engine, pair);
	(engine, pair, local, registered)
}

/// The keys of the problems of [`pair_with_problems`].
#[cfg(unix)]
const PROBLEMS: [&str; 5] = [
	"at:locked",
	"at:a?b",
	"at:blocked.txt",
	"at:link",
	"at:not/a name",
];

/// Let the directory of `local` nobody can read be removed with the rest.
#[cfg(unix)]
fn unlock(local: &Path) {
	std::fs::set_permissions(local.join("locked"), std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// The engine of `pair` under `dir` (see [`a_pair_whose_cache_socket_is_down`]), dropped and opened
/// again.
#[cfg(unix)]
async fn reopened(dir: &Path, pair: PairId) -> (SyncEngine, Arc<()>) {
	let account = Uuid::from_u128(1);
	let client = Arc::new(offline_client_with_root(&account.to_string()));
	// Without its cache, which the pair would subscribe to, and that would ask the server.
	let engine = SyncEngine::open(Arc::clone(&client), dir.join("sync.db"))
		.await
		.unwrap();
	client
		.configure_cache(dir.join("cache.db"), |_| {})
		.await
		.unwrap();
	let (_, _, registered) = stand_in_subscription(&engine, pair, account).await;
	(engine, registered)
}

/// The rows the database of the engine under `dir` keeps of problems.
#[cfg(unix)]
fn kept_problems(dir: &Path) -> usize {
	BaselineStore::open(&dir.join("sync.db"))
		.unwrap()
		.writer()
		.query_row("SELECT COUNT(*) FROM known_problems", [], |row| row.get(0))
		.unwrap()
}

/// What is wrong with a pair is listed again after a restart, as it was, and what was fixed meanwhile
/// goes as soon as a pass has looked.
#[cfg(unix)]
#[tokio::test]
async fn a_restart_keeps_every_problem_until_a_pass_has_looked() {
	let dir = tempfile::tempdir().unwrap();
	let (engine, pair, local, registered) = pair_with_problems(dir.path()).await;
	fill_account(&engine, pair);
	engine.sync_once(pair).await.unwrap();
	fill_account(&engine, pair);
	let before = engine.list_problems(pair, None, 1, 9).unwrap();
	assert_eq!((before.total, before.problems.len()), (6, 5));
	drop((engine, registered));

	let (engine, _registered) = reopened(dir.path(), pair).await;
	let after = engine.list_problems(pair, None, 0, 9).unwrap();
	assert_eq!(after.problems, before.problems);
	assert_eq!(after.checked_at_ms, None);
	assert_eq!(old_problem_keys(&engine, pair), PROBLEMS);

	unlock(&local);
	std::fs::remove_file(local.join("link")).unwrap();
	engine.sync_once(pair).await.unwrap();
	let left = ["at:a?b", "at:blocked.txt", "at:not/a name"];
	assert_eq!(problem_keys(&engine, pair), left);
	assert_eq!(old_problem_keys(&engine, pair), left);
	let page = engine.list_problems(pair, None, 0, 9).unwrap();
	assert!(page.checked_at_ms.is_some());
	assert_eq!(kept_problems(dir.path()), 3);

	engine.remove_pair(pair).await.unwrap();
	assert_eq!(kept_problems(dir.path()), 0);
}

/// An older build neither reads what is kept nor minds it: what it did meanwhile shows as soon as a
/// pass of this one has looked.
#[cfg(unix)]
#[tokio::test]
async fn an_older_build_in_between_leaves_the_problems_to_the_next_pass() {
	let dir = tempfile::tempdir().unwrap();
	let (engine, pair, local, registered) = pair_with_problems(dir.path()).await;
	engine.sync_once(pair).await.unwrap();
	// As it would on a retry of a file that is then deleted.
	{
		let store = engine.pair_store(pair).await.unwrap();
		locked(&store).clear_all_failures(pair).unwrap();
	}
	std::fs::remove_file(local.join("blocked.txt")).unwrap();
	std::fs::rename(local.join("a?b"), local.join("c?d")).unwrap();
	drop((engine, registered));

	let (engine, _registered) = reopened(dir.path(), pair).await;
	assert_eq!(old_problem_keys(&engine, pair), PROBLEMS);
	let blocked = engine.get_problem(pair, "at:blocked.txt").unwrap().unwrap();
	assert_eq!(blocked.problem.cause, SyncProblemCause::AccessDenied);
	assert_eq!((blocked.attempts, blocked.next_try_ms), (1, None));

	engine.sync_once(pair).await.unwrap();
	unlock(&local);
	assert_eq!(
		problem_keys(&engine, pair),
		["at:locked", "at:c?d", "at:link", "at:not/a name"]
	);
	assert_eq!(
		old_problem_keys(&engine, pair),
		["at:locked", "at:link", "at:not/a name"]
	);
}

/// A list that cannot be kept is none of the pass's failures.
#[cfg(unix)]
#[tokio::test]
async fn a_pass_whose_problems_cannot_be_kept_is_as_good() {
	let dir = tempfile::tempdir().unwrap();
	let (engine, pair, local, registered) = pair_with_problems(dir.path()).await;
	let store = engine.pair_store(pair).await.unwrap();
	let refuse = "CREATE TRIGGER refuse BEFORE DELETE ON known_problems
		 BEGIN SELECT RAISE(ABORT, 'refused'); END;";
	locked(&store).writer().execute_batch(refuse).unwrap();
	std::fs::remove_file(local.join("link")).unwrap();
	let expected = ["at:locked", "at:a?b", "at:blocked.txt", "at:not/a name"];

	for _ in 0..2 {
		let report = engine.sync_once(pair).await.unwrap();
		let [unread] = report.failures.as_slice() else {
			panic!("{:?}", report.failures);
		};
		assert_eq!(
			(unread.rel_path.as_str(), unread.step),
			("locked", SyncFailureStep::LocalScan)
		);
		assert!(
			unread.to_string().starts_with("local scan: locked: "),
			"{unread}"
		);
		assert!(report.pass_failure().is_none());
		assert_eq!(problem_keys(&engine, pair), expected);
		assert_eq!(kept_problems(dir.path()), 5);
	}

	locked(&store)
		.writer()
		.execute_batch("DROP TRIGGER refuse")
		.unwrap();
	// A wake with nothing to do is as good a time.
	let changes = engine.pair_changes(pair).await;
	watched(&changes);
	let _left = changes.take();
	engine
		.sync_pass(pair, &mut |_, _| {}, WhenIdle::Skip)
		.await
		.unwrap();
	unlock(&local);
	assert_eq!(kept_problems(dir.path()), 4);
	drop((engine, registered, store));
	let (engine, _registered) = reopened(dir.path(), pair).await;
	assert_eq!(problem_keys(&engine, pair), expected);
}

/// A drive unplugged for a pass, and for one that finds the bare mount point, takes no problem along,
/// nor its age.
#[cfg(unix)]
#[tokio::test]
async fn an_unplugged_root_keeps_every_problem_and_its_age() {
	let dir = tempfile::tempdir().unwrap();
	let (engine, pair, local, _registered) = pair_with_problems(dir.path()).await;
	fill_account(&engine, pair);
	backdate_problems(&engine, pair);
	let mut every = vec!["pair:account_full".to_string()];
	every.extend(PROBLEMS.map(str::to_string));
	let checked_at = || {
		engine
			.list_problems(pair, None, 0, 0)
			.unwrap()
			.checked_at_ms
	};
	let checked = checked_at();
	assert!(checked.is_some());

	let unplugged = dir.path().join("unplugged");
	std::fs::rename(&local, &unplugged).unwrap();
	let report = engine.sync_once(pair).await.unwrap();
	assert_eq!(report.held_deletions(), 2);
	assert_eq!(old_problem_keys(&engine, pair), every);
	let page = engine.list_problems(pair, None, 0, 2).unwrap();
	assert_eq!(page.problems[1].key, "pair:sync_folder_unavailable");
	assert!(page.problems[1].problem.holds_deletions);
	assert!(page.deletions_on_hold);

	// With no local side, nothing is asked of the server either.
	engine
		.problems
		.begin_pass(pair)
		.fail(&Error::custom(ErrorKind::Reqwest, "offline"));
	engine.sync_once(pair).await.unwrap();
	assert!(
		engine
			.get_problem(pair, "pair:server_unreachable")
			.unwrap()
			.is_some()
	);

	std::fs::create_dir(&local).unwrap();
	// Nothing the local side has any say in.
	engine
		.problems
		.begin_pass(pair)
		.fail(&Error::custom(ErrorKind::Reqwest, "offline"));
	assert_eq!(problem_keys(&engine, pair)[1], "pair:server_unreachable");
	let report = engine.sync_once(pair).await.unwrap();
	assert_eq!(report.held_deletions(), 2);
	assert_eq!(old_problem_keys(&engine, pair), every);
	assert!(
		engine
			.get_problem(pair, "pair:server_unreachable")
			.unwrap()
			.is_none()
	);
	assert_eq!(checked_at(), checked);

	std::fs::remove_dir(&local).unwrap();
	std::fs::rename(&unplugged, &local).unwrap();
	engine.sync_once(pair).await.unwrap();
	unlock(&local);
	assert_eq!(problem_keys(&engine, pair), PROBLEMS);
	assert_eq!(old_problem_keys(&engine, pair), PROBLEMS);
}

#[cfg(unix)]
#[tokio::test]
async fn a_partial_pass_elsewhere_ends_no_problem() {
	let dir = tempfile::tempdir().unwrap();
	let (engine, pair, local, _registered) = pair_with_problems(dir.path()).await;
	let changes = engine.pair_changes(pair).await;
	watched(&changes);
	std::fs::write(local.join("x?y"), b"misnamed too").unwrap();
	// Not as announced, which so few paths are too many to be.
	// The link is looked at again, which finds nothing there, as it leads nowhere.
	changes.note_owed(["x?y", "link"]);

	let report = engine.sync_once(pair).await.unwrap();

	assert_eq!(report.full_pass, None);
	assert_eq!(old_problem_keys(&engine, pair), PROBLEMS);
	let mut every = PROBLEMS.map(str::to_string).to_vec();
	every.push("at:x?y".to_string());
	assert_eq!(problem_keys(&engine, pair), every);

	// And one that looks at it again does. What the last one left undone would have it read all.
	let _left = changes.take();
	std::fs::rename(local.join("x?y"), local.join("keep.txt")).unwrap();
	std::fs::write(local.join("keep.txt"), b"synced").unwrap();
	changes.note_owed(["x?y", "keep.txt"]);
	let report = engine.sync_once(pair).await.unwrap();
	unlock(&local);
	assert_eq!(report.full_pass, None);
	assert_eq!(problem_keys(&engine, pair), PROBLEMS);
	assert_eq!(old_problem_keys(&engine, pair), PROBLEMS);
}

#[cfg(unix)]
#[tokio::test]
async fn what_is_fixed_or_newly_ignored_is_listed_no_more() {
	let dir = tempfile::tempdir().unwrap();
	let (engine, pair, local, _registered) = pair_with_problems(dir.path()).await;
	std::fs::remove_file(local.join("link")).unwrap();
	engine
		.set_user_ignore("locked\na[?]b\nblocked.txt")
		.await
		.unwrap();
	engine.sync_once(pair).await.unwrap();
	unlock(&local);
	assert_eq!(problem_keys(&engine, pair), ["at:not/a name"]);
	assert_eq!(old_problem_keys(&engine, pair), ["at:not/a name"]);
}

/// A wake with nothing to look at reports what a pass that found all well does.
#[tokio::test]
async fn an_idle_wake_ends_no_problem() {
	let dir = tempfile::tempdir().unwrap();
	let (engine, pair, cache, _reach, _catch_ups, _registered) =
		a_pair_whose_cache_socket_is_down(dir.path(), SyncMode::TwoWay).await;
	{
		let account = Uuid::from_u128(1);
		let state = CacheState::new_on_path(&cache, account);
		state.add_converged_roots(&[account]).unwrap();
		state.set_watermark(1).unwrap();
	}
	let changes = engine.pair_changes(pair).await;
	watched(&changes);
	assert!(changes.is_idle());
	fill_account(&engine, pair);
	let before = engine.list_problems(pair, None, 0, 9).unwrap();
	assert_eq!(before.total, 1);

	engine
		.sync_pass(pair, &mut |_, _| {}, WhenIdle::Skip)
		.await
		.unwrap();
	engine.plan_pair(pair).await.unwrap();
	engine.pause_pair(pair).await.unwrap();
	engine.sync_once(pair).await.unwrap();
	assert_eq!(engine.list_problems(pair, None, 0, 9).unwrap(), before);

	engine.resume_pair(pair).await.unwrap();
	engine.sync_once(pair).await.unwrap();
	let after = engine.list_problems(pair, None, 0, 9).unwrap();
	assert_eq!(after.total, 0);
	assert!(after.checked_at_ms.is_some());
	assert!(after.revision > before.revision);

	// A healthy pass has nothing to weigh, and changes nothing.
	let weighs = engine.problems.begin_pass(pair);
	assert!(weighs.remembered().is_none());
	assert!(weighs.failing().is_empty());
	engine.sync_once(pair).await.unwrap();
	let healthy = engine.list_problems(pair, None, 0, 9).unwrap();
	assert_eq!(healthy.revision, after.revision);
	// Nor does it have anything to keep.
	assert!(!engine.problems.of(pair).unwrap().unsaved());
}

/// A folder that was backed up and then emptied is as it should be, whatever was wrong before.
#[tokio::test]
async fn a_backup_whose_folder_was_emptied_is_well_again() {
	let dir = tempfile::tempdir().unwrap();
	let (engine, pair, cache, _reach, _catch_ups, _registered) =
		a_pair_whose_cache_socket_is_down(dir.path(), SyncMode::LocalBackup).await;
	let [account, file] = [1, 2].map(Uuid::from_u128);
	let mut state = CacheState::new_on_path(&cache, account);
	state
		.upsert_files([&cacheable_file(file, account, "a.txt")].into_iter())
		.unwrap();
	state.add_converged_roots(&[account]).unwrap();
	state.set_watermark(1).unwrap();
	drop(state);
	let store = engine.pair_store(pair).await.unwrap();
	locked(&store)
		.upsert_entry(pair, &file_row("a.txt", file, hash(1)))
		.unwrap();
	fill_account(&engine, pair);
	engine
		.problems
		.begin_pass(pair)
		.fail(&Error::custom(ErrorKind::Reqwest, "offline"));
	assert_eq!(
		problem_keys(&engine, pair),
		["pair:account_full", "pair:server_unreachable"]
	);

	let report = engine.sync_once(pair).await.unwrap();

	assert_eq!(report.held_deletions(), 0);
	assert!(locked(&store).baseline(pair).unwrap().contains_key("a.txt"));
	assert_eq!(problem_keys(&engine, pair), [""; 0]);
	let page = engine.list_problems(pair, None, 0, 0).unwrap();
	assert!(page.checked_at_ms.is_some());
}

/// A removal of the pair waits for a pass to have kept its problems, and so deletes them too.
#[tokio::test]
async fn a_pass_is_not_over_until_its_problems_are_kept() {
	let dir = tempfile::tempdir().unwrap();
	let (engine, pair, _cache, _reach, _catch_ups, _registered) =
		a_pair_whose_cache_socket_is_down(dir.path(), SyncMode::TwoWay).await;
	let changes = engine.pair_changes(pair).await;
	watched(&changes);
	assert!(changes.is_idle());
	let store = engine.pair_store(pair).await.unwrap();
	fill_account(&engine, pair);
	let control = engine.control_channel(pair).await;

	let mut observer = |_, _| {};
	let mut pass = Box::pin(engine.sync_pass(pair, &mut observer, WhenIdle::Skip));
	{
		let _busy = locked(&store);
		assert!(pass.as_mut().now_or_never().is_none());
		assert!(!control.is_closed());
	}
	pass.await.unwrap();
	assert!(control.is_closed());
	assert!(!engine.problems.of(pair).unwrap().unsaved());
}

/// As above, for a pass that reads the pair.
#[cfg(unix)]
#[tokio::test]
async fn a_pass_that_ran_is_not_over_until_its_problems_are_kept() {
	let dir = tempfile::tempdir().unwrap();
	let (engine, pair, local, _registered) = pair_with_problems(dir.path()).await;
	std::fs::remove_file(local.join("link")).unwrap();
	let problems = engine.problems.of(pair).unwrap();
	let store = engine.pair_store(pair).await.unwrap();
	problems.save(pair, &locked(&store)).unwrap();
	assert!(!problems.unsaved());
	let control = engine.control_channel(pair).await;

	// Whoever holds the store from the pass's last event on keeps it from saving.
	let (held, is_held) = std::sync::mpsc::channel();
	let (release, released) = std::sync::mpsc::channel::<()>();
	let mut holder = Some(move || {
		let _busy = locked(&store);
		held.send(()).unwrap();
		released.recv().unwrap();
	});
	let completed = Arc::new(AtomicBool::new(false));
	let now_completed = Arc::clone(&completed);
	let mut observer = move |event| {
		if matches!(event, SyncEvent::PassCompleted { .. }) {
			std::thread::spawn(holder.take().unwrap());
			is_held.recv().unwrap();
			now_completed.store(true, Ordering::Relaxed);
		}
	};
	let mut pass = Box::pin(engine.sync_once_observed(pair, &mut observer));
	std::future::poll_fn(|cx| {
		assert!(pass.as_mut().poll(cx).is_pending());
		if completed.load(Ordering::Relaxed) {
			std::task::Poll::Ready(())
		} else {
			std::task::Poll::Pending
		}
	})
	.await;
	assert!(problems.unsaved());
	assert!(!control.is_closed());

	release.send(()).unwrap();
	pass.await.unwrap();
	unlock(&local);
	assert!(control.is_closed());
	assert!(!problems.unsaved());
}

/// A directory renamed in the cloud is renamed here by the pass, which met what is wrong in it before
/// that.
#[cfg(unix)]
#[tokio::test]
async fn a_directorys_rename_keeps_the_age_of_the_problems_in_it() {
	let dir = tempfile::tempdir().unwrap();
	let (engine, pair, cache, _reach, _catch_ups, registered) =
		a_pair_whose_cache_socket_is_down(dir.path(), SyncMode::TwoWay).await;
	let [account, docs, file] = [1, 2, 3].map(Uuid::from_u128);
	let synced = Blake3Hash::from(*blake3::hash(b"synced").as_bytes());
	let mut state = CacheState::new_on_path(&cache, account);
	let cached = CacheableFile {
		hash: Some(synced),
		..cacheable_file(file, docs, "a.txt")
	};
	state
		.upsert_dirs([&cacheable_dir(docs, account, "docs")].into_iter())
		.unwrap();
	state.upsert_files([&cached].into_iter()).unwrap();
	state.add_converged_roots(&[account]).unwrap();
	state.set_watermark(1).unwrap();
	let local = dir.path().join("local");
	std::fs::create_dir(local.join("docs")).unwrap();
	std::fs::write(local.join("docs/a.txt"), b"synced").unwrap();
	std::os::unix::fs::symlink("nowhere", local.join("docs/link")).unwrap();
	{
		let store = engine.pair_store(pair).await.unwrap();
		let store = locked(&store);
		for row in [dir_row("docs", docs), file_row("docs/a.txt", file, synced)] {
			store.upsert_entry(pair, &row).unwrap();
		}
	}
	engine.sync_once(pair).await.unwrap();
	assert_eq!(problem_keys(&engine, pair), ["at:docs/link"]);
	backdate_problems(&engine, pair);

	state
		.upsert_dirs([&cacheable_dir(docs, account, "notes")].into_iter())
		.unwrap();
	drop(state);
	let report = engine.sync_once(pair).await.unwrap();
	assert_eq!(report.moved_local, 1, "{:?}", report.failures);
	assert!(local.join("notes/a.txt").exists());
	for _ in 0..2 {
		assert_eq!(problem_keys(&engine, pair), ["at:notes/link"]);
		assert_eq!(old_problem_keys(&engine, pair), ["at:notes/link"]);
		engine.sync_once(pair).await.unwrap();
	}

	drop((engine, registered));
	let (engine, _registered) = reopened(dir.path(), pair).await;
	assert_eq!(old_problem_keys(&engine, pair), ["at:notes/link"]);
	let known = engine.get_problem(pair, "at:notes/link").unwrap().unwrap();
	assert_eq!(known.problem.cause, SyncProblemCause::LinkUnusable);
	assert_eq!(known.problem.rel_path, "notes/link");
	assert_eq!(kept_problems(dir.path()), 1);
}

/// A pass that could not try it, as a directory above it is blocked, has not got to it.
#[tokio::test]
async fn a_retry_under_a_blocked_directory_is_neither_fixed_nor_over() {
	let dir = tempfile::tempdir().unwrap();
	let (engine, pair, cache, _reach, _catch_ups, _registered) =
		a_pair_whose_cache_socket_is_down(dir.path(), SyncMode::TwoWay).await;
	let [account, parent] = [1, 2].map(Uuid::from_u128);
	let mut state = CacheState::new_on_path(&cache, account);
	state
		.upsert_dirs([&cacheable_dir(parent, account, "d")].into_iter())
		.unwrap();
	state.add_converged_roots(&[account]).unwrap();
	state.set_watermark(1).unwrap();
	drop(state);
	let local = dir.path().join("local");
	std::fs::create_dir(local.join("d")).unwrap();
	std::fs::write(local.join("d/x"), b"new").unwrap();
	let store = engine.pair_store(pair).await.unwrap();
	let block = |path: &str| {
		let now = Utc::now().timestamp_millis();
		for _ in 0..3 {
			locked(&store)
				.record_failure(pair, path, "no", SyncProblemCause::AccessDenied, now)
				.unwrap();
		}
	};
	locked(&store)
		.upsert_entry(pair, &dir_row("d", parent))
		.unwrap();
	block("d/x");
	engine.sync_once(pair).await.unwrap();
	let known = engine.get_problem(pair, "at:d/x").unwrap().unwrap();
	assert_eq!(known.problem.subject, SyncProblemSubject::File);
	assert_eq!(known.attempts, 3);
	assert!(known.next_try_ms.is_some());
	backdate_problems(&engine, pair);

	block("d");
	engine.retry_path(pair, "d/x").await.unwrap();
	// Asks for the cloud as it is now, which nothing here answers. The pass reads whole anyway.
	let _asked = engine.pair_changes(pair).await.take();
	let report = engine.sync_once(pair).await.unwrap();

	assert_eq!((report.uploaded, report.interrupted), (0, 0));
	let known = engine.get_problem(pair, "at:d/x").unwrap().unwrap();
	assert!(known.retry_pending);
	assert_eq!(known.first_seen_ms, LONG_AGO_MS);
}

/// What a pass met is listed by the time it says what it is going to do, what it fails at by the time
/// it says so, and that is over once it lands, though a retry has cleared the count of its failures.
#[cfg(unix)]
#[tokio::test]
async fn an_action_is_a_problem_from_when_it_fails_until_it_lands() {
	let dir = tempfile::tempdir().unwrap();
	let (engine, pair, cache, _reach, _catch_ups, _registered) =
		a_pair_whose_cache_socket_is_down(dir.path(), SyncMode::TwoWay).await;
	let [account, new] = [1, 2].map(Uuid::from_u128);
	let mut state = CacheState::new_on_path(&cache, account);
	state
		.upsert_dirs([&cacheable_dir(new, account, "new")].into_iter())
		.unwrap();
	state.add_converged_roots(&[account]).unwrap();
	state.set_watermark(1).unwrap();
	drop(state);
	let local = dir.path().join("local");
	std::os::unix::fs::symlink("nowhere", local.join("link")).unwrap();
	let set_mode = |mode| {
		std::fs::set_permissions(&local, std::fs::Permissions::from_mode(mode)).unwrap();
	};

	set_mode(0o555);
	let mut heard = Vec::new();
	let failed = engine
		.sync_once_observed(pair, &mut |event| {
			if let SyncEvent::Planned { .. }
			| SyncEvent::ActionFailed { .. }
			| SyncEvent::PassCompleted { .. } = event
			{
				heard.push(problem_keys(&engine, pair));
			}
		})
		.await;
	set_mode(0o755);
	assert_eq!(failed.unwrap().local_dirs_created, 0);
	assert_eq!(
		heard,
		[
			vec!["at:link"],
			vec!["at:link", "at:new"],
			vec!["at:link", "at:new"]
		]
	);
	let known = engine.get_problem(pair, "at:new").unwrap().unwrap();
	assert_eq!(known.problem.subject, SyncProblemSubject::Directory);
	assert_eq!(known.problem.cause, SyncProblemCause::AccessDenied);
	assert_eq!(known.attempts, 1);

	engine.retry_path(pair, "new").await.unwrap();
	// Asks for the cloud as it is now, which nothing here answers. The pass reads whole anyway.
	let _asked = engine.pair_changes(pair).await.take();
	let report = engine.sync_once(pair).await.unwrap();
	assert_eq!(report.local_dirs_created, 1, "{:?}", report.failures);
	assert_eq!(problem_keys(&engine, pair), ["at:link"]);
}

/// The list names what failed a pass by the time anybody hears of it, and only a registered pair has
/// one.
#[tokio::test]
async fn a_pairs_problems_come_and_go_with_it() {
	let (_root, engine, pair, path) = engine_with_pair("known_problems").await;
	assert!(engine.list_problems(pair, None, 0, 9).is_err());
	drop(engine);
	let engine = SyncEngine::open(Arc::new(offline_client()), path.clone())
		.await
		.unwrap();
	let page = engine.list_problems(pair, None, 0, 9).unwrap();
	assert_eq!((page.total, page.checked_at_ms), (0, None));

	let mut heard = None;
	engine
		.sync_once_observed(pair, &mut |event| {
			if let SyncEvent::PassFailed { error, cause, .. } = event {
				heard = Some((
					error,
					cause,
					engine.list_problems(pair, None, 0, 9).unwrap(),
				));
			}
		})
		.await
		.expect_err("an offline pass reads no remote side");
	let (error, cause, page) = heard.unwrap();
	let [known] = page.problems.as_slice() else {
		panic!("{page:?}");
	};
	assert_eq!(known.problem.cause, cause);
	assert_eq!(known.problem.detail, error.to_string());
	assert_eq!(known.problem.subject, SyncProblemSubject::Pair);

	engine.retry_all(pair).await.unwrap();
	let key = known.key.as_str();
	let shown = || engine.get_problem(pair, key).unwrap().unwrap();
	assert!(shown().retry_pending);

	let running = engine.problems.begin_pass(pair);
	running.add(&Listed::default(), true, true);
	let on_hold = || {
		engine
			.list_problems(pair, None, 0, 0)
			.unwrap()
			.deletions_on_hold
	};
	assert!(on_hold());
	engine
		.reconfigure_pair(pair, SyncMode::LocalBackup, Backlog::Propagate)
		.await
		.unwrap();
	assert!(!on_hold());
	assert!(shown().retry_pending);

	engine.remove_pair(pair).await.unwrap();
	running.fail(&Error::custom(ErrorKind::Internal, "no"));
	assert!(engine.list_problems(pair, None, 0, 9).is_err());
	assert!(engine.get_problem(pair, key).is_err());

	drop(engine);
	std::fs::remove_file(&path).ok();
}

/// A pass's write about its paths that the store refused reads as the line the pass has always
/// reported it by, and is a problem of the kind the store's answer says.
#[test]
fn a_write_the_store_refused_reads_as_its_line() {
	let full = || {
		rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_FULL), None)
	};
	let answer = full().to_string();
	let cases = [
		(
			NotRecorded::FailureCount {
				rel_path: "docs/a.txt".to_string(),
				error: full(),
			},
			format!("docs/a.txt: recording the failure count failed: {answer}"),
		),
		(
			NotRecorded::Mismatch {
				rel_path: "a.bin".to_string(),
				error: full(),
			},
			format!(
				"a.bin: recording that its remote content does not match its hash failed: {answer}"
			),
		),
		(
			NotRecorded::ClearedFailures {
				paths: 3,
				error: full(),
			},
			format!("clearing the failure count of 3 applied path(s) failed: {answer}"),
		),
		(
			NotRecorded::Untracked { error: full() },
			format!("untracking ignored paths: {answer}"),
		),
		(
			NotRecorded::IgnoredRoots { error: full() },
			format!("recording the ignored paths: {answer}"),
		),
	];
	let paths = ["docs/a.txt", "a.bin", "", "", ""];
	for ((not_recorded, line), rel_path) in cases.into_iter().zip(paths) {
		assert_eq!(not_recorded.to_string(), line);
		assert_eq!(not_recorded.cause(), SyncProblemCause::DeviceFull, "{line}");
		let source = std::error::Error::source(&not_recorded)
			.and_then(|source| source.downcast_ref::<rusqlite::Error>());
		assert_eq!(
			source.and_then(rusqlite::Error::sqlite_error_code),
			Some(rusqlite::ErrorCode::DiskFull),
			"{line}"
		);
		let reported = not_recorded.into_failure(SyncFailureStep::RecordOutcome);
		assert_eq!(reported.to_string(), line);
		assert_eq!(reported.rel_path, rel_path);
		assert_eq!(reported.cause, SyncProblemCause::DeviceFull);
		assert_eq!(reported.error.kind(), ErrorKind::IO, "{line}");
	}
	assert_eq!(
		NotRecorded::Untracked {
			error: rusqlite::Error::QueryReturnedNoRows,
		}
		.cause(),
		SyncProblemCause::Internal
	);
}

/// A narrowed read that finds a protected link the pair carries no longer one, here a file at its
/// path, gives itself up for a whole read, and says so.
#[tokio::test]
async fn a_protected_link_no_longer_one_abandons_the_narrowed_read() {
	let dir = tempfile::tempdir().unwrap();
	let (engine, pair, _local, _health) = watched_pair_owing_a_look(dir.path()).await;
	engine
		.carried
		.lock()
		.await
		.get_mut(&pair)
		.unwrap()
		.facts
		.protected_links
		.insert("a.txt".to_string());
	let mut scope = engine.pair_changes(pair).await.take();
	let remote_root = engine.registered_pair(pair).unwrap().remote_root;
	let converged = engine
		.client
		.sync_root_converged(remote_root)
		.await
		.unwrap()
		.unwrap();
	let inputs = engine.pass_inputs(pair).await.unwrap();

	let scoped = engine
		.prepare_scoped(
			inputs,
			ScopedRead {
				scope: &mut scope,
				converged,
			},
			Seeding::Write,
		)
		.await
		.unwrap();
	match scoped {
		Scoped::Whole(_, reason) => assert_eq!(reason, FullPassReason::ProtectedLinkGone),
		Scoped::Prepared(prep) => panic!("planned from a narrowed read: {:?}", prep.read),
	}
}
