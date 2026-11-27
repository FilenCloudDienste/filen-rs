use std::borrow::Cow;

use chrono::DateTime;
use filen_types::{crypto::Blake3Hash, fs::StableUuid};
use uuid::Uuid;

use crate::cache::{
	CacheState, open_sqlite, open_sqlite_in_memory,
	sql::columns::{PRAGMA_CACHE_SIZE, PRAGMA_MMAP_SIZE, PRAGMA_TEMP_STORE},
};

use super::super::config::{SearchConfig, SearchItemType};
use super::*;

/// A read connection holds no more in memory than the worker's does: the PRAGMAs that bound it
/// are per connection, so the opener has to apply them itself.
#[test]
fn a_read_connection_opens_with_the_cache_memory_bounds() {
	let path = temp_db_path();
	let _state = CacheState::new_on_path(&path, Uuid::new_v4());
	let conn = open_read_connection(&path).unwrap();

	let pragma = |name: &str| -> i64 {
		conn.query_row(&format!("PRAGMA {name}"), [], |row| row.get(name))
			.unwrap()
	};
	// A 4 MiB page cache (a negative `cache_size` is KiB), no memory map, and TEMP storage in a
	// file (1 = FILE).
	assert_eq!(pragma(PRAGMA_CACHE_SIZE), -4096, "page-cache budget");
	assert_eq!(pragma(PRAGMA_MMAP_SIZE), 0, "no memory map");
	assert_eq!(pragma(PRAGMA_TEMP_STORE), 1, "TEMP storage in a file");
}

#[test]
fn matcher_handles_ascii_unicode_and_the_case_toggle() {
	let report = NameMatchers::compile("report").unwrap();
	assert!(report.matches(b"q3-REPORT.txt", true));
	assert!(!report.matches(b"other.txt", true));
	assert!(!report.matches(b"q3-REPORT.txt", false));
	assert!(!NameMatchers::compile("abc").unwrap().matches(b"ab", true));
	assert!(
		NameMatchers::compile("REPORT")
			.unwrap()
			.matches(b"q3-REPORT.txt", false)
	);

	// Unicode simple case folding, in both directions — the needle arrives RAW (NFC only),
	// never pre-folded.
	let umlaut = NameMatchers::compile("ärger").unwrap();
	assert!(umlaut.matches("Ärger.txt".as_bytes(), true));
	assert!(!umlaut.matches("Ärger.txt".as_bytes(), false));
	assert!(
		NameMatchers::compile("ÄRGER")
			.unwrap()
			.matches("ärger.txt".as_bytes(), true)
	);
}

#[test]
fn matcher_folds_sigma_position_independently_and_escapes_metacharacters() {
	// Lowercasing both sides got this WRONG: "ΟΔΟΣ".to_lowercase() ends in final ς while
	// "ΟΔΟΣ.txt".to_lowercase() holds non-final σ (the '.' is Case_Ignorable, so the sigma
	// is not word-final there) — exact-name search failed. Simple case folding puts Σ/σ/ς
	// in one orbit.
	let sigma = NameMatchers::compile("ΟΔΟΣ").unwrap();
	assert!(sigma.matches("ΟΔΟΣ.txt".as_bytes(), true));
	assert!(sigma.matches("οδος-notes.txt".as_bytes(), true));

	// Pre-lowercasing "İstanbul" would inject a combining dot ("i̇stanbul") and break
	// self-matching — this asserts the raw-needle contract end to end.
	let dotted = NameMatchers::compile("İstanbul").unwrap();
	assert!(dotted.matches("İstanbul.txt".as_bytes(), true));

	// Needles are regex-escaped: metacharacters only match themselves.
	let punctuated = NameMatchers::compile("a.b(c").unwrap();
	assert!(punctuated.matches(b"xa.b(cy", false));
	assert!(!punctuated.matches(b"xaxb(cy", false));
}

fn temp_db_path() -> std::path::PathBuf {
	std::env::temp_dir().join(format!("filen_search_query_test_{}.db", Uuid::new_v4()))
}

fn ms(millis: i64) -> DateTime<Utc> {
	DateTime::from_timestamp_millis(millis).unwrap()
}

fn test_dir(uuid: Uuid, parent: Uuid, name: &str) -> CacheableDir<'static> {
	CacheableDir {
		uuid,
		parent,
		color: DirColor::Custom(Cow::Borrowed("#123456")),
		favorited: true,
		timestamp: ms(1_700_000_000_000),
		name: Cow::Owned(name.to_string()),
		created: Some(ms(1_700_000_000_001)),
	}
}

fn test_file(uuid: Uuid, parent: Uuid, name: &str) -> CacheableFile<'static> {
	CacheableFile {
		uuid,
		stable_uuid: StableUuid::new_for_test(uuid),
		parent,
		chunks_size: 7,
		chunks: 2,
		favorited: true,
		region: Cow::Borrowed("eu-central-1"),
		bucket: Cow::Borrowed("bucket-x"),
		timestamp: ms(1_700_000_000_002),
		name: Cow::Owned(name.to_string()),
		size: 1234,
		mime: Cow::Borrowed("image/png"),
		key: FileKey::from_str_with_version(&"b".repeat(64), FileEncryptionVersion::V3).unwrap(),
		last_modified: ms(1_700_000_000_003),
		created: Some(ms(1_700_000_000_004)),
		hash: Some(Blake3Hash::from([7u8; 32])),
	}
}

/// account_root → { Beta.txt, sub(dir) → { alpha.txt, Übung.txt } }.
struct Fixture {
	path: std::path::PathBuf,
	root: Uuid,
	sub: CacheableDir<'static>,
	beta: CacheableFile<'static>,
	alpha: CacheableFile<'static>,
	uebung: CacheableFile<'static>,
	// Held open: the read connection works alongside the writer (WAL).
	_state: CacheState,
}

fn fixture() -> Fixture {
	let path = temp_db_path();
	let root = Uuid::new_v4();
	let mut state = CacheState::new_on_path(&path, root);
	let sub = test_dir(Uuid::new_v4(), root, "sub");
	let beta = test_file(Uuid::new_v4(), root, "Beta.txt");
	let alpha = test_file(Uuid::new_v4(), sub.uuid, "alpha.txt");
	let uebung = test_file(Uuid::new_v4(), sub.uuid, "Übung.txt");
	state.upsert_dirs(std::iter::once(&sub)).unwrap();
	state
		.upsert_files([&beta, &alpha, &uebung].into_iter())
		.unwrap();
	Fixture {
		path,
		root,
		sub,
		beta,
		alpha,
		uebung,
		_state: state,
	}
}

fn filter(config: &SearchConfig) -> CompiledFilter {
	CompiledFilter::compile(config)
}

fn result_names(results: &[SearchHit]) -> Vec<String> {
	results
		.iter()
		.map(|hit| hit.result.name().to_string())
		.collect()
}

fn parent_paths(results: &[SearchHit]) -> Vec<&str> {
	results.iter().map(|hit| hit.parent_path()).collect()
}

#[test]
fn account_scope_orders_dirs_first_then_case_folded_names() {
	let fixture = fixture();
	let conn = open_read_connection(&fixture.path).unwrap();
	let filter = filter(&SearchConfig::new());

	let results = window_results(&conn, Scope::Account(fixture.root), &filter, &(0..10)).unwrap();
	assert_eq!(
		result_names(&results),
		vec!["sub", "alpha.txt", "Beta.txt", "Übung.txt"],
		"dir first; then alpha < Beta under ASCII case folding; non-ASCII after"
	);
	assert_eq!(
		count_results(&conn, Scope::Account(fixture.root), &filter).unwrap(),
		4
	);
}

#[test]
fn subtree_and_children_scopes_bound_the_results() {
	let fixture = fixture();
	let conn = open_read_connection(&fixture.path).unwrap();
	let filter = filter(&SearchConfig::new());

	let subtree =
		window_results(&conn, Scope::Subtree(fixture.sub.uuid), &filter, &(0..10)).unwrap();
	assert_eq!(result_names(&subtree), vec!["alpha.txt", "Übung.txt"]);

	let children = window_results(&conn, Scope::Children(fixture.root), &filter, &(0..10)).unwrap();
	assert_eq!(
		result_names(&children),
		vec!["sub", "Beta.txt"],
		"direct children only"
	);
	assert_eq!(
		count_results(&conn, Scope::Children(fixture.root), &filter).unwrap(),
		2
	);
}

/// Between an edit's `fileTrash`/`fileArchived` and the paired `fileNew`, a tracked row sits
/// under the SUCCESSOR uuid still carrying the PREDECESSOR's chunks/size/key. Handing that out
/// hands out a file that cannot be downloaded — the successor's bytes under the old key — so
/// every scope must refuse it, and take it back the moment the successor's own record lands.
#[test]
fn a_row_mid_supersede_is_refused_until_the_successor_lands() {
	let path = temp_db_path();
	let root = Uuid::new_v4();
	let mut state = CacheState::new_on_path(&path, root);
	let original = test_file(Uuid::new_v4(), root, "edited.txt");
	state.upsert_files(std::iter::once(&original)).unwrap();

	let successor_uuid = Uuid::new_v4();
	state
		.supersede_file_uuid(original.uuid, successor_uuid)
		.unwrap();

	let conn = open_read_connection(&path).unwrap();
	let filter = filter(&SearchConfig::new());
	let scopes = [
		Scope::Account(root),
		Scope::Subtree(root),
		Scope::Children(root),
	];
	for scope in scopes {
		assert!(
			window_results(&conn, scope, &filter, &(0..10))
				.unwrap()
				.is_empty(),
			"a mid-supersede row must not be readable ({scope:?})"
		);
		assert_eq!(
			count_results(&conn, scope, &filter).unwrap(),
			0,
			"and must not be counted either ({scope:?})"
		);
	}

	// The paired `fileNew`: the successor's own record, which is exactly what the marker was
	// waiting for.
	let mut successor = original.clone();
	successor.uuid = successor_uuid;
	state.upsert_files(std::iter::once(&successor)).unwrap();
	for scope in scopes {
		assert_eq!(
			result_names(&window_results(&conn, scope, &filter, &(0..10)).unwrap()),
			vec!["edited.txt"],
			"the successor's record clears the marker ({scope:?})"
		);
	}
}

#[test]
fn needle_and_type_filters_apply_in_sql() {
	let fixture = fixture();
	let conn = open_read_connection(&fixture.path).unwrap();

	let insensitive = filter(&SearchConfig::new().with_name("ÜBUNG"));
	let results =
		window_results(&conn, Scope::Account(fixture.root), &insensitive, &(0..10)).unwrap();
	assert_eq!(result_names(&results), vec!["Übung.txt"]);

	let sensitive = filter(
		&SearchConfig::new()
			.with_name("beta")
			.with_case_sensitive(true),
	);
	assert_eq!(
		count_results(&conn, Scope::Account(fixture.root), &sensitive).unwrap(),
		0,
		"case-sensitive mode matches raw bytes only"
	);

	let dirs_only = filter(&SearchConfig::new().with_item_type(SearchItemType::Dir));
	let results =
		window_results(&conn, Scope::Account(fixture.root), &dirs_only, &(0..10)).unwrap();
	assert_eq!(result_names(&results), vec!["sub"]);
}

/// `window_and_count` takes the total from a page that ends the result set, and counts for the
/// pages that cannot tell (a full page, an empty page past the end, an empty range).
#[test]
fn window_and_count_reports_the_total_for_every_page_shape() {
	let fixture = fixture();
	let conn = open_read_connection(&fixture.path).unwrap();
	let all = filter(&SearchConfig::new());
	let scope = Scope::Account(fixture.root);
	assert_eq!(
		count_results(&conn, scope, &all).unwrap(),
		4,
		"fixture sanity"
	);

	let (page, total) = window_and_count(&conn, scope, &all, &(0..2)).unwrap();
	assert_eq!((page.len(), total), (2, exact(4)), "a full page counts");
	let (page, total) = window_and_count(&conn, scope, &all, &(0..10)).unwrap();
	assert_eq!(
		(page.len(), total),
		(4, exact(4)),
		"a short page from the top"
	);
	let (page, total) = window_and_count(&conn, scope, &all, &(3..10)).unwrap();
	assert_eq!(
		(page.len(), total),
		(1, exact(4)),
		"a short page further down"
	);
	let (page, total) = window_and_count(&conn, scope, &all, &(50..60)).unwrap();
	assert_eq!(
		(page.len(), total),
		(0, exact(4)),
		"an empty page past the end counts"
	);
	let (page, total) = window_and_count(&conn, scope, &all, &(3..3)).unwrap();
	assert_eq!((page.len(), total), (0, exact(4)), "an empty range counts");

	let none = filter(&SearchConfig::new().with_name("no-such-name"));
	let (page, total) = window_and_count(&conn, scope, &none, &(0..10)).unwrap();
	assert_eq!((page.len(), total), (0, exact(0)), "no matches");
}

/// A short page past the cap proves the whole set, so it reports the exact total, not the
/// count's "more than the cap".
#[test]
fn a_short_page_past_the_cap_reports_the_exact_total() {
	let fixture = cap_fixture(SEARCH_TOTAL_CAP + 50);
	let conn = open_read_connection(&fixture.path).unwrap();
	let needle = filter(&SearchConfig::new().with_name("f"));
	let (page, total) = window_and_count(
		&conn,
		Scope::Account(fixture.root),
		&needle,
		&(SEARCH_TOTAL_CAP + 48..SEARCH_TOTAL_CAP + 60),
	)
	.unwrap();
	assert_eq!((page.len(), total), (2, exact(10_050)));
}

/// A window wider than the cap that holds every match reports a total no smaller than its rows.
#[test]
fn a_window_wider_than_the_cap_reports_at_least_its_rows() {
	let fixture = cap_fixture(SEARCH_TOTAL_CAP + 50);
	let conn = open_read_connection(&fixture.path).unwrap();
	let needle = filter(&SearchConfig::new().with_name("f"));
	let (page, total) = window_and_count(
		&conn,
		Scope::Account(fixture.root),
		&needle,
		&(0..SEARCH_TOTAL_CAP + 100),
	)
	.unwrap();
	assert_eq!((page.len(), total), (10_050, exact(10_050)));
}

/// A full window wider than the cap proves more matches than the capped count reports, so the
/// total rises to the window's end instead of `SEARCH_TOTAL_CAP + 1`.
#[test]
fn a_full_window_wider_than_the_cap_reports_at_least_its_rows() {
	let fixture = cap_fixture(SEARCH_TOTAL_CAP + 50);
	let conn = open_read_connection(&fixture.path).unwrap();
	let needle = filter(&SearchConfig::new().with_name("f"));
	let (page, total) = window_and_count(
		&conn,
		Scope::Account(fixture.root),
		&needle,
		&(5..SEARCH_TOTAL_CAP + 20),
	)
	.unwrap();
	assert_eq!((page.len(), total), (10_015, at_least(10_020)));
}

/// A refresh whose full windows all end past the cap takes its total from the widest of them, and
/// a window past the end of the matches adds nothing to it.
#[test]
fn a_refresh_with_a_full_window_wider_than_the_cap_reports_at_least_its_rows() {
	let fixture = cap_fixture(SEARCH_TOTAL_CAP + 50);
	let conn = open_read_connection(&fixture.path).unwrap();
	let cap = u64::try_from(SEARCH_TOTAL_CAP).unwrap();
	let request = ReadRequest::Refresh {
		scope: Scope::Account(fixture.root),
		filter: filter(&SearchConfig::new().with_name("f")),
		windows: vec![(1, 0..10), (2, 0..cap + 20), (3, 0..cap + 10)],
	};
	let ReadReply::Refresh {
		total,
		total_is_lower_bound,
		windows,
	} = request.execute(&conn).unwrap()
	else {
		panic!("a refresh request answers with a refresh");
	};
	let rows: Vec<(u64, usize)> = windows
		.into_iter()
		.map(|(id, hits)| (id, hits.unwrap().len()))
		.collect();
	assert_eq!(rows, vec![(1, 10), (2, 10_020), (3, 10_010)]);
	assert_eq!((total, total_is_lower_bound), (10_020, true));
}

/// A window past the end of the matches proves nothing beyond them, so it leaves a total past the
/// cap at the capped count.
#[test]
fn an_empty_window_past_the_cap_keeps_the_capped_total() {
	let fixture = cap_fixture(SEARCH_TOTAL_CAP + 50);
	let conn = open_read_connection(&fixture.path).unwrap();
	let needle = filter(&SearchConfig::new().with_name("f"));
	let (page, total) = window_and_count(
		&conn,
		Scope::Account(fixture.root),
		&needle,
		&(SEARCH_TOTAL_CAP + 500..SEARCH_TOTAL_CAP + 510),
	)
	.unwrap();
	assert_eq!((page.len(), total), (0, at_least(10_001)));
}

/// A total that a page proves.
fn exact(matches: usize) -> MatchTotal {
	MatchTotal {
		matches,
		lower_bound: false,
	}
}

/// A total from a count that stopped past the cap.
fn at_least(matches: usize) -> MatchTotal {
	MatchTotal {
		matches,
		lower_bound: true,
	}
}

/// A full first window over `files` matches, so the total comes from the count.
fn counted_total(files: usize) -> MatchTotal {
	let fixture = cap_fixture(files);
	let conn = open_read_connection(&fixture.path).unwrap();
	let needle = filter(&SearchConfig::new().with_name("f"));
	let (page, total) =
		window_and_count(&conn, Scope::Account(fixture.root), &needle, &(0..10)).unwrap();
	assert_eq!(page.len(), 10, "a full window");
	total
}

#[test]
fn a_counted_total_below_the_cap_is_exact() {
	assert_eq!(counted_total(SEARCH_TOTAL_CAP - 1), exact(9_999));
}

#[test]
fn a_counted_total_at_the_cap_is_exact() {
	assert_eq!(counted_total(SEARCH_TOTAL_CAP), exact(10_000));
}

#[test]
fn a_counted_total_one_past_the_cap_is_a_lower_bound() {
	assert_eq!(counted_total(SEARCH_TOTAL_CAP + 1), at_least(10_001));
}

#[test]
fn a_counted_total_far_past_the_cap_is_a_lower_bound() {
	assert_eq!(counted_total(SEARCH_TOTAL_CAP + 50), at_least(10_001));
}

/// A page that ends the result set one match past the cap proves the total, which the count
/// alone would report as "more than the cap".
#[test]
fn a_short_page_one_past_the_cap_reports_an_exact_total() {
	let fixture = cap_fixture(SEARCH_TOTAL_CAP + 1);
	let conn = open_read_connection(&fixture.path).unwrap();
	let needle = filter(&SearchConfig::new().with_name("f"));
	let (page, total) = window_and_count(
		&conn,
		Scope::Account(fixture.root),
		&needle,
		&(SEARCH_TOTAL_CAP..SEARCH_TOTAL_CAP + 10),
	)
	.unwrap();
	assert_eq!((page.len(), total), (1, exact(10_001)));
}

/// A refresh whose windows are all full counts, and its count past the cap is a lower bound; one
/// whose window ends the result set past the cap is exact.
#[test]
fn a_refresh_flags_a_counted_total_past_the_cap_as_a_lower_bound() {
	let fixture = cap_fixture(SEARCH_TOTAL_CAP + 50);
	let conn = open_read_connection(&fixture.path).unwrap();
	let cap = u64::try_from(SEARCH_TOTAL_CAP).unwrap();
	let refresh = |windows| {
		let request = ReadRequest::Refresh {
			scope: Scope::Account(fixture.root),
			filter: filter(&SearchConfig::new().with_name("f")),
			windows,
		};
		let ReadReply::Refresh {
			total,
			total_is_lower_bound,
			..
		} = request.execute(&conn).unwrap()
		else {
			panic!("a refresh request answers with a refresh");
		};
		(total, total_is_lower_bound)
	};
	assert_eq!(refresh(vec![(1, 0..10)]), (10_001, true));
	assert_eq!(
		refresh(vec![(1, 0..10), (2, cap + 40..cap + 60)]),
		(10_050, false)
	);
}

/// A cache holding `files` files named `f00000`, `f00001`, ... directly under the account root,
/// plus one file the needle `f` does not match.
struct CapFixture {
	path: std::path::PathBuf,
	root: Uuid,
	_state: CacheState,
}

fn cap_fixture(files: usize) -> CapFixture {
	let path = temp_db_path();
	let root = Uuid::new_v4();
	let mut state = CacheState::new_on_path(&path, root);
	let mut items: Vec<CacheableFile<'static>> = (0..files)
		.map(|i| {
			let uuid = Uuid::from_u128(u128::try_from(i).unwrap() + 1);
			test_file(uuid, root, &format!("f{i:05}"))
		})
		.collect();
	items.push(test_file(Uuid::from_u128(u128::MAX), root, "other"));
	state.upsert_files(items.iter()).unwrap();
	CapFixture {
		path,
		root,
		_state: state,
	}
}

/// The capped count over the account root and, for the same rows, the root's direct children.
fn capped_counts(fixture: &CapFixture) -> (usize, usize) {
	let conn = open_read_connection(&fixture.path).unwrap();
	let needle = filter(&SearchConfig::new().with_name("f"));
	(
		count_results(&conn, Scope::Account(fixture.root), &needle).unwrap(),
		count_results(&conn, Scope::Children(fixture.root), &needle).unwrap(),
	)
}

#[test]
fn a_count_below_the_cap_is_exact() {
	let fixture = cap_fixture(SEARCH_TOTAL_CAP - 1);
	assert_eq!(capped_counts(&fixture), (9_999, 9_999));
}

#[test]
fn a_count_at_the_cap_is_exact() {
	let fixture = cap_fixture(SEARCH_TOTAL_CAP);
	assert_eq!(capped_counts(&fixture), (10_000, 10_000));
}

#[test]
fn a_count_one_past_the_cap_reports_more_than_the_cap() {
	let fixture = cap_fixture(SEARCH_TOTAL_CAP + 1);
	assert_eq!(capped_counts(&fixture), (10_001, 10_001));
}

#[test]
fn a_count_far_past_the_cap_stops_one_past_it() {
	let fixture = cap_fixture(SEARCH_TOTAL_CAP + 50);
	assert_eq!(capped_counts(&fixture), (10_001, 10_001));
}

#[test]
fn a_subtree_count_stops_one_past_the_cap() {
	let path = temp_db_path();
	let root = Uuid::new_v4();
	let mut state = CacheState::new_on_path(&path, root);
	let sub = test_dir(Uuid::from_u128(u128::MAX - 1), root, "sub");
	state.upsert_dirs(std::iter::once(&sub)).unwrap();
	let files: Vec<CacheableFile<'static>> = (0..SEARCH_TOTAL_CAP + 50)
		.map(|i| {
			let uuid = Uuid::from_u128(u128::try_from(i).unwrap() + 1);
			test_file(uuid, sub.uuid, &format!("f{i:05}"))
		})
		.collect();
	state.upsert_files(files.iter()).unwrap();
	let conn = open_read_connection(&path).unwrap();
	let needle = filter(&SearchConfig::new().with_name("f"));
	assert_eq!(
		count_results(&conn, Scope::Subtree(sub.uuid), &needle).unwrap(),
		10_001
	);
}

/// The count's cap leaves the windows alone: a window past the cap still returns its rows, in
/// the same order as below it.
#[test]
fn windows_past_the_cap_keep_their_rows_and_order() {
	let fixture = cap_fixture(SEARCH_TOTAL_CAP + 50);
	let conn = open_read_connection(&fixture.path).unwrap();
	let needle = filter(&SearchConfig::new().with_name("f"));
	let page = window_results(
		&conn,
		Scope::Account(fixture.root),
		&needle,
		&(SEARCH_TOTAL_CAP - 2..SEARCH_TOTAL_CAP + 2),
	)
	.unwrap();
	assert_eq!(
		result_names(&page),
		vec!["f09998", "f09999", "f10000", "f10001"]
	);
	let last = window_results(
		&conn,
		Scope::Account(fixture.root),
		&needle,
		&(SEARCH_TOTAL_CAP + 48..SEARCH_TOTAL_CAP + 60),
	)
	.unwrap();
	assert_eq!(result_names(&last), vec!["f10048", "f10049"]);
}

#[test]
fn case_flag_flip_with_unchanged_needle_is_not_confused_by_the_aux_cache() {
	// The compiled matchers are cached on the NEEDLE binding (SQLite aux data); flipping
	// only the case flag re-runs the same prepared statement with the needle binding
	// unchanged, so the cache survives — and must serve both modes correctly.
	let fixture = fixture();
	let conn = open_read_connection(&fixture.path).unwrap();
	let insensitive = filter(&SearchConfig::new().with_name("beta"));
	let sensitive = filter(
		&SearchConfig::new()
			.with_name("beta")
			.with_case_sensitive(true),
	);

	assert_eq!(
		count_results(&conn, Scope::Account(fixture.root), &insensitive).unwrap(),
		1
	);
	assert_eq!(
		count_results(&conn, Scope::Account(fixture.root), &sensitive).unwrap(),
		0
	);
	assert_eq!(
		count_results(&conn, Scope::Account(fixture.root), &insensitive).unwrap(),
		1
	);
}

#[test]
fn windows_paginate_with_limit_offset_and_clamp() {
	let fixture = fixture();
	let conn = open_read_connection(&fixture.path).unwrap();
	let filter = filter(&SearchConfig::new());

	let second_page =
		window_results(&conn, Scope::Account(fixture.root), &filter, &(2..4)).unwrap();
	assert_eq!(result_names(&second_page), vec!["Beta.txt", "Übung.txt"]);

	let beyond = window_results(&conn, Scope::Account(fixture.root), &filter, &(50..60)).unwrap();
	assert!(beyond.is_empty());

	let empty = window_results(&conn, Scope::Account(fixture.root), &filter, &(3..3)).unwrap();
	assert!(empty.is_empty());
}

#[test]
fn hydration_round_trips_payloads_faithfully() {
	let fixture = fixture();
	let conn = open_read_connection(&fixture.path).unwrap();
	let filter = filter(&SearchConfig::new());

	let results = window_results(&conn, Scope::Account(fixture.root), &filter, &(0..10)).unwrap();
	let by_uuid = |uuid: Uuid| {
		results
			.iter()
			.find(|hit| hit.result.uuid() == uuid)
			.unwrap()
			.clone()
	};
	assert_eq!(
		by_uuid(fixture.beta.uuid).result,
		SearchResult::File(fixture.beta.clone())
	);
	assert_eq!(
		by_uuid(fixture.alpha.uuid).result,
		SearchResult::File(fixture.alpha.clone())
	);
	assert_eq!(
		by_uuid(fixture.uebung.uuid).result,
		SearchResult::File(fixture.uebung.clone())
	);
	assert_eq!(
		by_uuid(fixture.sub.uuid).result,
		SearchResult::Dir(fixture.sub.clone())
	);
}

/// The parent path is the `/`-joined ancestor-dir chain from the search root (exclusive) down
/// to the parent (inclusive): empty for direct children of the root, the parent's name one
/// level down, and anchor-relative under a subtree scope.
#[test]
fn parent_path_is_relative_to_the_search_root() {
	let fixture = fixture();
	let conn = open_read_connection(&fixture.path).unwrap();
	let filter = filter(&SearchConfig::new());

	let account = window_results(&conn, Scope::Account(fixture.root), &filter, &(0..10)).unwrap();
	let path_of = |uuid: Uuid| {
		account
			.iter()
			.find(|hit| hit.result.uuid() == uuid)
			.unwrap()
			.parent_path()
			.to_string()
	};
	assert_eq!(path_of(fixture.sub.uuid), "", "dir directly under the root");
	assert_eq!(
		path_of(fixture.beta.uuid),
		"",
		"file directly under the root"
	);
	assert_eq!(path_of(fixture.alpha.uuid), "sub", "one level down");
	assert_eq!(path_of(fixture.uebung.uuid), "sub");

	// Anchored at `sub`: its own children sit at the root of the search → empty parent path.
	let subtree =
		window_results(&conn, Scope::Subtree(fixture.sub.uuid), &filter, &(0..10)).unwrap();
	assert_eq!(parent_paths(&subtree), vec!["", ""]);

	// Non-recursive: every result is a direct child of the root.
	let children = window_results(&conn, Scope::Children(fixture.root), &filter, &(0..10)).unwrap();
	assert_eq!(parent_paths(&children), vec!["", ""]);
}

/// Exercises the recursive climb STEP (more than one level) and the anchor-relative trimming:
/// a file under root/A/B/C reports "A/B/C" account-scoped, but "C" when anchored at B.
#[test]
fn parent_path_joins_multi_level_ancestry() {
	let path = temp_db_path();
	let root = Uuid::new_v4();
	let mut state = CacheState::new_on_path(&path, root);
	let a = test_dir(Uuid::new_v4(), root, "A");
	let b = test_dir(Uuid::new_v4(), a.uuid, "B");
	let c = test_dir(Uuid::new_v4(), b.uuid, "C");
	let deep = test_file(Uuid::new_v4(), c.uuid, "deep.txt");
	state.upsert_dirs([&a, &b, &c].into_iter()).unwrap();
	state.upsert_files(std::iter::once(&deep)).unwrap();

	let conn = open_read_connection(&path).unwrap();
	let filter = filter(&SearchConfig::new().with_name("deep.txt"));

	let account = window_results(&conn, Scope::Account(root), &filter, &(0..10)).unwrap();
	assert_eq!(result_names(&account), vec!["deep.txt"]);
	assert_eq!(
		account[0].parent_path(),
		"A/B/C",
		"full chain from the account root"
	);

	let from_b = window_results(&conn, Scope::Subtree(b.uuid), &filter, &(0..10)).unwrap();
	assert_eq!(from_b[0].parent_path(), "C", "relative to the anchor B");
}

#[test]
fn a_count_request_answers_the_capped_count() {
	let fixture = fixture();
	let conn = open_read_connection(&fixture.path).unwrap();
	let request = ReadRequest::Count {
		scope: Scope::Subtree(fixture.sub.uuid),
		filter: filter(&SearchConfig::new()),
	};
	assert_eq!(request.execute(&conn).unwrap(), ReadReply::Count(2));
}

#[test]
fn a_window_request_answers_its_page_and_the_total() {
	let fixture = fixture();
	let conn = open_read_connection(&fixture.path).unwrap();
	let request = ReadRequest::Window {
		scope: Scope::Account(fixture.root),
		filter: filter(&SearchConfig::new()),
		range: 1..3,
	};
	let ReadReply::Window {
		hits,
		total,
		total_is_lower_bound,
	} = request.execute(&conn).unwrap()
	else {
		panic!("a window request answers with a window");
	};
	assert_eq!(result_names(&hits), vec!["alpha.txt", "Beta.txt"]);
	assert_eq!(
		(total, total_is_lower_bound),
		(4, false),
		"a full page counts"
	);
}

#[test]
fn a_refresh_request_answers_every_window_under_its_id_and_one_total() {
	let fixture = fixture();
	let conn = open_read_connection(&fixture.path).unwrap();
	let request = ReadRequest::Refresh {
		scope: Scope::Account(fixture.root),
		filter: filter(&SearchConfig::new()),
		windows: vec![(7, 0..1), (3, 2..10)],
	};
	let ReadReply::Refresh {
		total,
		total_is_lower_bound,
		windows,
	} = request.execute(&conn).unwrap()
	else {
		panic!("a refresh request answers with a refresh");
	};
	assert_eq!(
		(total, total_is_lower_bound),
		(4, false),
		"the short second page proves the total"
	);
	let windows: Vec<(u64, Vec<String>)> = windows
		.into_iter()
		.map(|(id, hits)| (id, result_names(&hits.unwrap())))
		.collect();
	assert_eq!(
		windows,
		vec![
			(7, vec!["sub".to_string()]),
			(3, vec!["Beta.txt".to_string(), "Übung.txt".to_string()]),
		]
	);
}

/// A row that fails to hydrate fails only the window that holds it: the other window keeps its
/// rows and the count still answers the total.
#[test]
fn a_refresh_window_that_fails_carries_its_error_and_leaves_the_others() {
	let fixture = fixture();
	let writer = open_sqlite(&fixture.path).unwrap();
	writer
		.execute(
			"UPDATE files SET file_key = 'not a key' \
			 WHERE id = (SELECT id FROM items WHERE uuid = ?1)",
			[fixture.uebung.uuid],
		)
		.unwrap();
	let conn = open_read_connection(&fixture.path).unwrap();
	let request = ReadRequest::Refresh {
		scope: Scope::Account(fixture.root),
		filter: filter(&SearchConfig::new()),
		windows: vec![(1, 0..2), (2, 2..4)],
	};
	let ReadReply::Refresh { total, windows, .. } = request.execute(&conn).unwrap() else {
		panic!("a refresh request answers with a refresh");
	};
	assert_eq!(total, 4, "the count does not hydrate rows");
	let [(1, Ok(first)), (2, Err(_))] = windows.as_slice() else {
		panic!("the first window answers and the second fails: {windows:?}");
	};
	assert_eq!(result_names(first), vec!["sub", "alpha.txt"]);
}

#[test]
fn a_request_on_a_database_without_the_cache_schema_fails() {
	let conn = open_sqlite_in_memory().unwrap();
	register_name_matches(&conn).unwrap();
	let request = ReadRequest::Count {
		scope: Scope::Account(Uuid::from_u128(1)),
		filter: filter(&SearchConfig::new()),
	};
	assert!(request.execute(&conn).is_err());
}

/// Requests and replies are plain data: each survives an rkyv round trip unchanged.
#[test]
fn read_requests_and_replies_round_trip_through_rkyv() {
	let fixture = fixture();
	let request = ReadRequest::Refresh {
		scope: Scope::Children(Uuid::from_u128(5)),
		filter: filter(
			&SearchConfig::new()
				.with_name(" Übung ")
				.with_item_type(SearchItemType::File)
				.with_case_sensitive(true),
		),
		windows: vec![(0, 0..10), (u64::MAX, u64::MAX - 1..u64::MAX)],
	};
	let bytes = rkyv::to_bytes::<rkyv::rancor::Error>(&request).unwrap();
	assert_eq!(
		rkyv::from_bytes::<ReadRequest, rkyv::rancor::Error>(&bytes).unwrap(),
		request
	);

	let reply = ReadReply::Refresh {
		total: 10_001,
		total_is_lower_bound: true,
		windows: vec![
			(
				0,
				Ok(vec![
					SearchHit {
						result: SearchResult::Dir(fixture.sub.clone()),
						parent_path: "".into(),
					},
					SearchHit {
						result: SearchResult::File(fixture.alpha.clone()),
						parent_path: "sub".into(),
					},
				]),
			),
			(1, Err("no such table: items".to_string())),
		],
	};
	let bytes = rkyv::to_bytes::<rkyv::rancor::Error>(&reply).unwrap();
	assert_eq!(
		rkyv::from_bytes::<ReadReply, rkyv::rancor::Error>(&bytes).unwrap(),
		reply
	);
}
