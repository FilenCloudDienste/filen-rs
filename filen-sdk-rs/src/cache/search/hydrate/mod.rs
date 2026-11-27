//! The search engine's DB side: its own READ-ONLY connection to the cache file (WAL lets it read
//! concurrently with the worker's writer), the `filen_name_matches` scalar function that gives
//! SQLite full-Unicode case-insensitive matching (its built-in `LIKE`/`lower()` are ASCII-only)
//! via per-query compiled regexes (see `NameMatchers`), and the window/count queries that do ALL
//! filtering, ordering, windowing, and hydration inside SQLite — the engine holds no result set
//! in memory.
//!
//! NAME NORMALIZATION ASSUMPTION: cached names are assumed to already be NFC-normalized
//! (matching compares codepoints; there is no canonical-equivalence pass). Pre-v4 drives can
//! contain NFD names written by old clients; those may fail to match visually-identical needles
//! until the v4 re-encode normalizes the whole drive. The NEEDLE is always NFC-normalized in
//! Rust (user input is untrusted either way).

use std::{borrow::Cow, ops::Range, sync::Arc, time::Duration};

use chrono::{DateTime, Utc};
use filen_types::{api::v3::dir::color::DirColor, auth::FileEncryptionVersion, crypto::Blake3Hash};
use regex::bytes::Regex;
use rusqlite::{Connection, Row, functions::FunctionFlags, params, types::ValueRef};
use uuid::Uuid;

// Native-only: the engine opens its own read connection here (wasm routes reads through the
// worker), so these are unused on the wasm cache build.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
use {
	crate::cache::{keep_plans_across_bindings, open_sqlite_with_flags, sql::bound_memory},
	rusqlite::OpenFlags,
	std::path::Path,
};

use crate::{
	crypto::file::FileKey,
	fs::{dir::cache::CacheableDir, file::cache::CacheableFile},
};

use super::{
	config::CompiledFilter,
	result::{SEARCH_TOTAL_CAP, SearchHit, SearchResult},
};
use crate::cache::sql::columns::{
	COUNT, DIR_CREATED, DIR_FAVORITE, DIR_NAME, DIR_TIMESTAMP, DIRS_COLOR, FILE_CREATED,
	FILE_FAVORITE, FILE_NAME, FILE_TIMESTAMP, FILES_BUCKET, FILES_CHUNKS, FILES_CHUNKS_SIZE,
	FILES_HASH, FILES_KEY, FILES_KEY_VERSION, FILES_MIME, FILES_MODIFIED, FILES_REGION, FILES_SIZE,
	FILES_STABLE_UUID, ITEMS_PARENT, ITEMS_TYPE, ITEMS_UUID, SEARCH_PARENT_PATH,
};

// Bounds the worker round-trip in `ReadConn::run`; wasm-only (native reads are synchronous, so
// the worker read path does not exist there).
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
use wasmtimer::tokio::timeout as reply_timeout;

/// How long a [`ReadConn`] query waits for its reply. The worker serves reads with
/// priority (including during a resync's network waits), so the residual queue time is one
/// in-flight unit of worker work — e.g. applying one drained event burst. A timeout surfaces as
/// a query error: the engine logs it and keeps the window's last snapshot; the next ping retries.
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
const READ_REPLY_TIMEOUT: Duration = Duration::from_secs(30);

const SEARCH_WINDOW_ACCOUNT: &str = include_str!("../raw/search_window_account.sql");
const SEARCH_WINDOW_SUBTREE: &str = include_str!("../raw/search_window_subtree.sql");
const SEARCH_WINDOW_CHILDREN: &str = include_str!("../raw/search_window_children.sql");
const SEARCH_COUNT_ACCOUNT: &str = include_str!("../raw/search_count_account.sql");
const SEARCH_COUNT_SUBTREE: &str = include_str!("../raw/search_count_subtree.sql");
const SEARCH_COUNT_CHILDREN: &str = include_str!("../raw/search_count_children.sql");

/// What part of the cache a search queries: the account root needs no scoping at all (everything
/// cached lives under it), a subdir scope walks the recursive CTE, and non-recursive mode is a
/// parent lookup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(crate) enum Scope {
	/// Carries the account-root uuid — bound as the climb stop-anchor so each result's parent
	/// path is computed relative to the account root.
	Account(Uuid),
	Subtree(Uuid),
	Children(Uuid),
}

/// One search read, as plain data: the three shapes the engine issues. Native runs it on the
/// engine's own connection; wasm ships it to the cache worker's connection as a [`ReadTask`].
/// It owns its filter, as data that crosses to the worker must, so the engine clones its filter
/// into each request. Ranges and totals are `u64` so the request reads the same on every target;
/// they convert back with [`from_wire`].
#[derive(Debug, Clone, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(crate) enum ReadRequest {
	/// The match count alone (the engine's initial total).
	Count {
		scope: Scope,
		filter: CompiledFilter,
	},
	/// One window plus the match total, in one read transaction (a new window's snapshot).
	Window {
		scope: Scope,
		filter: CompiledFilter,
		range: Range<u64>,
	},
	/// Every live window plus one total, in one read transaction (a refresh), each window keyed
	/// by the engine's window id.
	Refresh {
		scope: Scope,
		filter: CompiledFilter,
		windows: Vec<(u64, Range<u64>)>,
	},
}

/// The answer to a [`ReadRequest`], one variant per request shape.
#[derive(Debug, Clone, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(crate) enum ReadReply {
	Count(u64),
	Window {
		hits: Vec<SearchHit>,
		total: u64,
		/// See [`MatchTotal::lower_bound`].
		total_is_lower_bound: bool,
	},
	/// A window whose query failed carries its error and leaves the others standing; a failed
	/// count fails the whole request instead.
	Refresh {
		total: u64,
		/// See [`MatchTotal::lower_bound`].
		total_is_lower_bound: bool,
		windows: Vec<(u64, Result<Vec<SearchHit>, String>)>,
	},
}

/// A search's match total: exact, or, past [`SEARCH_TOTAL_CAP`], possibly only a lower bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct MatchTotal {
	pub(super) matches: usize,
	/// Whether more than [`matches`](Self::matches) may match: the count stopped one match past
	/// [`SEARCH_TOTAL_CAP`], whether or not a window's rows then raised the total past that.
	pub(super) lower_bound: bool,
}

impl MatchTotal {
	/// A total that a page ending the result set proves (see [`total_from_page`]).
	fn exact(matches: usize) -> Self {
		Self {
			matches,
			lower_bound: false,
		}
	}

	/// The total a [`count_results`] count gives, raised to `rows_end`, the furthest row a window
	/// holds (see [`rows_end`]). The count is a lower bound once it reached past the cap.
	fn counted(count: usize, rows_end: usize) -> Self {
		Self {
			matches: count.max(rows_end),
			lower_bound: count > SEARCH_TOTAL_CAP,
		}
	}
}

impl ReadRequest {
	/// Run the request on `conn`. Native and the worker's wasm path both come through here, so
	/// both run the same SQL. `Window` and `Refresh` read inside one transaction, so a reply never
	/// pairs a total from one DB state with rows from another.
	pub(super) fn execute(self, conn: &Connection) -> rusqlite::Result<ReadReply> {
		match self {
			Self::Count { scope, filter } => Ok(ReadReply::Count(to_wire(count_results(
				conn, scope, &filter,
			)?))),
			Self::Window {
				scope,
				filter,
				range,
			} => {
				let tx = conn.unchecked_transaction()?;
				let (hits, total) =
					window_and_count(&tx, scope, &filter, &range_from_wire(&range))?;
				Ok(ReadReply::Window {
					hits,
					total: to_wire(total.matches),
					total_is_lower_bound: total.lower_bound,
				})
			}
			Self::Refresh {
				scope,
				filter,
				windows,
			} => {
				let tx = conn.unchecked_transaction()?;
				let windows = windows
					.into_iter()
					.map(|(id, range)| {
						let range = range_from_wire(&range);
						let results = window_results(&tx, scope, &filter, &range);
						(id, range, results)
					})
					.collect::<Vec<_>>();
				// A page that ends the result set gives the total for free; otherwise one count,
				// which is capped (it stops scanning past `SEARCH_TOTAL_CAP` matches) and
				// buffers nothing, as each window's sort keeps only its own rows. The count is
				// raised to the furthest row a window holds, so a full window wider than the cap
				// never carries a total below its own rows.
				let from_page = windows.iter().find_map(|(_, range, results)| {
					results
						.as_ref()
						.ok()
						.and_then(|results| total_from_page(range, results))
				});
				let total = match from_page {
					Some(total) => MatchTotal::exact(total),
					None => MatchTotal::counted(
						count_results(&tx, scope, &filter)?,
						windows
							.iter()
							.filter_map(|(_, range, results)| {
								results
									.as_ref()
									.ok()
									.map(|results| rows_end(range, results))
							})
							.max()
							.unwrap_or(0),
					),
				};
				Ok(ReadReply::Refresh {
					total: to_wire(total.matches),
					total_is_lower_bound: total.lower_bound,
					windows: windows
						.into_iter()
						.map(|(id, _, results)| (id, results.map_err(|e| e.to_string())))
						.collect(),
				})
			}
		}
	}
}

/// A count or offset as it crosses in a [`ReadRequest`] or [`ReadReply`]. `usize` is at most 64
/// bits on every target, so this never saturates in practice.
fn to_wire(n: usize) -> u64 {
	u64::try_from(n).unwrap_or(u64::MAX)
}

/// The engine-side `usize` for a wire count or offset, saturating on a 32-bit target. The values
/// started out as `usize` on the same target, and the SQL saturates its bindings anyway.
fn from_wire(n: u64) -> usize {
	usize::try_from(n).unwrap_or(usize::MAX)
}

fn range_from_wire(range: &Range<u64>) -> Range<usize> {
	from_wire(range.start)..from_wire(range.end)
}

/// A [`ReadRequest`] shipped to the cache worker with the channel its reply goes back on, run
/// against the worker's connection between drains (the wasm read path, see [`ReadConn`]). An
/// error crosses as its message.
pub(crate) struct ReadTask {
	request: ReadRequest,
	reply: tokio::sync::oneshot::Sender<Result<ReadReply, String>>,
}

impl ReadTask {
	/// A task for `request`, answered on `reply`: how the cache owner tab serves another tab's
	/// forwarded read on its connection.
	#[cfg(any(test, all(target_family = "wasm", target_os = "unknown")))]
	pub(crate) fn new(
		request: ReadRequest,
		reply: tokio::sync::oneshot::Sender<Result<ReadReply, String>>,
	) -> Self {
		Self { request, reply }
	}

	/// The request and its reply channel: how a follower tab forwards the read to the owner.
	#[cfg(any(test, all(target_family = "wasm", target_os = "unknown")))]
	pub(crate) fn into_parts(
		self,
	) -> (
		ReadRequest,
		tokio::sync::oneshot::Sender<Result<ReadReply, String>>,
	) {
		(self.request, self.reply)
	}

	/// Run the request on `conn` and send the reply. A receiver that gave up (the engine timed
	/// out or exited) is not an error here.
	pub(crate) fn serve(self, conn: &Connection) {
		let reply = self.request.execute(conn).map_err(|e| e.to_string());
		let _ = self.reply.send(reply);
	}
}

// Where the engine's queries run — a separate newtype per target (the choice is fixed at compile
// time), not an enum. Native holds a dedicated READ-ONLY connection reading concurrently with the
// worker's writer via WAL. The wasm VFS supports neither WAL nor a second connection to the same
// DB, so wasm holds a sender that ships each request to the cache worker's single connection,
// which runs it between drains — which serializes snapshots behind in-flight worker work (a
// bounded resync attempt at worst), instead of reading in parallel.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
pub(super) struct ReadConn(pub(super) Connection);
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub(super) struct ReadConn(pub(super) tokio::sync::mpsc::UnboundedSender<ReadTask>);

impl ReadConn {
	/// The match count (see [`ReadRequest::Count`]).
	pub(super) async fn count(
		&self,
		scope: Scope,
		filter: CompiledFilter,
	) -> rusqlite::Result<usize> {
		match self.run(ReadRequest::Count { scope, filter }).await? {
			ReadReply::Count(total) => Ok(from_wire(total)),
			ReadReply::Window { .. } | ReadReply::Refresh { .. } => Err(mismatched_reply()),
		}
	}

	/// One window and the match total (see [`ReadRequest::Window`]).
	pub(super) async fn window(
		&self,
		scope: Scope,
		filter: CompiledFilter,
		range: &Range<usize>,
	) -> rusqlite::Result<(Vec<SearchHit>, MatchTotal)> {
		let request = ReadRequest::Window {
			scope,
			filter,
			range: to_wire(range.start)..to_wire(range.end),
		};
		match self.run(request).await? {
			ReadReply::Window {
				hits,
				total,
				total_is_lower_bound,
			} => Ok((
				hits,
				MatchTotal {
					matches: from_wire(total),
					lower_bound: total_is_lower_bound,
				},
			)),
			ReadReply::Count(_) | ReadReply::Refresh { .. } => Err(mismatched_reply()),
		}
	}

	/// Every window and one total (see [`ReadRequest::Refresh`]).
	pub(super) async fn refresh(
		&self,
		scope: Scope,
		filter: CompiledFilter,
		windows: impl Iterator<Item = (u64, Range<usize>)>,
	) -> rusqlite::Result<RefreshedWindows> {
		let request = ReadRequest::Refresh {
			scope,
			filter,
			windows: windows
				.map(|(id, range)| (id, to_wire(range.start)..to_wire(range.end)))
				.collect(),
		};
		match self.run(request).await? {
			ReadReply::Refresh {
				total,
				total_is_lower_bound,
				windows,
			} => Ok(RefreshedWindows {
				total: MatchTotal {
					matches: from_wire(total),
					lower_bound: total_is_lower_bound,
				},
				windows,
			}),
			ReadReply::Count(_) | ReadReply::Window { .. } => Err(mismatched_reply()),
		}
	}

	/// Run `request` against the cache DB: synchronously on the native connection, or
	/// round-tripped through the worker on wasm. A worker that shut down surfaces as an error (the
	/// search is terminal by then anyway).
	async fn run(&self, request: ReadRequest) -> rusqlite::Result<ReadReply> {
		#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
		{
			request.execute(&self.0)
		}
		#[cfg(all(target_family = "wasm", target_os = "unknown"))]
		{
			let (reply, reply_receiver) = tokio::sync::oneshot::channel();
			self.0
				.send(ReadTask { request, reply })
				.map_err(|_| worker_gone())?;
			match reply_timeout(READ_REPLY_TIMEOUT, reply_receiver).await {
				Ok(reply) => reply
					.map_err(|_| worker_gone())?
					.map_err(|e| rusqlite::Error::UserFunctionError(e.into())),
				// A worker alive-but-wedged is indistinguishable from dead from here; erroring
				// beats hanging the search forever (the caller keeps its last snapshot).
				Err(_) => Err(read_timed_out())?,
			}
		}
	}
}

/// What a refresh read: one total for every window, and each window's rows or error.
pub(super) struct RefreshedWindows {
	pub(super) total: MatchTotal,
	/// Keyed by the engine's window id.
	pub(super) windows: Vec<(u64, Result<Vec<SearchHit>, String>)>,
}

/// A reply of another shape than its request's. Only a misrouted reply can cause it: each request
/// is answered on its own channel.
fn mismatched_reply() -> rusqlite::Error {
	rusqlite::Error::UserFunctionError(
		"a search query was answered with another query's reply (should be impossible)".into(),
	)
}

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
fn read_timed_out() -> rusqlite::Error {
	rusqlite::Error::UserFunctionError(
		"cache worker did not answer a search query in time (wedged or overloaded)".into(),
	)
}

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
fn worker_gone() -> rusqlite::Error {
	rusqlite::Error::UserFunctionError(
		"cache worker shut down before answering a search query".into(),
	)
}

/// The matchers behind the SQL `filen_name_matches(name, needle, case_insensitive)` function:
/// one escaped-literal regex per case mode, compiled once per query and cached on the needle
/// argument via SQLite's auxiliary-data slot (`get_or_create_aux` — kept across rows, dropped
/// when the bound needle changes). An escaped literal compiles to a SIMD-prefiltered substring
/// scan, so the per-row cost is allocation-free with NO haystack transform — unlike a
/// `to_lowercase().contains()` fold, which rewrites every non-ASCII name on every row.
///
/// BOTH modes are compiled together because the aux slot is keyed on the NEEDLE argument alone:
/// the case flag is a separate binding whose changes do not invalidate this slot, so the cached
/// object must serve either flag value.
///
/// Case-insensitive matching is Unicode SIMPLE case folding (`(?i)`). Versus folding both sides
/// through `to_lowercase`: Greek Σ/σ/ς now match position-independently (needle "ΟΔΟΣ" finds
/// "ΟΔΟΣ.txt", which final-sigma lowercasing got wrong), ſ/s and µ/μ fold together, while İ no
/// longer folds onto plain "i" (it needs full folding, which neither approach does — same as
/// ß≠ss). Matching runs on the raw TEXT bytes, so an out-of-contract non-UTF-8 name is matched
/// bytewise instead of erroring the whole query.
struct NameMatchers {
	sensitive: Regex,
	insensitive: Regex,
}

impl NameMatchers {
	/// Only fails on pathological needles (the compiled-size limit); an escaped literal can
	/// never produce a parse error.
	fn compile(needle: &str) -> Result<Self, regex::Error> {
		let literal = regex::escape(needle);
		Ok(Self {
			sensitive: Regex::new(&literal)?,
			insensitive: Regex::new(&format!("(?i){literal}"))?,
		})
	}

	fn matches(&self, name: &[u8], case_insensitive: bool) -> bool {
		if case_insensitive {
			self.insensitive.is_match(name)
		} else {
			self.sensitive.is_match(name)
		}
	}
}

/// Open the engine's NATIVE read-only connection and register `filen_name_matches` on it (WAL
/// lets it read concurrently with the worker's writer). `NO_MUTEX` is safe because the
/// connection never leaves the engine task; the busy timeout rides out WAL checkpoints by the
/// worker. On wasm the engine never opens this — the wasm VFS supports neither WAL nor a second
/// connection, so reads route to the worker instead (see [`ReadConn`]).
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
pub(in crate::cache) fn open_read_connection(path: &Path) -> rusqlite::Result<Connection> {
	let conn = open_sqlite_with_flags(
		path,
		OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
	)?;
	conn.busy_timeout(Duration::from_millis(5000))?;
	bound_memory(&conn)?;
	// As the worker's connection does (see `CacheState::init_db`).
	keep_plans_across_bindings(&conn)?;
	register_name_matches(&conn)?;
	Ok(conn)
}

/// Register the `filen_name_matches` scalar function on `conn` (re-registering replaces, so this
/// is idempotent). Needed on every connection search queries run against: the engine's own read
/// connection on native, and the WORKER's single connection (which serves [`ReadConn`]
/// queries) on wasm.
pub(in crate::cache) fn register_name_matches(conn: &Connection) -> rusqlite::Result<()> {
	conn.create_scalar_function(
		"filen_name_matches",
		3,
		FunctionFlags::SQLITE_UTF8
			| FunctionFlags::SQLITE_DETERMINISTIC
			| FunctionFlags::SQLITE_INNOCUOUS,
		|ctx| {
			let name = match ctx.get_raw(0) {
				// An items row whose files/dirs companion row is missing (mid-upsert or
				// corrupt): never a match; the explaining event converges it later.
				ValueRef::Null => return Ok(false),
				ValueRef::Text(bytes) => bytes,
				other => {
					return Err(rusqlite::Error::InvalidParameterType(0, other.data_type()));
				}
			};
			if matches!(ctx.get_raw(1), ValueRef::Text(needle) if needle.is_empty()) {
				return Ok(true);
			}
			let case_insensitive: bool = ctx.get(2)?;
			let matchers: Arc<NameMatchers> = ctx.get_or_create_aux(
				1,
				|needle| -> Result<_, Box<dyn std::error::Error + Send + Sync + 'static>> {
					Ok(NameMatchers::compile(needle.as_str()?)?)
				},
			)?;
			Ok(matchers.matches(name, case_insensitive))
		},
	)
}

fn type_filter_param(filter: &CompiledFilter) -> i64 {
	use super::config::SearchItemType;
	match filter.item_type {
		SearchItemType::All => 0,
		SearchItemType::Dir => 1,
		SearchItemType::File => 2,
	}
}

/// One window: scope + filter + order + LIMIT/OFFSET + full hydration, all in one statement.
/// With a needle this scans the scope (substring matches cannot use an index); without one it
/// is bounded by the scope and the window. The sort keeps only the best `range.end` rows, so
/// memory is bounded by the window, not by the match count; the total is
/// [`count_results`]'s, a separate capped count.
pub(super) fn window_results(
	conn: &Connection,
	scope: Scope,
	filter: &CompiledFilter,
	range: &Range<usize>,
) -> rusqlite::Result<Vec<SearchHit>> {
	let limit = i64::try_from(range.end.saturating_sub(range.start)).unwrap_or(i64::MAX);
	let offset = i64::try_from(range.start).unwrap_or(i64::MAX);
	if limit == 0 {
		return Ok(Vec::new());
	}
	let needle = filter.needle.as_deref().unwrap_or("");
	let type_filter = type_filter_param(filter);
	let case_insensitive = !filter.case_sensitive;
	let map_row = |row: &Row<'_>| {
		Ok(SearchHit {
			result: row_to_result(row)?,
			parent_path: row.get::<_, String>(SEARCH_PARENT_PATH)?.into(),
		})
	};
	match scope {
		Scope::Account(root) => conn
			.prepare_cached(SEARCH_WINDOW_ACCOUNT)?
			.query_map(
				params![root, type_filter, needle, case_insensitive, limit, offset],
				map_row,
			)?
			.collect(),
		Scope::Subtree(anchor) => conn
			.prepare_cached(SEARCH_WINDOW_SUBTREE)?
			.query_map(
				params![anchor, type_filter, needle, case_insensitive, limit, offset],
				map_row,
			)?
			.collect(),
		Scope::Children(parent) => conn
			.prepare_cached(SEARCH_WINDOW_CHILDREN)?
			.query_map(
				params![parent, type_filter, needle, case_insensitive, limit, offset],
				map_row,
			)?
			.collect(),
	}
}

/// The match total a window's page already proves, without a count: a page shorter than its
/// range that holds rows, or that starts at the top, ends the result set, so the total is its
/// offset plus its rows. That total is exact, past [`SEARCH_TOTAL_CAP`] too, so it is never less
/// than the rows of the page it comes from. `None` for a full page, and for an empty one past the
/// top, which say nothing about what lies beyond.
pub(super) fn total_from_page(range: &Range<usize>, results: &[SearchHit]) -> Option<usize> {
	let requested = range.end.saturating_sub(range.start);
	let ends_the_set = results.len() < requested && (range.start == 0 || !results.is_empty());
	ends_the_set.then(|| range.start.saturating_add(results.len()))
}

/// The number of matches a page proves exist: its offset plus its rows, or 0 for an empty
/// page, which proves nothing. A capped count below it (a full window wider than
/// [`SEARCH_TOTAL_CAP`]) is raised to it, so a total is never less than the rows it comes with.
fn rows_end(range: &Range<usize>, results: &[SearchHit]) -> usize {
	if results.is_empty() {
		0
	} else {
		range.start.saturating_add(results.len())
	}
}

/// One window plus the match total: the total from the page when it proves one (see
/// [`total_from_page`]), so a needle with fewer matches than the window costs one scan, else from
/// [`count_results`] (same connection, so within a caller's transaction the two agree), raised to
/// the window's last row (see [`rows_end`]).
pub(super) fn window_and_count(
	conn: &Connection,
	scope: Scope,
	filter: &CompiledFilter,
	range: &Range<usize>,
) -> rusqlite::Result<(Vec<SearchHit>, MatchTotal)> {
	let results = window_results(conn, scope, filter, range)?;
	let total = match total_from_page(range, &results) {
		Some(total) => MatchTotal::exact(total),
		None => MatchTotal::counted(
			count_results(conn, scope, filter)?,
			rows_end(range, &results),
		),
	};
	Ok((results, total))
}

/// The match count for the same scope + filter as [`window_results`], counting no further than
/// one match past [`SEARCH_TOTAL_CAP`]: exact up to the cap, `SEARCH_TOTAL_CAP + 1` for "more
/// than the cap". The count stops scanning there, so a common needle on a huge drive costs the
/// cap, not the drive.
pub(super) fn count_results(
	conn: &Connection,
	scope: Scope,
	filter: &CompiledFilter,
) -> rusqlite::Result<usize> {
	let needle = filter.needle.as_deref().unwrap_or("");
	let type_filter = type_filter_param(filter);
	let case_insensitive = !filter.case_sensitive;
	let count_limit =
		i64::try_from(SEARCH_TOTAL_CAP.saturating_add(1)).expect("the cap fits in an i64");
	let count: i64 = match scope {
		// The count SQL computes no path, so it takes no anchor and the account-root uuid is
		// unused here.
		Scope::Account(_) => conn.prepare_cached(SEARCH_COUNT_ACCOUNT)?.query_row(
			params![type_filter, needle, case_insensitive, count_limit],
			|row| row.get(COUNT),
		)?,
		Scope::Subtree(anchor) => conn.prepare_cached(SEARCH_COUNT_SUBTREE)?.query_row(
			params![anchor, type_filter, needle, case_insensitive, count_limit],
			|row| row.get(COUNT),
		)?,
		Scope::Children(parent) => conn.prepare_cached(SEARCH_COUNT_CHILDREN)?.query_row(
			params![parent, type_filter, needle, case_insensitive, count_limit],
			|row| row.get(COUNT),
		)?,
	};
	Ok(usize::try_from(count.max(0)).unwrap_or(usize::MAX))
}

/// The position of `column` in `row`'s result set, for the `FromSqlConversionFailure` payload
/// (which is index-based). Only ever called on an error path, so the name lookup is free in
/// practice; an unresolvable name degrades to 0 rather than masking the real error.
fn column_index(row: &Row<'_>, column: &str) -> usize {
	let stmt: &rusqlite::Statement<'_> = row.as_ref();
	stmt.column_index(column).unwrap_or(0)
}

fn conversion_error(
	row: &Row<'_>,
	column: &str,
	error: impl std::error::Error + Send + Sync + 'static,
) -> rusqlite::Error {
	rusqlite::Error::FromSqlConversionFailure(
		column_index(row, column),
		rusqlite::types::Type::Text,
		Box::new(error),
	)
}

fn timestamp_millis(row: &Row<'_>, column: &str, millis: i64) -> rusqlite::Result<DateTime<Utc>> {
	DateTime::from_timestamp_millis(millis).ok_or_else(|| {
		rusqlite::Error::FromSqlConversionFailure(
			column_index(row, column),
			rusqlite::types::Type::Integer,
			Box::new(rusqlite::types::FromSqlError::OutOfRange(millis)),
		)
	})
}

/// One window-query row → the full result payload, mirroring the column encodings written by
/// `sql/file.rs` / `sql/dir.rs`.
///
/// Every column is read by NAME, so this is independent of the `SELECT` order. Shared with
/// `cache::enumerate` (the sync engine's whole-subtree snapshot projects the SAME columns under
/// the same names).
pub(in crate::cache) fn row_to_result(row: &Row<'_>) -> rusqlite::Result<SearchResult> {
	let uuid: Uuid = row.get(ITEMS_UUID)?;
	let parent: Uuid = row.get(ITEMS_PARENT)?;
	let item_type: i64 = row.get(ITEMS_TYPE)?;
	match item_type {
		2 => {
			let key_str: String = row.get(FILES_KEY)?;
			let key_version: u8 = row.get(FILES_KEY_VERSION)?;
			let key_version = FileEncryptionVersion::try_from(key_version)
				.map_err(|e| conversion_error(row, FILES_KEY_VERSION, e))?;
			let key = FileKey::from_str_with_version(&key_str, key_version)
				.map_err(|e| conversion_error(row, FILES_KEY, e))?;
			let hash = row
				.get::<_, Option<String>>(FILES_HASH)?
				.map(|hex_str| {
					let mut bytes = [0u8; 32];
					hex::decode_to_slice(hex_str, &mut bytes)
						.map_err(|e| conversion_error(row, FILES_HASH, e))?;
					Ok::<_, rusqlite::Error>(Blake3Hash::from(bytes))
				})
				.transpose()?;
			Ok(SearchResult::File(CacheableFile {
				uuid,
				parent,
				stable_uuid: row.get(FILES_STABLE_UUID)?,
				chunks_size: row.get(FILES_CHUNKS_SIZE)?,
				chunks: row.get(FILES_CHUNKS)?,
				favorited: row.get(FILE_FAVORITE)?,
				region: Cow::Owned(row.get::<_, String>(FILES_REGION)?),
				bucket: Cow::Owned(row.get::<_, String>(FILES_BUCKET)?),
				timestamp: timestamp_millis(row, FILE_TIMESTAMP, row.get(FILE_TIMESTAMP)?)?,
				size: row.get(FILES_SIZE)?,
				name: Cow::Owned(row.get::<_, String>(FILE_NAME)?),
				mime: Cow::Owned(row.get::<_, String>(FILES_MIME)?),
				key,
				created: row
					.get::<_, Option<i64>>(FILE_CREATED)?
					.map(|millis| timestamp_millis(row, FILE_CREATED, millis))
					.transpose()?,
				last_modified: timestamp_millis(row, FILES_MODIFIED, row.get(FILES_MODIFIED)?)?,
				hash,
			}))
		}
		1 => Ok(SearchResult::Dir(CacheableDir {
			uuid,
			parent,
			favorited: row.get(DIR_FAVORITE)?,
			color: row
				.get::<_, Option<DirColor<'static>>>(DIRS_COLOR)?
				.unwrap_or_default(),
			timestamp: timestamp_millis(row, DIR_TIMESTAMP, row.get(DIR_TIMESTAMP)?)?,
			name: Cow::Owned(row.get::<_, String>(DIR_NAME)?),
			created: row
				.get::<_, Option<i64>>(DIR_CREATED)?
				.map(|millis| timestamp_millis(row, DIR_CREATED, millis))
				.transpose()?,
		})),
		other => Err(rusqlite::Error::FromSqlConversionFailure(
			column_index(row, ITEMS_TYPE),
			rusqlite::types::Type::Integer,
			Box::new(rusqlite::types::FromSqlError::OutOfRange(other)),
		)),
	}
}

#[cfg(test)]
mod tests;
