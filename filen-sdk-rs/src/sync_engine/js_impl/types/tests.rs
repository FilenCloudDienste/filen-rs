use std::{path::PathBuf, sync::Arc};

use super::*;
use crate::{
	auth::test_support::offline_client,
	cache::open_sqlite,
	fs::HasUUID,
	sync_engine::{
		IgnoreLevel, LocalSurvey, PairParams, PairPreparation, PairSurvey, PlannedActionKind,
		PlannedNodeKind, RemoteRootCheck, SurveyCollision, SurveyCounts, SurveyLoop,
		SurveyOutsideDir, SurveyUnreadable, SyncEngine, SyncFailureStep, SyncProblemOutlook,
		SyncProblemRetry, SyncProblemSubject, SyncSide, UnsyncableReason,
		apply::test_support::{failure, halt_failure},
		engine::test_support::prepare_and_confirm,
	},
};

fn conflict(index: usize) -> PlannedConflict {
	PlannedConflict {
		rel_path: format!("conflict-{index}"),
		local: Some(PlannedNodeKind::File),
		remote: None,
		reason: ConflictReason::Diverged,
	}
}

fn trash(index: usize) -> PlannedAction {
	PlannedAction {
		kind: PlannedActionKind::TrashRemote,
		rel_path: format!("trash-{index}"),
		node: PlannedNodeKind::File,
		size: Some(1),
		transfer: None,
	}
}

fn report_with(entries: usize) -> SyncReport {
	SyncReport {
		conflicts: (0..entries).map(conflict).collect(),
		held: (0..entries).map(trash).collect(),
		unsyncable: (0..entries)
			.map(|index| UnsyncablePath {
				rel_path: format!("unsyncable-{index}"),
				reason: UnsyncableReason::RemoteUndecodable,
			})
			.collect(),
		ignored: (0..entries)
			.map(|index| IgnoredPath {
				rel_path: format!("ignored-{index}"),
				level: IgnoreLevel::User,
				pattern: "*.tmp".to_owned(),
				tracked: false,
			})
			.collect(),
		failures: (0..entries)
			.map(|index| {
				failure(
					&format!("failure-{index}"),
					SyncFailureStep::Upload,
					ErrorKind::IO,
					"denied",
				)
			})
			.collect(),
		quarantined: (0..entries)
			.map(|index| format!("quarantined-{index}"))
			.collect(),
		..SyncReport::default()
	}
}

fn list_lengths(report: &SyncPassReport) -> [usize; 6] {
	[
		report.conflicts.len(),
		report.held.len(),
		report.unsyncable.len(),
		report.ignored.len(),
		report.failures.len(),
		report.quarantined.len(),
	]
}

fn totals(report: &SyncPassReport) -> [u64; 6] {
	[
		report.conflicts_total,
		report.held_total,
		report.unsyncable_total,
		report.ignored_total,
		report.failures_total,
		report.quarantined_total,
	]
}

#[test]
fn a_report_at_the_limit_keeps_every_entry() {
	let report = SyncPassReport::from(report_with(1000));

	assert_eq!(list_lengths(&report), [1000; 6]);
	assert_eq!(totals(&report), [1000; 6]);
	assert_eq!(report.held_deletions, 1000);
}

#[test]
fn a_report_past_the_limit_keeps_the_first_entries_and_counts_them_all() {
	let report = SyncPassReport::from(report_with(1001));

	assert_eq!(list_lengths(&report), [1000; 6]);
	assert_eq!(totals(&report), [1001; 6]);
	assert_eq!(report.held_deletions, 1001);
	assert_eq!(report.conflicts.first(), Some(&conflict(0)));
	assert_eq!(report.conflicts.last(), Some(&conflict(999)));
	assert_eq!(
		report
			.failures
			.last()
			.map(|failure| failure.rel_path.as_str()),
		Some("failure-999")
	);
}

#[test]
fn a_report_counts_its_directory_symlinks_past_the_limit() {
	let unsyncable = |reason: UnsyncableReason| {
		move |index| UnsyncablePath {
			rel_path: format!("unsyncable-{index}"),
			reason: reason.clone(),
		}
	};
	let alias = UnsyncableReason::LocalAlias {
		target: "real".to_owned(),
	};
	let report = SyncPassReport::from(SyncReport {
		unsyncable: (0..600)
			.map(unsyncable(UnsyncableReason::RemoteUndecodable))
			.chain((600..1500).map(unsyncable(alias.clone())))
			.collect(),
		..SyncReport::default()
	});

	assert_eq!(report.unsyncable.len(), 1000);
	assert_eq!(report.unsyncable_total, 1500);
	assert_eq!(report.unsyncable_local_alias_total, 900);
	// The engine's order, which a plan's pages share.
	assert_eq!(report.unsyncable.last(), Some(&unsyncable(alias)(999)));
	assert_eq!(
		SyncPassReport::from(report_with(1001)).unsyncable_local_alias_total,
		0
	);
}

#[test]
fn a_report_carries_its_counts_and_why_its_pass_failed() {
	let report = SyncReport {
		downloaded: 2,
		uploaded: 3,
		interrupted: 4,
		halted: Some(HaltReason::LocalStorageFull),
		halted_by: Some(halt_failure(HaltReason::LocalStorageFull)),
		guard: Some(GuardReason::RemoteEmptied { deletions: 5 }),
		deletion_token: Some("token".to_owned()),
		..SyncReport::default()
	};
	let mirrored = SyncPassReport::from(report);

	assert_eq!(mirrored.downloaded, 2);
	assert_eq!(mirrored.uploaded, 3);
	assert_eq!(mirrored.interrupted, 4);
	assert_eq!(mirrored.halted, Some(HaltReason::LocalStorageFull));
	assert_eq!(
		mirrored.guard,
		Some(SyncGuardReason::RemoteEmptied { deletions: 5 })
	);
	assert_eq!(mirrored.deletion_token.as_deref(), Some("token"));
	let pass_failure = mirrored.pass_failure.expect("the pass halted");
	assert_eq!(pass_failure.rel_path, "held.bin");
	assert_eq!(pass_failure.step, SyncFailureStep::Download);
	assert_eq!(
		pass_failure.error.kind(),
		HaltReason::LocalStorageFull.error_kind()
	);
	assert_eq!(
		pass_failure.error.inner_message().as_deref(),
		Some("the local disk is full: no further downloads were started this pass")
	);
	let healthy = SyncPassReport::from(SyncReport::default());
	assert!(healthy.pass_failure.is_none());
}

/// What became of a decision about the held batch crosses with the guard's counts widened.
#[test]
fn a_report_carries_what_became_of_a_decision_about_its_held_batch() {
	let mirrored = |decision| {
		SyncPassReport::from(SyncReport {
			deletion_decision: Some(decision),
			..SyncReport::default()
		})
		.deletion_decision
	};

	assert_eq!(
		mirrored(DeletionDecisionOutcome::ApprovalRefused(
			GuardReason::RemoteUnconverged { deletions: 3 }
		)),
		Some(SyncDeletionDecisionOutcome::ApprovalRefused {
			reason: SyncGuardReason::RemoteUnconverged { deletions: 3 }
		})
	);
	assert_eq!(
		mirrored(DeletionDecisionOutcome::ApprovalPartial(
			GuardReason::ScanIncomplete
		)),
		Some(SyncDeletionDecisionOutcome::ApprovalPartial {
			reason: SyncGuardReason::ScanIncomplete
		})
	);
	assert_eq!(
		mirrored(DeletionDecisionOutcome::RestoreRefused(
			RestoreRefusal::Guard(UnverifiedHold::RemoteEmptied { deletions: 4 })
		)),
		Some(SyncDeletionDecisionOutcome::RestoreRefused {
			refusal: SyncRestoreRefusal::Guard {
				reason: SyncUnverifiedHold::RemoteEmptied { deletions: 4 }
			}
		})
	);
	assert_eq!(
		mirrored(DeletionDecisionOutcome::RestoreRefused(
			RestoreRefusal::Untrusted(UntrustedAbsence::RemoteEmpty)
		)),
		Some(SyncDeletionDecisionOutcome::RestoreRefused {
			refusal: SyncRestoreRefusal::Untrusted {
				absence: UntrustedAbsence::RemoteEmpty
			}
		})
	);
	assert_eq!(
		mirrored(DeletionDecisionOutcome::RestoreRefused(
			RestoreRefusal::NoBatch
		)),
		Some(SyncDeletionDecisionOutcome::RestoreRefused {
			refusal: SyncRestoreRefusal::NoBatch
		})
	);
	assert_eq!(
		SyncPassReport::from(SyncReport::default()).deletion_decision,
		None
	);
}

/// The engine's own count, not how many it listed or how many cross.
#[test]
fn a_report_lists_the_first_problems_and_counts_them_all() {
	let problem = |index: usize| SyncProblem {
		cause: SyncProblemCause::FileInUse,
		subject: SyncProblemSubject::File,
		rel_path: format!("{index}"),
		side: Some(SyncSide::Local),
		line: None,
		outlook: SyncProblemOutlook::KeepsTrying,
		retry: SyncProblemRetry::Useful,
		ignorable: true,
		holds_deletions: false,
		detail: "in use".to_owned(),
	};
	let mirrored = SyncPassReport::from(SyncReport {
		problems: (0..1500).map(problem).collect(),
		problems_total: 12_000,
		..SyncReport::default()
	});

	assert_eq!(
		mirrored.problems,
		(0..1000).map(problem).collect::<Vec<_>>()
	);
	assert_eq!(mirrored.problems_total, 12_000);
}

#[test]
fn a_report_names_the_paths_its_scan_could_not_read_and_why() {
	let report = SyncReport {
		guard: Some(GuardReason::ScanIncomplete),
		scan_gaps: vec![
			ScanGap {
				rel_path: "locked".to_owned(),
				cause: ScanGapCause::Unreadable {
					kind: std::io::ErrorKind::PermissionDenied,
					cause: SyncProblemCause::AccessDenied,
				},
			},
			ScanGap {
				rel_path: "moving".to_owned(),
				cause: ScanGapCause::ChangedDuringScan,
			},
			ScanGap {
				rel_path: "bad\u{fffd}".to_owned(),
				cause: ScanGapCause::NonUtf8Name,
			},
		],
		scan_gaps_total: 250,
		..SyncReport::default()
	};
	let mirrored = SyncPassReport::from(report);

	assert_eq!(
		mirrored.scan_gaps,
		vec![
			SyncScanGap {
				rel_path: "locked".to_owned(),
				cause: SyncScanGapCause::Unreadable {
					kind: "PermissionDenied".to_owned(),
					cause: SyncProblemCause::AccessDenied,
				},
			},
			SyncScanGap {
				rel_path: "moving".to_owned(),
				cause: SyncScanGapCause::ChangedDuringScan,
			},
			SyncScanGap {
				rel_path: "bad\u{fffd}".to_owned(),
				cause: SyncScanGapCause::NonUtf8Name,
			},
		]
	);
	assert_eq!(mirrored.scan_gaps_total, 250);
}

#[test]
fn unverified_holds_map_with_their_counts() {
	let cases = [
		(
			UnverifiedHold::ScanIncomplete,
			SyncUnverifiedHold::ScanIncomplete,
		),
		(
			UnverifiedHold::RemoteUnconverged { deletions: 2 },
			SyncUnverifiedHold::RemoteUnconverged { deletions: 2 },
		),
		(
			UnverifiedHold::RemoteEmptied { deletions: 3 },
			SyncUnverifiedHold::RemoteEmptied { deletions: 3 },
		),
	];
	for (hold, expected) in cases {
		assert_eq!(SyncUnverifiedHold::from(hold), expected);
		assert_eq!(
			SyncRestoreRefusal::from(RestoreRefusal::Guard(hold)),
			SyncRestoreRefusal::Guard { reason: expected }
		);
	}
}

#[test]
fn guard_reasons_map_with_their_counts() {
	let cases = [
		(GuardReason::ScanIncomplete, SyncGuardReason::ScanIncomplete),
		(
			GuardReason::FirstSyncWithDeletions { deletions: 1 },
			SyncGuardReason::FirstSyncWithDeletions { deletions: 1 },
		),
		(
			GuardReason::RemoteUnconverged { deletions: 2 },
			SyncGuardReason::RemoteUnconverged { deletions: 2 },
		),
		(
			GuardReason::RemoteEmptied { deletions: 3 },
			SyncGuardReason::RemoteEmptied { deletions: 3 },
		),
		(
			GuardReason::ExceededThreshold {
				deletions: 40,
				limit: 10,
			},
			SyncGuardReason::ExceededThreshold {
				deletions: 40,
				limit: 10,
			},
		),
		(
			GuardReason::RestoreUnfinished { deletions: 4 },
			SyncGuardReason::RestoreUnfinished { deletions: 4 },
		),
	];
	for (reason, expected) in cases {
		assert_eq!(SyncGuardReason::from(reason), expected);
	}
}

#[test]
fn events_map_with_their_payloads() {
	let gone = Arc::new(Error::custom(ErrorKind::Unauthenticated, "gone"));
	let denied = SyncFailure::new(
		"a/b.txt",
		SyncFailureStep::Upload,
		SyncProblemCause::AccessDenied,
		Arc::new(Error::custom(ErrorKind::IO, "denied")),
	);
	let cases = [
		(
			SyncEvent::Planned { actions: 7 },
			SyncEventMessage::Planned { actions: 7 },
		),
		(
			SyncEvent::DeletionsHeld {
				count: 12,
				reason: GuardReason::ExceededThreshold {
					deletions: 12,
					limit: 10,
				},
				pass_token: "token".to_owned(),
			},
			SyncEventMessage::DeletionsHeld {
				count: 12,
				reason: SyncGuardReason::ExceededThreshold {
					deletions: 12,
					limit: 10,
				},
				pass_token: "token".to_owned(),
			},
		),
		(
			SyncEvent::Progress {
				rel_path: "a/b.txt".to_owned(),
				direction: TransferDirection::Download,
				bytes: 10,
				total: 20,
			},
			SyncEventMessage::Progress {
				rel_path: "a/b.txt".to_owned(),
				direction: TransferDirection::Download,
				bytes: 10,
				total: 20,
			},
		),
		(
			SyncEvent::Scanning {
				progress: LocalScanProgress {
					entries: 9,
					files_to_hash: 4,
					bytes_to_hash: 400,
					files_hashed: 3,
					bytes_hashed: 350,
				},
			},
			SyncEventMessage::Scanning {
				progress: LocalScanProgress {
					entries: 9,
					files_to_hash: 4,
					bytes_to_hash: 400,
					files_hashed: 3,
					bytes_hashed: 350,
				},
			},
		),
		(
			SyncEvent::Quarantined {
				rel_path: "a/b.txt".to_owned(),
				bin_path: PathBuf::from("/root/.filen-sync-trash/b.txt"),
			},
			SyncEventMessage::Quarantined {
				rel_path: "a/b.txt".to_owned(),
				bin_path: "/root/.filen-sync-trash/b.txt".to_owned(),
			},
		),
		(
			SyncEvent::MovingLocal {
				from: "a".to_owned(),
				to: "b".to_owned(),
			},
			SyncEventMessage::MovingLocal {
				from: "a".to_owned(),
				to: "b".to_owned(),
			},
		),
		(
			SyncEvent::Interrupted { actions: 3 },
			SyncEventMessage::Interrupted { actions: 3 },
		),
		(
			SyncEvent::ActionFailed(denied.clone()),
			SyncEventMessage::ActionFailed {
				failure: denied.clone(),
			},
		),
		(
			SyncEvent::PassFailed {
				error: Arc::clone(&gone),
				cause: SyncProblemCause::SignedOut,
			},
			SyncEventMessage::PassFailed {
				error: Arc::clone(&gone),
				cause: SyncProblemCause::SignedOut,
			},
		),
	];
	for (event, expected) in cases {
		assert_eq!(
			format!("{:?}", SyncEventMessage::from(event)),
			format!("{:?}", expected)
		);
	}
}

/// A failure's error reaches JS as the error the engine reported, not a copy of it.
#[test]
fn failure_events_hand_js_the_error_they_carry() {
	let gone = Arc::new(Error::custom(ErrorKind::Unauthenticated, "gone"));
	let message = SyncEventMessage::from(SyncEvent::PassFailed {
		error: Arc::clone(&gone),
		cause: SyncProblemCause::SignedOut,
	});
	let SyncEventMessage::PassFailed { error, .. } = &message else {
		panic!("{message:?}");
	};
	assert!(Arc::ptr_eq(error, &gone));

	let failure = SyncFailure::new(
		"a.txt",
		SyncFailureStep::Download,
		SyncProblemCause::DeviceFull,
		Arc::clone(&gone),
	);
	let message = SyncEventMessage::from(SyncEvent::ActionFailed(failure));
	let SyncEventMessage::ActionFailed { failure } = &message else {
		panic!("{message:?}");
	};
	assert!(Arc::ptr_eq(&failure.error, &gone));
}

#[test]
fn a_conflict_event_carries_its_reason() {
	assert_eq!(
		format!(
			"{:?}",
			SyncEventMessage::from(SyncEvent::Conflict {
				rel_path: "x".to_owned(),
				reason: ConflictReason::RemoteKeepsDir,
			})
		),
		format!(
			"{:?}",
			SyncEventMessage::Conflict {
				rel_path: "x".to_owned(),
				reason: ConflictReason::RemoteKeepsDir,
			}
		)
	);
}

#[test]
fn a_report_keeps_each_conflicts_reason() {
	let held = PlannedConflict {
		rel_path: "x".to_owned(),
		local: Some(PlannedNodeKind::Dir),
		remote: Some(PlannedNodeKind::File),
		reason: ConflictReason::LocalKeepsDir,
	};
	let report = SyncPassReport::from(SyncReport {
		conflicts: vec![held.clone()],
		..SyncReport::default()
	});
	assert_eq!(report.conflicts, [held]);
}

#[test]
fn a_completed_pass_carries_its_capped_report() {
	let message = SyncEventMessage::from(SyncEvent::PassCompleted {
		report: report_with(1001),
	});

	let SyncEventMessage::PassCompleted { report } = message else {
		panic!("a completed pass mapped to {message:?}");
	};
	assert_eq!(list_lengths(&report), [1000; 6]);
	assert_eq!(totals(&report), [1001; 6]);
}

#[test]
fn delete_guards_map_to_their_state() {
	assert_eq!(
		DeleteGuardState::from(DeleteGuard::default()),
		DeleteGuardState::Limited {
			floor: 10,
			ratio: 0.5
		}
	);
	assert_eq!(
		DeleteGuardState::from(DeleteGuard::unlimited()),
		DeleteGuardState::Unlimited
	);
	assert_eq!(
		DeleteGuardState::from(DeleteGuard::new(3, 0.25).unwrap()),
		DeleteGuardState::Limited {
			floor: 3,
			ratio: 0.25
		}
	);
}

#[test]
fn pause_options_map_both_ways() {
	let options = PauseOptions::from(SyncPauseOptions {
		mode: PauseMode::Suspend,
		cancel_after_ms: Some(1500),
	});
	assert_eq!(options.mode, PauseMode::Suspend);
	assert_eq!(options.cancel_after, Some(Duration::from_millis(1500)));

	let never = PauseOptions::from(SyncPauseOptions {
		mode: PauseMode::Cancel,
		cancel_after_ms: None,
	});
	assert_eq!(never.cancel_after, None);

	assert_eq!(
		SyncPauseOptions::from(PauseOptions::default()),
		SyncPauseOptions {
			mode: PauseMode::Suspend,
			cancel_after_ms: Some(300_000),
		}
	);
}

#[test]
fn a_negative_pair_id_is_an_internal_error() {
	assert_eq!(pair_id_out(7).unwrap(), 7);
	assert_eq!(pair_id_out(-1).unwrap_err().kind(), ErrorKind::Internal);
}

/// The refusal a second engine on an open baseline fails with, read off the engine's own error.
#[tokio::test]
async fn a_baseline_in_use_reads_as_its_refusal() {
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("baseline.db");
	let _first = SyncEngine::open(Arc::new(offline_client()), path.clone())
		.await
		.unwrap();

	let error = match SyncEngine::open(Arc::new(offline_client()), path.clone()).await {
		Ok(_) => panic!("a second engine opened a baseline the first one has open"),
		Err(error) => error,
	};
	assert_eq!(
		sync_refusal(&error),
		Some(SyncRefusal::BaselineInUse {
			path: path.to_string_lossy().into_owned(),
		})
	);
}

/// The refusal an open of a baseline stamped at a schema version this build does not read fails
/// with, read off the engine's own error and naming both versions, and the DB left as it was.
#[tokio::test]
async fn a_baseline_at_another_schema_version_is_refused_as_a_typed_refusal() {
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("baseline.db");
	drop(
		SyncEngine::open(Arc::new(offline_client()), path.clone())
			.await
			.unwrap(),
	);
	let user_version = |conn: &rusqlite::Connection| -> i64 {
		conn.query_row("PRAGMA user_version", [], |row| row.get(0))
			.unwrap()
	};
	let conn = open_sqlite(&path).unwrap();
	let current = user_version(&conn);
	conn.execute_batch("PRAGMA user_version = 1000;").unwrap();
	drop(conn);

	let error = match SyncEngine::open(Arc::new(offline_client()), path.clone()).await {
		Ok(_) => panic!("an engine opened a baseline at another schema version"),
		Err(error) => error,
	};
	assert_eq!(error.kind(), ErrorKind::InvalidState);
	assert_eq!(
		sync_refusal(&error),
		Some(SyncRefusal::BaselineSchemaMismatch {
			path: path.to_string_lossy().into_owned(),
			found: 1000,
			expected: current,
		})
	);
	assert_eq!(
		user_version(&open_sqlite(&path).unwrap()),
		1000,
		"the refused DB was rewritten"
	);
}

/// The refusal of the prepare of `local_root` against `remote_root` for a two-way pair, as JS reads
/// it; `None` for a confirmable one.
async fn refusal_of(
	engine: &SyncEngine,
	local_root: PathBuf,
	remote_root: Uuid,
) -> Option<SyncRefusal> {
	let params = PairParams {
		local_root,
		remote_root,
		mode: SyncMode::TwoWay,
	};
	match engine.prepare_pair(&params, &mut |_| {}).await.unwrap() {
		PairPreparation::Confirmable { .. } => None,
		PairPreparation::Refused { refusal, .. } => sync_refusal(&refusal),
	}
}

/// The refusals a prepare carries for overlapping roots, read off the engine's own errors, naming
/// the conflicting pair by its JS id. Both are decided before any request, which the offline client
/// could not answer.
#[tokio::test]
async fn an_overlapping_pair_reads_as_its_refusal() {
	let dir = tempfile::tempdir().unwrap();
	let outer = dir.path().join("outer");
	let inner = outer.join("inner");
	let other = dir.path().join("other");
	std::fs::create_dir_all(&inner).unwrap();
	std::fs::create_dir_all(&other).unwrap();
	let engine = SyncEngine::open(Arc::new(offline_client()), dir.path().join("baseline.db"))
		.await
		.unwrap();
	// The drive root: its check asks the server nothing.
	let remote = engine.client.root().uuid();
	let pair = prepare_and_confirm(&engine, outer.clone(), remote, SyncMode::TwoWay)
		.await
		.unwrap();
	let pair = u64::try_from(pair).unwrap();

	assert_eq!(
		refusal_of(&engine, inner, Uuid::from_u128(2)).await,
		Some(SyncRefusal::LocalRootNested {
			pair,
			existing: dunce::canonicalize(&outer)
				.unwrap()
				.to_string_lossy()
				.into_owned(),
		})
	);

	assert_eq!(
		refusal_of(&engine, other, remote).await,
		Some(SyncRefusal::RemoteRootInUse {
			pair,
			existing: remote,
		})
	);
}

#[test]
fn a_refused_resolution_reads_as_its_refusal() {
	let error = Error::custom_with_source(
		ErrorKind::InvalidState,
		ResolutionRefused {
			rel_path: "x".to_owned(),
			resolution: ConflictResolution::KeepLocal,
			reason: ConflictReason::RemoteKeepsFile,
		},
		None::<&str>,
	);
	assert_eq!(
		sync_refusal(&error),
		Some(SyncRefusal::ResolutionRefused {
			rel_path: "x".to_owned(),
			resolution: ConflictResolution::KeepLocal,
			reason: ConflictReason::RemoteKeepsFile,
		})
	);
}

#[test]
fn an_error_without_a_refusal_has_none() {
	let error = Error::custom(ErrorKind::InvalidState, "unknown sync pair");
	assert_eq!(sync_refusal(&error), None);
}

#[test]
fn each_preparation_refusal_reads_as_its_refusal() {
	let refusals = [
		(PreparationRefused::Unknown, SyncRefusal::PreparationUnknown),
		(
			PreparationRefused::Used { pair: 4 },
			SyncRefusal::PreparationUsed { pair: 4 },
		),
		(
			PreparationRefused::Superseded,
			SyncRefusal::PreparationSuperseded,
		),
	];
	for (refused, expected) in refusals {
		assert_eq!(sync_refusal(&refused.into()), Some(expected));
	}
}

#[test]
fn a_prepare_stopped_by_a_later_one_reads_as_superseded() {
	// What a prepare still walking fails with when a later one of the same roots begins.
	let error = Error::custom_with_source(
		ErrorKind::Cancelled,
		PreparationRefused::Superseded,
		None::<&str>,
	);
	assert_eq!(
		sync_refusal(&error),
		Some(SyncRefusal::PreparationSuperseded)
	);
}

#[test]
fn each_local_root_refusal_reads_as_its_refusal() {
	let refusals = [
		(
			PairRefusal::LocalRootUnresolvable {
				path: PathBuf::from("/gone"),
				source: std::io::Error::other("no such directory"),
			},
			SyncRefusal::LocalRootUnresolvable {
				path: "/gone".to_owned(),
				reason: "no such directory".to_owned(),
			},
		),
		(
			PairRefusal::LocalRootNotADirectory {
				path: PathBuf::from("/a/file"),
			},
			SyncRefusal::LocalRootNotADirectory {
				path: "/a/file".to_owned(),
			},
		),
		(
			PairRefusal::LocalRootNotUtf8 {
				path: PathBuf::from("/a/root"),
			},
			SyncRefusal::LocalRootNotUtf8 {
				path: "/a/root".to_owned(),
			},
		),
		(
			PairRefusal::LocalRootChanged {
				prepared: PathBuf::from("/a/root"),
				now: PathBuf::from("/b/root"),
			},
			SyncRefusal::LocalRootChanged {
				prepared: "/a/root".to_owned(),
				now: "/b/root".to_owned(),
			},
		),
	];
	for (refusal, expected) in refusals {
		assert_eq!(sync_refusal(&refusal.into()), Some(expected));
	}
}

#[test]
fn each_remote_root_and_mode_refusal_reads_as_its_refusal() {
	let root = Uuid::from_u128(9);
	let refusals = [
		(
			PairRefusal::RemoteRootMissing { root },
			SyncRefusal::RemoteRootMissing { root },
		),
		(
			PairRefusal::RemoteRootTrashed { root },
			SyncRefusal::RemoteRootTrashed { root },
		),
		(
			PairRefusal::RegisteredWithMode {
				pair: 3,
				mode: SyncMode::TwoWay,
				requested: SyncMode::LocalToRemote,
			},
			SyncRefusal::RegisteredWithMode {
				pair: 3,
				mode: SyncMode::TwoWay,
				requested: SyncMode::LocalToRemote,
			},
		),
	];
	for (refusal, expected) in refusals {
		assert_eq!(sync_refusal(&refusal.into()), Some(expected));
	}
}

#[test]
fn a_refusal_naming_a_negative_pair_does_not_cross() {
	let error = PreparationRefused::Used { pair: -1 }.into();
	assert_eq!(sync_refusal(&error), None);
}

/// A confirmable preparation of [`survey_of_every_kind`].
fn surveyed() -> PairPreparation {
	PairPreparation::Confirmable {
		token: "token".to_owned(),
		survey: survey_of_every_kind(),
	}
}

/// A survey whose every count differs from the others, with one entry in each list.
fn survey_of_every_kind() -> PairSurvey {
	PairSurvey {
		local_root: PathBuf::from("/a/root"),
		remote_root: Uuid::from_u128(5),
		mode: SyncMode::LocalBackup,
		existing_pair: Some(6),
		refusal: None,
		remote: Some(RemoteRootCheck::Unverified {
			error: Error::custom(ErrorKind::Server, "the server is down"),
		}),
		local: LocalSurvey {
			complete: true,
			counts: SurveyCounts {
				dirs: 1,
				files: 2,
				bytes: 3,
				symlinks_to_files: 4,
				symlinks_to_dirs: 5,
				outside_dirs: 6,
				aliased_inside: 7,
				aliased_outside: 8,
				loops: 9,
				unreadable: 10,
				ignored: 11,
				ignored_by_defaults: 12,
				collisions: 13,
				invalid_names: 14,
				other_device_dirs: 15,
				rule_errors: 16,
			},
			loops: vec![SurveyLoop {
				rel_path: "z".to_owned(),
				ancestor: PathBuf::from("/a"),
			}],
			unreadable: vec![SurveyUnreadable {
				rel_path: "locked".to_owned(),
				error: "permission denied".to_owned(),
			}],
			collisions: vec![SurveyCollision {
				taken: "A".to_owned(),
				refused: "a".to_owned(),
			}],
			outside_dirs: vec![SurveyOutsideDir {
				rel_path: "out".to_owned(),
				target: PathBuf::from("/elsewhere"),
				other_device: true,
			}],
			invalid_names: vec![UnsyncablePath {
				rel_path: "bad".to_owned(),
				reason: UnsyncableReason::RemoteUndecodable,
			}],
		},
	}
}

#[test]
fn a_preparations_summary_carries_every_count_and_its_lists_every_entry() {
	let (summary, lists) = split_preparation(surveyed()).unwrap();

	assert_eq!(
		summary,
		SyncPairSurvey {
			local_root: "/a/root".to_owned(),
			remote_root: Uuid::from_u128(5),
			mode: SyncMode::LocalBackup,
			existing_pair_id: Some(6),
			refusal: None,
			remote_root_check: Some(survey::SyncRemoteRootCheck::Unverified {
				error: "Error of kind Server: context: the server is down".to_owned(),
				kind: ErrorKind::Server,
			}),
			token: Some("token".to_owned()),
			complete: true,
			dirs: 1,
			files: 2,
			bytes: 3,
			symlinks_to_files: 4,
			symlinks_to_dirs: 5,
			outside_dirs: 6,
			aliased_inside: 7,
			aliased_outside: 8,
			loops: 9,
			unreadable: 10,
			ignored: 11,
			ignored_by_defaults: 12,
			collisions: 13,
			invalid_names: 14,
			other_device_dirs: 15,
			rule_errors: 16,
		}
	);
	assert_eq!(
		lists,
		SurveyLists {
			loops: vec![SyncSurveyLoop {
				rel_path: "z".to_owned(),
				ancestor: "/a".to_owned(),
			}],
			unreadable: vec![SyncSurveyUnreadable {
				rel_path: "locked".to_owned(),
				error: "permission denied".to_owned(),
			}],
			collisions: vec![SyncSurveyCollision {
				taken: "A".to_owned(),
				refused: "a".to_owned(),
			}],
			outside_dirs: vec![SyncSurveyOutsideDir {
				rel_path: "out".to_owned(),
				target: "/elsewhere".to_owned(),
				other_device: true,
			}],
			invalid_names: vec![UnsyncablePath {
				rel_path: "bad".to_owned(),
				reason: UnsyncableReason::RemoteUndecodable,
			}],
		}
	);
}

#[test]
fn a_refused_preparations_summary_carries_its_refusal_and_no_token() {
	let preparation = PairPreparation::Refused {
		refusal: PairRefusal::RemoteRootTrashed {
			root: Uuid::from_u128(5),
		}
		.into(),
		survey: PairSurvey {
			remote: None,
			..survey_of_every_kind()
		},
	};

	let (summary, _) = split_preparation(preparation).unwrap();

	assert_eq!(
		summary.refusal,
		Some(SyncRefusal::RemoteRootTrashed {
			root: Uuid::from_u128(5)
		})
	);
	assert_eq!(summary.token, None);
	assert_eq!(summary.remote_root_check, None);
}

#[test]
fn the_params_of_a_prepare_keep_their_roots_and_mode() {
	let params = PairParams::from(SyncPairParams {
		local_root: "/a/root".to_owned(),
		remote_root: Uuid::from_u128(5),
		mode: SyncMode::RemoteToLocal,
	});

	assert_eq!(
		params,
		PairParams {
			local_root: PathBuf::from("/a/root"),
			remote_root: Uuid::from_u128(5),
			mode: SyncMode::RemoteToLocal,
		}
	);
}
