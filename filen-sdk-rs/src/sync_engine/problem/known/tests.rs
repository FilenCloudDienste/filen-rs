use uuid::Uuid;

use super::{
	super::{
		ReadProblems,
		tests::{blocked, download, failed, read, shared, unread, unsyncable, upload},
	},
	test_support::{LONG_AGO_MS, backdate},
	*,
};
use crate::{
	ErrorKind,
	sync_engine::{
		SyncProblemRetry, SyncSide, UnsyncableReason,
		apply::{FailedPath, SyncReport},
		baseline::{BaselineStore, MismatchedVersion, NodeKind},
		ignore::{IgnoreLevel, IgnoreParseError, RuleError},
		outcome::HaltReason,
		problem::{ActionProblem, PairDetail, PairWide, SyncFailure, SyncFailureStep},
	},
};

const PAIR: PairId = 1;

fn known() -> (KnownProblems, Arc<PairProblems>) {
	let known = KnownProblems::default();
	known.add_pair(PAIR, SyncMode::TwoWay);
	let problems = known.of(PAIR).unwrap();
	(known, problems)
}

fn failing(paths: &[&str]) -> Listed {
	let report = SyncReport {
		failed_paths: paths
			.iter()
			.map(|path| failed(&upload(path), SyncProblemCause::AccessDenied))
			.collect(),
		..SyncReport::default()
	};
	read(Vec::new()).list(&report)
}

fn unreadable(paths: &[&str]) -> Listed {
	let scan = paths
		.iter()
		.map(|path| unread(path, NodeKind::Dir))
		.collect();
	read(scan).list(&SyncReport::default())
}

fn pair_wide(cause: SyncProblemCause) -> Listed {
	let report = SyncReport {
		pair_wide: vec![PairWide {
			cause,
			detail: PairDetail::Error(Arc::new(Error::custom(ErrorKind::Internal, "no"))),
		}],
		..SyncReport::default()
	};
	read(Vec::new()).list(&report)
}

/// The end of a pass that read both sides whole and ran to its end.
fn ran(ran: Ran) -> PassEnd {
	PassEnd {
		whole: true,
		checked_at_ms: Some(7),
		scan_incomplete: Some(false),
		ran: Some(ran),
	}
}

/// The end of a change-scoped pass that ran to its end.
fn scoped() -> PassEnd {
	PassEnd {
		whole: false,
		checked_at_ms: None,
		..ran(Ran::default())
	}
}

fn evidence(pair: PairEvidence) -> PassEnd {
	ran(Ran {
		pair,
		..Ran::default()
	})
}

const CLEAN: PairEvidence = PairEvidence {
	clean: true,
	served: true,
	cloud_listed: true,
	landed: Landed {
		uploads: false,
		downloads: false,
		remote: false,
	},
};

/// A pass that ends all it remembers, but for what it meets.
fn ending_all(pass: &PassProblems) -> PassEnd {
	ran(Ran {
		ended: pass.remembered().unwrap_or_default(),
		settled: Vec::new(),
		pair: CLEAN,
	})
}

fn all(problems: &PairProblems) -> SyncProblemPage {
	problems.page(None, 0, usize::MAX)
}

fn keys(problems: &PairProblems) -> Vec<String> {
	all(problems)
		.problems
		.into_iter()
		.map(|known| known.key)
		.collect()
}

fn at(problems: &PairProblems, rel_path: &str) -> SyncKnownProblem {
	problems.get(&format!("at:{rel_path}")).unwrap()
}

fn fail(pass: &PassProblems, rel_path: &str, cause: SyncProblemCause) {
	pass.note_event(&SyncEvent::ActionFailed(SyncFailure::new(
		rel_path,
		SyncFailureStep::Upload,
		cause,
		Arc::new(Error::custom(ErrorKind::IO, "now")),
	)));
}

#[test]
fn a_problem_stays_until_a_pass_has_evidence_of_its_end() {
	let (known, problems) = known();
	known.begin_pass(PAIR).finish(&failing(&["a"]), scoped());
	known
		.begin_pass(PAIR)
		.finish(&unreadable(&["b"]), ran(Ran::default()));
	backdate(&problems);

	// Neither a pass that met nothing, nor one that met something else, says anything of them.
	for (listed, end) in [
		(Listed::default(), scoped()),
		(Listed::default(), ran(Ran::default())),
		(failing(&["c"]), scoped()),
	] {
		known.begin_pass(PAIR).finish(&listed, end);
	}
	assert_eq!(keys(&problems), ["at:b", "at:a", "at:c"]);
	assert_eq!(at(&problems, "a").first_seen_ms, LONG_AGO_MS);
	assert_eq!(at(&problems, "b").first_seen_ms, LONG_AGO_MS);

	// One that meets it again has no evidence worth the name.
	let again = known.begin_pass(PAIR);
	again.finish(&unreadable(&["b"]), ending_all(&again));
	assert_eq!(keys(&problems), ["at:b"]);
	assert_eq!(at(&problems, "b").first_seen_ms, LONG_AGO_MS);

	let last = known.begin_pass(PAIR);
	last.finish(&Listed::default(), ending_all(&last));
	assert_eq!(keys(&problems), [""; 0]);
}

#[test]
fn an_action_that_landed_ends_its_problem_and_no_other_at_the_path() {
	let (known, problems) = known();
	known.begin_pass(PAIR).finish(&failing(&["a"]), scoped());
	known.begin_pass(PAIR).finish(&unreadable(&["a"]), scoped());
	assert_eq!(at(&problems, "a").attempts, 1);
	assert!(at(&problems, "a").problem.holds_deletions);

	known.begin_pass(PAIR).finish(
		&Listed::default(),
		ran(Ran {
			settled: vec!["a".to_owned()],
			..Ran::default()
		}),
	);
	assert_eq!(at(&problems, "a").attempts, 0);
	assert_eq!(
		at(&problems, "a").problem.subject,
		SyncProblemSubject::Directory
	);
}

/// What is wrong with an item may change, and it is the item's age that is shown.
#[test]
fn an_item_keeps_its_age_while_anything_is_wrong_with_it() {
	let (known, problems) = known();
	known.begin_pass(PAIR).finish(&unreadable(&["a"]), scoped());
	backdate(&problems);

	let pass = known.begin_pass(PAIR);
	pass.finish(&failing(&["a"]), ending_all(&pass));

	let shown = at(&problems, "a");
	assert_eq!(shown.problem.subject, SyncProblemSubject::File);
	assert!(!shown.problem.holds_deletions);
	assert_eq!(shown.first_seen_ms, LONG_AGO_MS);
}

/// What a pass lists past its cap, or behind something else at the same path, it has met all the same.
#[test]
fn what_a_pass_met_but_did_not_list_has_not_ended() {
	let (known, problems) = known();
	let name = unsyncable(
		"a",
		UnsyncableReason::InvalidName {
			detail: "no".to_owned(),
		},
	);
	let named = SyncReport {
		unsyncable: vec![name.clone()],
		..SyncReport::default()
	};
	known
		.begin_pass(PAIR)
		.finish(&read(Vec::new()).list(&named), scoped());

	let pass = known.begin_pass(PAIR);
	let behind = read(vec![unread("a", NodeKind::File)]).list(&named);
	pass.finish(&behind, ending_all(&pass));
	let pass = known.begin_pass(PAIR);
	let unread_part = pass
		.remembered()
		.unwrap()
		.into_iter()
		.filter(|remembered| remembered.kind == Kind::Unread)
		.collect();
	pass.finish(
		&Listed::default(),
		ran(Ran {
			ended: unread_part,
			..Ran::default()
		}),
	);
	assert_eq!(
		at(&problems, "a").problem.cause,
		SyncProblemCause::NameNotAllowed
	);
}

/// A pass that could not ask about a rule file, as it was offline, has not found it to be fine.
#[test]
fn a_rule_file_out_of_reach_is_as_wrong_as_it_was() {
	let (known, problems) = known();
	let failing = |kind| {
		ReadProblems {
			rules: shared(vec![RuleError::NotDownloaded {
				level: IgnoreLevel::File {
					dir: "d".to_owned(),
				},
				error: Error::custom(kind, "no"),
			}]),
			..read(Vec::new())
		}
		.list(&SyncReport::default())
	};
	known
		.begin_pass(PAIR)
		.finish(&failing(ErrorKind::Internal), scoped());
	assert_eq!(keys(&problems), ["at:d/.filenignore"]);

	let offline = known.begin_pass(PAIR);
	offline.finish(&failing(ErrorKind::Reqwest), ending_all(&offline));
	assert_eq!(
		keys(&problems),
		["pair:server_unreachable", "at:d/.filenignore"]
	);
}

#[test]
fn a_pass_that_was_cut_short_adds_and_takes_nothing_off() {
	let (known, problems) = known();
	known.begin_pass(PAIR).finish(&unreadable(&["a"]), scoped());
	let before = all(&problems);
	assert_eq!(before.checked_at_ms, None);

	known.begin_pass(PAIR).finish(
		&failing(&["b"]),
		PassEnd {
			scan_incomplete: Some(true),
			ran: None,
			..ran(Ran::default())
		},
	);
	let page = all(&problems);
	assert_eq!(keys(&problems), ["at:a", "at:b"]);
	assert!(page.deletions_on_hold);
	assert_eq!(page.checked_at_ms, None);

	// Nor does it say that the deletions are on hold no more.
	known.begin_pass(PAIR).finish(
		&Listed::default(),
		PassEnd {
			ran: None,
			..ran(Ran::default())
		},
	);
	assert!(all(&problems).deletions_on_hold);
	// Nor one that cannot tell.
	known.begin_pass(PAIR).finish(
		&Listed::default(),
		PassEnd {
			scan_incomplete: None,
			..scoped()
		},
	);
	assert!(all(&problems).deletions_on_hold);
	known
		.begin_pass(PAIR)
		.finish(&Listed::default(), ran(Ran::default()));
	assert!(!all(&problems).deletions_on_hold);
	assert_eq!(all(&problems).checked_at_ms, Some(7));
}

#[test]
fn a_condition_of_the_pair_lasts_until_what_it_kept_from_happening_happens() {
	let uploads = Landed {
		uploads: true,
		remote: true,
		..Landed::default()
	};
	let downloads = Landed {
		downloads: true,
		remote: true,
		..Landed::default()
	};
	let trashes = Landed {
		remote: true,
		..Landed::default()
	};
	let listed = PairEvidence {
		cloud_listed: true,
		..PairEvidence::default()
	};
	let landed = |landed| PairEvidence { landed, ..listed };
	// On a local side that could not be read.
	let served = PairEvidence {
		served: true,
		..listed
	};
	for (cause, not_over, over) in [
		(
			SyncProblemCause::AccountFull,
			vec![
				PairEvidence::default(),
				listed,
				landed(downloads),
				landed(trashes),
				served,
			],
			vec![landed(uploads), CLEAN],
		),
		(
			SyncProblemCause::DeviceFull,
			vec![listed, landed(uploads), landed(trashes), served],
			vec![landed(downloads), CLEAN],
		),
		(
			SyncProblemCause::ServerUnreachable,
			vec![listed],
			vec![landed(trashes), served, CLEAN],
		),
		(
			SyncProblemCause::SignedOut,
			vec![listed],
			vec![landed(uploads), served, CLEAN],
		),
		(
			SyncProblemCause::DriveBusy,
			vec![listed],
			vec![landed(trashes), served, CLEAN],
		),
		(
			SyncProblemCause::CloudLoading,
			vec![PairEvidence::default()],
			vec![listed],
		),
		(
			SyncProblemCause::CloudFolderMissing,
			vec![PairEvidence::default()],
			vec![listed],
		),
		(
			SyncProblemCause::Internal,
			vec![landed(uploads), landed(downloads), served],
			vec![CLEAN],
		),
	] {
		for over in over {
			let (known, problems) = known();
			known
				.begin_pass(PAIR)
				.finish(&pair_wide(cause), evidence(CLEAN));
			for not_over in &not_over {
				known
					.begin_pass(PAIR)
					.finish(&Listed::default(), evidence(*not_over));
			}
			assert_eq!(keys(&problems), [format!("pair:{}", cause.code())]);
			known
				.begin_pass(PAIR)
				.finish(&Listed::default(), evidence(over));
			assert_eq!(keys(&problems), [""; 0], "{cause:?} by {over:?}");
		}
	}
}

#[test]
fn an_account_found_full_is_still_full_after_a_pass_that_was_offline() {
	let (known, problems) = known();
	known
		.begin_pass(PAIR)
		.finish(&pair_wide(SyncProblemCause::AccountFull), evidence(CLEAN));
	known.begin_pass(PAIR).finish(
		&pair_wide(SyncProblemCause::ServerUnreachable),
		evidence(CLEAN),
	);
	known
		.begin_pass(PAIR)
		.fail(&Error::custom(ErrorKind::Unauthenticated, "not logged in"));
	assert_eq!(
		keys(&problems),
		[
			"pair:account_full",
			"pair:server_unreachable",
			"pair:signed_out"
		]
	);
}

/// By the time a listener hears of it, and until the pass's own list says what it is.
#[test]
fn what_a_pass_fails_at_is_listed_as_it_fails() {
	let (known, problems) = known();
	let pass = known.begin_pass(PAIR);
	fail(&pass, "d", SyncProblemCause::AccessDenied);
	fail(&pass, "d/under", SyncProblemCause::Unknown);
	fail(&pass, "e", SyncProblemCause::ServerError);
	fail(&pass, "f", SyncProblemCause::AccountFull);
	assert_eq!(keys(&problems), ["pair:account_full", "at:d", "at:e"]);
	// The error's own words, not the failure's line, which names the path as well.
	assert_eq!(
		at(&problems, "d").problem.detail,
		"Error of kind IO: context: now"
	);
	assert_eq!(at(&problems, "d").attempts, 1);

	// `e` turned out to be no problem of its own, and the pass was cut short besides.
	let mut listed = failing(&["d"]);
	listed
		.problems
		.extend(pair_wide(SyncProblemCause::AccountFull).problems);
	pass.finish(
		&listed,
		PassEnd {
			ran: None,
			..scoped()
		},
	);
	assert_eq!(keys(&problems), ["pair:account_full", "at:d"]);
	let shown = at(&problems, "d");
	assert_eq!(shown.problem.subject, SyncProblemSubject::File);
	assert_eq!(shown.problem.side, Some(SyncSide::Local));
	assert_eq!(shown.attempts, 1);

	// The next time it is known what it is. A pass that panics then leaves it as it stands.
	let next = known.begin_pass(PAIR);
	fail(&next, "d", SyncProblemCause::FileInUse);
	fail(&next, "g", SyncProblemCause::FileInUse);
	next.fail(&Error::custom(ErrorKind::Internal, "panicked"));
	let shown = at(&problems, "d");
	assert_eq!(shown.problem.cause, SyncProblemCause::FileInUse);
	assert_eq!(shown.problem.retry, SyncProblemRetry::Useful);
	assert_eq!(shown.problem.subject, SyncProblemSubject::File);
	assert_eq!(shown.attempts, 2);
	assert_eq!(
		keys(&problems),
		["pair:account_full", "pair:unknown", "at:d", "at:g"]
	);
}

/// The removal of an item and what takes its place are two actions at one path.
#[test]
fn what_a_pass_fails_at_twice_and_does_not_list_is_no_problem() {
	let (known, problems) = known();
	let pass = known.begin_pass(PAIR);
	fail(&pass, "a", SyncProblemCause::Unknown);
	fail(&pass, "a", SyncProblemCause::Unknown);
	assert_eq!(keys(&problems), ["at:a"]);
	pass.finish(&Listed::default(), scoped());
	assert_eq!(keys(&problems), [""; 0]);

	// Unless it was one before.
	known.begin_pass(PAIR).finish(&failing(&["a"]), scoped());
	let pass = known.begin_pass(PAIR);
	fail(&pass, "a", SyncProblemCause::Unknown);
	fail(&pass, "a", SyncProblemCause::Unknown);
	pass.finish(&Listed::default(), scoped());
	assert_eq!(keys(&problems), ["at:a"]);
}

#[test]
fn how_often_an_action_failed_and_when_it_is_tried_again_is_told() {
	let (known, problems) = known();
	let report = |failures| SyncReport {
		failed_paths: vec![failed_after("a", failures)],
		..SyncReport::default()
	};
	known
		.begin_pass(PAIR)
		.finish(&read(Vec::new()).list(&report(1)), scoped());
	assert_eq!(at(&problems, "a").attempts, 2);
	assert_eq!(at(&problems, "a").next_try_ms, None);

	let before = now_ms();
	known
		.begin_pass(PAIR)
		.finish(&read(Vec::new()).list(&report(2)), scoped());
	assert_eq!(at(&problems, "a").attempts, 3);
	let hour = 60 * 60 * 1000;
	assert!(at(&problems, "a").next_try_ms.unwrap() >= before + hour);

	let waiting = SyncReport {
		unsyncable: vec![blocked("a")],
		..SyncReport::default()
	};
	known
		.begin_pass(PAIR)
		.finish(&read(Vec::new()).list(&waiting), scoped());
	assert_eq!(at(&problems, "a").attempts, 3);
	assert_eq!(at(&problems, "a").next_try_ms, Some(1));
}

fn failed_after(rel_path: &str, failures: u32) -> FailedPath {
	let cause = SyncProblemCause::AccessDenied;
	FailedPath {
		problem: Some(ActionProblem::new(&upload(rel_path), cause).after(failures)),
		..failed(&upload(rel_path), cause)
	}
}

/// A pass that was running when the retry was asked for may have tried before that.
#[test]
fn a_retry_asked_for_while_a_pass_runs_waits_for_a_later_one() {
	let (known, problems) = known();
	known.begin_pass(PAIR).finish(&failing(&["a"]), scoped());
	assert!(!at(&problems, "a").retry_pending);

	let running = known.begin_pass(PAIR);
	problems.retry(Some("a"));
	assert!(at(&problems, "a").retry_pending);
	fail(&running, "a", SyncProblemCause::AccessDenied);
	running.finish(&failing(&["a"]), ran(Ran::default()));
	assert!(at(&problems, "a").retry_pending);

	// A later one has to get to it: not to another path, nor only to find that it is not tried.
	known
		.begin_pass(PAIR)
		.finish(&failing(&["b"]), ran(Ran::default()));
	let waiting = SyncReport {
		unsyncable: vec![blocked("a")],
		..SyncReport::default()
	};
	known
		.begin_pass(PAIR)
		.finish(&read(Vec::new()).list(&waiting), ran(Ran::default()));
	known
		.begin_pass(PAIR)
		.fail(&Error::custom(ErrorKind::Internal, "no"));
	assert!(at(&problems, "a").retry_pending);

	let later = known.begin_pass(PAIR);
	fail(&later, "a", SyncProblemCause::AccessDenied);
	assert!(!at(&problems, "a").retry_pending);
}

/// What could not be read is got to by a pass that reads everything, and no other.
#[test]
fn a_retry_of_what_could_not_be_read_waits_for_a_whole_read() {
	let (known, problems) = known();
	known.begin_pass(PAIR).finish(&unreadable(&["a"]), scoped());
	problems.retry(None);
	known.begin_pass(PAIR).finish(&unreadable(&["a"]), scoped());
	assert!(at(&problems, "a").retry_pending);
	known
		.begin_pass(PAIR)
		.finish(&unreadable(&["a"]), ran(Ran::default()));
	assert!(!at(&problems, "a").retry_pending);
}

#[test]
fn a_directorys_rename_takes_the_problems_in_it_along() {
	let moved = |remote: bool| {
		let (from_path, to_path) = ("docs".to_owned(), "notes".to_owned());
		if remote {
			SyncAction::MoveRemote {
				from_path,
				to_path,
				remote_uuid: Uuid::nil(),
				kind: NodeKind::Dir,
			}
		} else {
			SyncAction::MoveLocal {
				from_path,
				to_path,
				kind: NodeKind::Dir,
			}
		}
	};
	// The scan of a pass that renames the local directory comes before the rename.
	for (action, scanned) in [(moved(true), "notes/a"), (moved(false), "docs/a")] {
		let (known, problems) = known();
		known
			.begin_pass(PAIR)
			.finish(&unreadable(&["docs/a", "docs-a"]), scoped());
		known
			.begin_pass(PAIR)
			.finish(&failing(&["docs/b"]), scoped());
		backdate(&problems);

		let pass = known.begin_pass(PAIR);
		pass.follow(&[action]);
		pass.add(&unreadable(&[scanned]), true, true);
		pass.finish(&unreadable(&[scanned]), ran(Ran::default()));

		let page = all(&problems);
		assert_eq!(keys(&problems), ["at:docs-a", "at:notes/a", "at:notes/b"]);
		assert!(
			page.problems.iter().all(
				|known| known.key == format!("at:{}", known.problem.rel_path)
					&& known.first_seen_ms == LONG_AGO_MS
			),
			"{page:?}"
		);
	}
}

#[test]
fn past_ten_thousand_the_ones_that_matter_most_are_kept() {
	let (known, problems) = known();
	let paths: Vec<String> = (0..12_000).map(|n| format!("f{n:05}")).collect();
	let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
	known.begin_pass(PAIR).finish(&failing(&paths), scoped());
	let page = problems.page(None, 9_999, 10);
	assert_eq!(page.total, 10_000);
	assert_eq!(page.problems.len(), 1);
	assert!(page.more);
	assert_eq!(page.problems[0].key, "at:f09999");
	backdate(&problems);

	// The same again changes nothing.
	known.begin_pass(PAIR).finish(&failing(&paths), scoped());
	let page = all(&problems);
	assert!(
		page.problems
			.iter()
			.all(|known| known.first_seen_ms == LONG_AGO_MS)
	);

	// What comes first in the list takes the place of what comes last.
	let pass = known.begin_pass(PAIR);
	fail(&pass, "full", SyncProblemCause::AccountFull);
	fail(&pass, "zzz", SyncProblemCause::FileInUse);
	let mut listed = unreadable(&["z1", "z2"]);
	listed
		.problems
		.extend(pair_wide(SyncProblemCause::AccountFull).problems);
	listed.total = listed.problems.len();
	pass.finish(&listed, scoped());
	let page = all(&problems);
	assert_eq!(page.total, 10_000);
	assert_eq!(page.problems.len(), 10_000);
	let first: Vec<&str> = page.problems[..4]
		.iter()
		.map(|known| known.key.as_str())
		.collect();
	assert_eq!(first, ["pair:account_full", "at:z1", "at:z2", "at:f00000"]);
	assert_eq!(page.problems[9_999].key, "at:f09996");

	// Once there is room for all, there are no more.
	let pass = known.begin_pass(PAIR);
	pass.finish(&failing(&["f00000"]), ending_all(&pass));
	let page = all(&problems);
	assert_eq!((page.total, page.more), (1, false));
}

#[test]
fn the_pages_add_up_and_a_change_between_two_shows() {
	let (known, problems) = known();
	known
		.begin_pass(PAIR)
		.finish(&failing(&["c", "a", "e"]), scoped());
	known.begin_pass(PAIR).finish(&unreadable(&["d"]), scoped());
	let twin = SyncReport {
		unsyncable: vec![unsyncable("b", UnsyncableReason::LocalNameCollision)],
		..SyncReport::default()
	};
	known
		.begin_pass(PAIR)
		.finish(&read(Vec::new()).list(&twin), scoped());

	let first = problems.page(None, 0, 2);
	let second = problems.page(None, 2, 2);
	let third = problems.page(None, 4, 2);
	let paged: Vec<&str> = [&first, &second, &third]
		.into_iter()
		.flat_map(|page| &page.problems)
		.map(|known| known.problem.rel_path.as_str())
		.collect();
	assert_eq!(paged, ["d", "a", "b", "c", "e"]);
	assert_eq!((first.total, third.total), (5, 5));
	assert_eq!(first.revision, third.revision);
	let groups = [
		SyncProblemGroup {
			cause: SyncProblemCause::AccessDenied,
			count: 4,
		},
		SyncProblemGroup {
			cause: SyncProblemCause::NameCollision,
			count: 1,
		},
	];
	assert_eq!(first.groups, groups);

	let collisions = problems.page(Some(SyncProblemCause::NameCollision), 0, 9);
	assert_eq!((collisions.total, collisions.problems.len()), (1, 1));
	assert_eq!(collisions.groups, groups);
	let none = problems.page(Some(SyncProblemCause::FileInUse), 0, 9);
	assert_eq!((none.total, none.problems.len()), (0, 0));

	// What a pass only says again is no change.
	let revision = || all(&problems).revision;
	let before = revision();
	known
		.begin_pass(PAIR)
		.finish(&read(Vec::new()).list(&twin), ran(Ran::default()));
	assert_eq!(revision(), before);
	assert_eq!(all(&problems).checked_at_ms, Some(7));

	let changes: [(&str, &dyn Fn()); 6] = [
		("a retry", &|| problems.retry(Some("a"))),
		("a failure", &|| {
			fail(&known.begin_pass(PAIR), "f", SyncProblemCause::FileInUse)
		}),
		("another detail", &|| {
			let pass = known.begin_pass(PAIR);
			fail(&pass, "c", SyncProblemCause::AccessDenied);
			pass.finish(&failing(&["c"]), scoped());
		}),
		("a rename", &|| {
			known.begin_pass(PAIR).follow(&[SyncAction::MoveLocal {
				from_path: "e".to_owned(),
				to_path: "g".to_owned(),
				kind: NodeKind::Dir,
			}]);
		}),
		("an end", &|| {
			let pass = known.begin_pass(PAIR);
			pass.finish(&Listed::default(), ending_all(&pass));
		}),
		("a failed pass", &|| {
			known
				.begin_pass(PAIR)
				.fail(&Error::custom(ErrorKind::Internal, "no"));
		}),
	];
	for (what, change) in changes {
		let before = revision();
		change();
		assert!(revision() > before, "{what}");
	}
}

/// What holds a pair's deletions is the mode's to say, whatever a pass that began before it was
/// changed has to say.
#[test]
fn only_a_mode_that_propagates_deletions_has_any_on_hold() {
	let (known, problems) = known();
	let holding = PassEnd {
		scan_incomplete: Some(true),
		..scoped()
	};
	let pass = known.begin_pass(PAIR);
	pass.add(&unreadable(&["a"]), true, true);
	assert!(all(&problems).deletions_on_hold);
	assert!(at(&problems, "a").problem.holds_deletions);

	problems.set_mode(SyncMode::LocalBackup);
	assert!(!all(&problems).deletions_on_hold);
	assert!(!at(&problems, "a").problem.holds_deletions);
	pass.finish(&unreadable(&["a"]), holding);
	assert!(!all(&problems).deletions_on_hold);
	assert!(!at(&problems, "a").problem.holds_deletions);

	problems.set_mode(SyncMode::LocalToRemote);
	assert!(all(&problems).deletions_on_hold);
	assert!(at(&problems, "a").problem.holds_deletions);
}

#[test]
fn a_pass_of_a_removed_pair_says_nothing_to_anybody() {
	let (known, _problems) = known();
	let running = known.begin_pass(PAIR);
	fail(&running, "a", SyncProblemCause::FileInUse);

	known.remove_pair(PAIR);
	assert!(known.of(PAIR).is_none());
	let unheard = known.begin_pass(PAIR);
	unheard.fail(&Error::custom(ErrorKind::InvalidState, "unknown pair"));
	running.finish(&failing(&["a", "b"]), ran(Ran::default()));
	running.fail(&Error::custom(ErrorKind::Internal, "no"));
	assert!(known.of(PAIR).is_none());
}

#[test]
fn adding_a_pair_that_is_there_keeps_what_is_known_of_it() {
	let (known, _problems) = known();
	known.begin_pass(PAIR).finish(&failing(&["a"]), scoped());
	known.add_pair(PAIR, SyncMode::TwoWay);
	assert_eq!(keys(&known.of(PAIR).unwrap()), ["at:a"]);
}

/// Two passes of a pair can overlap, and the one that began last knows best.
#[test]
fn a_pass_that_began_earlier_takes_nothing_off_that_a_later_one_met() {
	let (known, problems) = known();
	known.begin_pass(PAIR).finish(&unreadable(&["a"]), scoped());
	let earlier = known.begin_pass(PAIR);
	let end = ending_all(&earlier);
	known.begin_pass(PAIR).finish(&unreadable(&["a"]), scoped());
	earlier.finish(&Listed::default(), end);
	assert_eq!(keys(&problems), ["at:a"]);
}

/// A name outlives the engine that gave it.
#[test]
fn what_a_problem_is_called_does_not_change() {
	let (known, problems) = known();
	let report = SyncReport {
		unsyncable: vec![
			unsyncable("d", UnsyncableReason::RemoteUndecodable),
			unsyncable("d", UnsyncableReason::RemoteBrokenParent),
		],
		failed_paths: vec![failed(&download("d"), SyncProblemCause::ServerError)],
		..SyncReport::default()
	};
	let read = ReadProblems {
		root_unavailable: true,
		..read(Vec::new())
	};
	known.begin_pass(PAIR).finish(&read.list(&report), scoped());
	assert_eq!(
		keys(&problems),
		[
			"pair:sync_folder_unavailable",
			"at:d",
			"misplaced:d",
			"undecodable:d"
		]
	);
	assert_eq!(Key::UserIgnore.name(), "ignore-patterns");
	assert!(problems.get("at:e").is_none());
}

/// A store that holds a pair, and the list of that pair's problems.
fn stored() -> (BaselineStore, PairId, KnownProblems, Arc<PairProblems>) {
	let store = BaselineStore::open_in_memory().unwrap();
	let (pair, _) = store
		.create_pair("/root", Uuid::from_u128(1), SyncMode::TwoWay)
		.unwrap();
	let known = KnownProblems::default();
	known.add_pair(pair, SyncMode::TwoWay);
	let problems = known.of(pair).unwrap();
	(store, pair, known, problems)
}

/// Save all there is to save, and answer how many goes that took.
fn save(problems: &PairProblems, pair: PairId, store: &BaselineStore) -> usize {
	let mut goes = 1;
	while problems.save(pair, store).unwrap() {
		goes += 1;
	}
	assert!(!problems.unsaved());
	goes
}

/// The list of an engine that opens `store` next.
fn restarted(pair: PairId, store: &BaselineStore) -> (KnownProblems, Arc<PairProblems>) {
	let known = KnownProblems::default();
	known.add_pair(pair, SyncMode::TwoWay);
	let problems = known.of(pair).unwrap();
	problems.restore(store.problems(pair).unwrap());
	(known, problems)
}

fn rows(store: &BaselineStore) -> usize {
	store
		.writer()
		.query_row("SELECT COUNT(*) FROM known_problems", [], |row| row.get(0))
		.unwrap()
}

/// Have every write to what `store` keeps of the problems refused, until [`accept`].
fn refuse(store: &BaselineStore) {
	store
		.writer()
		.execute_batch(
			"CREATE TRIGGER refuse_put BEFORE INSERT ON known_problems
			 BEGIN SELECT RAISE(ABORT, 'refused'); END;
			 CREATE TRIGGER refuse_remove BEFORE DELETE ON known_problems
			 BEGIN SELECT RAISE(ABORT, 'refused'); END;",
		)
		.unwrap();
}

fn accept(store: &BaselineStore) {
	store
		.writer()
		.execute_batch("DROP TRIGGER refuse_put; DROP TRIGGER refuse_remove;")
		.unwrap();
}

#[test]
fn a_restart_keeps_what_is_wrong_with_an_item_and_nothing_of_the_pair() {
	let (store, pair, known, problems) = stored();
	let at_ms = 1_800_000_000_000_i64;
	for (path, failures) in [("upload", 1), ("blocked", 3)] {
		for _ in 0..failures {
			store
				.record_failure(pair, path, "no", SyncProblemCause::AccessDenied, at_ms)
				.unwrap();
		}
	}
	let mismatched = MismatchedVersion {
		remote_uuid: Uuid::from_u128(2),
		declared_hash: [1; 32].into(),
	};
	for _ in 0..3 {
		store
			.record_mismatch(pair, "mismatched", mismatched, "does not match", at_ms)
			.unwrap();
	}
	let hour = 60 * 60 * 1000;
	let retries_at_ms = u64::try_from(at_ms).unwrap() + hour;
	let report = SyncReport {
		pair_wide: vec![PairWide {
			cause: SyncProblemCause::AccountFull,
			detail: PairDetail::Halt(HaltReason::RemoteStorageFull),
		}],
		failed_paths: vec![failed(&upload("upload"), SyncProblemCause::AccessDenied)],
		unsyncable: vec![
			unsyncable("d", UnsyncableReason::RemoteUndecodable),
			unsyncable("d", UnsyncableReason::RemoteBrokenParent),
			unsyncable("a?b", UnsyncableReason::LocalNameCollision),
			unsyncable(
				"blocked",
				UnsyncableReason::RepeatedFailure {
					attempts: 3,
					last_error: "no".to_owned(),
					cause: SyncProblemCause::OutsideLink,
					retries_at_ms,
				},
			),
			unsyncable(
				"mismatched",
				UnsyncableReason::RemoteContentHashMismatch {
					last_error: "does not match".to_owned(),
				},
			),
		],
		..SyncReport::default()
	};
	let rules = |level, line| IgnoreParseError {
		level,
		line,
		reason: "bad".to_owned(),
	};
	let in_d = IgnoreLevel::File {
		dir: "d".to_owned(),
	};
	let read = ReadProblems {
		rules: shared(vec![
			RuleError::User(rules(IgnoreLevel::User, Some(1))),
			RuleError::Remote(rules(in_d, Some(7))),
		]),
		root_unavailable: true,
		..read(vec![unread("unread", NodeKind::Dir)])
	};
	known
		.begin_pass(pair)
		.finish(&read.list(&report), ran(Ran::default()));
	// Once more at one that failed, which is two things wrong with it.
	known
		.begin_pass(pair)
		.finish(&unreadable(&["upload"]), scoped());
	backdate(&problems);
	save(&problems, pair, &store);

	let (known_after, after) = restarted(pair, &store);
	let weighed = |known: &KnownProblems| -> Vec<_> {
		known
			.begin_pass(pair)
			.remembered()
			.unwrap()
			.into_iter()
			.filter(|problem| !matches!(problem.kind, Kind::Root | Kind::UserIgnore))
			.map(|problem| {
				let Remembered {
					name,
					kind,
					rel_path,
					subject,
					cause,
					effect,
				} = problem;
				(name, kind, rel_path, subject, cause, effect)
			})
			.collect()
	};
	assert_eq!(weighed(&known_after), weighed(&known));
	let before = all(&problems);
	let of_items: Vec<SyncKnownProblem> = before
		.problems
		.into_iter()
		.filter(|known| {
			!matches!(
				known.problem.subject,
				SyncProblemSubject::Pair | SyncProblemSubject::UserIgnore
			)
		})
		// Failed a third time, as far as anybody counted, when it was first met.
		.map(|known| match known.key.as_str() {
			"at:mismatched" => SyncKnownProblem {
				attempts: 3,
				..known
			},
			_ => known,
		})
		.collect();
	let page = all(&after);
	assert_eq!(page.problems, of_items);
	assert_eq!(
		keys(&after),
		[
			"at:unread",
			"at:upload",
			"at:a?b",
			"at:blocked",
			"misplaced:d",
			"undecodable:d",
			"at:d/.filenignore",
			"at:mismatched",
		]
	);
	assert_eq!(page.checked_at_ms, None);
	assert_eq!(at(&after, "d/.filenignore").problem.line, Some(7));
	let blocked = at(&after, "blocked");
	assert_eq!(blocked.problem.cause, SyncProblemCause::OutsideLink);
	assert_eq!(blocked.problem.retry, SyncProblemRetry::Useful);
	assert_eq!(
		(blocked.attempts, blocked.next_try_ms),
		(3, Some(retries_at_ms))
	);
	assert_eq!(at(&after, "mismatched").next_try_ms, None);
	let unread = at(&after, "unread");
	assert_eq!(unread.first_seen_ms, LONG_AGO_MS);
	assert!(unread.problem.holds_deletions);

	// What it read back it need not write.
	refuse(&store);
	save(&after, pair, &store);

	// And is of the mode the pair has now.
	after.set_mode(SyncMode::LocalBackup);
	assert!(!at(&after, "unread").problem.holds_deletions);
}

#[test]
fn only_what_changed_is_saved() {
	let (store, pair, known, problems) = stored();
	assert!(!problems.unsaved());
	known
		.begin_pass(pair)
		.finish(&Listed::default(), ran(Ran::default()));
	assert!(!problems.unsaved());

	known
		.begin_pass(pair)
		.finish(&unreadable(&["a", "b"]), scoped());
	assert!(problems.unsaved());
	assert_eq!(save(&problems, pair, &store), 1);
	assert_eq!(rows(&store), 2);

	refuse(&store);
	known
		.begin_pass(pair)
		.finish(&unreadable(&["a", "b"]), scoped());
	assert!(!problems.unsaved());
	// Listed, but not kept.
	known
		.begin_pass(pair)
		.finish(&pair_wide(SyncProblemCause::AccountFull), scoped());
	assert!(problems.unsaved());
	save(&problems, pair, &store);

	accept(&store);
	store
		.writer()
		.execute_batch(
			"CREATE TRIGGER refuse_a BEFORE INSERT ON known_problems WHEN NEW.name = 'at:a'
			 BEGIN SELECT RAISE(ABORT, 'refused'); END;",
		)
		.unwrap();
	known.begin_pass(pair).finish(&failing(&["b"]), scoped());
	save(&problems, pair, &store);
	assert_eq!(rows(&store), 3);
}

#[test]
fn a_list_that_could_not_be_saved_is_right_and_saved_later() {
	let (store, pair, known, problems) = stored();
	known
		.begin_pass(pair)
		.finish(&unreadable(&["a", "b"]), scoped());
	save(&problems, pair, &store);

	refuse(&store);
	let pass = known.begin_pass(pair);
	pass.finish(&unreadable(&["b", "c"]), ending_all(&pass));
	let listed = all(&problems);
	for _ in 0..2 {
		problems.save(pair, &store).unwrap_err();
		assert!(problems.unsaved());
		assert_eq!(all(&problems), listed);
	}
	assert_eq!(keys(&problems), ["at:b", "at:c"]);
	assert_eq!(keys(&restarted(pair, &store).1), ["at:a", "at:b"]);

	// It changes once more before it can be.
	known.begin_pass(pair).finish(&unreadable(&["d"]), scoped());
	accept(&store);
	save(&problems, pair, &store);
	let (_, after) = restarted(pair, &store);
	assert_eq!(all(&after).problems, all(&problems).problems);
	assert_eq!(keys(&after), ["at:b", "at:c", "at:d"]);
}

#[test]
fn a_long_list_is_saved_a_batch_at_a_time() {
	let (store, pair, known, problems) = stored();
	let paths: Vec<String> = (0..1001).map(|n| format!("{n:04}")).collect();
	let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
	known.begin_pass(pair).finish(&unreadable(&paths), scoped());
	// The third go is cut short.
	assert!(problems.save(pair, &store).unwrap());
	assert!(problems.save(pair, &store).unwrap());
	assert_eq!(rows(&store), 1000);
	refuse(&store);
	problems.save(pair, &store).unwrap_err();
	accept(&store);
	assert_eq!(save(&problems, pair, &store), 1);
	assert_eq!(rows(&store), 1001);

	let pass = known.begin_pass(pair);
	pass.finish(&Listed::default(), ending_all(&pass));
	assert_eq!(save(&problems, pair, &store), 3);
	assert_eq!(rows(&store), 0);
}

#[test]
fn no_more_than_the_list_holds_is_read_back_into_it() {
	let (store, pair, known, problems) = stored();
	known.begin_pass(pair).finish(&failing(&["z"]), scoped());
	known
		.begin_pass(pair)
		.finish(&unreadable(&["zz"]), scoped());
	save(&problems, pair, &store);
	// Like "z", and before it.
	store
		.writer()
		.execute_batch(
			"WITH RECURSIVE n (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM n LIMIT 50000)
			 INSERT INTO known_problems
			 SELECT pair_id, 'at:' || n, kind, n, first_seen_at, cause, subject, side, line, retry,
			 ignorable, effect, detail FROM n, known_problems WHERE name = 'at:z';",
		)
		.unwrap();
	assert_eq!(rows(&store), 50_002);
	assert_eq!(store.problems(pair).unwrap().len(), MAX_STORED);
	// What it left out of those goes, a part on each start.
	for left in [20_002, 10_000] {
		let (_, after) = restarted(pair, &store);
		let page = all(&after);
		assert_eq!((page.total, page.more), (10_000, true));
		save(&after, pair, &store);
		assert_eq!(rows(&store), left);
	}
}

#[test]
fn a_list_that_is_full_may_still_have_left_some_out_after_a_restart() {
	let (store, pair, known, problems) = stored();
	let paths: Vec<String> = (0..10_001).map(|n| format!("{n:05}")).collect();
	let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
	known.begin_pass(pair).finish(&unreadable(&paths), scoped());
	save(&problems, pair, &store);
	let page = restarted(pair, &store).1.page(None, 0, 0);
	assert_eq!((page.total, page.more), (10_000, true));

	let pass = known.begin_pass(pair);
	pass.finish(&unreadable(&paths[..9_999]), ending_all(&pass));
	save(&problems, pair, &store);
	let page = restarted(pair, &store).1.page(None, 0, 0);
	assert_eq!((page.total, page.more), (9_999, false));
}

/// What a newer build calls something this one does not know is not lost on the way back.
#[test]
fn what_this_build_does_not_know_is_read_as_far_as_it_can_be_and_kept() {
	let (store, pair, known, problems) = stored();
	known.begin_pass(pair).finish(&failing(&["a"]), scoped());
	save(&problems, pair, &store);
	store
		.writer()
		.execute_batch(
			"UPDATE known_problems SET cause = 'newer', subject = 'newer', side = 'newer',
			 retry = 'newer', effect = 'newer';
			 INSERT INTO known_problems SELECT pair_id, 'newer:b', kind, rel_path, first_seen_at, cause,
			 subject, side, line, retry, ignorable, effect, detail FROM known_problems;
			 INSERT INTO known_problems SELECT pair_id, 'at:c', 'newer', rel_path, first_seen_at, cause,
			 subject, side, line, retry, ignorable, effect, detail FROM known_problems
			 WHERE name = 'at:a';",
		)
		.unwrap();

	let (known, after) = restarted(pair, &store);
	assert_eq!(keys(&after), ["at:a"]);
	let SyncKnownProblem { problem, .. } = at(&after, "a");
	assert_eq!(problem.cause, SyncProblemCause::Unknown);
	assert_eq!(problem.subject, SyncProblemSubject::Item);
	assert_eq!(problem.side, None);
	assert_eq!(problem.retry, SyncProblemRetry::Useful);
	assert_eq!(
		problem.detail,
		at(&problems, "a").problem.detail,
		"what there is to copy says it all"
	);
	known.begin_pass(pair).finish(&unreadable(&["d"]), scoped());
	save(&after, pair, &store);
	let newer: usize = store
		.writer()
		.query_row(
			"SELECT COUNT(*) FROM known_problems WHERE cause = 'newer'",
			[],
			|row| row.get(0),
		)
		.unwrap();
	assert_eq!((rows(&store), newer), (4, 3));
}

#[test]
fn a_very_long_detail_is_kept_in_part() {
	let (store, pair, known, problems) = stored();
	let mut failed = failed(&upload("a"), SyncProblemCause::AccessDenied);
	// After its 33 bytes of kind, the cap falls inside a character.
	failed.error = Arc::new(Error::custom(ErrorKind::Internal, "\u{e9}".repeat(5000)));
	let report = SyncReport {
		failed_paths: vec![failed],
		..SyncReport::default()
	};
	known
		.begin_pass(pair)
		.finish(&read(Vec::new()).list(&report), scoped());
	save(&problems, pair, &store);
	assert_eq!(at(&problems, "a").problem.detail.len(), 10_033);
	let (_, after) = restarted(pair, &store);
	assert_eq!(
		at(&after, "a").problem.detail,
		format!("Error of kind Internal: context: {}", "\u{e9}".repeat(2031))
	);
}

#[test]
fn what_is_kept_goes_with_its_pair() {
	let (store, pair, known, problems) = stored();
	let (other, _) = store
		.create_pair("/other", Uuid::from_u128(2), SyncMode::TwoWay)
		.unwrap();
	known.add_pair(other, SyncMode::TwoWay);
	for pair in [pair, other] {
		known.begin_pass(pair).finish(&unreadable(&["a"]), scoped());
		save(&known.of(pair).unwrap(), pair, &store);
	}
	assert_eq!(rows(&store), 2);

	let running = known.begin_pass(pair);
	store.delete_pair(pair).unwrap();
	known.remove_pair(pair);
	assert_eq!(rows(&store), 1);

	// A pass that was still running keeps nothing of it.
	running.finish(&unreadable(&["a", "b"]), scoped());
	problems.save(pair, &store).unwrap_err();
	assert_eq!(keys(&restarted(pair, &store).1), [""; 0]);
	assert_eq!(keys(&restarted(other, &store).1), ["at:a"]);
}
