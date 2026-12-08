#[cfg(unix)]
use std::os::unix::fs::{PermissionsExt, symlink};
use std::{
	collections::{BTreeMap, BTreeSet},
	fs,
	sync::atomic::{AtomicBool, Ordering},
};

use uuid::Uuid;

use super::*;
use crate::sync_engine::{
	SyncMode,
	ignore::{FILENIGNORE, parse_user_ignore},
	plan::RemoteView,
	rows::Baseline,
	scan::{LocalNode, LocalScan, PairRoot, scan_local},
	side::Side,
};

#[cfg(unix)]
use crate::sync_engine::{
	scan::protected_test_support::{DeniedLink, every_link},
	side::Nodes,
};

/// A fresh directory holding `root`, so a test can put what lies outside the root beside it.
fn temp_base() -> (PathBuf, PathBuf) {
	let base = std::env::temp_dir().join(format!("filen_survey_test_{}", Uuid::new_v4()));
	let root = base.join("root");
	fs::create_dir_all(&root).unwrap();
	(base, root)
}

fn scan_root(root: &Path) -> ScanRoot<'_> {
	ScanRoot {
		path: root,
		pair_root: PairRoot::Directory,
	}
}

fn rules(user: &str) -> IgnoreRules {
	IgnoreRules::new(Some(parse_user_ignore(user).unwrap()))
}

fn survey_with(root: &Path, user: &str, progress: &WalkProgress) -> LocalSurvey {
	survey_local(
		scan_root(root),
		rules(user),
		&RuleFiles::Read,
		&AtomicBool::new(false),
		progress,
	)
}

fn survey(root: &Path, user: &str) -> LocalSurvey {
	survey_with(root, user, &WalkProgress::default())
}

/// What a pass's scan sees of the same tree, with the same rules.
fn scan(root: &Path, user: &str) -> LocalScan {
	scan_local(
		scan_root(root),
		&Baseline::default(),
		rules(user),
		RuleFiles::Read,
	)
	.0
}

/// The scan's nodes as `(dirs, files, bytes)`.
#[cfg(unix)]
fn node_counts(scan: &LocalScan) -> (u64, u64, u64) {
	scan.nodes
		.whole()
		.iter()
		.fold((0, 0, 0), |(dirs, files, bytes), (_, node)| {
			match node.kind {
				NodeKind::Dir => (dirs + 1, files, bytes),
				NodeKind::File => (dirs, files + 1, bytes + node.size),
			}
		})
}

#[cfg(unix)]
fn loop_count(scan: &LocalScan) -> u64 {
	widen(
		scan.errors
			.iter()
			.filter(|error| matches!(error, ScanError::Loop { .. }))
			.count(),
	)
}

#[cfg(unix)]
fn io_count(scan: &LocalScan) -> u64 {
	widen(
		scan.errors
			.iter()
			.filter(|error| matches!(error, ScanError::Io { .. }))
			.count(),
	)
}

/// A tree with one of everything the survey counts, but collisions (which need a case-sensitive
/// file system; see `case_twins`).
#[cfg(unix)]
fn every_kind_of_entry(base: &Path, root: &Path) {
	fs::create_dir_all(root.join("docs")).unwrap();
	fs::write(root.join("docs").join("a.txt"), b"aaa").unwrap();
	fs::write(root.join("docs").join("b.txt"), b"bbbbb").unwrap();
	fs::create_dir(root.join("empty")).unwrap();
	// Hidden by the built-in rules, by the user's and by a rule file.
	fs::write(root.join(".DS_Store"), b"ds").unwrap();
	fs::write(root.join("skip.log"), b"log").unwrap();
	fs::create_dir(root.join("hidden")).unwrap();
	fs::write(root.join("hidden").join("h.txt"), b"h").unwrap();
	fs::write(root.join(FILENIGNORE), b"hidden/\n").unwrap();
	// A name the remote rejects.
	fs::write(root.join(" bad"), b"x").unwrap();
	// A link to a file outside, synced as that file.
	fs::write(base.join("outside.txt"), b"oooo").unwrap();
	symlink(base.join("outside.txt"), root.join("file_link")).unwrap();
	// A link to a directory inside, walked under its own path.
	symlink(root.join("docs"), root.join("inside_link")).unwrap();
	// Two links to one directory outside: walked under the first, the other an alias.
	fs::create_dir(base.join("ext")).unwrap();
	fs::write(base.join("ext").join("e.txt"), b"ee").unwrap();
	symlink(base.join("ext"), root.join("ext1")).unwrap();
	symlink(base.join("ext"), root.join("ext2")).unwrap();
	// A link to an ancestor of the root, and one that leads nowhere.
	symlink(base, root.join("up")).unwrap();
	symlink(base.join("nowhere"), root.join("dangling")).unwrap();
}

#[cfg(unix)]
#[test]
fn the_survey_counts_what_a_scan_of_the_same_tree_sees() {
	let (base, root) = temp_base();
	every_kind_of_entry(&base, &root);

	let survey = survey(&root, "*.log");
	let scan = scan(&root, "*.log");

	let (dirs, files, bytes) = node_counts(&scan);
	let counts = &survey.counts;
	assert_eq!(
		(counts.dirs, counts.files, counts.bytes),
		(dirs, files, bytes)
	);
	assert_eq!(
		counts.aliased_inside + counts.aliased_outside,
		widen(scan.aliased_dirs.len())
	);
	assert_eq!(counts.outside_dirs, widen(scan.outside_dirs.len()));
	assert_eq!(counts.loops, loop_count(&scan));
	assert_eq!(counts.unreadable, io_count(&scan));
	assert_eq!(counts.ignored, widen(scan.ignored.len()));
	assert_eq!(
		counts.ignored_by_defaults,
		widen(scan.ignored_default_untracked)
	);
	assert_eq!(counts.invalid_names, widen(scan.invalid_names.len()));
	assert_eq!(counts.collisions, widen(scan.collisions.len()));
	assert_eq!(survey.complete, scan.complete);

	// And what that is, entry by entry.
	assert_eq!(
		survey.counts,
		SurveyCounts {
			// docs, empty, ext1.
			dirs: 3,
			// docs/a.txt, docs/b.txt, " bad", file_link, ext1/e.txt and the rule file.
			files: 6,
			bytes: 3 + 5 + 1 + 4 + 2 + 8,
			symlinks_to_files: 1,
			// ext1, ext2, inside_link and up.
			symlinks_to_dirs: 4,
			outside_dirs: 1,
			aliased_inside: 1,
			aliased_outside: 1,
			loops: 1,
			unreadable: 1,
			ignored: 2,
			ignored_by_defaults: 1,
			collisions: 0,
			invalid_names: 1,
			other_device_dirs: 0,
			rule_errors: 0,
		}
	);
	assert!(survey.complete);
	assert_eq!(
		survey.loops,
		vec![SurveyLoop {
			rel_path: "up".to_owned(),
			ancestor: fs::canonicalize(&base).unwrap(),
		}]
	);
	assert_eq!(
		survey
			.unreadable
			.iter()
			.map(|entry| entry.rel_path.as_str())
			.collect::<Vec<_>>(),
		vec!["dangling"]
	);
	assert_eq!(
		survey.outside_dirs,
		vec![SurveyOutsideDir {
			rel_path: "ext1".to_owned(),
			target: fs::canonicalize(base.join("ext")).unwrap(),
			other_device: false,
		}]
	);
	assert_eq!(
		survey
			.invalid_names
			.iter()
			.map(|path| path.rel_path.as_str())
			.collect::<Vec<_>>(),
		vec![" bad"]
	);

	fs::remove_dir_all(&base).ok();
}

/// A file that cannot be read is counted with its size, where a scan fails to hash it: the survey
/// opens no file, and counts no hash.
#[cfg(unix)]
#[test]
fn the_survey_opens_no_file() {
	let (base, root) = temp_base();
	let locked = root.join("locked.bin");
	fs::write(&locked, b"secret").unwrap();
	fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
	assert!(
		fs::File::open(&locked).is_err(),
		"the file opens all the same, as it does for root: run this as a user permissions bind"
	);
	// More entries than a walk stats on its own thread, so the workers' reads are covered too.
	for at in 0..300 {
		fs::write(root.join(format!("f{at:03}")), b"1").unwrap();
	}

	let progress = WalkProgress::default();
	let survey = survey_with(&root, "", &progress);
	let scan = scan(&root, "");

	assert_eq!(survey.counts.files, 301);
	assert_eq!(survey.counts.bytes, 300 + 6);
	assert_eq!(survey.counts.unreadable, 0);
	assert!(survey.complete);
	assert_eq!(
		io_count(&scan),
		1,
		"a scan reads the file: {:?}",
		scan.errors
	);
	let progress = progress.snapshot();
	assert_eq!(progress.entries, 301);
	assert_eq!((progress.files_to_hash, progress.bytes_to_hash), (0, 0));

	fs::set_permissions(&locked, fs::Permissions::from_mode(0o600)).unwrap();
	fs::remove_dir_all(&base).ok();
}

#[test]
fn a_bad_rule_file_line_counts_as_a_rule_error_and_the_rest_applies() {
	let (base, root) = temp_base();
	fs::write(root.join(FILENIGNORE), b"[z-a]\n*.tmp\n").unwrap();
	fs::write(root.join("a.tmp"), b"t").unwrap();
	fs::write(root.join("keep.txt"), b"k").unwrap();

	let survey = survey(&root, "");

	assert_eq!(survey.counts.rule_errors, 1);
	assert_eq!(survey.counts.ignored, 1);
	assert_eq!(survey.counts.files, 2, "keep.txt and the rule file");

	fs::remove_dir_all(&base).ok();
}

/// Write two names folding together, and say whether the file system holds them apart: the macOS
/// and Windows defaults hold one file under both, which no walk there can meet a twin on.
fn case_twins(dir: &Path, upper: &str, lower: &str) -> bool {
	fs::write(dir.join(upper), b"x").unwrap();
	fs::write(dir.join(lower), b"y").unwrap();
	fs::read(dir.join(upper)).unwrap() != fs::read(dir.join(lower)).unwrap()
}

/// The paths of the survey's collisions, both sides of each.
fn collision_paths(survey: &LocalSurvey) -> BTreeSet<String> {
	survey
		.collisions
		.iter()
		.flat_map(|c| [c.taken.clone(), c.refused.clone()])
		.collect()
}

#[test]
fn case_twins_are_one_collision_naming_both_as_a_scan_names_them() {
	let (base, root) = temp_base();
	let twins = case_twins(&root, "A.txt", "a.txt");

	let survey = survey(&root, "");
	let scan = scan(&root, "");

	assert_eq!(collision_paths(&survey), scan.collisions);
	if twins {
		assert_eq!(survey.counts.collisions, 1);
		assert_eq!(
			scan.collisions,
			BTreeSet::from(["A.txt".to_owned(), "a.txt".to_owned()])
		);
		assert_eq!(survey.counts.files, 1, "the refused twin holds no node");
	} else {
		// One file under both names: nothing to collide, and the survey says so.
		assert_eq!(survey.counts.collisions, 0);
	}

	fs::remove_dir_all(&base).ok();
}

/// `a/x` meets `A/x` once `a` is refused for `A`'s name: the twin is found in the directory that
/// took the name.
#[test]
fn twins_under_twin_directories_collide_as_a_scan_has_them() {
	let (base, root) = temp_base();
	fs::create_dir(root.join("Dir")).unwrap();
	let twins = fs::create_dir(root.join("dir")).is_ok();
	fs::write(root.join("Dir").join("x.txt"), b"1").unwrap();
	fs::write(root.join("dir").join("x.txt"), b"2").unwrap();
	let held_apart = twins && fs::read(root.join("Dir").join("x.txt")).unwrap() == b"1";

	let survey = survey(&root, "");
	let scan = scan(&root, "");

	assert_eq!(collision_paths(&survey), scan.collisions);
	if held_apart {
		assert_eq!(survey.counts.collisions, 2, "the directory and its file");
		assert_eq!(
			scan.collisions,
			BTreeSet::from([
				"Dir".to_owned(),
				"Dir/x.txt".to_owned(),
				"dir".to_owned(),
				"dir/x.txt".to_owned(),
			])
		);
	} else {
		assert_eq!(survey.counts.collisions, 0);
	}

	fs::remove_dir_all(&base).ok();
}

#[cfg(unix)]
#[test]
fn nfc_and_nfd_twins_collide_as_a_scan_has_them() {
	let (base, root) = temp_base();
	let (nfc, nfd) = ("caf\u{e9}.txt", "cafe\u{301}.txt");
	fs::write(root.join(nfc), b"1").unwrap();
	fs::write(root.join(nfd), b"2").unwrap();
	let held_apart = fs::read_dir(&root).unwrap().count() == 2;

	let survey = survey(&root, "");
	let scan = scan(&root, "");

	assert_eq!(collision_paths(&survey), scan.collisions);
	let expected = u64::from(held_apart);
	assert_eq!(survey.counts.collisions, expected);
	if held_apart {
		assert_eq!(scan.collisions, BTreeSet::from([nfc.to_owned()]));
	}

	fs::remove_dir_all(&base).ok();
}

#[test]
fn a_stopped_survey_is_incomplete_and_counts_nothing_past_the_stop() {
	let (base, root) = temp_base();
	fs::create_dir(root.join("dir")).unwrap();
	fs::write(root.join("dir").join("a.txt"), b"a").unwrap();

	let survey = survey_local(
		scan_root(&root),
		IgnoreRules::default(),
		&RuleFiles::Read,
		&AtomicBool::new(true),
		&WalkProgress::default(),
	);

	assert!(!survey.complete);
	assert_eq!(survey.counts, SurveyCounts::default());

	fs::remove_dir_all(&base).ok();
}

/// A stop set while the walk runs ends it at the next entry, however much is left to walk.
#[test]
fn a_stop_while_the_survey_walks_ends_it_at_the_next_entry() {
	let (base, root) = temp_base();
	for dir in 0..4 {
		let dir = root.join(format!("d{dir}"));
		fs::create_dir(&dir).unwrap();
		for file in 0..10 {
			fs::write(dir.join(format!("f{file}")), b"1").unwrap();
		}
	}
	let stop = AtomicBool::new(false);
	let progress = WalkProgress::default();
	let mut admitted = 0u64;

	let (scan, _) = scan::scan_local_surveyed(
		scan_root(&root),
		IgnoreRules::default(),
		&RuleFiles::Read,
		SurveySink::new(&root),
		SurveyHooks {
			stop: &stop,
			progress: &progress,
			// What an abort does from another thread, here as the first entry is admitted.
			on_admitted: &mut |_, _| {
				admitted += 1;
				stop.store(true, Ordering::Relaxed);
			},
			link_marks: marked_protected,
		},
	);

	assert!(!scan.complete);
	assert_eq!(admitted, 1);
	assert_eq!(progress.snapshot().entries, 1);
	assert_eq!(scan.nodes.dirs + scan.nodes.files, 1);

	fs::remove_dir_all(&base).ok();
}

#[test]
fn a_directory_counts_as_another_device_only_where_its_parent_is_not() {
	let mut frames = DeviceFrames::new(Some(1));
	let unasked = || -> Option<u64> { panic!("the parent's device is known") };
	// On the root's device.
	assert!(!frames.crossed("a", 1, unasked));
	assert!(!frames.crossed("a/b", 1, unasked));
	// A mount: its top counts, what lies under it on the same device does not.
	assert!(frames.crossed("a/b/mnt", 2, unasked));
	assert!(!frames.crossed("a/b/mnt/x", 2, unasked));
	assert!(!frames.crossed("a/b/mnt/x/y", 2, unasked));
	// Back on the root's device beside it: the frames under `a/b/mnt` are left.
	assert!(!frames.crossed("a/c", 1, unasked));
	// A top-level directory on another device.
	assert!(frames.crossed("usb", 3, unasked));
	// A link taken last, whose parent's device is no longer kept: asked for.
	assert!(frames.crossed("a/b/link", 4, || Some(1)));
	assert!(!frames.crossed("a/c/link", 1, || Some(1)));
	// A parent that cannot be stat'd counts nothing.
	assert!(!frames.crossed("q/r/link", 5, || None));
}

#[test]
fn rules_for_a_new_pair_match_a_first_pass() {
	let view = RemoteView {
		nodes: Side::default(),
		collisions: BTreeSet::new(),
		held_paths: BTreeSet::new(),
		skipped: Vec::new(),
		ignored: BTreeMap::new(),
		ignored_default_untracked: 0,
	};
	for mode in [
		SyncMode::TwoWay,
		SyncMode::LocalToRemote,
		SyncMode::LocalBackup,
		SyncMode::RemoteToLocal,
		SyncMode::RemoteBackup,
	] {
		assert_eq!(
			RuleFiles::for_new_pair(mode),
			RuleFiles::for_pass(mode, &Baseline::default(), &view, None),
			"{mode:?}"
		);
	}
}

/// Three names folding together: both refused ones name the one that took the name, never each
/// other, as a scan names them.
#[test]
fn three_sibling_twins_name_the_one_that_took_the_name_as_a_scan_does() {
	let (base, root) = temp_base();
	let held_apart = case_twins(&root, "A.txt", "a.txt") && case_twins(&root, "A.txt", "a.TXT");

	let survey = survey(&root, "");
	let scan = scan(&root, "");

	assert_eq!(collision_paths(&survey), scan.collisions);
	if held_apart {
		assert_eq!(survey.counts.collisions, 2);
		assert_eq!(survey.counts.files, 1);
		let taken = survey
			.collisions
			.iter()
			.map(|c| c.taken.as_str())
			.collect::<BTreeSet<_>>();
		assert_eq!(
			taken.len(),
			1,
			"one entry took the name: {:?}",
			survey.collisions
		);
		assert!(
			survey.collisions.iter().all(|c| c.taken != c.refused),
			"{:?}",
			survey.collisions
		);
	} else {
		assert_eq!(survey.counts.collisions, 0);
	}

	fs::remove_dir_all(&base).ok();
}

/// A twin that took no name, here a link that leads nowhere and so is never put, is never named as
/// the one that took it.
#[cfg(unix)]
#[test]
fn a_twin_that_took_no_name_is_not_named_as_taking_it() {
	let (base, root) = temp_base();
	let held_apart = case_twins(&root, "foo", "FOO");
	if held_apart {
		symlink(base.join("nowhere"), root.join("Foo")).unwrap();
	}

	let survey = survey(&root, "");
	let scan = scan(&root, "");

	assert_eq!(collision_paths(&survey), scan.collisions);
	if held_apart {
		assert_eq!(survey.counts.collisions, 1);
		assert_eq!(survey.counts.unreadable, 1, "the link");
		assert_eq!(
			scan.collisions,
			BTreeSet::from(["FOO".to_owned(), "foo".to_owned()])
		);
	} else {
		assert_eq!(survey.counts.collisions, 0);
	}

	fs::remove_dir_all(&base).ok();
}

/// Every entry of a tree refused for its twin's name collides with its twin, at every level.
#[test]
fn a_whole_tree_under_a_twin_directory_collides_as_a_scan_has_it() {
	let (base, root) = temp_base();
	fs::create_dir_all(root.join("Dir").join("Sub")).unwrap();
	let held_apart = fs::create_dir(root.join("dir")).is_ok();
	if held_apart {
		fs::create_dir(root.join("dir").join("sub")).unwrap();
	}
	for at in 0..40 {
		fs::write(root.join("Dir").join(format!("F{at:02}")), b"1").unwrap();
		fs::write(root.join("Dir").join("Sub").join(format!("G{at:02}")), b"1").unwrap();
		if held_apart {
			fs::write(root.join("dir").join(format!("f{at:02}")), b"2").unwrap();
			fs::write(root.join("dir").join("sub").join(format!("g{at:02}")), b"2").unwrap();
		}
	}

	let survey = survey(&root, "");
	let scan = scan(&root, "");

	assert_eq!(collision_paths(&survey), scan.collisions);
	let expected = if held_apart { 2 + 2 * 40 } else { 0 };
	assert_eq!(survey.counts.collisions, expected);
	assert_eq!(survey.counts.files, 2 * 40);

	fs::remove_dir_all(&base).ok();
}

fn dir_node(rel_path: &str) -> Found {
	Found::Node(LocalNode {
		rel_path: rel_path.to_owned(),
		kind: NodeKind::Dir,
		size: 0,
		mtime_millis: 0,
		mtime_nanos: 0,
		content_hash: None,
	})
}

fn file_claim(rel_path: &str) -> Found {
	Found::Claim(rel_path.to_owned())
}

/// The taken twin directory is listed once for all the hits under the refused one: once listed, it
/// can go from disk and every later hit still names its twin as the listing spelled it.
#[test]
fn a_refused_directory_lists_its_taken_twin_once_for_all_its_hits() {
	let (base, root) = temp_base();
	fs::create_dir(root.join("Dir")).unwrap();
	for at in 0..3 {
		fs::write(root.join("Dir").join(format!("F{at}")), b"1").unwrap();
	}
	let mut sink = SurveySink::new(&root);
	sink.put(dir_node("Dir")).unwrap();
	for at in 0..3 {
		sink.put(file_claim(&format!("Dir/F{at}"))).unwrap();
	}
	let refused = sink.put(dir_node("dir")).unwrap();
	assert_eq!(
		refused,
		Some(Collision {
			taken: "Dir".to_owned(),
			refused: "dir".to_owned()
		})
	);
	let first = sink.put(file_claim("dir/f0")).unwrap();
	assert_eq!(first.map(|c| c.taken), Some("Dir/F0".to_owned()));

	fs::remove_dir_all(root.join("Dir")).unwrap();
	let later = (1..3)
		.map(|at| {
			sink.put(file_claim(&format!("dir/f{at}")))
				.unwrap()
				.map(|c| c.taken)
		})
		.collect::<Vec<_>>();

	assert_eq!(
		later,
		[Some("Dir/F1".to_owned()), Some("Dir/F2".to_owned())],
		"named from the listing, not the fallback spelling `Dir/f1`"
	);
	fs::remove_dir_all(&base).ok();
}

/// A frame goes once the walk puts something outside its directory; the root's never does.
#[test]
fn twin_listings_keep_the_frames_along_the_walks_path() {
	let mut listings = TwinListings::default();
	let dirs = |listings: &TwinListings| {
		listings
			.frames
			.iter()
			.map(|frame| frame.dir.clone())
			.collect::<Vec<_>>()
	};
	for dir in ["", "a", "a/b", "a/b/c"] {
		listings.frame(dir);
	}
	assert_eq!(dirs(&listings), ["", "a", "a/b", "a/b/c"]);

	listings.frame("a/bc");
	assert_eq!(dirs(&listings), ["", "a", "a/bc"]);
	listings.frame("z");
	assert_eq!(dirs(&listings), ["", "z"]);
}

/// A protected link is nothing the user has to look at: the survey is complete, and counts it
/// nowhere, as the pair's first pass leaves it out.
#[cfg(unix)]
#[test]
fn a_protected_link_is_not_unreadable() {
	let denied = DeniedLink::unlistable();
	let survey = |link_marks| {
		survey_local_marking(
			scan_root(&denied.root),
			IgnoreRules::default(),
			&RuleFiles::Read,
			&AtomicBool::new(false),
			&WalkProgress::default(),
			link_marks,
		)
	};

	let protected = survey(every_link);
	assert!(protected.complete);
	assert_eq!(protected.unreadable, Vec::new());
	assert_eq!(
		protected.counts,
		SurveyCounts {
			dirs: 1,
			files: 1,
			bytes: 4,
			..SurveyCounts::default()
		}
	);

	let unmarked = survey(marked_protected);
	assert!(!unmarked.complete);
	assert_eq!(unmarked.counts.unreadable, 1);
}
