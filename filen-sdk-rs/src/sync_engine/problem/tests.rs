use std::{io, sync::Arc};

use uuid::Uuid;

use super::{
	SyncProblemCause::{
		AccessDenied, ContentMismatch, FileInUse, NameCollision, NameNotAllowed, NameUnusableHere,
		ReadOnlyDisk, RemoteItemUnreadable, ServerError, WriteRefused,
	},
	SyncSide::{Local, Remote},
	cause::{Access, Os, of_io},
	*,
};
use crate::{
	Error, ErrorKind,
	cache::CacheError,
	sync_engine::{
		apply::{
			Refusal,
			test_support::{refused_error, session_refused, status_error},
		},
		engine::CaughtPanic,
	},
};

pub(super) fn upload(rel_path: &str) -> SyncAction {
	SyncAction::UploadFile {
		rel_path: rel_path.to_owned(),
	}
}

pub(super) fn download(rel_path: &str) -> SyncAction {
	SyncAction::DownloadFile {
		rel_path: rel_path.to_owned(),
		remote_uuid: Uuid::from_u128(1),
	}
}

fn denied() -> io::Error {
	io::ErrorKind::PermissionDenied.into()
}

/// `list`, each entry shared as the pass shares the errors of its read.
pub(super) fn shared<T>(list: Vec<T>) -> Vec<Arc<T>> {
	list.into_iter().map(Arc::new).collect()
}

pub(super) fn read(scan: Vec<ScanError>) -> ReadProblems {
	ReadProblems {
		scan: shared(scan),
		rules: Vec::new(),
		root_unavailable: false,
		blocked: HashMap::new(),
		failed_over_mismatch: HashMap::new(),
		mode: SyncMode::TwoWay,
	}
}

pub(super) fn unread(rel_path: &str, kind: NodeKind) -> ScanError {
	ScanError::Io {
		rel_path: rel_path.to_owned(),
		source: denied(),
		failed: ReadFailure::Item { kind: Some(kind) },
	}
}

fn gap(rel_path: &str, cause: ScanGapCause) -> ScanGap {
	ScanGap {
		rel_path: rel_path.to_owned(),
		cause,
	}
}

const DENIED: ScanGapCause = ScanGapCause::Unreadable {
	kind: io::ErrorKind::PermissionDenied,
	cause: SyncProblemCause::AccessDenied,
};

pub(super) fn failed(action: &SyncAction, cause: SyncProblemCause) -> FailedPath {
	FailedPath {
		rel_path: action.rel_path().to_owned(),
		error: Arc::new(Error::custom(ErrorKind::Internal, "no")),
		cause,
		problem: Some(ActionProblem::new(action, cause)),
	}
}

pub(super) fn unsyncable(rel_path: &str, reason: UnsyncableReason) -> UnsyncablePath {
	UnsyncablePath {
		rel_path: rel_path.to_owned(),
		reason,
	}
}

pub(super) fn blocked(rel_path: &str) -> UnsyncablePath {
	blocked_for(rel_path, SyncProblemCause::AccessDenied)
}

fn blocked_for(rel_path: &str, cause: SyncProblemCause) -> UnsyncablePath {
	unsyncable(
		rel_path,
		UnsyncableReason::RepeatedFailure {
			attempts: 3,
			last_error: "no".to_owned(),
			cause,
			retries_at_ms: 1,
		},
	)
}

fn paths(problems: &[SyncProblem]) -> Vec<&str> {
	problems
		.iter()
		.map(|problem| problem.rel_path.as_str())
		.collect()
}

fn causes(problems: &[SyncProblem]) -> Vec<SyncProblemCause> {
	problems.iter().map(|problem| problem.cause).collect()
}

/// The numbers Windows gives its error codes are other errors elsewhere, and Windows alone denies a
/// write to a file another program has open.
#[test]
fn an_os_error_is_read_by_the_codes_of_its_own_os() {
	for code in [32, 33] {
		let error = io::Error::from_raw_os_error(code);
		for access in [Access::Read, Access::Write] {
			assert_eq!(of_io(&error, access, Os::Windows), Some(FileInUse));
			assert_eq!(of_io(&error, access, Os::Other), None, "{code}");
		}
	}
	// EIO, outside Windows.
	#[cfg(unix)]
	assert_eq!(
		of_io(&io::Error::from_raw_os_error(5), Access::Read, Os::Other),
		None
	);
	for error in [io::Error::from_raw_os_error(5), denied()] {
		assert_eq!(of_io(&error, Access::Read, Os::Windows), Some(AccessDenied));
		assert_eq!(
			of_io(&error, Access::Write, Os::Windows),
			Some(WriteRefused)
		);
	}
	for access in [Access::Read, Access::Write] {
		assert_eq!(of_io(&denied(), access, Os::Other), Some(AccessDenied));
		assert_eq!(
			of_io(&io::ErrorKind::ReadOnlyFilesystem.into(), access, Os::Other),
			Some(ReadOnlyDisk)
		);
	}
}

#[cfg(not(windows))]
#[test]
fn a_denied_local_file_is_told_from_one_denied_under_a_servers_error() {
	let of = |error: &Error| of_action(error, &upload("a"), None);

	let local = Error::from(denied()).with_context("opening the file");
	assert_eq!(of(&local), SyncProblemCause::AccessDenied);
	assert_eq!(
		of_action(&local, &download("a"), None),
		SyncProblemCause::AccessDenied
	);

	for kind in [ErrorKind::Reqwest, ErrorKind::Server, ErrorKind::Response] {
		let under = Error::custom_with_source(kind, denied(), Some("sending a request"));
		assert_eq!(of(&under), SyncProblemCause::ServerError, "{kind:?}");
		// As a transfer's writer hands it on.
		let wrapped =
			Error::custom_with_source(ErrorKind::IO, io::Error::other(under), None::<&str>);
		assert_eq!(of(&wrapped), SyncProblemCause::ServerError, "{kind:?}");
	}
}

/// Only what the pass found to halt on is an outage: the same error is its item's where the server
/// answered meanwhile.
#[tokio::test]
async fn a_servers_failure_is_an_outage_only_where_the_pass_halted_on_it() {
	for error in [
		Error::from(refused_error().await),
		Error::from(status_error(503).await),
	] {
		assert_eq!(
			of_action(&error, &upload("a"), None),
			SyncProblemCause::ServerError
		);
		assert_eq!(
			of_action(&error, &upload("a"), Some(HaltReason::RemoteUnavailable)),
			SyncProblemCause::ServerUnreachable
		);
		assert_eq!(of_pass(&error), SyncProblemCause::ServerUnreachable);
		assert_eq!(of_lock(&error), SyncProblemCause::ServerUnreachable);
	}
	assert_eq!(
		of_pass(&Error::from(status_error(403).await)),
		SyncProblemCause::ServerError
	);

	let rejected = Error::custom_with_source(
		ErrorKind::TlsVerification,
		refused_error().await,
		Some("the certificate"),
	);
	assert_eq!(
		of_action(&rejected, &upload("a"), Some(HaltReason::RemoteUnavailable)),
		SyncProblemCause::CertificateRejected
	);
	assert_eq!(of_lock(&rejected), SyncProblemCause::CertificateRejected);
}

#[test]
fn an_internal_error_is_the_engines_fault_only_where_it_panicked_or_its_database_failed() {
	let of = |error: Error| of_action(&error, &download("a/b"), None);

	assert_eq!(
		of(Error::custom(ErrorKind::Internal, "anything")),
		SyncProblemCause::Unknown
	);
	assert_eq!(
		of(Refusal::UploadParentMissing.into()),
		SyncProblemCause::Unknown
	);
	assert_eq!(
		of(Refusal::OutsideRoot("a/b".to_owned()).into()),
		SyncProblemCause::OutsideLink
	);
	let panic = Error::from(CaughtPanic::new("the pass", &"boom"));
	assert_eq!(
		panic.to_string(),
		"Error of kind Internal: context: the pass panicked: boom"
	);
	assert_eq!(of(panic), SyncProblemCause::Internal);

	let sqlite = |code| {
		crate::sync_engine::engine::db_error(
			rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(code), None),
			"baseline",
		)
	};
	assert_eq!(
		of(sqlite(rusqlite::ffi::SQLITE_FULL)),
		SyncProblemCause::DeviceFull
	);
	assert_eq!(
		of(sqlite(rusqlite::ffi::SQLITE_BUSY)),
		SyncProblemCause::Internal
	);
}

#[test]
fn a_failed_pass_is_named_by_what_failed_it() {
	let invalid_root = CacheError::InvalidSyncRoot {
		uuid: Uuid::from_u128(1),
		message: "in the trash".to_owned(),
	};
	let offline = Arc::new(Error::custom(ErrorKind::Reqwest, "offline"));
	for (error, cause) in [
		(
			Error::custom_with_source(ErrorKind::InvalidState, invalid_root, Some("registering")),
			SyncProblemCause::CloudFolderMissing,
		),
		(session_refused(), SyncProblemCause::SignedOut),
		// A failure the cache remembers, without the transport's error.
		(
			Error::custom_with_source(ErrorKind::Reqwest, offline, Some("listing")),
			SyncProblemCause::ServerUnreachable,
		),
		(
			Error::custom(ErrorKind::StaleState, "another stale state"),
			SyncProblemCause::Unknown,
		),
		(
			Error::from(io::Error::from(io::ErrorKind::StorageFull)),
			SyncProblemCause::DeviceFull,
		),
	] {
		assert_eq!(of_pass(&error), cause, "{error}");
	}
	let held_elsewhere = Error::custom(ErrorKind::RetryFailed, "held elsewhere");
	assert_eq!(of_lock(&held_elsewhere), SyncProblemCause::DriveBusy);
	// As an action that takes the lock itself fails.
	assert_eq!(
		of_action(&held_elsewhere, &upload("a"), None),
		SyncProblemCause::DriveBusy
	);
}

#[test]
fn a_healthy_pass_has_no_problems() {
	assert_eq!(
		read(Vec::new()).list(&SyncReport::default()),
		Listed::default()
	);
}

/// An item that could not be read, that an action failed at and that is not tried any more is one
/// problem, the one that holds the deletions.
#[test]
fn a_path_in_three_lists_is_one_problem_and_the_read_failure_names_it() {
	let report = SyncReport {
		scan_gaps: vec![gap("docs", DENIED)],
		scan_gaps_total: 1,
		failed_paths: vec![failed(&download("docs"), SyncProblemCause::ServerError)],
		unsyncable: vec![blocked("docs")],
		..SyncReport::default()
	};
	let (problems, total) = read(vec![unread("docs", NodeKind::Dir)])
		.list(&report)
		.into_report();

	assert_eq!(total, 1);
	assert_eq!(
		problems,
		[SyncProblem {
			cause: SyncProblemCause::AccessDenied,
			subject: SyncProblemSubject::Directory,
			rel_path: "docs".to_owned(),
			side: Some(SyncSide::Local),
			line: None,
			outlook: SyncProblemOutlook::NeedsUser,
			retry: SyncProblemRetry::AfterFix,
			ignorable: true,
			holds_deletions: true,
			detail: format!("docs: {}", denied()),
		}]
	);

	// Without its error, as a change-scoped pass carries it on.
	let (problems, total) = read(Vec::new()).list(&report).into_report();
	assert_eq!(total, 1);
	assert_eq!(causes(&problems), [SyncProblemCause::AccessDenied]);
	assert!(problems[0].holds_deletions);
}

#[test]
fn only_a_mode_that_propagates_deletions_has_any_to_hold() {
	let report = SyncReport {
		scan_gaps: vec![
			gap("docs", DENIED),
			gap("gone", ScanGapCause::ChangedDuringScan),
		],
		..SyncReport::default()
	};
	for (mode, holds) in [
		(SyncMode::TwoWay, true),
		(SyncMode::LocalToRemote, true),
		(SyncMode::RemoteToLocal, true),
		(SyncMode::LocalBackup, false),
		(SyncMode::RemoteBackup, false),
	] {
		let read = ReadProblems {
			mode,
			..read(vec![unread("docs", NodeKind::Dir)])
		};
		let (problems, _) = read.list(&report).into_report();
		assert_eq!(paths(&problems), ["docs", "gone"]);
		for problem in problems {
			assert_eq!(problem.holds_deletions, holds, "{mode:?}");
		}
		let unavailable = ReadProblems {
			root_unavailable: true,
			..read
		};
		let (problems, _) = unavailable.list(&report).into_report();
		assert_eq!(problems[0].cause, SyncProblemCause::SyncFolderUnavailable);
		assert_eq!(problems[0].holds_deletions, holds, "{mode:?}");
	}
}

/// A link that leads nowhere is no hole in the scan, and no rule reaches it; one that loops can be
/// ignored.
#[test]
fn a_link_that_cannot_be_followed_holds_deletions_only_where_it_was_synced() {
	let dangling = |rel_path: &str, missed| ScanError::Io {
		rel_path: rel_path.to_owned(),
		source: io::ErrorKind::NotFound.into(),
		failed: ReadFailure::DanglingLink { missed },
	};
	let (problems, _) = read(vec![
		dangling("a", false),
		dangling("b", true),
		ScanError::Loop {
			rel_path: "c".to_owned(),
			ancestor: "/".into(),
			missed: false,
		},
		ScanError::Io {
			rel_path: "d".to_owned(),
			source: denied(),
			failed: ReadFailure::LinkTarget,
		},
	])
	.list(&SyncReport::default())
	.into_report();

	let seen: Vec<_> = problems
		.iter()
		.map(|problem| {
			(
				problem.rel_path.as_str(),
				problem.cause,
				problem.ignorable,
				problem.holds_deletions,
			)
		})
		.collect();
	assert_eq!(
		seen,
		[
			("b", SyncProblemCause::LinkUnusable, false, true),
			("d", SyncProblemCause::AccessDenied, false, true),
			("a", SyncProblemCause::LinkUnusable, false, false),
			("c", SyncProblemCause::LinkUnusable, true, false),
		]
	);
}

/// A scan error the scan could not place looks like the root's, and only the root's is the folder's.
#[test]
fn an_error_at_no_path_is_the_roots_only_where_the_root_fails_again() {
	let mut read = read(vec![unread("", NodeKind::Dir)]);
	let mut report = SyncReport {
		scan_gaps: vec![gap("", DENIED)],
		..SyncReport::default()
	};
	assert!(read.may_be_the_root(&report.scan_gaps));

	let (problems, total) = read.list(&report).into_report();
	assert_eq!(total, 1);
	assert_eq!(problems[0].cause, SyncProblemCause::AccessDenied);
	assert_eq!(problems[0].subject, SyncProblemSubject::Item);
	assert_eq!(problems[0].side, None);
	assert!(!problems[0].ignorable);
	assert!(problems[0].holds_deletions);

	read.root_unavailable = true;
	name_the_root(&mut report.scan_gaps);
	let (problems, total) = read.list(&report).into_report();
	assert_eq!(total, 1);
	assert_eq!(problems[0].cause, SyncProblemCause::SyncFolderUnavailable);
	assert_eq!(problems[0].subject, SyncProblemSubject::Pair);
	assert_eq!(problems[0].detail, format!("local root: {}", denied()));
	assert_eq!(
		report.scan_gaps,
		[gap(
			"",
			ScanGapCause::Unreadable {
				kind: io::ErrorKind::PermissionDenied,
				cause: SyncProblemCause::SyncFolderUnavailable,
			}
		)]
	);
}

/// Everything a rule file says wrong is one problem, the worse one, with its first bad line.
#[test]
fn an_ignore_file_is_one_problem_with_all_that_is_wrong_with_it() {
	let parse = |dir: &str, line| IgnoreParseError {
		level: IgnoreLevel::File {
			dir: dir.to_owned(),
		},
		line,
		reason: "bad".to_owned(),
	};
	let read = ReadProblems {
		rules: shared(vec![
			RuleError::Remote(parse("b", None)),
			RuleError::User(IgnoreParseError {
				level: IgnoreLevel::User,
				line: Some(3),
				reason: "bad".to_owned(),
			}),
			RuleError::NotDownloaded {
				level: IgnoreLevel::File {
					dir: "c".to_owned(),
				},
				error: Error::custom(ErrorKind::Server, "no"),
			},
			RuleError::NotDownloaded {
				level: IgnoreLevel::File {
					dir: "d".to_owned(),
				},
				error: session_refused(),
			},
			RuleError::ListedTwice {
				level: IgnoreLevel::File {
					dir: "e".to_owned(),
				},
			},
		]),
		..read(vec![
			ScanError::IgnoreRules(parse("", Some(2))),
			ScanError::IgnoreRules(parse("", Some(7))),
			ScanError::IgnoreRules(parse("b", Some(4))),
		])
	};
	let (problems, total) = read.list(&SyncReport::default()).into_report();

	assert_eq!(total, 6);
	let seen: Vec<_> = problems
		.iter()
		.map(|problem| {
			(
				problem.subject,
				problem.rel_path.as_str(),
				problem.cause,
				problem.line,
			)
		})
		.collect();
	assert_eq!(
		seen,
		[
			(
				SyncProblemSubject::Pair,
				"",
				SyncProblemCause::SignedOut,
				None
			),
			(
				SyncProblemSubject::UserIgnore,
				"",
				SyncProblemCause::IgnoreFileUnusable,
				Some(3)
			),
			(
				SyncProblemSubject::IgnoreFile,
				".filenignore",
				SyncProblemCause::IgnoreLineInvalid,
				Some(2)
			),
			(
				SyncProblemSubject::IgnoreFile,
				"b/.filenignore",
				SyncProblemCause::IgnoreFileUnusable,
				Some(4)
			),
			(
				SyncProblemSubject::IgnoreFile,
				"c/.filenignore",
				SyncProblemCause::ServerError,
				None
			),
			(
				SyncProblemSubject::IgnoreFile,
				"e/.filenignore",
				SyncProblemCause::CloudLoading,
				None
			),
		]
	);
	assert_eq!(
		problems[2].detail,
		".filenignore:2: bad\n.filenignore:7: bad"
	);
	assert!(problems.iter().all(|problem| !problem.ignorable));
}

/// What failed for want of a directory is that directory's problem, whether the directory failed in
/// this pass or is not tried any more.
#[test]
fn a_directorys_problem_covers_what_is_under_it() {
	let create = SyncAction::CreateRemoteDir {
		rel_path: "new".to_owned(),
	};
	let report = SyncReport {
		failed_paths: vec![
			failed(&create, SyncProblemCause::ServerError),
			failed(&upload("new/a"), SyncProblemCause::Unknown),
			failed(&upload("new/sub/b"), SyncProblemCause::Unknown),
			failed(&upload("newer"), SyncProblemCause::AccessDenied),
			// Failed on the whole pair's problem, which is what the rest failed for too.
			FailedPath {
				problem: None,
				..failed(
					&SyncAction::CreateRemoteDir {
						rel_path: "busy".to_owned(),
					},
					SyncProblemCause::DriveBusy,
				)
			},
			failed(&upload("busy/a"), SyncProblemCause::Unknown),
		],
		unsyncable: vec![
			blocked("old"),
			blocked("old/a"),
			unsyncable(
				"old/b.",
				UnsyncableReason::InvalidName {
					detail: "a trailing dot".to_owned(),
				},
			),
		],
		..SyncReport::default()
	};
	let (problems, total) = read(Vec::new()).list(&report).into_report();

	assert_eq!(total, 4);
	assert_eq!(paths(&problems), ["new", "newer", "old", "old/b."]);
	assert_eq!(problems[0].subject, SyncProblemSubject::Directory);
	// Whatever it is blocked for.
	assert_eq!(problems[2].cause, SyncProblemCause::AccessDenied);
	assert_eq!(problems[2].retry, SyncProblemRetry::Useful);
}

/// A path not tried any more is still there to open, on the side that holds it.
#[test]
fn a_path_not_tried_any_more_is_the_item_a_side_holds_there() {
	let read = ReadProblems {
		blocked: HashMap::from([
			(
				"file".to_owned(),
				ItemOn {
					kind: NodeKind::File,
					side: SyncSide::Local,
				},
			),
			(
				"dir".to_owned(),
				ItemOn {
					kind: NodeKind::Dir,
					side: SyncSide::Remote,
				},
			),
		]),
		..read(Vec::new())
	};
	let report = SyncReport {
		unsyncable: vec![blocked("dir"), blocked("file"), blocked("gone")],
		..SyncReport::default()
	};
	let (problems, _) = read.list(&report).into_report();
	let seen: Vec<_> = problems
		.iter()
		.map(|problem| (problem.subject, problem.side))
		.collect();
	assert_eq!(
		seen,
		[
			(SyncProblemSubject::Directory, Some(Remote)),
			(SyncProblemSubject::File, Some(Local)),
			(SyncProblemSubject::Item, None),
		]
	);
}

/// What a path last failed on may be over by the time it is tried again, and where it was the whole
/// pair's, the list says whether it still is.
#[test]
fn a_path_not_tried_any_more_is_not_said_to_wait_for_the_pairs_problem() {
	let read = ReadProblems {
		failed_over_mismatch: HashMap::from([("c".to_owned(), SyncProblemCause::DriveBusy)]),
		..read(Vec::new())
	};
	let report = SyncReport {
		unsyncable: vec![
			blocked_for("a", SyncProblemCause::SignedOut),
			blocked_for("b", SyncProblemCause::ServerUnreachable),
			unsyncable(
				"c",
				UnsyncableReason::RemoteContentHashMismatch {
					last_error: "no".to_owned(),
				},
			),
		],
		..SyncReport::default()
	};
	let (problems, total) = read.list(&report).into_report();
	assert_eq!(total, 3);
	for problem in problems {
		assert_eq!(problem.cause, SyncProblemCause::Unknown);
		assert_eq!(problem.outlook, SyncProblemOutlook::Unclear);
		assert_eq!(problem.retry, SyncProblemRetry::Useful);
		assert!(problem.ignorable);
		assert_eq!(problem.detail, "no");
	}
}

/// An undecodable item is reported at its directory and a misplaced one by its bare name, and neither
/// is a problem of what is there.
#[test]
fn a_cloud_item_with_no_path_of_its_own_is_no_problem_of_the_path_it_is_reported_at() {
	let report = SyncReport {
		scan_gaps: vec![gap("docs", DENIED)],
		unsyncable: vec![
			unsyncable("docs", UnsyncableReason::RemoteUndecodable),
			blocked("photos"),
			unsyncable("photos", UnsyncableReason::RemoteBrokenParent),
		],
		..SyncReport::default()
	};
	let (problems, total) = read(Vec::new()).list(&report).into_report();
	assert_eq!(total, 4);
	assert_eq!(paths(&problems), ["docs", "docs", "photos", "photos"]);
	assert_eq!(
		causes(&problems),
		[
			AccessDenied,
			RemoteItemUnreadable,
			AccessDenied,
			RemoteItemUnreadable
		]
	);
}

/// A remote ignore file that could not be fetched for want of a connection says nothing of the file.
#[test]
fn an_ignore_file_out_of_reach_is_the_connections_problem() {
	let read = ReadProblems {
		rules: shared(
			["", "a"]
				.map(|dir| RuleError::NotDownloaded {
					level: IgnoreLevel::File {
						dir: dir.to_owned(),
					},
					error: Error::custom(ErrorKind::Reqwest, "offline"),
				})
				.into(),
		),
		..read(Vec::new())
	};
	let (problems, total) = read.list(&SyncReport::default()).into_report();
	assert_eq!(total, 1);
	assert_eq!(problems[0].cause, SyncProblemCause::ServerUnreachable);
	assert_eq!(problems[0].subject, SyncProblemSubject::Pair);
	assert_eq!(problems[0].outlook, SyncProblemOutlook::KeepsTrying);
}

/// Rules that block the whole pair are listed whatever else is wrong, right after the pair's own.
#[test]
fn ignore_rules_that_block_the_whole_pair_are_listed_before_what_holds_its_deletions() {
	let whole = |level| IgnoreParseError {
		level,
		line: None,
		reason: "bad".to_owned(),
	};
	let root = || IgnoreLevel::File { dir: String::new() };
	let scan: Vec<_> = (0..12_000)
		.map(|at| unread(&format!("{at:05}"), NodeKind::File))
		.collect();
	let in_dir = RuleError::Remote(whole(IgnoreLevel::File {
		dir: "a".to_owned(),
	}));
	let remote = ReadProblems {
		rules: shared(vec![
			in_dir,
			RuleError::User(whole(IgnoreLevel::User)),
			RuleError::Remote(whole(root())),
		]),
		..read(scan)
	};
	let report = SyncReport {
		pair_wide: vec![PairWide {
			cause: SyncProblemCause::DriveBusy,
			detail: PairDetail::Error(Arc::new(Error::custom(ErrorKind::Internal, "busy"))),
		}],
		..SyncReport::default()
	};
	let (problems, total) = remote.list(&report).into_report();
	assert_eq!(total, 12_004);
	assert_eq!(problems.len(), 10_000);
	assert_eq!(paths(&problems[..4]), ["", "", ".filenignore", "00000"]);
	assert_eq!(problems[1].subject, SyncProblemSubject::UserIgnore);

	// On disk, where the scan reports it.
	let mut scan: Vec<_> = (0..12_000)
		.map(|at| unread(&format!("{at:05}"), NodeKind::File))
		.collect();
	scan.push(ScanError::IgnoreRules(whole(root())));
	let (problems, total) = read(scan).list(&SyncReport::default()).into_report();
	assert_eq!(total, 12_001);
	assert_eq!(paths(&problems[..2]), [".filenignore", "00000"]);
	assert_eq!(problems[0].detail, ".filenignore: bad");
}

/// The read failure at a rule file is what its problem is, at the pair's root as below it, and holds
/// the deletions whatever the rules are wrong about.
#[test]
fn a_rule_file_the_scan_missed_holds_the_deletions() {
	let parse = |dir: &str| IgnoreParseError {
		level: IgnoreLevel::File {
			dir: dir.to_owned(),
		},
		line: Some(2),
		reason: "bad".to_owned(),
	};
	let rules = || {
		shared(vec![
			RuleError::Remote(parse("")),
			RuleError::Remote(parse("dir")),
		])
	};
	let in_gaps = (
		ReadProblems {
			rules: rules(),
			..read(vec![
				ScanError::IgnoreRules(parse("")),
				ScanError::IgnoreRules(parse("dir")),
			])
		},
		SyncReport {
			scan_gaps: vec![gap(".filenignore", DENIED), gap("dir/.filenignore", DENIED)],
			..SyncReport::default()
		},
	);
	let in_errors = (
		ReadProblems {
			rules: rules(),
			..read(vec![
				ScanError::IgnoreRules(parse("")),
				unread(".filenignore", NodeKind::File),
				unread("dir/.filenignore", NodeKind::File),
			])
		},
		SyncReport::default(),
	);
	for (read, report) in [in_gaps, in_errors] {
		let (problems, total) = read.list(&report).into_report();
		assert_eq!(total, 2, "{problems:?}");
		assert_eq!(paths(&problems), [".filenignore", "dir/.filenignore"]);
		for problem in &problems {
			assert_eq!(problem.cause, AccessDenied, "{problem:?}");
			assert!(problem.holds_deletions, "{problem:?}");
		}
	}
}

/// Failures are met in no order, and the ones past the cap are the same every pass all the same.
#[test]
fn the_failures_kept_are_the_first_in_path_order() {
	let report = SyncReport {
		failed_paths: (0..12_000)
			.rev()
			.map(|at| failed(&upload(&format!("{at:05}")), SyncProblemCause::ServerError))
			.collect(),
		..SyncReport::default()
	};
	let (problems, total) = read(Vec::new()).list(&report).into_report();
	assert_eq!(total, 12_000);
	assert_eq!(problems.len(), 10_000);
	assert_eq!(problems[9_999].rel_path, "09999");
}

#[test]
fn every_unsyncable_path_but_an_alias_is_a_problem() {
	let text = || "x".to_owned();
	let reasons = [
		(
			UnsyncableReason::InvalidName { detail: text() },
			Some((NameNotAllowed, Some(Local), true)),
		),
		(
			UnsyncableReason::RepeatedFailure {
				attempts: 3,
				last_error: text(),
				cause: ServerError,
				retries_at_ms: 1,
			},
			Some((ServerError, None, true)),
		),
		(
			UnsyncableReason::RemoteUndecodable,
			Some((RemoteItemUnreadable, Some(Remote), false)),
		),
		(
			UnsyncableReason::RemoteInvalidName { name: text() },
			Some((RemoteItemUnreadable, Some(Remote), true)),
		),
		(
			UnsyncableReason::RemoteNameNotStorable {
				name: text(),
				detail: text(),
			},
			Some((NameUnusableHere, Some(Remote), true)),
		),
		(
			UnsyncableReason::RemoteBrokenParent,
			Some((RemoteItemUnreadable, None, false)),
		),
		(UnsyncableReason::LocalAlias { target: text() }, None),
		(
			UnsyncableReason::LocalNameCollision,
			Some((NameCollision, Some(Local), false)),
		),
		(
			UnsyncableReason::RemoteNameCollision,
			Some((NameCollision, Some(Remote), false)),
		),
		(
			UnsyncableReason::RemoteContentHashMismatch { last_error: text() },
			Some((ContentMismatch, Some(Remote), true)),
		),
	];
	for (reason, expected) in reasons {
		let report = SyncReport {
			unsyncable: vec![unsyncable("a", reason.clone())],
			..SyncReport::default()
		};
		let (problems, _) = read(Vec::new()).list(&report).into_report();
		let seen = problems
			.first()
			.map(|problem| (problem.cause, problem.side, problem.ignorable));
		assert_eq!(seen, expected, "{reason}");
	}
}

/// All are counted, and the pair's own problems and those that hold its deletions are kept, though
/// they were met last.
#[test]
fn twelve_thousand_failures_are_counted_and_the_ones_that_matter_most_are_kept() {
	let report = SyncReport {
		failed_paths: (0..12_000)
			.map(|at| failed(&upload(&format!("{at:05}")), SyncProblemCause::ServerError))
			.collect(),
		pair_wide: vec![PairWide {
			cause: SyncProblemCause::DeviceFull,
			detail: PairDetail::Halt(HaltReason::LocalStorageFull),
		}],
		// The last of the failures is one the read met too.
		scan_gaps: vec![gap("11999", DENIED), gap("zzz", ScanGapCause::NonUtf8Name)],
		..SyncReport::default()
	};
	let (problems, total) = read(Vec::new()).list(&report).into_report();

	assert_eq!(total, 12_002);
	assert_eq!(problems.len(), 10_000);
	assert_eq!(
		causes(&problems[..3]),
		[
			SyncProblemCause::DeviceFull,
			SyncProblemCause::AccessDenied,
			SyncProblemCause::NameNotAllowed,
		]
	);
	assert_eq!(paths(&problems[1..4]), ["11999", "zzz", "00000"]);
}
