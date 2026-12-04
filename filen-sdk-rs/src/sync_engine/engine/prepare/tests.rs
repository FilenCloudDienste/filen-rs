#[cfg(target_os = "linux")]
use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

use tempfile::TempDir;

use super::*;
use crate::{auth::test_support::offline_client, sync_engine::SurveyCounts};

/// An engine on a client that never reaches the network, in a fresh directory that also holds the
/// local roots.
async fn engine() -> (TempDir, SyncEngine) {
	let dir = tempfile::tempdir().unwrap();
	let engine = SyncEngine::open(Arc::new(offline_client()), dir.path().join("baseline.db"))
		.await
		.unwrap();
	(dir, engine)
}

/// The drive root: a remote root the survey checks with no request.
fn drive(engine: &SyncEngine) -> Uuid {
	engine.client.root().uuid()
}

async fn survey(engine: &SyncEngine, local_root: PathBuf, remote_root: Uuid) -> PairSurvey {
	survey_in(engine, local_root, remote_root, SyncMode::TwoWay).await
}

async fn survey_in(
	engine: &SyncEngine,
	local_root: PathBuf,
	remote_root: Uuid,
	mode: SyncMode,
) -> PairSurvey {
	engine
		.survey_pair(
			&PairParams {
				local_root,
				remote_root,
				mode,
			},
			&mut |_| {},
		)
		.await
		.unwrap()
}

/// The refusal a survey carries, as the typed source it was built from.
fn refusal(survey: &PairSurvey) -> &Error {
	survey.refusal.as_ref().expect("the survey is refused")
}

/// A refused survey walked nothing and asked the remote nothing.
fn assert_walked_nothing(survey: &PairSurvey) {
	assert_eq!(survey.local, LocalSurvey::default());
	assert!(survey.remote.is_none(), "{:?}", survey.remote);
}

#[tokio::test]
async fn a_survey_of_a_missing_root_is_refused_and_walks_nothing() {
	let (dir, engine) = engine().await;
	let missing = dir.path().join("missing");

	let survey = survey(&engine, missing.clone(), drive(&engine)).await;

	let error = refusal(&survey);
	assert_eq!(error.kind(), ErrorKind::IO, "{error}");
	assert!(matches!(
		error.downcast_ref::<PairRefusal>(),
		Some(PairRefusal::LocalRootUnresolvable { path, .. }) if *path == missing
	));
	assert_eq!(survey.local_root, missing);
	assert_walked_nothing(&survey);
}

#[tokio::test]
async fn a_survey_of_a_file_is_refused_and_walks_nothing() {
	let (dir, engine) = engine().await;
	let file = dir.path().join("file.txt");
	std::fs::write(&file, b"f").unwrap();

	let survey = survey(&engine, file, drive(&engine)).await;

	let error = refusal(&survey);
	assert_eq!(error.kind(), ErrorKind::InvalidState, "{error}");
	assert!(matches!(
		error.downcast_ref::<PairRefusal>(),
		Some(PairRefusal::LocalRootNotADirectory { .. })
	));
	assert_walked_nothing(&survey);
}

/// Linux only: APFS, for one, refuses a name that is not valid UTF-8.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_survey_of_a_non_utf8_root_is_refused_and_walks_nothing() {
	let (dir, engine) = engine().await;
	let root = dir.path().join(OsStr::from_bytes(b"bad\xff"));
	std::fs::create_dir(&root).unwrap();

	let survey = survey(&engine, root, drive(&engine)).await;

	let error = refusal(&survey);
	assert_eq!(error.kind(), ErrorKind::InvalidState, "{error}");
	assert!(matches!(
		error.downcast_ref::<PairRefusal>(),
		Some(PairRefusal::LocalRootNotUtf8 { .. })
	));
	assert_walked_nothing(&survey);
}

/// The local overlap is decided before anything is asked of the server, which the offline client
/// could not answer.
#[tokio::test]
async fn a_survey_overlapping_a_pair_is_refused_before_any_request() {
	let (dir, engine) = engine().await;
	let outer = dir.path().join("outer");
	std::fs::create_dir_all(outer.join("inner")).unwrap();
	let pair = engine
		.add_pair(outer.clone(), drive(&engine), SyncMode::TwoWay)
		.await
		.unwrap();

	let survey = survey(&engine, outer.join("inner"), Uuid::from_u128(7)).await;

	let error = refusal(&survey);
	assert_eq!(error.kind(), ErrorKind::InvalidState, "{error}");
	assert!(matches!(
		error.downcast_ref::<PairOverlap>(),
		Some(PairOverlap::LocalRootNested { pair: p, .. }) if *p == pair
	));
	assert_eq!(survey.existing_pair, None);
	assert_walked_nothing(&survey);
}

#[tokio::test]
async fn a_survey_of_the_drive_root_needs_no_request_and_counts_the_tree() {
	let (dir, engine) = engine().await;
	let root = dir.path().join("root");
	std::fs::create_dir_all(root.join("docs")).unwrap();
	std::fs::write(root.join("docs").join("a.txt"), b"aaa").unwrap();
	std::fs::write(root.join("b.txt"), b"bb").unwrap();

	let survey = survey(&engine, root.clone(), drive(&engine)).await;

	assert!(survey.refusal.is_none(), "{:?}", survey.refusal);
	assert!(
		matches!(survey.remote, Some(RemoteRootCheck::Exists)),
		"{:?}",
		survey.remote
	);
	assert_eq!(survey.local_root, dunce::canonicalize(&root).unwrap());
	assert_eq!(survey.existing_pair, None);
	assert!(survey.local.complete);
	assert_eq!(
		survey.local.counts,
		SurveyCounts {
			dirs: 1,
			files: 2,
			bytes: 5,
			..SurveyCounts::default()
		}
	);
	assert!(
		engine.list_pairs().await.unwrap().is_empty(),
		"a survey registers nothing"
	);
}

/// The stored user patterns decide what the survey walks, as they decide a pass's walk.
#[tokio::test]
async fn a_survey_walks_with_the_stored_user_patterns() {
	let (dir, engine) = engine().await;
	let root = dir.path().join("root");
	std::fs::create_dir(&root).unwrap();
	std::fs::write(root.join("keep.txt"), b"k").unwrap();
	std::fs::write(root.join("skip.log"), b"s").unwrap();
	engine.set_user_ignore("*.log").await.unwrap();

	let survey = survey(&engine, root, drive(&engine)).await;

	assert_eq!(
		(survey.local.counts.files, survey.local.counts.ignored),
		(1, 1)
	);
}

#[tokio::test]
async fn a_survey_of_registered_roots_names_their_pair() {
	let (dir, engine) = engine().await;
	let root = dir.path().join("root");
	std::fs::create_dir(&root).unwrap();
	let pair = engine
		.add_pair(root.clone(), drive(&engine), SyncMode::TwoWay)
		.await
		.unwrap();

	let survey = survey(&engine, root, drive(&engine)).await;

	assert!(survey.refusal.is_none(), "{:?}", survey.refusal);
	assert_eq!(survey.existing_pair, Some(pair));
	assert!(
		matches!(survey.remote, Some(RemoteRootCheck::Exists)),
		"{:?}",
		survey.remote
	);
}

#[tokio::test]
async fn a_survey_of_registered_roots_in_another_mode_is_refused() {
	let (dir, engine) = engine().await;
	let root = dir.path().join("root");
	std::fs::create_dir(&root).unwrap();
	let pair = engine
		.add_pair(root.clone(), drive(&engine), SyncMode::TwoWay)
		.await
		.unwrap();

	let survey = survey_in(&engine, root, drive(&engine), SyncMode::LocalBackup).await;

	let error = refusal(&survey);
	assert_eq!(error.kind(), ErrorKind::InvalidState, "{error}");
	assert!(matches!(
		error.downcast_ref::<PairRefusal>(),
		Some(PairRefusal::RegisteredWithMode {
			pair: p,
			mode: SyncMode::TwoWay,
			requested: SyncMode::LocalBackup,
		}) if *p == pair
	));
	assert_eq!(survey.existing_pair, Some(pair));
	assert_walked_nothing(&survey);
}

/// A registration refused for its mode carries the same typed refusal as a survey of it.
#[tokio::test]
async fn add_pair_in_another_mode_carries_the_typed_refusal() {
	let (dir, engine) = engine().await;
	let root = dir.path().join("root");
	std::fs::create_dir(&root).unwrap();
	let pair = engine
		.add_pair(root.clone(), drive(&engine), SyncMode::TwoWay)
		.await
		.unwrap();

	let error = engine
		.add_pair(root, drive(&engine), SyncMode::LocalBackup)
		.await
		.unwrap_err();

	assert_eq!(error.kind(), ErrorKind::InvalidState, "{error}");
	assert!(matches!(
		error.downcast_ref::<PairRefusal>(),
		Some(PairRefusal::RegisteredWithMode {
			pair: p,
			mode: SyncMode::TwoWay,
			requested: SyncMode::LocalBackup,
		}) if *p == pair
	));
}

/// A remote root the server cannot be asked about (here: no network) refuses nothing: the survey
/// walks the local root and reports the check as unverified, with the request's error.
#[tokio::test]
async fn a_survey_whose_remote_root_cannot_be_checked_walks_and_reports_it_unverified() {
	let (dir, engine) = engine().await;
	let root = dir.path().join("root");
	std::fs::create_dir(&root).unwrap();
	std::fs::write(root.join("a.txt"), b"aaa").unwrap();

	let survey = survey(&engine, root, Uuid::from_u128(7)).await;

	assert!(survey.refusal.is_none(), "{:?}", survey.refusal);
	match &survey.remote {
		Some(RemoteRootCheck::Unverified { error }) => {
			assert_ne!(error.kind(), ErrorKind::FolderNotFound, "{error}");
		}
		other => panic!("the remote root check is unverified: {other:?}"),
	}
	assert!(survey.local.complete);
	assert_eq!(
		survey.local.counts,
		SurveyCounts {
			files: 1,
			bytes: 3,
			..SurveyCounts::default()
		}
	);
}
