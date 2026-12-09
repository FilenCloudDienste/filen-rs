//! `sync --json`: one JSON object per line for each event, which a program can read as it comes.

use std::borrow::Cow;

use filen_sdk_rs::sync_engine::{
	ConflictReason, ConflictResolution, HaltReason, PairId, SyncEvent, SyncReport,
	TransferDirection, WatchState, WatchStatus,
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

/// The lines a completed pass's `errors` holds: what became of the caller's decision about its held
/// batch, which the pass met before it applied anything, then its failures, then the condition it
/// halted on.
fn error_lines(report: &SyncReport) -> Vec<Cow<'_, str>> {
	report
		.deletion_decision
		.iter()
		.map(|decision| Cow::Owned(decision.to_string()))
		.chain(
			report
				.errors
				.iter()
				.map(|error| Cow::Borrowed(error.as_str())),
		)
		.chain(
			report
				.halted
				.map(|halt| Cow::Owned(HaltReason::held_line(halt))),
		)
		.collect()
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
			"last_error": status.last_error,
			"last_error_kind": status.last_error_kind.map(|kind| format!("{kind:?}")),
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
		SyncEvent::Refused { reason } => ("refused", json!({ "reason": reason })),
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
			json!({ "count": count, "reason": reason }),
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
		SyncEvent::ActionFailed {
			rel_path,
			error,
			cause: _,
		} => ("action_failed", json!({ "path": rel_path, "error": error })),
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
				"errors": error_lines(report),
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
		SyncEvent::PassFailed {
			error,
			kind: _,
			cause: _,
		} => ("pass_failed", json!({ "error": error })),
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
	use filen_sdk_rs::{
		ErrorKind,
		sync_engine::{
			ConflictReason, DeletionDecisionOutcome, HaltReason, RestoreRefusal, SyncEvent,
			SyncMode, SyncReport, TransferDirection, UnsyncablePath, UnsyncableReason, WatchState,
			WatchStatus,
		},
	};
	use serde_json::{Value, json};

	use super::{approved_line, event_line, resolve_failed_line, watch_status_line};
	use crate::commands::sync_cmd::transfers::Transfers;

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
			last_error: Some("offline".to_owned()),
			last_error_kind: Some(ErrorKind::IO),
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
				"consecutive_failures": 2, "last_error": "offline", "last_error_kind": "IO",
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
		report.errors = vec!["a: denied".to_string()];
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
				"errors": ["a: denied"],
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

	/// What became of an approval comes before the failures, and the halt after them.
	#[test]
	fn a_completed_pass_lists_a_refused_approval_and_its_halt_with_its_errors() {
		let mut report = SyncReport::default();
		report.errors = vec!["a: no space left on device".to_string()];
		report.halted = Some(HaltReason::LocalStorageFull);
		report.deletion_decision = Some(DeletionDecisionOutcome::RestoreRefused(
			RestoreRefusal::NoBatch,
		));

		assert_eq!(
			parsed(&SyncEvent::PassCompleted { report }, &Transfers::default())["errors"],
			json!([
				"the held deletions were not restored, since the pass holds no batch; they stay held",
				"a: no space left on device",
				"the local disk is full: no further downloads were started this pass",
			])
		);
	}

	#[test]
	fn a_held_batch_of_deletions_leaves_its_token_out() {
		assert_eq!(
			parsed(
				&SyncEvent::DeletionsHeld {
					count: 3,
					reason: "many".to_string(),
					pass_token: "token-1".to_string(),
				},
				&Transfers::default()
			),
			json!({"pair": 7, "label": "L", "event": "deletions_held", "count": 3, "reason": "many"})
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
