//! `sync --json`: one JSON object per line for each event, which a program can read as it comes.

use filen_sdk_rs::{
	network::TransferNetState,
	sync_engine::{
		ConflictReason, ConflictResolution, DeletionDecisionOutcome, GuardReason, HaltReason,
		PairId, RestoreRefusal, SyncEvent, SyncFailure, SyncFailureStep, SyncProblemCause,
		TransferDirection, UntrustedAbsence, WatchState, WatchStatus,
	},
};
use serde_json::{Map, Value, json};

use super::{sync_pairs::sync_mode_str, transfers::Transfers};

/// `event` of `pair`, labelled `label`, as one line of JSON. `transfers` gives the bytes the pass
/// has moved, which a progress event and the pass's summary carry.
pub(super) fn event_line(
	pair: PairId,
	label: &str,
	event: &SyncEvent,
	transfers: &Transfers,
) -> String {
	let (name, fields) = event_fields(pair, event, transfers);
	line(pair, label, name, fields)
}

/// `failure` as an object of a completed pass's `failures`: its `path` (`""` for the sync pair as a
/// whole), the `step` it failed at, its `cause`, the `kind` of its error, and its `message`, the line
/// it reads as.
fn failure_object(failure: &SyncFailure) -> Value {
	json!({
		"path": failure.rel_path,
		"step": failure_step_str(failure.step),
		"cause": problem_cause_str(failure.cause),
		"kind": format!("{:?}", failure.error.kind()),
		"message": failure.to_string(),
	})
}

/// How `--json` names `step`.
fn failure_step_str(step: SyncFailureStep) -> &'static str {
	match step {
		SyncFailureStep::Upload => "upload",
		SyncFailureStep::Download => "download",
		SyncFailureStep::CreateRemoteDir => "create_remote_dir",
		SyncFailureStep::CreateLocalDir => "create_local_dir",
		SyncFailureStep::MoveRemote => "move_remote",
		SyncFailureStep::MoveLocal => "move_local",
		SyncFailureStep::TrashRemote => "trash_remote",
		SyncFailureStep::DeleteLocal => "delete_local",
		SyncFailureStep::AdoptBaseline => "adopt_baseline",
		SyncFailureStep::DriveLock => "drive_lock",
		SyncFailureStep::ReadPlan => "read_plan",
		SyncFailureStep::RecordWritten => "record_written",
		SyncFailureStep::RecordOutcome => "record_outcome",
		SyncFailureStep::LocalScan => "local_scan",
		SyncFailureStep::IgnoreRules => "ignore_rules",
		SyncFailureStep::ForgetMismatch => "forget_mismatch",
		SyncFailureStep::ForgetFailures => "forget_failures",
		SyncFailureStep::UntrackIgnored => "untrack_ignored",
		SyncFailureStep::FirstPass => "first_pass",
		SyncFailureStep::Restore => "restore",
		SyncFailureStep::EndRestore => "end_restore",
		SyncFailureStep::RecordConflict => "record_conflict",
		SyncFailureStep::Pass => "pass",
		SyncFailureStep::Watch => "watch",
		SyncFailureStep::ProtectedLinks => "protected_links",
	}
}

/// How `--json` names `cause`.
fn problem_cause_str(cause: SyncProblemCause) -> &'static str {
	match cause {
		SyncProblemCause::AccessDenied => "access_denied",
		SyncProblemCause::FileInUse => "file_in_use",
		SyncProblemCause::WriteRefused => "write_refused",
		SyncProblemCause::ReadOnlyDisk => "read_only_disk",
		SyncProblemCause::FileChanging => "file_changing",
		SyncProblemCause::LinkUnusable => "link_unusable",
		SyncProblemCause::OutsideLink => "outside_link",
		SyncProblemCause::NameNotAllowed => "name_not_allowed",
		SyncProblemCause::NameCollision => "name_collision",
		SyncProblemCause::NameUnusableHere => "name_unusable_here",
		SyncProblemCause::RemoteItemUnreadable => "remote_item_unreadable",
		SyncProblemCause::ContentMismatch => "content_mismatch",
		SyncProblemCause::ServerError => "server_error",
		SyncProblemCause::IgnoreLineInvalid => "ignore_line_invalid",
		SyncProblemCause::IgnoreFileUnusable => "ignore_file_unusable",
		SyncProblemCause::SyncFolderUnavailable => "sync_folder_unavailable",
		SyncProblemCause::CloudFolderMissing => "cloud_folder_missing",
		SyncProblemCause::DeviceFull => "device_full",
		SyncProblemCause::AccountFull => "account_full",
		SyncProblemCause::ServerUnreachable => "server_unreachable",
		SyncProblemCause::CertificateRejected => "certificate_rejected",
		SyncProblemCause::SignedOut => "signed_out",
		SyncProblemCause::DriveBusy => "drive_busy",
		SyncProblemCause::CloudLoading => "cloud_loading",
		SyncProblemCause::Internal => "internal",
		SyncProblemCause::Unknown => "unknown",
	}
}

/// `reason` as a completed pass's `halted`: its `code` and its `message`, the line saying the pass
/// halted on it.
fn halt_object(reason: HaltReason) -> Value {
	json!({ "code": halt_reason_str(reason), "message": reason.held_line() })
}

/// How `--json` names the condition a pass halted on.
fn halt_reason_str(reason: HaltReason) -> &'static str {
	match reason {
		HaltReason::LocalStorageFull => "local_storage_full",
		HaltReason::RemoteStorageFull => "remote_storage_full",
		HaltReason::RemoteUnavailable => "remote_unavailable",
		HaltReason::Unauthenticated => "unauthenticated",
	}
}

/// `outcome` as a completed pass's `deletion_decision`: its `code`, what the caller decided and
/// that the pass did not carry it out whole, the `reason` it did not, and its `message`, the line
/// it reads as.
fn deletion_decision_object(outcome: &DeletionDecisionOutcome) -> Value {
	let (code, reason) = match outcome {
		DeletionDecisionOutcome::ApprovalRefused(reason) => {
			("approval_refused", guard_reason_str(reason))
		}
		DeletionDecisionOutcome::ApprovalPartial(reason) => {
			("approval_partial", guard_reason_str(reason))
		}
		DeletionDecisionOutcome::RestoreRefused(refusal) => {
			("restore_refused", restore_refusal_str(refusal))
		}
	};
	json!({ "code": code, "reason": reason, "message": outcome.to_string() })
}

/// How `--json` names why the guard holds a batch of deletions.
fn guard_reason_str(reason: &GuardReason) -> &'static str {
	match reason {
		GuardReason::ScanIncomplete => "scan_incomplete",
		GuardReason::FirstSyncWithDeletions { .. } => "first_sync_with_deletions",
		GuardReason::RemoteUnconverged { .. } => "remote_unconverged",
		GuardReason::RemoteEmptied { .. } => "remote_emptied",
		GuardReason::ExceededThreshold { .. } => "exceeded_threshold",
		GuardReason::RestoreUnfinished { .. } => "restore_unfinished",
	}
}

/// How `--json` names why a restoration of held deletions was not carried out: a reason the batch
/// is held for that a restoration is refused for, named as the guard reason it is; why the pass's
/// evidence of absence cannot be acted on, prefixed `untrusted_`; or `no_batch`.
fn restore_refusal_str(refusal: &RestoreRefusal) -> &'static str {
	match refusal {
		RestoreRefusal::Guard(hold) => guard_reason_str(&GuardReason::from(*hold)),
		RestoreRefusal::Untrusted(UntrustedAbsence::ScanIncomplete) => "untrusted_scan_incomplete",
		RestoreRefusal::Untrusted(UntrustedAbsence::RemoteUnconverged) => {
			"untrusted_remote_unconverged"
		}
		RestoreRefusal::Untrusted(UntrustedAbsence::RemoteEmpty) => "untrusted_remote_empty",
		RestoreRefusal::NoBatch => "no_batch",
	}
}

/// A line the flags settled, as one line of JSON.
pub(super) fn approved_line(pair: PairId, label: &str, message: &str) -> String {
	line(pair, label, "approved", json!({ "message": message }))
}

/// That the conflict at `rel_path` of `pair` could not be resolved, `message` saying why, as one
/// line of JSON.
pub(super) fn resolve_failed_line(
	pair: PairId,
	label: &str,
	rel_path: &str,
	message: &str,
) -> String {
	line(
		pair,
		label,
		"resolve_failed",
		json!({ "path": rel_path, "message": message }),
	)
}

/// How `--json` names `reason`.
pub(super) fn conflict_reason_str(reason: ConflictReason) -> &'static str {
	match reason {
		ConflictReason::Diverged => "diverged",
		ConflictReason::RemoteKeepsDir => "remote_keeps_dir",
		ConflictReason::RemoteKeepsFile => "remote_keeps_file",
		ConflictReason::LocalKeepsDir => "local_keeps_dir",
		ConflictReason::LocalKeepsFile => "local_keeps_file",
	}
}

/// How `--json` names `resolution`.
fn resolution_str(resolution: ConflictResolution) -> &'static str {
	match resolution {
		ConflictResolution::KeepLocal => "keep_local",
		ConflictResolution::KeepRemote => "keep_remote",
		ConflictResolution::KeepBoth => "keep_both",
	}
}

/// The resolutions that can clear a conflict held for `reason`, as `--json` names them.
pub(super) fn resolution_strs(reason: ConflictReason) -> Vec<&'static str> {
	reason
		.resolutions()
		.iter()
		.map(|resolution| resolution_str(*resolution))
		.collect()
}

/// The health of `pair`'s watch, as one line of JSON.
pub(super) fn watch_status_line(pair: PairId, label: &str, status: &WatchStatus) -> String {
	let state = match status.state {
		WatchState::Running => "running",
		WatchState::Paused => "paused",
		WatchState::Stopped => "stopped",
		WatchState::PairRemoved => "pair_removed",
	};
	line(
		pair,
		label,
		"watch_status",
		json!({
			"state": state,
			"consecutive_failures": status.consecutive_failures,
			"last_failure": status.last_failure.as_ref().map(failure_object),
			"local_events_degraded": status.local_events_degraded,
			"remote_events_degraded": status.remote_events_degraded,
		}),
	)
}

/// `{"pair":..,"label":..,"event":..}` with `fields` added.
fn line(pair: PairId, label: &str, name: &str, fields: Value) -> String {
	let mut object = Map::new();
	object.insert("pair".to_owned(), json!(pair));
	object.insert("label".to_owned(), json!(label));
	object.insert("event".to_owned(), json!(name));
	if let Value::Object(fields) = fields {
		object.extend(fields);
	}
	Value::Object(object).to_string()
}

fn direction_str(direction: TransferDirection) -> &'static str {
	match direction {
		TransferDirection::Upload => "upload",
		TransferDirection::Download => "download",
	}
}

/// The event's name and its fields.
fn event_fields(pair: PairId, event: &SyncEvent, transfers: &Transfers) -> (&'static str, Value) {
	let moved = |direction| transfers.moved(pair, direction);
	match event {
		SyncEvent::PassStarted { mode } => {
			("pass_started", json!({ "mode": sync_mode_str(*mode) }))
		}
		SyncEvent::Planned { actions } => ("planned", json!({ "actions": actions })),
		SyncEvent::Conflict { rel_path, reason } => (
			"conflict",
			json!({
				"path": rel_path,
				"reason": conflict_reason_str(*reason),
				"resolutions": resolution_strs(*reason),
			}),
		),
		SyncEvent::DeletionsHeld {
			count,
			reason,
			pass_token: _,
		} => (
			"deletions_held",
			json!({ "count": count, "reason": reason.to_string() }),
		),
		// The engine reports a transfer once it has landed.
		SyncEvent::Uploading { rel_path } => ("uploaded", json!({ "path": rel_path })),
		SyncEvent::Downloading { rel_path } => ("downloaded", json!({ "path": rel_path })),
		SyncEvent::Progress {
			rel_path,
			direction,
			bytes,
			total,
		} => (
			"progress",
			json!({
				"path": rel_path,
				"direction": direction_str(*direction),
				"bytes": bytes,
				"total": total,
				"pass_uploaded_bytes": moved(TransferDirection::Upload),
				"pass_downloaded_bytes": moved(TransferDirection::Download),
			}),
		),
		SyncEvent::NetworkState {
			rel_path,
			direction,
			state,
		} => (
			"network_state",
			match state {
				TransferNetState::Retrying {
					attempt,
					next_in_ms,
					error_kind,
				} => json!({
					"path": rel_path,
					"direction": direction_str(*direction),
					"state": "retrying",
					"attempt": attempt,
					"next_in_ms": next_in_ms,
					"error_kind": format!("{error_kind:?}"),
				}),
				TransferNetState::WaitingForNetwork => json!({
					"path": rel_path,
					"direction": direction_str(*direction),
					"state": "waiting_for_network",
				}),
				TransferNetState::Resumed => json!({
					"path": rel_path,
					"direction": direction_str(*direction),
					"state": "resumed",
				}),
				TransferNetState::Ended => json!({
					"path": rel_path,
					"direction": direction_str(*direction),
					"state": "ended",
				}),
			},
		),
		// The other actions are reported before they run.
		SyncEvent::CreatingRemoteDir { rel_path } => {
			("creating_remote_dir", json!({ "path": rel_path }))
		}
		SyncEvent::CreatingLocalDir { rel_path } => {
			("creating_local_dir", json!({ "path": rel_path }))
		}
		SyncEvent::TrashingRemote { rel_path } => ("trashing_remote", json!({ "path": rel_path })),
		SyncEvent::DeletingLocal { rel_path } => ("deleting_local", json!({ "path": rel_path })),
		SyncEvent::MovingRemote { from, to } => {
			("moving_remote", json!({ "from": from, "to": to }))
		}
		SyncEvent::MovingLocal { from, to } => ("moving_local", json!({ "from": from, "to": to })),
		SyncEvent::Quarantined { rel_path, bin_path } => (
			"moved_aside",
			json!({ "path": rel_path, "to": bin_path.display().to_string() }),
		),
		SyncEvent::ActionFailed(failure) => (
			"action_failed",
			json!({
				"path": failure.rel_path,
				"error": failure.error.to_string(),
				"cause": problem_cause_str(failure.cause),
			}),
		),
		SyncEvent::Interrupted { actions } => ("interrupted", json!({ "actions": actions })),
		SyncEvent::AdoptedBaseline { rel_path } => ("already_in_sync", json!({ "path": rel_path })),
		SyncEvent::PassCompleted { report } => (
			"pass_completed",
			json!({
				"uploaded": report.uploaded,
				"downloaded": report.downloaded,
				"remote_dirs_created": report.remote_dirs_created,
				"local_dirs_created": report.local_dirs_created,
				"remotely_trashed": report.remotely_trashed,
				"locally_deleted": report.locally_deleted,
				"moved_remote": report.moved_remote,
				"moved_local": report.moved_local,
				"uploaded_bytes": moved(TransferDirection::Upload),
				"downloaded_bytes": moved(TransferDirection::Download),
				"conflicts": report.conflict_paths().collect::<Vec<_>>(),
				"held_deletions": report.held_deletions(),
				"failures": report.failures.iter().map(failure_object).collect::<Vec<_>>(),
				"halted": report.halted.map(halt_object),
				"deletion_decision": report.deletion_decision.as_ref().map(deletion_decision_object),
				"unsyncable": report
					.unsyncable
					.iter()
					.map(|path| json!({
						"path": path.rel_path,
						"reason": path.reason.to_string(),
					}))
					.collect::<Vec<_>>(),
				"moved_aside": report.quarantined,
				"interrupted": report.interrupted,
				"paused": report.paused,
			}),
		),
		SyncEvent::PassFailed { error, cause } => (
			"pass_failed",
			json!({
				"error": error.to_string(),
				"kind": format!("{:?}", error.kind()),
				"cause": problem_cause_str(*cause),
			}),
		),
		SyncEvent::AwaitingRemote => ("awaiting_remote", json!({})),
		SyncEvent::Scanning { progress } => (
			"scanning",
			json!({
				"entries": progress.entries,
				"files_to_hash": progress.files_to_hash,
				"bytes_to_hash": progress.bytes_to_hash,
				"files_hashed": progress.files_hashed,
				"bytes_hashed": progress.bytes_hashed,
			}),
		),
	}
}

#[cfg(test)]
mod tests {
	use std::sync::Arc;

	use filen_sdk_rs::{
		Error, ErrorKind,
		sync_engine::{
			ConflictReason, DeletionDecisionOutcome, GuardReason, HaltReason, RestoreRefusal,
			SyncEvent, SyncFailure, SyncFailureStep, SyncMode, SyncProblemCause, SyncReport,
			TransferDirection, UnsyncablePath, UnsyncableReason, UntrustedAbsence, UnverifiedHold,
			WatchState, WatchStatus,
		},
	};
	use serde_json::{Value, json};

	use super::{
		approved_line, deletion_decision_object, event_line, failure_step_str, problem_cause_str,
		resolve_failed_line, watch_status_line,
	};
	use crate::commands::sync_cmd::transfers::Transfers;

	/// A failure to upload `rel_path`, of an error of `kind` that says `message`.
	fn upload_failed(rel_path: &str, kind: ErrorKind, message: &'static str) -> SyncFailure {
		SyncFailure {
			rel_path: rel_path.to_owned(),
			step: SyncFailureStep::Upload,
			cause: SyncProblemCause::AccessDenied,
			error: Arc::new(Error::custom(kind, message)),
		}
	}

	/// The line `event_line` gives for `event` of pair 7 labelled `L`, after `transfers`.
	fn parsed(event: &SyncEvent, transfers: &Transfers) -> Value {
		let line = event_line(7, "L", event, transfers);
		assert!(!line.contains('\n'), "{line}");
		serde_json::from_str(&line).unwrap()
	}

	#[test]
	fn a_watch_status_is_one_line_with_every_field() {
		let status = WatchStatus {
			consecutive_failures: 2,
			last_failure: Some(SyncFailure {
				rel_path: String::new(),
				step: SyncFailureStep::Pass,
				cause: SyncProblemCause::ServerUnreachable,
				error: Arc::new(Error::custom(ErrorKind::Reqwest, "offline")),
			}),
			state: WatchState::Running,
			local_events_degraded: Some("too many watches".to_owned()),
			remote_events_degraded: None,
		};
		let line = watch_status_line(7, "L", &status);

		assert!(!line.contains('\n'), "{line}");
		assert_eq!(
			serde_json::from_str::<Value>(&line).unwrap(),
			json!({
				"pair": 7, "label": "L", "event": "watch_status", "state": "running",
				"consecutive_failures": 2,
				"last_failure": {
					"path": "", "step": "pass", "cause": "server_unreachable", "kind": "Reqwest",
					"message": "Error of kind Reqwest: context: offline",
				},
				"local_events_degraded": "too many watches", "remote_events_degraded": null,
			})
		);
	}

	#[test]
	fn an_event_is_one_line_naming_its_pair() {
		assert_eq!(
			parsed(
				&SyncEvent::PassStarted {
					mode: SyncMode::LocalBackup
				},
				&Transfers::default()
			),
			json!({"pair": 7, "label": "L", "event": "pass_started", "mode": "localBackup"})
		);
		assert_eq!(
			parsed(
				&SyncEvent::Uploading {
					rel_path: "a/b.txt".to_string()
				},
				&Transfers::default()
			),
			json!({"pair": 7, "label": "L", "event": "uploaded", "path": "a/b.txt"})
		);
	}

	#[test]
	fn a_progress_event_carries_what_the_pass_has_moved_each_way() {
		let mut transfers = Transfers::default();
		let upload = |rel_path: &str, bytes| SyncEvent::Progress {
			rel_path: rel_path.to_string(),
			direction: TransferDirection::Upload,
			bytes,
			total: 100,
		};
		transfers.note(7, &upload("a", 100));
		let event = upload("b", 30);
		transfers.note(7, &event);

		assert_eq!(
			parsed(&event, &transfers),
			json!({
				"pair": 7,
				"label": "L",
				"event": "progress",
				"path": "b",
				"direction": "upload",
				"bytes": 30,
				"total": 100,
				"pass_uploaded_bytes": 130,
				"pass_downloaded_bytes": 0,
			})
		);
	}

	#[test]
	fn a_completed_pass_carries_its_report() {
		// some of its fields are the engine's own, so it is filled in rather than built
		let mut report = SyncReport::default();
		report.uploaded = 2;
		report.downloaded = 1;
		report.failures = vec![upload_failed("a", ErrorKind::IO, "denied")];
		report.unsyncable = vec![UnsyncablePath {
			rel_path: "nul".to_string(),
			reason: UnsyncableReason::InvalidName {
				detail: "reserved".to_string(),
			},
		}];
		report.quarantined = vec!["c".to_string()];

		assert_eq!(
			parsed(&SyncEvent::PassCompleted { report }, &Transfers::default()),
			json!({
				"pair": 7,
				"label": "L",
				"event": "pass_completed",
				"uploaded": 2,
				"downloaded": 1,
				"remote_dirs_created": 0,
				"local_dirs_created": 0,
				"remotely_trashed": 0,
				"locally_deleted": 0,
				"moved_remote": 0,
				"moved_local": 0,
				"uploaded_bytes": 0,
				"downloaded_bytes": 0,
				"conflicts": [],
				"held_deletions": 0,
				"failures": [{
					"path": "a",
					"step": "upload",
					"cause": "access_denied",
					"kind": "IO",
					"message": "a: Error of kind IO: context: denied",
				}],
				"halted": null,
				"deletion_decision": null,
				"unsyncable": [{
					"path": "nul",
					"reason": "the remote would reject this name: reserved",
				}],
				"moved_aside": ["c"],
				"interrupted": 0,
				"paused": false,
			})
		);
	}

	/// What became of an approval and the condition the pass halted on are fields of their own, not
	/// failures.
	#[test]
	fn a_completed_pass_names_a_refused_restoration_and_its_halt_apart_from_its_failures() {
		let mut report = SyncReport::default();
		report.failures = vec![upload_failed("a", ErrorKind::IO, "no space left on device")];
		report.halted = Some(HaltReason::LocalStorageFull);
		report.deletion_decision = Some(DeletionDecisionOutcome::RestoreRefused(
			RestoreRefusal::NoBatch,
		));

		let completed = parsed(&SyncEvent::PassCompleted { report }, &Transfers::default());

		assert_eq!(
			completed["failures"].as_array().map(|failures| failures
				.iter()
				.map(|f| f["path"].clone())
				.collect::<Vec<_>>()),
			Some(vec![json!("a")])
		);
		assert_eq!(
			completed["halted"],
			json!({
				"code": "local_storage_full",
				"message": "the local disk is full: no further downloads were started this pass",
			})
		);
		assert_eq!(
			completed["deletion_decision"],
			json!({
				"code": "restore_refused",
				"reason": "no_batch",
				"message": "the held deletions were not restored, since the pass holds no batch; \
							they stay held",
			})
		);
	}

	/// The `halted` of a completed pass that halted on `reason`.
	fn halted(reason: HaltReason) -> Value {
		let mut report = SyncReport::default();
		report.halted = Some(reason);
		parsed(&SyncEvent::PassCompleted { report }, &Transfers::default())["halted"].clone()
	}

	/// Each condition a pass halts on has a code of its own beside its line.
	#[test]
	fn a_halt_is_named_by_its_code() {
		for (reason, code, message) in [
			(
				HaltReason::LocalStorageFull,
				"local_storage_full",
				"the local disk is full: no further downloads were started this pass",
			),
			(
				HaltReason::RemoteStorageFull,
				"remote_storage_full",
				"the account's storage is full: no further uploads were started this pass",
			),
			(
				HaltReason::RemoteUnavailable,
				"remote_unavailable",
				"the remote could not be reached or is unavailable: no further remote actions were \
				 started this pass",
			),
			(
				HaltReason::Unauthenticated,
				"unauthenticated",
				"the server no longer accepts this session: no further remote actions were started \
				 this pass",
			),
		] {
			assert_eq!(
				halted(reason),
				json!({ "code": code, "message": message }),
				"{reason:?}"
			);
		}
		assert_eq!(
			parsed(
				&SyncEvent::PassCompleted {
					report: SyncReport::default()
				},
				&Transfers::default()
			)["halted"],
			Value::Null
		);
	}

	/// What became of a decision about held deletions is named by its code and the code of the
	/// reason, each distinct, so a script can tell them apart without reading the message.
	#[test]
	fn a_deletion_decision_is_named_by_its_code_and_its_reasons() {
		let threshold = GuardReason::ExceededThreshold {
			deletions: 4,
			limit: 2,
		};
		let refused = DeletionDecisionOutcome::RestoreRefused;
		let cases = [
			(
				DeletionDecisionOutcome::ApprovalRefused(threshold.clone()),
				"approval_refused",
				"exceeded_threshold",
			),
			(
				DeletionDecisionOutcome::ApprovalPartial(threshold),
				"approval_partial",
				"exceeded_threshold",
			),
			(
				DeletionDecisionOutcome::ApprovalRefused(GuardReason::ScanIncomplete),
				"approval_refused",
				"scan_incomplete",
			),
			(
				DeletionDecisionOutcome::ApprovalRefused(GuardReason::FirstSyncWithDeletions {
					deletions: 1,
				}),
				"approval_refused",
				"first_sync_with_deletions",
			),
			(
				DeletionDecisionOutcome::ApprovalRefused(GuardReason::RemoteUnconverged {
					deletions: 1,
				}),
				"approval_refused",
				"remote_unconverged",
			),
			(
				DeletionDecisionOutcome::ApprovalRefused(GuardReason::RemoteEmptied {
					deletions: 2,
				}),
				"approval_refused",
				"remote_emptied",
			),
			(
				DeletionDecisionOutcome::ApprovalPartial(GuardReason::RestoreUnfinished {
					deletions: 1,
				}),
				"approval_partial",
				"restore_unfinished",
			),
			(
				refused(RestoreRefusal::Guard(UnverifiedHold::ScanIncomplete)),
				"restore_refused",
				"scan_incomplete",
			),
			(
				refused(RestoreRefusal::Guard(UnverifiedHold::RemoteUnconverged {
					deletions: 1,
				})),
				"restore_refused",
				"remote_unconverged",
			),
			(
				refused(RestoreRefusal::Guard(UnverifiedHold::RemoteEmptied {
					deletions: 2,
				})),
				"restore_refused",
				"remote_emptied",
			),
			(
				refused(RestoreRefusal::Untrusted(UntrustedAbsence::ScanIncomplete)),
				"restore_refused",
				"untrusted_scan_incomplete",
			),
			(
				refused(RestoreRefusal::Untrusted(
					UntrustedAbsence::RemoteUnconverged,
				)),
				"restore_refused",
				"untrusted_remote_unconverged",
			),
			(
				refused(RestoreRefusal::Untrusted(UntrustedAbsence::RemoteEmpty)),
				"restore_refused",
				"untrusted_remote_empty",
			),
			(
				refused(RestoreRefusal::NoBatch),
				"restore_refused",
				"no_batch",
			),
		];
		let mut restore_reasons = std::collections::HashSet::new();
		for (outcome, code, reason) in cases {
			let message = outcome.to_string();
			if code == "restore_refused" {
				assert!(restore_reasons.insert(reason), "{reason}");
			}
			let mut report = SyncReport::default();
			report.deletion_decision = Some(outcome);
			assert_eq!(
				parsed(&SyncEvent::PassCompleted { report }, &Transfers::default())["deletion_decision"],
				json!({ "code": code, "reason": reason, "message": message })
			);
		}
		assert_eq!(restore_reasons.len(), 7);
		assert_eq!(
			deletion_decision_object(&DeletionDecisionOutcome::ApprovalPartial(
				GuardReason::ScanIncomplete
			))["message"],
			json!(
				"the approved deletions were not all applied, since the local scan did not \
				 complete, so an apparently-deleted item may just be unread; the rest stay held"
			)
		);
	}

	/// Each step and each cause has a name of its own.
	#[test]
	fn every_failure_step_and_cause_has_its_own_name() {
		let steps = [
			SyncFailureStep::Upload,
			SyncFailureStep::Download,
			SyncFailureStep::CreateRemoteDir,
			SyncFailureStep::CreateLocalDir,
			SyncFailureStep::MoveRemote,
			SyncFailureStep::MoveLocal,
			SyncFailureStep::TrashRemote,
			SyncFailureStep::DeleteLocal,
			SyncFailureStep::AdoptBaseline,
			SyncFailureStep::DriveLock,
			SyncFailureStep::ReadPlan,
			SyncFailureStep::RecordWritten,
			SyncFailureStep::RecordOutcome,
			SyncFailureStep::LocalScan,
			SyncFailureStep::IgnoreRules,
			SyncFailureStep::ForgetMismatch,
			SyncFailureStep::ForgetFailures,
			SyncFailureStep::UntrackIgnored,
			SyncFailureStep::FirstPass,
			SyncFailureStep::Restore,
			SyncFailureStep::EndRestore,
			SyncFailureStep::RecordConflict,
			SyncFailureStep::Pass,
			SyncFailureStep::Watch,
			SyncFailureStep::ProtectedLinks,
		];
		let names: std::collections::HashSet<_> =
			steps.iter().map(|s| failure_step_str(*s)).collect();
		assert_eq!(names.len(), steps.len());
		assert_eq!(failure_step_str(SyncFailureStep::DriveLock), "drive_lock");
		let causes = [
			SyncProblemCause::AccessDenied,
			SyncProblemCause::FileInUse,
			SyncProblemCause::WriteRefused,
			SyncProblemCause::ReadOnlyDisk,
			SyncProblemCause::FileChanging,
			SyncProblemCause::LinkUnusable,
			SyncProblemCause::OutsideLink,
			SyncProblemCause::NameNotAllowed,
			SyncProblemCause::NameCollision,
			SyncProblemCause::NameUnusableHere,
			SyncProblemCause::RemoteItemUnreadable,
			SyncProblemCause::ContentMismatch,
			SyncProblemCause::ServerError,
			SyncProblemCause::IgnoreLineInvalid,
			SyncProblemCause::IgnoreFileUnusable,
			SyncProblemCause::SyncFolderUnavailable,
			SyncProblemCause::CloudFolderMissing,
			SyncProblemCause::DeviceFull,
			SyncProblemCause::AccountFull,
			SyncProblemCause::ServerUnreachable,
			SyncProblemCause::CertificateRejected,
			SyncProblemCause::SignedOut,
			SyncProblemCause::DriveBusy,
			SyncProblemCause::CloudLoading,
			SyncProblemCause::Internal,
			SyncProblemCause::Unknown,
		];
		let names: std::collections::HashSet<_> =
			causes.iter().map(|c| problem_cause_str(*c)).collect();
		assert_eq!(names.len(), causes.len());
		assert_eq!(
			problem_cause_str(SyncProblemCause::CertificateRejected),
			"certificate_rejected"
		);
	}

	#[test]
	fn a_held_batch_of_deletions_leaves_its_token_out() {
		assert_eq!(
			parsed(
				&SyncEvent::DeletionsHeld {
					count: 3,
					reason: GuardReason::RemoteEmptied { deletions: 3 },
					pass_token: "token-1".to_string(),
				},
				&Transfers::default()
			),
			json!({
				"pair": 7, "label": "L", "event": "deletions_held", "count": 3,
				"reason": GuardReason::RemoteEmptied { deletions: 3 }.to_string(),
			})
		);
	}

	/// A failed action names its path, its error and what the error says is wrong.
	#[test]
	fn a_failed_action_names_its_error_and_its_cause() {
		let failure = upload_failed("a/b.txt", ErrorKind::IO, "denied");
		assert_eq!(
			parsed(&SyncEvent::ActionFailed(failure), &Transfers::default()),
			json!({
				"pair": 7, "label": "L", "event": "action_failed", "path": "a/b.txt",
				"error": "Error of kind IO: context: denied", "cause": "access_denied",
			})
		);
	}

	/// A pass that failed outright names its error, the error's kind and what it says is wrong.
	#[test]
	fn a_failed_pass_names_its_error_its_kind_and_its_cause() {
		let event = SyncEvent::PassFailed {
			error: Arc::new(Error::custom(ErrorKind::Unauthenticated, "signed out")),
			cause: SyncProblemCause::SignedOut,
		};
		assert_eq!(
			parsed(&event, &Transfers::default()),
			json!({
				"pair": 7, "label": "L", "event": "pass_failed",
				"error": "Error of kind Unauthenticated: context: signed out",
				"kind": "Unauthenticated", "cause": "signed_out",
			})
		);
	}

	#[test]
	fn a_conflict_carries_its_reason_and_the_resolutions_that_clear_it() {
		assert_eq!(
			parsed(
				&SyncEvent::Conflict {
					rel_path: "x".to_string(),
					reason: ConflictReason::RemoteKeepsDir,
				},
				&Transfers::default()
			),
			json!({
				"pair": 7, "label": "L", "event": "conflict", "path": "x",
				"reason": "remote_keeps_dir", "resolutions": ["keep_remote", "keep_both"],
			})
		);
	}

	#[test]
	fn a_failed_resolution_is_one_line_naming_its_path() {
		let line = resolve_failed_line(7, "L", "x", "--keep-local cannot resolve it");

		assert!(!line.contains('\n'), "{line}");
		assert_eq!(
			serde_json::from_str::<Value>(&line).unwrap(),
			json!({
				"pair": 7, "label": "L", "event": "resolve_failed", "path": "x",
				"message": "--keep-local cannot resolve it",
			})
		);
	}

	#[test]
	fn an_approval_is_one_line() {
		assert_eq!(
			serde_json::from_str::<Value>(&approved_line(7, "L", "Approved 3 deletions")).unwrap(),
			json!({"pair": 7, "label": "L", "event": "approved", "message": "Approved 3 deletions"})
		);
	}
}
