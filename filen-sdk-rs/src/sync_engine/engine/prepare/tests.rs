#[cfg(target_os = "linux")]
use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

use std::sync::{atomic::Ordering, mpsc};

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

async fn prepare(engine: &SyncEngine, local_root: PathBuf, mode: SyncMode) -> PairPreparation {
	let remote_root = drive(engine);
	engine
		.prepare_pair(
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

/// The engine's tokens and running prepares.
fn registry(engine: &SyncEngine) -> MutexGuard<'_, Preparations> {
	lock_preparations(&engine.preparations)
}

/// The token of a prepare that is not refused.
fn token(preparation: &PairPreparation) -> &str {
	match preparation {
		PairPreparation::Confirmable { token, .. } => token,
		PairPreparation::Refused { refusal, .. } => panic!("the prepare is refused: {refusal}"),
	}
}

/// The refusal of a refused prepare.
fn refusal_of(preparation: &PairPreparation) -> &Error {
	match preparation {
		PairPreparation::Confirmable { .. } => panic!("the prepare is not refused"),
		PairPreparation::Refused { refusal, .. } => refusal,
	}
}

/// What a prepare surveyed, refused or not.
fn survey_of(preparation: &PairPreparation) -> &PairSurvey {
	match preparation {
		PairPreparation::Confirmable { survey, .. } | PairPreparation::Refused { survey, .. } => {
			survey
		}
	}
}

/// A fresh directory `name` under `dir`.
fn root_in(dir: &TempDir, name: &str) -> PathBuf {
	let root = dir.path().join(name);
	std::fs::create_dir(&root).unwrap();
	root
}

fn preparation_refused(error: &Error) -> Option<PreparationRefused> {
	error.downcast_ref::<PreparationRefused>().copied()
}

#[tokio::test]
async fn nothing_is_registered_before_the_confirmation() {
	let (dir, engine) = engine().await;
	let root = root_in(&dir, "root");
	std::fs::write(root.join("a.txt"), b"aaa").unwrap();

	let preparation = prepare(&engine, root, SyncMode::TwoWay).await;

	token(&preparation);
	assert_eq!(survey_of(&preparation).local.counts.files, 1);
	assert!(engine.list_pairs().await.unwrap().is_empty());
	assert!(registry(&engine).is_idle());
}

#[tokio::test]
async fn a_confirmation_registers_the_prepared_roots_and_mode() {
	let (dir, engine) = engine().await;
	let root = root_in(&dir, "root");
	let preparation = prepare(&engine, root.clone(), SyncMode::LocalBackup).await;

	let pair = engine.confirm_pair(token(&preparation)).await.unwrap();

	let pairs = engine.list_pairs().await.unwrap();
	assert_eq!(pairs.len(), 1);
	let record = &pairs[0];
	assert_eq!(record.id, pair);
	assert_eq!(
		Path::new(&record.local_root),
		dunce::canonicalize(&root).unwrap()
	);
	assert_eq!(record.remote_root, drive(&engine));
	assert_eq!(record.mode, SyncMode::LocalBackup);
}

#[tokio::test]
async fn a_second_confirmation_of_a_token_is_refused_as_used() {
	let (dir, engine) = engine().await;
	let preparation = prepare(&engine, root_in(&dir, "root"), SyncMode::TwoWay).await;
	let pair = engine.confirm_pair(token(&preparation)).await.unwrap();

	let error = engine.confirm_pair(token(&preparation)).await.unwrap_err();

	assert_eq!(error.kind(), ErrorKind::InvalidState, "{error}");
	assert_eq!(
		preparation_refused(&error),
		Some(PreparationRefused::Used { pair })
	);
}

#[tokio::test]
async fn a_token_this_engine_never_issued_is_refused_as_unknown() {
	let (dir, engine) = engine().await;
	prepare(&engine, root_in(&dir, "root"), SyncMode::TwoWay).await;

	let error = engine.confirm_pair("0123abcd").await.unwrap_err();

	assert_eq!(error.kind(), ErrorKind::InvalidState, "{error}");
	assert_eq!(
		preparation_refused(&error),
		Some(PreparationRefused::Unknown)
	);
	assert!(engine.list_pairs().await.unwrap().is_empty());
}

#[tokio::test]
async fn a_second_prepare_of_the_same_roots_supersedes_the_first_token() {
	let (dir, engine) = engine().await;
	let root = root_in(&dir, "root");
	let first = prepare(&engine, root.clone(), SyncMode::TwoWay).await;
	let second = prepare(&engine, root, SyncMode::LocalBackup).await;

	let error = engine.confirm_pair(token(&first)).await.unwrap_err();

	assert_eq!(error.kind(), ErrorKind::InvalidState, "{error}");
	assert_eq!(
		preparation_refused(&error),
		Some(PreparationRefused::Superseded)
	);
	assert!(engine.list_pairs().await.unwrap().is_empty());
	let pair = engine.confirm_pair(token(&second)).await.unwrap();
	assert_eq!(
		engine.list_pairs().await.unwrap()[0].mode,
		SyncMode::LocalBackup,
		"pair {pair}"
	);
}

/// A token is bound to its roots: the same folder spelled through a link is the same roots.
#[cfg(unix)]
#[tokio::test]
async fn a_prepare_through_a_link_to_the_same_root_supersedes_too() {
	let (dir, engine) = engine().await;
	let root = root_in(&dir, "root");
	let link = dir.path().join("link");
	std::os::unix::fs::symlink(&root, &link).unwrap();
	let first = prepare(&engine, root, SyncMode::TwoWay).await;

	prepare(&engine, link, SyncMode::TwoWay).await;

	let error = engine.confirm_pair(token(&first)).await.unwrap_err();
	assert_eq!(
		preparation_refused(&error),
		Some(PreparationRefused::Superseded)
	);
}

#[tokio::test]
async fn confirming_the_roots_and_mode_of_an_existing_pair_returns_that_pair() {
	let (dir, engine) = engine().await;
	let root = root_in(&dir, "root");
	let existing = engine
		.add_pair(root.clone(), drive(&engine), SyncMode::TwoWay)
		.await
		.unwrap();
	let preparation = prepare(&engine, root, SyncMode::TwoWay).await;
	assert_eq!(survey_of(&preparation).existing_pair, Some(existing));

	let pair = engine.confirm_pair(token(&preparation)).await.unwrap();

	assert_eq!(pair, existing);
	assert_eq!(engine.list_pairs().await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_refused_prepare_issues_no_token_and_leaves_nothing_running() {
	let (dir, engine) = engine().await;
	let root = root_in(&dir, "root");
	engine
		.add_pair(root.clone(), drive(&engine), SyncMode::TwoWay)
		.await
		.unwrap();

	let preparation = prepare(&engine, root, SyncMode::LocalBackup).await;

	assert!(matches!(
		refusal_of(&preparation).downcast_ref::<PairRefusal>(),
		Some(PairRefusal::RegisteredWithMode { .. })
	));
	assert!(registry(&engine).is_idle());
}

#[tokio::test]
async fn a_prepare_of_a_missing_root_issues_no_token() {
	let (dir, engine) = engine().await;

	let preparation = prepare(&engine, dir.path().join("missing"), SyncMode::TwoWay).await;

	assert!(matches!(
		refusal_of(&preparation).downcast_ref::<PairRefusal>(),
		Some(PairRefusal::LocalRootUnresolvable { .. })
	));
	assert!(registry(&engine).is_idle());
}

#[tokio::test]
async fn a_pair_registered_for_overlapping_roots_since_the_prepare_refuses_the_confirmation() {
	let (dir, engine) = engine().await;
	let outer = root_in(&dir, "outer");
	let inner = outer.join("inner");
	std::fs::create_dir(&inner).unwrap();
	let preparation = prepare(&engine, inner, SyncMode::TwoWay).await;
	let pair = engine
		.add_pair(outer, drive(&engine), SyncMode::TwoWay)
		.await
		.unwrap();

	let error = engine.confirm_pair(token(&preparation)).await.unwrap_err();

	assert_eq!(error.kind(), ErrorKind::InvalidState, "{error}");
	assert!(matches!(
		error.downcast_ref::<PairOverlap>(),
		Some(PairOverlap::LocalRootNested { pair: p, .. }) if *p == pair
	));
	assert_eq!(engine.list_pairs().await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_pair_registered_in_another_mode_since_the_prepare_refuses_the_confirmation() {
	let (dir, engine) = engine().await;
	let root = root_in(&dir, "root");
	let preparation = prepare(&engine, root.clone(), SyncMode::TwoWay).await;
	let pair = engine
		.add_pair(root, drive(&engine), SyncMode::LocalBackup)
		.await
		.unwrap();

	let error = engine.confirm_pair(token(&preparation)).await.unwrap_err();

	assert_eq!(error.kind(), ErrorKind::InvalidState, "{error}");
	assert!(matches!(
		error.downcast_ref::<PairRefusal>(),
		Some(PairRefusal::RegisteredWithMode {
			pair: p,
			mode: SyncMode::LocalBackup,
			requested: SyncMode::TwoWay,
		}) if *p == pair
	));
}

#[tokio::test]
async fn a_root_gone_since_the_prepare_refuses_the_confirmation() {
	let (dir, engine) = engine().await;
	let root = root_in(&dir, "root");
	let preparation = prepare(&engine, root.clone(), SyncMode::TwoWay).await;
	std::fs::remove_dir(&root).unwrap();

	let error = engine.confirm_pair(token(&preparation)).await.unwrap_err();

	assert_eq!(error.kind(), ErrorKind::IO, "{error}");
	assert!(matches!(
		error.downcast_ref::<PairRefusal>(),
		Some(PairRefusal::LocalRootUnresolvable { .. })
	));
	assert!(engine.list_pairs().await.unwrap().is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn a_root_replaced_by_a_link_since_the_prepare_is_refused_as_changed() {
	let (dir, engine) = engine().await;
	let root = root_in(&dir, "root");
	let elsewhere = root_in(&dir, "elsewhere");
	let preparation = prepare(&engine, root.clone(), SyncMode::TwoWay).await;
	std::fs::remove_dir(&root).unwrap();
	std::os::unix::fs::symlink(&elsewhere, &root).unwrap();

	let error = engine.confirm_pair(token(&preparation)).await.unwrap_err();

	assert_eq!(error.kind(), ErrorKind::InvalidState, "{error}");
	assert!(matches!(
		error.downcast_ref::<PairRefusal>(),
		Some(PairRefusal::LocalRootChanged { prepared, now })
			if *prepared == survey_of(&preparation).local_root
				&& *now == dunce::canonicalize(&elsewhere).unwrap()
	));
	assert!(engine.list_pairs().await.unwrap().is_empty());
}

/// The same path, another directory: the root moved aside and a new one made where it was.
#[tokio::test]
async fn a_directory_made_at_the_root_path_since_the_prepare_is_refused_as_changed() {
	let (dir, engine) = engine().await;
	let root = root_in(&dir, "root");
	let preparation = prepare(&engine, root.clone(), SyncMode::TwoWay).await;
	std::fs::rename(&root, dir.path().join("root.old")).unwrap();
	std::fs::create_dir(&root).unwrap();

	let error = engine.confirm_pair(token(&preparation)).await.unwrap_err();

	assert_eq!(error.kind(), ErrorKind::InvalidState, "{error}");
	let canonical = dunce::canonicalize(&root).unwrap();
	assert!(matches!(
		error.downcast_ref::<PairRefusal>(),
		Some(PairRefusal::LocalRootChanged { prepared, now })
			if *prepared == canonical && *now == canonical
	));
	assert!(engine.list_pairs().await.unwrap().is_empty());
}

/// On a case-insensitive volume (the default on macOS and Windows) a case-only rename keeps the
/// directory: it is confirmed, under the spelling it has now.
#[cfg(any(target_os = "macos", windows))]
#[tokio::test]
async fn a_root_renamed_in_case_only_since_the_prepare_is_confirmed_under_its_new_spelling() {
	let (dir, engine) = engine().await;
	let root = root_in(&dir, "Root");
	let preparation = prepare(&engine, root, SyncMode::TwoWay).await;
	let renamed = dir.path().join("root");
	std::fs::rename(dir.path().join("Root"), &renamed).unwrap();

	let pair = engine.confirm_pair(token(&preparation)).await.unwrap();

	let pairs = engine.list_pairs().await.unwrap();
	assert_eq!(pairs.len(), 1);
	assert_eq!(pairs[0].id, pair);
	assert_eq!(
		Path::new(&pairs[0].local_root),
		dunce::canonicalize(&renamed).unwrap()
	);
	assert!(
		pairs[0].local_root.ends_with("root"),
		"{}",
		pairs[0].local_root
	);
}

/// A refused confirmation spends nothing: once its cause is gone, the same token registers.
#[tokio::test]
async fn a_refused_confirmation_leaves_the_token_confirmable() {
	let (dir, engine) = engine().await;
	let root = root_in(&dir, "root");
	let aside = dir.path().join("aside");
	let preparation = prepare(&engine, root.clone(), SyncMode::TwoWay).await;
	std::fs::rename(&root, &aside).unwrap();
	engine.confirm_pair(token(&preparation)).await.unwrap_err();
	// The same directory back, not a new one made there, which would be another directory.
	std::fs::rename(&aside, &root).unwrap();

	let pair = engine.confirm_pair(token(&preparation)).await.unwrap();

	assert_eq!(engine.list_pairs().await.unwrap()[0].id, pair);
}

/// The guard a prepare holds while it walks: dropping it, as whatever ends the prepare early
/// does, takes its running entry away.
#[tokio::test]
async fn a_prepare_dropped_while_running_leaves_nothing_running() {
	let (_dir, engine) = engine().await;
	let running = RunningPrepare::begin(&engine.preparations, ("/root".to_owned(), drive(&engine)));
	let walk = running.walk();
	assert!(!registry(&engine).is_idle());

	drop(running);

	assert!(registry(&engine).is_idle());
	drop(walk);
}

#[tokio::test]
async fn a_dropped_walk_guard_stops_the_walk() {
	let (_dir, engine) = engine().await;
	let running = RunningPrepare::begin(&engine.preparations, ("/root".to_owned(), drive(&engine)));

	drop(running.walk());

	assert!(running.stop.load(Ordering::Relaxed));
}

#[tokio::test]
async fn a_prepare_superseded_while_running_fails_as_cancelled_with_the_typed_source() {
	let (_dir, engine) = engine().await;
	let key = ("/root".to_owned(), drive(&engine));
	let first = RunningPrepare::begin(&engine.preparations, key.clone());
	let _second = RunningPrepare::begin(&engine.preparations, key);

	let error = stopped(first.finish(bound()).unwrap_err());

	assert_eq!(error.kind(), ErrorKind::Cancelled, "{error}");
	assert_eq!(
		preparation_refused(&error),
		Some(PreparationRefused::Superseded)
	);
}

#[tokio::test]
async fn a_prepare_cancelled_while_running_fails_as_cancelled_without_a_source() {
	let (_dir, engine) = engine().await;
	let running = RunningPrepare::begin(&engine.preparations, ("/root".to_owned(), drive(&engine)));

	engine.cancel_preparations();

	assert!(running.stop.load(Ordering::Relaxed));
	let error = stopped(running.finish(bound()).unwrap_err());
	assert_eq!(error.kind(), ErrorKind::Cancelled, "{error}");
	assert_eq!(preparation_refused(&error), None);
	assert!(registry(&engine).is_idle());
}

/// What a token for `/root` would be bound to.
fn bound() -> Bound {
	Bound {
		local_root: PathBuf::from("/root"),
		local: "/root".to_owned(),
		// Any directory: these tests stop the prepare before anything compares it.
		identity: RootIdentity::of(&std::env::temp_dir()).unwrap(),
		remote_root: Uuid::from_u128(1),
		mode: SyncMode::TwoWay,
	}
}

/// A runtime with one blocking thread, which [`hold_blocking_thread`] can keep busy: a prepare's
/// walk and a registration's insert run there, so the test decides when they may.
fn one_blocking_thread() -> tokio::runtime::Runtime {
	tokio::runtime::Builder::new_current_thread()
		.enable_all()
		.max_blocking_threads(1)
		.build()
		.unwrap()
}

/// Keep the runtime's one blocking thread busy until the returned sender is dropped: what is sent
/// there meanwhile waits behind it.
fn hold_blocking_thread() -> mpsc::Sender<()> {
	let (release, held) = mpsc::channel::<()>();
	// Detached: it ends once `release` is dropped.
	drop(tokio::task::spawn_blocking(move || held.recv()));
	release
}

fn params(engine: &SyncEngine, local_root: PathBuf, mode: SyncMode) -> PairParams {
	PairParams {
		local_root,
		remote_root: drive(engine),
		mode,
	}
}

/// The prepare is stopped while it waits for its walk, which then fails it as the engine closing.
#[test]
fn a_prepare_cancelled_while_it_walks_fails_as_cancelled_and_leaves_nothing_running() {
	one_blocking_thread().block_on(async {
		let (dir, engine) = engine().await;
		let root = root_in(&dir, "root");
		std::fs::write(root.join("a.txt"), b"a").unwrap();
		let held = hold_blocking_thread();
		let params = params(&engine, root, SyncMode::TwoWay);

		let mut quiet = |_| {};
		let (prepared, ()) = tokio::join!(engine.prepare_pair(&params, &mut quiet), async {
			assert!(!registry(&engine).is_idle(), "the prepare is walking");
			engine.cancel_preparations();
			drop(held);
		});

		let error = prepared.unwrap_err();
		assert_eq!(error.kind(), ErrorKind::Cancelled, "{error}");
		assert_eq!(preparation_refused(&error), None);
		assert!(registry(&engine).is_idle());
	});
}

/// A second prepare of the same roots begins while the first waits for its walk: the first fails
/// as superseded, the second gets the token.
#[test]
fn a_prepare_superseded_while_it_walks_fails_as_cancelled_and_the_later_one_gets_the_token() {
	one_blocking_thread().block_on(async {
		let (dir, engine) = engine().await;
		let root = root_in(&dir, "root");
		let held = hold_blocking_thread();
		let first = params(&engine, root.clone(), SyncMode::TwoWay);
		let second = params(&engine, root, SyncMode::LocalBackup);

		let mut quiet = |_| {};
		let (first, second) = tokio::join!(engine.prepare_pair(&first, &mut quiet), async {
			assert!(!registry(&engine).is_idle(), "the first prepare is walking");
			drop(held);
			engine.prepare_pair(&second, &mut |_| {}).await
		});

		let error = first.unwrap_err();
		assert_eq!(error.kind(), ErrorKind::Cancelled, "{error}");
		assert_eq!(
			preparation_refused(&error),
			Some(PreparationRefused::Superseded)
		);
		let pair = engine.confirm_pair(token(&second.unwrap())).await.unwrap();
		assert_eq!(engine.list_pairs().await.unwrap()[0].id, pair);
		assert!(registry(&engine).is_idle());
	});
}

/// Both confirmations start before either registers (the insert waits for the blocking thread):
/// one registers the pair, the other finds the token used.
#[test]
fn two_concurrent_confirmations_of_a_token_register_once_and_refuse_the_other_as_used() {
	one_blocking_thread().block_on(async {
		let (dir, engine) = engine().await;
		let preparation = prepare(&engine, root_in(&dir, "root"), SyncMode::TwoWay).await;
		let token = token(&preparation);
		let held = hold_blocking_thread();

		let (first, second) = tokio::join!(engine.confirm_pair(token), async {
			drop(held);
			engine.confirm_pair(token).await
		});

		let pair = first.unwrap();
		let error = second.unwrap_err();
		assert_eq!(error.kind(), ErrorKind::InvalidState, "{error}");
		assert_eq!(
			preparation_refused(&error),
			Some(PreparationRefused::Used { pair })
		);
		assert_eq!(engine.list_pairs().await.unwrap().len(), 1);
	});
}
