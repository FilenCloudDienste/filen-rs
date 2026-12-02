//! [cli-doc] search-queries
//! `search <query>` prints every file and directory under the working directory (or
//! `--working-path`), at any depth, or with `--no-recursive` only those directly in it, whose name
//! contains the query, ignoring case. Names and the
//! query are compared in Unicode NFC, and spaces around the query are ignored. It prints one full
//! path per line, directories first, or with `--json`
//! `{"results": [{"path", "type", "size", "uuid"}], "total", "complete"}`, where only files have a
//! `size`.
//!
//! The search reads a local cache of your drive, which it brings up to date first. It waits for
//! that as long as the cache makes progress, however large the directory is, and prints what the
//! cache holds with a warning that the results may be incomplete (`"complete": false` with
//! `--json`) when no sync of the directory started within 30 seconds, when the sync failed 5 times
//! in a row, or when `--timeout` ran out first. Meanwhile, in a terminal, a line on stderr says
//! what the sync is at, such as downloading the directory's listing or indexing it.
//!
//! Without a query, `search` is interactive in a terminal: results appear as you type, and
//! choosing one goes to that directory, or to the directory of that file.

use std::{
	num::NonZeroUsize,
	pin::pin,
	sync::{Arc, Mutex},
	time::Duration,
};

use crate::{
	CommandResult,
	auth::LazyClient,
	commands::CommandContext,
	docs::DocElement,
	ui::{self, StderrProgress, UI},
	util::RemotePath,
};
use anyhow::{Context, Result, anyhow};
use clap::{Subcommand, ValueEnum};
use filen_sdk_rs::{
	auth::Client,
	cache::{
		CacheMessage, ResyncProgress, SearchConfig, SearchHit, SearchItemType, SearchResult,
		SearchSnapshot,
	},
	fs::HasUUID as _,
};
use filen_types::fs::Uuid;
use inquire::InquireError;
use serde_json::json;
use tokio::{
	sync::mpsc::UnboundedReceiver,
	time::{Instant, MissedTickBehavior},
};

#[derive(Debug, Subcommand)]
pub(crate) enum SearchCommands {
	/// Search for files and directories by name
	Search {
		/// Part of the names to look for, matched ignoring case (without it, search
		/// interactively)
		query: Option<String>,
		/// Only list files, or only directories
		#[arg(long = "type", value_name = "TYPE")]
		item_type: Option<ItemKind>,
		/// Only search the items directly in the working directory, not those in its
		/// subdirectories
		#[arg(long)]
		no_recursive: bool,
		/// Print at most this many results
		#[arg(long, default_value_t = DEFAULT_LIMIT, requires = "query")]
		limit: NonZeroUsize,
		/// Wait at most this many seconds for the search index to sync, then print what it holds
		/// (by default, wait as long as the sync makes progress)
		#[arg(long, value_name = "SECONDS", requires = "query")]
		timeout: Option<u64>,
	},
}

/// The docs' "Accessing Files" section places `search` between browsing and organizing files.
pub(crate) const DOCS: &[DocElement] = &[
	DocElement::DocFragment("search-queries"),
	DocElement::CommandHelp("search"),
];

impl SearchCommands {
	pub(super) async fn execute(self, ctx: CommandContext<'_>) -> Result<CommandResult> {
		let CommandContext {
			ui,
			client,
			working_path,
			..
		} = ctx;
		match self {
			Self::Search {
				query: Some(query),
				item_type,
				no_recursive,
				limit,
				timeout,
			} => {
				let config = search_filter(item_type, no_recursive).with_name(query);
				let timeout = timeout.map(Duration::from_secs);
				search_cmd_non_interactive(ui, client, working_path, config, limit, timeout)
					.await?;
				Ok(CommandResult::default())
			}
			Self::Search {
				query: None,
				item_type,
				no_recursive,
				..
			} => Ok(search_cmd(
				ui,
				client,
				working_path,
				search_filter(item_type, no_recursive),
			)
			.await?
			.unwrap_or_default()),
		}
	}
}

/// The UUID of the directory at `working_path`, which the search looks under.
async fn find_working_dir_uuid(client: &Client, working_path: &RemotePath) -> Result<Uuid> {
	Ok(client
		.find_item_at_path(&working_path.0)
		.await
		.context("Failed to find working directory")?
		.ok_or(anyhow::anyhow!("Working directory not found"))?
		.uuid())
}

pub(crate) async fn search_cmd(
	ui: &mut UI,
	client: &mut LazyClient,
	working_path: &RemotePath,
	filter: SearchConfig,
) -> Result<Option<CommandResult>> {
	let client = client.get(ui).await?;
	let working_dir_uuid = find_working_dir_uuid(client, working_path).await?;

	let (results_tx, mut results_rx) = tokio::sync::mpsc::unbounded_channel();
	let (set_search_query_tx, mut set_search_query_rx) = tokio::sync::mpsc::unbounded_channel();
	let search_autocompleter = SearchAutocomplete {
		set_search_query_tx,
		last_set_query: String::new(),
		results: Arc::new(Mutex::new(SearchAutocompleteResults {
			results: Vec::new(),
			new_results_available: false,
		})),
	};
	let search = client
		.clone()
		// a copy, as each query typed takes the filter again: a few bytes, without a name
		.create_search(working_dir_uuid, filter.clone())
		.await
		.context("Failed to create search")?;
	let callback = Box::new(move |snapshot: SearchSnapshot| {
		if let Err(e) = results_tx.send(
			snapshot
				.results
				.iter()
				.map(|r| r.full_path())
				.collect::<Vec<_>>(),
		) {
			log::error!("Failed to handle search results: {}", e);
		}
	});
	let (_, _search_window_handle) = search.get_range(0..100, callback).await?;
	let mut prompt_task = {
		let search_autocompleter = search_autocompleter.clone();
		let working_path = working_path.clone();
		let prompt_text = if working_path.is_root() {
			String::from("Search globally:")
		} else {
			format!("Search in {}:", working_path)
		};
		ui.ensure_can_prompt(&prompt_text)?;
		let prompt_text = ui.redact_for_replay_testing(prompt_text);
		filen_sdk_rs::runtime::spawn_blocking(move || {
			inquire::Text::new(&prompt_text)
				.with_placeholder("(your query)")
				.with_help_message(
					"Results will appear as you type, ↑↓ to select, enter to navigate, esc to cancel",
				)
				.with_autocomplete(search_autocompleter.clone())
				.prompt_skippable()
		})
	};
	let search_autocompleter = search_autocompleter.clone();
	let result = loop {
		tokio::select! {
			set_search_query_rx = set_search_query_rx.recv() => {
				if let Some(query) = set_search_query_rx {
					search
							.set_config(filter.clone().with_name(query))
							.await?;
				}
			}
			results_rx = results_rx.recv() => {
				if let Some(new_results) = results_rx {
					let mut results = search_autocompleter
						.results
						.lock()
						.map_err(|e| anyhow!("Failed to lock search results mutex: {}", e))?;
					results.results.clear();
					results.results.extend(new_results);
					results.new_results_available = true;
				}
			}
			result = &mut prompt_task => {
				break match result.context("Failed to await prompt task")? {
					// Esc is already `Ok(None)` from `prompt_skippable`; Ctrl-C cancels as well
					Err(InquireError::OperationCanceled | InquireError::OperationInterrupted) => None,
					answer => answer.context("Failed to prompt for search")?,
				};
			}
		}
	};
	let Some(result) = result else {
		return Ok(None);
	};
	let selected_path = working_path.navigate(&result);
	let navigate_to = match client
		.find_item_at_path(&selected_path.0)
		.await
		.context("Failed to find selected item")?
		.ok_or(UI::failure("Selected item not found"))?
	{
		filen_sdk_rs::fs::categories::NonRootFileType::Dir(_) => {
			ui.print_muted(&format!("Navigating to directory: {}", selected_path));
			selected_path
		}
		filen_sdk_rs::fs::categories::NonRootFileType::File(_) => {
			ui.print_muted(&format!(
				"Navigating to parent directory: {}",
				selected_path.parent().0
			));
			selected_path.parent()
		}
		filen_sdk_rs::fs::categories::NonRootFileType::Root(_) => {
			ui.print_muted("Navigating to root directory");
			RemotePath::new("/")
		}
	};
	Ok(Some(CommandResult {
		working_path: Some(navigate_to),
		..Default::default()
	}))
}

#[derive(Clone)]
struct SearchAutocomplete {
	set_search_query_tx: tokio::sync::mpsc::UnboundedSender<String>,
	last_set_query: String,
	results: Arc<Mutex<SearchAutocompleteResults>>,
}
struct SearchAutocompleteResults {
	results: Vec<String>,
	new_results_available: bool,
}

impl inquire::Autocomplete for SearchAutocomplete {
	fn get_suggestions(
		&mut self,
		input: &str,
	) -> std::prelude::v1::Result<Vec<String>, inquire::CustomUserError> {
		if input != self.last_set_query {
			self.set_search_query_tx
				.send(input.to_string())
				.map_err(|e| anyhow!("Failed to send search query: {}", e))?;
			self.last_set_query = input.to_string();
		}
		let mut results = self
			.results
			.lock()
			.map_err(|e| anyhow!("Failed to lock search results mutex: {}", e))?;
		results.new_results_available = false;
		Ok(results.results.clone())
	}

	fn get_completion(
		&mut self,
		_input: &str,
		highlighted_suggestion: Option<String>,
	) -> std::prelude::v1::Result<inquire::autocompletion::Replacement, inquire::CustomUserError> {
		Ok(highlighted_suggestion)
	}

	fn updated_suggestions_available(&mut self, _input: &str) -> bool {
		self.results
			.lock()
			.map(|r| r.new_results_available)
			.unwrap_or(false)
	}
}

pub(crate) async fn search_cmd_non_interactive(
	ui: &mut UI,
	lazy_client: &mut LazyClient,
	working_path: &RemotePath,
	config: SearchConfig,
	limit: NonZeroUsize,
	timeout: Option<Duration>,
) -> Result<()> {
	// An owned handle, so that the cache's status channel can be borrowed from the lazy client
	let client = Arc::clone(lazy_client.get(ui).await?);
	let cache_status = lazy_client
		.get_cache_callback_rx()
		.ok_or(anyhow::anyhow!("Failed to get cache callback receiver"))?;
	// What an earlier command left in the channel is about other resyncs.
	while cache_status.try_recv().is_ok() {}

	let mut line = StageLine::new(ui, working_path);
	let working_dir_uuid = redrawing(find_working_dir_uuid(&client, working_path), || {
		line.redraw()
	})
	.await?;
	line.set(Stage::Sync(SyncState::AwaitingStart));
	let search = redrawing(client.create_search(working_dir_uuid, config), || {
		line.redraw()
	})
	.await
	.context("Failed to create search")?;

	let synced = wait_for_resync(cache_status, search.root_uuid(), timeout, &mut line).await;
	line.set(Stage::Searching);
	// Queried after the resync, so the snapshot holds everything it committed. The window
	// stays open until the results are printed. It holds one result past the limit, which tells
	// whether more match than are printed once the count is past the cap (see `reported_total`).
	let (snapshot, _window) = search
		.get_range(0..limit.get().saturating_add(1), Box::new(|_| {}))
		.await
		.context("Failed to get search results")?;
	// erases the line before the results and warnings are printed
	drop(line);

	let mut found = snapshot
		.results
		.iter()
		.map(|hit| FoundItem::new(working_path, hit))
		.collect::<Vec<_>>();
	let total = reported_total(
		snapshot.total,
		snapshot.total_is_lower_bound,
		found.len(),
		limit.get(),
	);
	found.truncate(limit.get());
	print_found_items(ui, &found, total, synced)?;

	Ok(())
}

/// The match total a search reports: `matches`, or, as a lower bound, at least `matches`, which
/// it shows as "more than `matches - 1`".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ReportedTotal {
	matches: usize,
	lower_bound: bool,
}

/// The match total a search reports when it prints up to `limit` results, from the snapshot's
/// `total` and `total_is_lower_bound` and from `fetched`, the results of a window one longer than
/// `limit`. The cache counts matches only up to
/// [`SEARCH_TOTAL_CAP`](filen_sdk_rs::cache::SEARCH_TOTAL_CAP), so past it the total may be a
/// lower bound: a window that ended within the limit then holds every match, and one past it shows
/// that more match than are printed, reported as at least the larger of the lower bound and
/// `limit + 1`.
fn reported_total(
	total: usize,
	total_is_lower_bound: bool,
	fetched: usize,
	limit: usize,
) -> ReportedTotal {
	if !total_is_lower_bound {
		ReportedTotal {
			matches: total,
			lower_bound: false,
		}
	} else if fetched <= limit {
		ReportedTotal {
			matches: fetched,
			lower_bound: false,
		}
	} else {
		ReportedTotal {
			matches: total.max(fetched),
			lower_bound: true,
		}
	}
}

/// How long a search waits for a sync of the searched directory to start, when the cache is not
/// syncing other directories, before it prints what the cache holds.
const START_WINDOW: Duration = Duration::from_secs(30);

/// After this many syncs of the searched directory in a row that did not converge, a search stops
/// waiting for the cache's next retry.
const MAX_UNCONVERGED_SYNCS: u32 = 5;

/// How often a search redraws its stage line, so that the time spent in a stage keeps counting
/// while the cache reports nothing, as while it decrypts or indexes a large listing.
const REDRAW_INTERVAL: Duration = Duration::from_secs(1);

/// How many results a search prints unless `--limit` says otherwise.
const DEFAULT_LIMIT: NonZeroUsize = NonZeroUsize::new(100_000).expect("is not zero");

/// Which kind of item `search --type` lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum ItemKind {
	File,
	#[value(alias = "directory")]
	Dir,
}

/// What a search with `--type item_type` and `--no-recursive` (or without them) matches, but for
/// the name.
fn search_filter(item_type: Option<ItemKind>, no_recursive: bool) -> SearchConfig {
	SearchConfig::new()
		.with_item_type(search_item_type(item_type))
		.with_recursive(!no_recursive)
}

/// What a search with `--type item_type` (or without it) matches.
fn search_item_type(item_type: Option<ItemKind>) -> SearchItemType {
	match item_type {
		None => SearchItemType::All,
		Some(ItemKind::File) => SearchItemType::File,
		Some(ItemKind::Dir) => SearchItemType::Dir,
	}
}

/// A search result as a search prints it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FoundItem {
	/// The full path, which other commands take as it is.
	path: String,
	kind: FoundKind,
	uuid: Uuid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FoundKind {
	Directory,
	File { size: u64 },
}

impl FoundItem {
	/// `hit` of a search in `working_path`.
	fn new(working_path: &RemotePath, hit: &SearchHit) -> Self {
		let relative = hit.full_path();
		let path = if working_path.is_root() {
			format!("/{relative}")
		} else {
			format!("{working_path}/{relative}")
		};
		let kind = match &hit.result {
			SearchResult::Dir(_) => FoundKind::Directory,
			SearchResult::File(file) => FoundKind::File { size: file.size },
		};
		Self {
			path,
			kind,
			uuid: hit.result.uuid(),
		}
	}

	/// The item's object in `--json` output. Its keys are named as `stat` and `ls --json` name
	/// them.
	fn to_json(&self) -> serde_json::Value {
		match self.kind {
			FoundKind::Directory => json!({
				"path": self.path,
				"type": "directory",
				"uuid": self.uuid,
			}),
			FoundKind::File { size } => json!({
				"path": self.path,
				"type": "file",
				"size": size,
				"uuid": self.uuid,
			}),
		}
	}
}

/// Prints `found`, one path per line or as `{"results", "total", "complete"}` with `--json`,
/// then warns on stderr when they are fewer than the `total` matches or the resync did not
/// finish.
fn print_found_items(
	ui: &mut UI,
	found: &[FoundItem],
	total: ReportedTotal,
	resync: Resync,
) -> Result<()> {
	if ui.json {
		ui.print_json(json!({
			"results": found.iter().map(FoundItem::to_json).collect::<Vec<_>>(),
			"total": total.matches,
			"complete": resync == Resync::Converged,
		}))?;
	} else if found.is_empty() {
		if !ui.is_quiet() {
			ui.print_muted_to_stderr("No items match");
		}
	} else {
		for item in found {
			ui.print(&item.path);
		}
	}
	for warning in search_warnings(resync, found.len(), total) {
		ui.print_warning(&warning);
	}
	Ok(())
}

/// How the wait for the cache to sync the searched directory ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Resync {
	/// A sync of the directory converged: the results are complete.
	Converged,
	/// No sync of the directory started within [`START_WINDOW`].
	NotStarted,
	/// [`MAX_UNCONVERGED_SYNCS`] syncs of the directory in a row did not converge.
	GaveUp,
	/// `--timeout`, here `after`, ran out first.
	TimedOut { after: Duration },
	/// The cache's status channel closed, so no sync can be reported any more.
	StatusClosed,
}

/// Where the cache's syncs stand for a search, read from its status messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SyncState {
	/// No sync is running: the search waits for one of its directory to start.
	AwaitingStart,
	/// A sync of the searched directory did not converge, and the search waits for the cache to
	/// start the next one, the `attempt`th in a row.
	AwaitingRetry { attempt: u32 },
	/// A sync of other directories is running. A sync of the searched one cannot start before it
	/// ends, since the cache runs one at a time.
	OthersSyncing,
	/// A sync of the searched directory started, and waits for the drive lock and the server.
	Started,
	/// The sync downloads a directory's listing: `downloaded` bytes, of `total` when the server
	/// said how many.
	Downloading {
		listing: ListingOf,
		downloaded: u64,
		total: Option<u64>,
	},
	/// The sync downloaded a directory's listing and decrypts it.
	Decrypting { listing: ListingOf },
	/// The sync writes the listings into the cache.
	Indexing,
}

/// Which listing a sync downloads, when it lists more than one directory (the searched one and
/// the cache's other sync roots).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ListingOf {
	/// The only directory the sync lists.
	Single,
	/// The `number`th of `count` directories, from 1.
	Numbered { number: usize, count: usize },
}

impl SyncState {
	/// Whether a sync of the searched directory is running.
	fn syncs_root(self) -> bool {
		match self {
			Self::Started | Self::Downloading { .. } | Self::Decrypting { .. } | Self::Indexing => {
				true
			}
			Self::AwaitingStart | Self::AwaitingRetry { .. } | Self::OthersSyncing => false,
		}
	}

	/// The state of a sync that has downloaded `downloaded` bytes of the `root_index`th of
	/// `root_count` listings, of `total` bytes if the server said: once all are in, it decrypts
	/// them.
	fn listing(root_index: usize, root_count: usize, downloaded: u64, total: Option<u64>) -> Self {
		let listing = if root_count > 1 {
			ListingOf::Numbered {
				number: root_index.saturating_add(1),
				count: root_count,
			}
		} else {
			ListingOf::Single
		};
		if total == Some(downloaded) {
			Self::Decrypting { listing }
		} else {
			Self::Downloading {
				listing,
				downloaded,
				total,
			}
		}
	}
}

/// Follows the cache's syncs of the directory a search looks under.
#[derive(Debug)]
struct SyncWatch {
	root: Uuid,
	state: SyncState,
	/// The syncs of `root` in a row that ended without converging.
	unconverged: u32,
	/// The syncs of other directories that started.
	others_started: u32,
}

impl SyncWatch {
	fn new(root: Uuid) -> Self {
		Self {
			root,
			state: SyncState::AwaitingStart,
			unconverged: 0,
			others_started: 0,
		}
	}

	/// Whether the search waits for a sync of `root` to start within [`START_WINDOW`].
	///
	/// A sync relists every directory the cache syncs (see [`ResyncProgress`]), so only one that
	/// was already running when the search registered `root` can leave it out while a sync of it
	/// is still due: the window waits for that one to end. A sync of other directories after it
	/// means that `root` needed none (see [`wait_for_resync`]), so the window runs on through it,
	/// and a cache that keeps syncing other directories cannot hold the search forever.
	fn start_window_runs(&self) -> bool {
		match self.state {
			SyncState::AwaitingStart | SyncState::AwaitingRetry { .. } => true,
			SyncState::OthersSyncing => self.others_started > 1,
			SyncState::Started
			| SyncState::Downloading { .. }
			| SyncState::Decrypting { .. }
			| SyncState::Indexing => false,
		}
	}

	/// Takes in `message`, and tells how the wait ended if it did.
	fn observe(&mut self, message: &CacheMessage) -> Option<Resync> {
		let CacheMessage::ResyncProgress(progress) = message else {
			// errors (which the cache retries) and deleted roots
			log::debug!("Cache status during a search: {message:?}");
			return None;
		};
		match progress {
			ResyncProgress::Started { roots } => {
				self.state = if roots.contains(&self.root) {
					SyncState::Started
				} else {
					self.others_started = self.others_started.saturating_add(1);
					SyncState::OthersSyncing
				};
			}
			ResyncProgress::Listing {
				root,
				root_index,
				root_count,
				bytes_downloaded,
				total_bytes,
			} => {
				// A listing of the searched directory shows that its sync runs even if its `Started`
				// was lost, as status messages can be under load.
				if self.state.syncs_root() || *root == self.root {
					self.state = SyncState::listing(
						*root_index,
						*root_count,
						*bytes_downloaded,
						*total_bytes,
					);
				}
			}
			ResyncProgress::Applying => {
				if self.state.syncs_root() {
					self.state = SyncState::Indexing;
				}
			}
			ResyncProgress::Finished { converged } => {
				let ours = self.state.syncs_root();
				self.state = SyncState::AwaitingStart;
				if ours && *converged {
					return Some(Resync::Converged);
				}
				if ours {
					// The cache retries a sync that did not converge, as when another device held
					// the drive lock.
					self.unconverged += 1;
					if self.unconverged >= MAX_UNCONVERGED_SYNCS {
						return Some(Resync::GaveUp);
					}
					self.state = SyncState::AwaitingRetry {
						attempt: self.unconverged + 1,
					};
				}
			}
		}
		None
	}
}

/// Waits until the cache reports a sync of `root` that converged. Once one has started, the wait
/// has no deadline of its own, as a large drive takes as long as it takes to list, but it ends
/// when no sync of `root` starts within [`START_WINDOW`] of the cache going idle (at the start,
/// after a sync of other directories that was running then, or after one of `root` that did not
/// converge and that the cache retries; later syncs of other directories do not stop the window,
/// see [`SyncWatch::start_window_runs`]), when [`MAX_UNCONVERGED_SYNCS`] syncs of `root` in a row did not converge, and
/// after `timeout`, if given.
///
/// A root that is already an active sync root of the cache, or lies below one, is registered
/// without a sync, so no progress arrives and the wait runs out the start window, then reports the
/// results as possibly incomplete although they are not: the cache does not say that a
/// registration needed no sync. A one-off search is the only registration in its process, but in
/// the REPL one an earlier command left, if still active, has this effect. Ctrl-C cancels the
/// wait, as it cancels every command ([`crate::interrupt::cancellable`]).
///
/// The cache's status messages are lossy. If the end of a running sync of `root` is lost, the wait
/// goes on until the cache's next sync, `timeout` or Ctrl-C, as no message says that the sync
/// ended.
///
/// `line` shows the sync's stage as it goes.
async fn wait_for_resync(
	cache_status: &mut UnboundedReceiver<CacheMessage>,
	root: Uuid,
	timeout: Option<Duration>,
	line: &mut StageLine<'_>,
) -> Resync {
	let now = Instant::now();
	// a timeout too long to reach is none
	let deadline =
		timeout.and_then(|after| Some((now.checked_add(after)?, Resync::TimedOut { after })));
	let mut start_by = Some(now + START_WINDOW);
	let mut watch = SyncWatch::new(root);
	let mut redraws = tokio::time::interval(REDRAW_INTERVAL);
	redraws.set_missed_tick_behavior(MissedTickBehavior::Skip);
	loop {
		tokio::select! {
			// messages already queued count before a deadline that passed meanwhile
			biased;
			message = cache_status.recv() => {
				let Some(message) = message else {
					log::warn!("The cache's status channel closed during a search");
					return Resync::StatusClosed;
				};
				let window_ran = watch.start_window_runs();
				if let Some(resync) = watch.observe(&message) {
					return resync;
				}
				line.set(Stage::Sync(watch.state));
				start_by = match (window_ran, watch.start_window_runs()) {
					(_, false) => None,
					(false, true) => Some(Instant::now() + START_WINDOW),
					(true, true) => start_by,
				};
			}
			resync = alarm(deadline) => return resync,
			resync = alarm(start_by.map(|at| (at, Resync::NotStarted))) => return resync,
			_ = redraws.tick() => line.redraw(),
		}
	}
}

/// Runs `work`, calling `redraw` every [`REDRAW_INTERVAL`] meanwhile, so that a stage line shows
/// the time spent in a step the cache reports nothing about, as finding the directory or opening
/// the search index.
async fn redrawing<T>(work: impl Future<Output = T>, redraw: impl Fn()) -> T {
	let mut redraws = tokio::time::interval(REDRAW_INTERVAL);
	redraws.set_missed_tick_behavior(MissedTickBehavior::Skip);
	let mut work = pin!(work);
	loop {
		tokio::select! {
			biased;
			output = &mut work => return output,
			_ = redraws.tick() => redraw(),
		}
	}
}

/// Sleeps until the alarm's instant and returns its value, or sleeps forever without an alarm.
async fn alarm<T>(alarm: Option<(Instant, T)>) -> T {
	match alarm {
		Some((at, value)) => {
			tokio::time::sleep_until(at).await;
			value
		}
		None => std::future::pending().await,
	}
}

/// What a search is doing, as its stage line shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
	/// Looking up the directory to search in.
	Finding,
	/// Waiting for the cache to sync it.
	Sync(SyncState),
	/// Querying the cache.
	Searching,
}

impl Stage {
	/// Whether `self` goes on with the step `before` was at, as a download that got further, so
	/// that the time spent in it keeps counting.
	fn continues(self, before: Self) -> bool {
		match (self, before) {
			(
				Self::Sync(SyncState::Downloading { listing, .. }),
				Self::Sync(SyncState::Downloading {
					listing: listing_before,
					..
				}),
			) => listing == listing_before,
			_ => self == before,
		}
	}
}

/// The stage line's text for `stage` of a search in `working_path`, which it has been at for
/// `elapsed`.
fn stage_text(stage: Stage, working_path: &RemotePath, elapsed: Duration) -> String {
	let text = match stage {
		Stage::Finding => format!("Finding {working_path}"),
		Stage::Sync(state) => sync_text(state),
		Stage::Searching => "Searching".to_owned(),
	};
	let seconds = elapsed.as_secs();
	match seconds {
		0 => text,
		1..60 => format!("{text}, {seconds}s"),
		_ => format!("{text}, {}m {:02}s", seconds / 60, seconds % 60),
	}
}

/// What the stage line says about the cache's sync in `state`.
fn sync_text(state: SyncState) -> String {
	match state {
		SyncState::AwaitingStart => "Opening the search index".to_owned(),
		SyncState::AwaitingRetry { attempt } => {
			format!("Sync did not finish, retrying (attempt {attempt} of {MAX_UNCONVERGED_SYNCS})")
		}
		SyncState::OthersSyncing => "Waiting for the index to finish other folders".to_owned(),
		SyncState::Started => "Waiting for the server".to_owned(),
		SyncState::Downloading {
			listing,
			downloaded,
			total,
		} => {
			let amount = match total {
				Some(total) if total > 0 => format!(
					"{} of {} ({}%)",
					ui::format_size(downloaded),
					ui::format_size(total),
					(u128::from(downloaded) * 100 / u128::from(total)).min(100)
				),
				_ => ui::format_size(downloaded),
			};
			format!("Downloading {}: {amount}", listing_name(listing))
		}
		SyncState::Decrypting { listing } => format!("Decrypting {}", listing_name(listing)),
		SyncState::Indexing => "Indexing".to_owned(),
	}
}

/// How the stage line names `listing`.
fn listing_name(listing: ListingOf) -> String {
	match listing {
		ListingOf::Single => "the folder listing".to_owned(),
		ListingOf::Numbered { number, count } => format!("folder listing {number} of {count}"),
	}
}

/// The line on stderr that says which [`Stage`] a search is at, and for how long, shown only to a
/// person at a terminal (see [`StderrProgress`]). Dropping it erases it, so that the results, or
/// the error of a search that failed or was cancelled, start on a clean row.
struct StageLine<'a> {
	progress: StderrProgress,
	working_path: &'a RemotePath,
	stage: Stage,
	/// When the search got to the step `stage` is at.
	since: Instant,
}

impl<'a> StageLine<'a> {
	/// The line of a search in `working_path`, which starts by finding it.
	fn new(ui: &UI, working_path: &'a RemotePath) -> Self {
		let line = Self {
			progress: StderrProgress::new(ui),
			working_path,
			stage: Stage::Finding,
			since: Instant::now(),
		};
		line.redraw();
		line
	}

	/// Shows `stage`, counting its time from now unless it goes on with the step before.
	fn set(&mut self, stage: Stage) {
		if !stage.continues(self.stage) {
			self.since = Instant::now();
		}
		self.stage = stage;
		self.redraw();
	}

	/// Draws the line again, with the time spent in the stage so far.
	fn redraw(&self) {
		self.progress.draw(&stage_text(
			self.stage,
			self.working_path,
			self.since.elapsed(),
		));
	}
}

impl Drop for StageLine<'_> {
	fn drop(&mut self) {
		self.progress.end();
	}
}

/// Why the results of a search whose wait for the cache ended as `resync` may be incomplete, if
/// they may be.
fn incomplete_because(resync: Resync) -> Option<String> {
	match resync {
		Resync::Converged => None,
		Resync::NotStarted => Some(format!(
			"The search index did not start syncing within {} seconds",
			START_WINDOW.as_secs()
		)),
		Resync::GaveUp => Some(format!(
			"The search index failed to sync {MAX_UNCONVERGED_SYNCS} times in a row"
		)),
		Resync::TimedOut { after } => Some(format!(
			"The search index did not finish syncing within the --timeout of {} seconds",
			after.as_secs()
		)),
		Resync::StatusClosed => {
			Some("The search index stopped reporting how its sync goes".to_owned())
		}
	}
}

/// What a search says on stderr about the results it printed: `shown` of `total` matches.
fn search_warnings(resync: Resync, shown: usize, total: ReportedTotal) -> Vec<String> {
	let mut warnings = Vec::new();
	if let Some(why) = incomplete_because(resync) {
		warnings.push(format!("{why}, so results may be incomplete"));
	}
	let ReportedTotal {
		matches,
		lower_bound,
	} = total;
	if matches > shown && lower_bound {
		warnings.push(format!(
			"Showing {shown} of more than {} results. Use --limit to show more",
			matches - 1
		));
	} else if matches > shown {
		warnings.push(format!(
			"Showing {shown} of {matches} results. Use --limit to show more"
		));
	}
	warnings
}

#[cfg(test)]
mod tests {
	use std::cell::Cell;

	use clap::Parser;
	use tokio::sync::mpsc::unbounded_channel;

	use super::*;
	use crate::ui::test_support::Printed;

	const ROOT: Uuid = Uuid::from_u128(1);
	const OTHER_ROOT: Uuid = Uuid::from_u128(2);

	fn started(roots: &[Uuid]) -> CacheMessage {
		CacheMessage::ResyncProgress(ResyncProgress::Started {
			roots: roots.to_vec(),
		})
	}

	fn finished(converged: bool) -> CacheMessage {
		CacheMessage::ResyncProgress(ResyncProgress::Finished { converged })
	}

	fn listing(downloaded: u64) -> CacheMessage {
		listing_of(ROOT, (0, 1), downloaded, None)
	}

	/// The listing progress of `root`, the `index.0`th of `index.1` roots from 0.
	fn listing_of(
		root: Uuid,
		(root_index, root_count): (usize, usize),
		downloaded: u64,
		total: Option<u64>,
	) -> CacheMessage {
		CacheMessage::ResyncProgress(ResyncProgress::Listing {
			root,
			root_index,
			root_count,
			bytes_downloaded: downloaded,
			total_bytes: total,
		})
	}

	fn applying() -> CacheMessage {
		CacheMessage::ResyncProgress(ResyncProgress::Applying)
	}

	/// The sync state a search watching [`ROOT`] is in after each of `messages`.
	fn states_after(messages: impl IntoIterator<Item = CacheMessage>) -> Vec<SyncState> {
		let mut watch = SyncWatch::new(ROOT);
		messages
			.into_iter()
			.map(|message| {
				assert_eq!(watch.observe(&message), None, "{message:?}");
				watch.state
			})
			.collect()
	}

	#[test]
	fn a_resync_of_the_searched_directory_goes_through_its_stages() {
		assert_eq!(
			states_after([
				started(&[ROOT]),
				listing_of(ROOT, (0, 1), 1, Some(4)),
				listing_of(ROOT, (0, 1), 4, Some(4)),
				applying(),
			]),
			[
				SyncState::Started,
				SyncState::Downloading {
					listing: ListingOf::Single,
					downloaded: 1,
					total: Some(4)
				},
				SyncState::Decrypting {
					listing: ListingOf::Single
				},
				SyncState::Indexing,
			]
		);
	}

	#[test]
	fn a_listing_without_a_total_is_still_downloading() {
		assert_eq!(
			states_after([started(&[ROOT]), listing_of(ROOT, (0, 1), 5, None)]),
			[
				SyncState::Started,
				SyncState::Downloading {
					listing: ListingOf::Single,
					downloaded: 5,
					total: None
				},
			]
		);
	}

	#[test]
	fn a_resync_of_several_directories_numbers_their_listings() {
		assert_eq!(
			states_after([
				started(&[OTHER_ROOT, ROOT]),
				listing_of(OTHER_ROOT, (0, 2), 1, Some(2)),
				listing_of(ROOT, (1, 2), 3, Some(3)),
			]),
			[
				SyncState::Started,
				SyncState::Downloading {
					listing: ListingOf::Numbered {
						number: 1,
						count: 2
					},
					downloaded: 1,
					total: Some(2)
				},
				SyncState::Decrypting {
					listing: ListingOf::Numbered {
						number: 2,
						count: 2
					}
				},
			]
		);
	}

	#[test]
	fn a_resync_of_other_directories_is_waited_out() {
		assert_eq!(
			states_after([
				started(&[OTHER_ROOT]),
				listing_of(OTHER_ROOT, (0, 1), 1, Some(2)),
				applying(),
				finished(true),
			]),
			[
				SyncState::OthersSyncing,
				SyncState::OthersSyncing,
				SyncState::OthersSyncing,
				SyncState::AwaitingStart,
			]
		);
	}

	#[test]
	fn a_resync_that_did_not_converge_awaits_the_next_attempt() {
		assert_eq!(
			states_after([
				started(&[ROOT]),
				finished(false),
				started(&[ROOT]),
				finished(false)
			]),
			[
				SyncState::Started,
				SyncState::AwaitingRetry { attempt: 2 },
				SyncState::Started,
				SyncState::AwaitingRetry { attempt: 3 },
			]
		);
	}

	#[test]
	fn a_listing_of_the_searched_directory_shows_its_resync_runs_without_its_start() {
		assert_eq!(
			states_after([listing(7), applying()]),
			[
				SyncState::Downloading {
					listing: ListingOf::Single,
					downloaded: 7,
					total: None
				},
				SyncState::Indexing,
			]
		);
	}

	/// The stage line's text for `state` in `/dir`, at a stage just begun.
	fn sync_line(state: SyncState) -> String {
		stage_text(Stage::Sync(state), &RemotePath::new("/dir"), Duration::ZERO)
	}

	#[test]
	fn the_stage_line_names_each_stage() {
		let path = RemotePath::new("/dir");
		assert_eq!(
			stage_text(Stage::Finding, &path, Duration::ZERO),
			"Finding /dir"
		);
		assert_eq!(
			sync_line(SyncState::AwaitingStart),
			"Opening the search index"
		);
		assert_eq!(
			sync_line(SyncState::OthersSyncing),
			"Waiting for the index to finish other folders"
		);
		assert_eq!(sync_line(SyncState::Started), "Waiting for the server");
		assert_eq!(
			sync_line(SyncState::Decrypting {
				listing: ListingOf::Single
			}),
			"Decrypting the folder listing"
		);
		assert_eq!(sync_line(SyncState::Indexing), "Indexing");
		assert_eq!(
			sync_line(SyncState::AwaitingRetry { attempt: 2 }),
			"Sync did not finish, retrying (attempt 2 of 5)"
		);
		assert_eq!(
			stage_text(Stage::Searching, &path, Duration::ZERO),
			"Searching"
		);
	}

	#[test]
	fn a_download_shows_how_much_of_its_total_arrived() {
		assert_eq!(
			sync_line(SyncState::Downloading {
				listing: ListingOf::Single,
				downloaded: 3 * 1024 * 1024,
				total: Some(10 * 1024 * 1024)
			}),
			"Downloading the folder listing: 3 MiB of 10 MiB (30%)"
		);
	}

	#[test]
	fn a_download_without_a_total_shows_how_much_arrived() {
		assert_eq!(
			sync_line(SyncState::Downloading {
				listing: ListingOf::Single,
				downloaded: 1536,
				total: None
			}),
			"Downloading the folder listing: 1.50 KiB"
		);
	}

	#[test]
	fn a_download_of_one_of_several_listings_says_which() {
		let listing = ListingOf::Numbered {
			number: 2,
			count: 3,
		};

		assert_eq!(
			sync_line(SyncState::Downloading {
				listing,
				downloaded: 0,
				total: Some(2048)
			}),
			"Downloading folder listing 2 of 3: 0 B of 2 KiB (0%)"
		);
		assert_eq!(
			sync_line(SyncState::Decrypting { listing }),
			"Decrypting folder listing 2 of 3"
		);
	}

	#[test]
	fn the_stage_line_counts_the_time_in_the_stage() {
		let path = RemotePath::new("/dir");
		let at = |elapsed| stage_text(Stage::Searching, &path, Duration::from_secs(elapsed));

		assert_eq!(at(0), "Searching");
		assert_eq!(at(1), "Searching, 1s");
		assert_eq!(at(59), "Searching, 59s");
		assert_eq!(at(60), "Searching, 1m 00s");
		assert_eq!(at(3725), "Searching, 62m 05s");
	}

	fn downloading(listing: ListingOf, downloaded: u64) -> Stage {
		Stage::Sync(SyncState::Downloading {
			listing,
			downloaded,
			total: None,
		})
	}

	#[tokio::test(start_paused = true)]
	async fn a_step_the_cache_reports_nothing_about_is_redrawn_every_second() {
		let redraws = Cell::new(0);
		let output = redrawing(
			async {
				tokio::time::sleep(Duration::from_millis(3500)).await;
				7
			},
			|| redraws.set(redraws.get() + 1),
		)
		.await;

		assert_eq!((output, redraws.get()), (7, 4));
	}

	#[test]
	fn a_download_getting_further_goes_on_with_its_stage() {
		assert!(downloading(ListingOf::Single, 2).continues(downloading(ListingOf::Single, 1)));
	}

	#[test]
	fn the_download_of_the_next_listing_is_a_new_stage() {
		let listing = |number| ListingOf::Numbered { number, count: 2 };

		assert!(!downloading(listing(2), 0).continues(downloading(listing(1), 9)));
	}

	#[test]
	fn a_download_after_the_wait_for_the_server_is_a_new_stage() {
		assert!(!downloading(ListingOf::Single, 0).continues(Stage::Sync(SyncState::Started)));
	}

	#[tokio::test(start_paused = true)]
	async fn the_time_in_a_stage_counts_from_when_it_began() {
		let path = RemotePath::new("/dir");
		let mut line = StageLine::new(&Printed::default().ui(), &path);
		tokio::time::advance(Duration::from_secs(5)).await;
		line.set(downloading(ListingOf::Single, 1));
		tokio::time::advance(Duration::from_secs(3)).await;
		line.set(downloading(ListingOf::Single, 2));

		assert_eq!(line.since.elapsed(), Duration::from_secs(3));
	}

	/// How [`wait_for_resync`] with `timeout` ends, and after how long, when the cache sends each
	/// of `messages` after its delay (counted from the message before). Those without a delay at
	/// the start are queued before the wait starts. The status channel stays open after the last
	/// one.
	async fn wait_with(
		messages: Vec<(Duration, CacheMessage)>,
		timeout: Option<Duration>,
	) -> (Resync, Duration) {
		let (sender, mut receiver) = unbounded_channel();
		let mut messages = messages.into_iter().peekable();
		while let Some((_, message)) = messages.next_if(|(delay, _)| delay.is_zero()) {
			sender.send(message).unwrap();
		}
		let cache = tokio::spawn(async move {
			for (delay, message) in messages {
				tokio::time::sleep(delay).await;
				sender.send(message).unwrap();
			}
			// keeps the channel open while the wait goes on
			std::future::pending::<()>().await;
		});
		let path = RemotePath::new("/");
		let mut line = StageLine::new(&Printed::default().ui(), &path);
		let start = Instant::now();
		let resync = wait_for_resync(&mut receiver, ROOT, timeout, &mut line).await;
		cache.abort();
		(resync, start.elapsed())
	}

	/// `messages` sent at once.
	fn at_once(messages: impl IntoIterator<Item = CacheMessage>) -> Vec<(Duration, CacheMessage)> {
		messages
			.into_iter()
			.map(|message| (Duration::ZERO, message))
			.collect()
	}

	const HOUR: Duration = Duration::from_secs(3600);

	#[tokio::test(start_paused = true)]
	async fn a_converged_resync_of_the_searched_directory_ends_the_wait() {
		assert_eq!(
			wait_with(
				at_once([started(&[OTHER_ROOT, ROOT]), finished(true)]),
				None
			)
			.await,
			(Resync::Converged, Duration::ZERO)
		);
	}

	#[tokio::test(start_paused = true)]
	async fn a_resync_of_the_searched_directory_is_waited_for_however_long_it_takes() {
		assert_eq!(
			wait_with(
				vec![
					(Duration::ZERO, started(&[ROOT])),
					(HOUR, listing(1)),
					(HOUR, finished(true)),
				],
				None
			)
			.await,
			(Resync::Converged, 2 * HOUR)
		);
	}

	#[tokio::test(start_paused = true)]
	async fn no_resync_starting_within_the_start_window_ends_the_wait() {
		assert_eq!(
			wait_with(Vec::new(), None).await,
			(Resync::NotStarted, Duration::from_secs(30))
		);
	}

	#[tokio::test(start_paused = true)]
	async fn a_resync_starting_within_the_start_window_is_waited_for() {
		assert_eq!(
			wait_with(
				vec![
					(Duration::from_secs(29), started(&[ROOT])),
					(HOUR, finished(true)),
				],
				None
			)
			.await,
			(Resync::Converged, Duration::from_secs(29) + HOUR)
		);
	}

	#[tokio::test(start_paused = true)]
	async fn a_resync_of_other_directories_does_not_end_the_wait() {
		assert_eq!(
			wait_with(at_once([started(&[OTHER_ROOT]), finished(true)]), None).await,
			(Resync::NotStarted, Duration::from_secs(30))
		);
	}

	#[tokio::test(start_paused = true)]
	async fn the_start_window_waits_for_a_resync_of_other_directories_to_end() {
		assert_eq!(
			wait_with(
				vec![
					(Duration::ZERO, started(&[OTHER_ROOT])),
					(HOUR, finished(true)),
					(Duration::from_secs(29), started(&[ROOT])),
					(Duration::ZERO, finished(true)),
				],
				None
			)
			.await,
			(Resync::Converged, HOUR + Duration::from_secs(29))
		);
	}

	#[tokio::test(start_paused = true)]
	async fn later_resyncs_of_other_directories_do_not_hold_the_start_window() {
		let thirty = Duration::from_secs(30);
		let eight = Duration::from_secs(8);

		assert_eq!(
			wait_with(
				vec![
					(Duration::ZERO, started(&[OTHER_ROOT])),
					(HOUR, finished(true)),
					(eight, started(&[OTHER_ROOT])),
					(eight, finished(false)),
					(eight, started(&[OTHER_ROOT])),
					(eight, finished(false)),
					(eight, started(&[OTHER_ROOT])),
				],
				Some(2 * HOUR)
			)
			.await,
			(Resync::NotStarted, HOUR + thirty)
		);
	}

	#[tokio::test(start_paused = true)]
	async fn a_resync_that_did_not_converge_is_waited_out_for_its_retry() {
		assert_eq!(
			wait_with(
				vec![
					(Duration::ZERO, started(&[ROOT])),
					(Duration::from_secs(20), finished(false)),
					(Duration::from_secs(29), started(&[ROOT])),
					(Duration::ZERO, finished(true)),
				],
				None
			)
			.await,
			(Resync::Converged, Duration::from_secs(49))
		);
	}

	#[tokio::test(start_paused = true)]
	async fn a_retry_that_does_not_start_within_the_start_window_ends_the_wait() {
		assert_eq!(
			wait_with(
				vec![
					(Duration::ZERO, started(&[ROOT])),
					(Duration::from_secs(20), finished(false)),
				],
				None
			)
			.await,
			(Resync::NotStarted, Duration::from_secs(50))
		);
	}

	#[tokio::test(start_paused = true)]
	async fn five_resyncs_in_a_row_that_did_not_converge_end_the_wait() {
		let failures = (0..5).flat_map(|_| [started(&[ROOT]), finished(false)]);

		assert_eq!(
			wait_with(at_once(failures), None).await,
			(Resync::GaveUp, Duration::ZERO)
		);
	}

	#[tokio::test(start_paused = true)]
	async fn a_resync_converging_after_four_that_did_not_ends_the_wait_complete() {
		let messages = (0..4)
			.flat_map(|_| [started(&[ROOT]), finished(false)])
			.chain([started(&[ROOT]), finished(true)]);

		assert_eq!(
			wait_with(at_once(messages), None).await,
			(Resync::Converged, Duration::ZERO)
		);
	}

	#[tokio::test(start_paused = true)]
	async fn the_timeout_ends_a_running_resync() {
		let timeout = Duration::from_secs(10);

		assert_eq!(
			wait_with(at_once([started(&[ROOT])]), Some(timeout)).await,
			(Resync::TimedOut { after: timeout }, timeout)
		);
	}

	#[tokio::test(start_paused = true)]
	async fn the_timeout_ends_the_wait_before_the_start_window() {
		let timeout = Duration::from_secs(5);

		assert_eq!(
			wait_with(Vec::new(), Some(timeout)).await,
			(Resync::TimedOut { after: timeout }, timeout)
		);
	}

	#[tokio::test(start_paused = true)]
	async fn a_timeout_too_long_to_reach_sets_no_deadline() {
		assert_eq!(
			wait_with(
				vec![(Duration::ZERO, started(&[ROOT])), (HOUR, finished(true)),],
				Some(Duration::from_secs(u64::MAX))
			)
			.await,
			(Resync::Converged, HOUR)
		);
	}

	#[tokio::test(start_paused = true)]
	async fn a_converged_resync_already_reported_wins_over_a_zero_timeout() {
		assert_eq!(
			wait_with(
				at_once([started(&[ROOT]), finished(true)]),
				Some(Duration::ZERO)
			)
			.await,
			(Resync::Converged, Duration::ZERO)
		);
	}

	#[tokio::test(start_paused = true)]
	async fn a_resync_finishing_without_its_start_is_not_the_searched_directorys() {
		assert_eq!(
			wait_with(at_once([finished(true)]), None).await,
			(Resync::NotStarted, Duration::from_secs(30))
		);
	}

	#[tokio::test(start_paused = true)]
	async fn a_closed_status_channel_ends_the_wait() {
		let (sender, mut receiver) = unbounded_channel();
		drop(sender);
		let path = RemotePath::new("/");
		let mut line = StageLine::new(&Printed::default().ui(), &path);

		assert_eq!(
			wait_for_resync(&mut receiver, ROOT, None, &mut line).await,
			Resync::StatusClosed
		);
	}

	fn exact(matches: usize) -> ReportedTotal {
		ReportedTotal {
			matches,
			lower_bound: false,
		}
	}

	fn at_least(matches: usize) -> ReportedTotal {
		ReportedTotal {
			matches,
			lower_bound: true,
		}
	}

	#[test]
	fn all_results_of_a_converged_resync_need_no_warning() {
		assert_eq!(
			search_warnings(Resync::Converged, 3, exact(3)),
			Vec::<String>::new()
		);
	}

	#[test]
	fn more_results_than_the_limit_are_warned_about() {
		assert_eq!(
			search_warnings(Resync::Converged, 3, exact(4)),
			["Showing 3 of 4 results. Use --limit to show more"]
		);
	}

	#[test]
	fn a_total_past_the_cache_count_cap_is_warned_about_as_more_than_the_cap() {
		assert_eq!(
			search_warnings(Resync::Converged, 100, at_least(10_001)),
			["Showing 100 of more than 10000 results. Use --limit to show more"]
		);
	}

	#[test]
	fn an_exact_total_past_the_cap_is_warned_about_as_counted() {
		assert_eq!(
			search_warnings(Resync::Converged, 100, exact(10_050)),
			["Showing 100 of 10050 results. Use --limit to show more"]
		);
	}

	#[test]
	fn a_total_below_the_cap_is_reported_as_counted() {
		assert_eq!(reported_total(4, false, 4, 3), exact(4));
	}

	#[test]
	fn an_exact_total_at_the_cap_is_reported_as_counted() {
		assert_eq!(reported_total(10_000, false, 101, 100), exact(10_000));
	}

	#[test]
	fn an_exact_total_past_the_cap_is_reported_as_counted() {
		assert_eq!(reported_total(10_001, false, 101, 100), exact(10_001));
	}

	#[test]
	fn a_short_window_past_the_cap_reports_every_match_it_holds() {
		assert_eq!(reported_total(10_001, true, 50_000, 100_000), exact(50_000));
	}

	#[test]
	fn a_window_past_the_cap_holding_exactly_the_limit_reports_an_exact_count() {
		let total = reported_total(10_001, true, 20_000, 20_000);
		assert_eq!(total, exact(20_000));
		assert!(search_warnings(Resync::Converged, 20_000, total).is_empty());
	}

	#[test]
	fn a_window_past_the_limit_and_the_cap_reports_a_lower_bound() {
		assert_eq!(reported_total(10_001, true, 101, 100), at_least(10_001));
		assert_eq!(
			reported_total(10_001, true, 100_001, 100_000),
			at_least(100_001)
		);
	}

	#[test]
	fn a_lower_bound_past_the_window_is_warned_about_as_more_than_the_window() {
		assert_eq!(
			search_warnings(Resync::Converged, 100_000, at_least(100_001)),
			["Showing 100000 of more than 100000 results. Use --limit to show more"]
		);
	}

	#[test]
	fn a_resync_that_did_not_start_is_warned_about() {
		assert_eq!(
			search_warnings(Resync::NotStarted, 1, exact(2)),
			[
				"The search index did not start syncing within 30 seconds, so results may be \
				 incomplete",
				"Showing 1 of 2 results. Use --limit to show more"
			]
		);
	}

	#[test]
	fn a_resync_given_up_on_is_warned_about() {
		assert_eq!(
			search_warnings(Resync::GaveUp, 0, exact(0)),
			["The search index failed to sync 5 times in a row, so results may be incomplete"]
		);
	}

	#[test]
	fn a_resync_cut_short_by_the_timeout_is_warned_about() {
		assert_eq!(
			search_warnings(
				Resync::TimedOut {
					after: Duration::from_secs(10)
				},
				0,
				exact(0)
			),
			[
				"The search index did not finish syncing within the --timeout of 10 seconds, so \
				 results may be incomplete"
			]
		);
	}

	#[test]
	fn a_closed_status_channel_is_warned_about() {
		assert_eq!(
			search_warnings(Resync::StatusClosed, 0, exact(0)),
			["The search index stopped reporting how its sync goes, so results may be incomplete"]
		);
	}

	#[derive(Debug, Parser)]
	struct Args {
		#[command(subcommand)]
		command: SearchCommands,
	}

	#[test]
	fn the_limit_defaults_to_a_hundred_thousand_results() {
		let Args {
			command: SearchCommands::Search { limit, .. },
		} = Args::try_parse_from(["filen", "search", "a"]).unwrap();

		assert_eq!(limit.get(), 100_000);
	}

	#[test]
	fn a_limit_of_zero_is_refused() {
		assert!(Args::try_parse_from(["filen", "search", "a", "--limit", "0"]).is_err());
	}

	#[test]
	fn the_timeout_defaults_to_none() {
		let Args {
			command: SearchCommands::Search { timeout, .. },
		} = Args::try_parse_from(["filen", "search", "a"]).unwrap();

		assert_eq!(timeout, None);
	}

	#[test]
	fn the_timeout_takes_seconds() {
		let Args {
			command: SearchCommands::Search { timeout, .. },
		} = Args::try_parse_from(["filen", "search", "a", "--timeout", "90"]).unwrap();

		assert_eq!(timeout, Some(90));
	}

	#[test]
	fn a_timeout_without_a_query_is_refused() {
		assert_eq!(
			Args::try_parse_from(["filen", "search", "--timeout", "5"])
				.unwrap_err()
				.kind(),
			clap::error::ErrorKind::MissingRequiredArgument
		);
	}

	#[test]
	fn a_limit_without_a_query_is_refused() {
		assert_eq!(
			Args::try_parse_from(["filen", "search", "--limit", "5"])
				.unwrap_err()
				.kind(),
			clap::error::ErrorKind::MissingRequiredArgument
		);
	}

	fn found(path: &str, kind: FoundKind, uuid: u128) -> FoundItem {
		FoundItem {
			path: path.to_owned(),
			kind,
			uuid: Uuid::from_u128(uuid),
		}
	}

	fn printed_results(
		found: &[FoundItem],
		total: ReportedTotal,
		resync: Resync,
		json: bool,
	) -> (String, String) {
		let (out, err) = (Printed::default(), Printed::default());
		let mut ui = Printed::split_ui(&out, &err);
		ui.json = json;
		print_found_items(&mut ui, found, total, resync).unwrap();
		(
			out.lines_or_empty(),
			console::strip_ansi_codes(&err.lines_or_empty()).into_owned(),
		)
	}

	#[test]
	fn results_print_one_full_path_per_line() {
		let results = [
			found("/dir/needle", FoundKind::Directory, 1),
			found("/dir/sub/needle.txt", FoundKind::File { size: 7 }, 2),
		];

		assert_eq!(
			printed_results(&results, exact(2), Resync::Converged, false),
			("/dir/needle\n/dir/sub/needle.txt".to_owned(), String::new())
		);
	}

	#[test]
	fn no_results_say_so_on_stderr() {
		assert_eq!(
			printed_results(&[], exact(0), Resync::Converged, false),
			(String::new(), "No items match".to_owned())
		);
	}

	#[test]
	fn json_results_give_each_items_path_type_size_and_uuid() {
		let results = [
			found("/needle", FoundKind::Directory, 1),
			found("/needle.txt", FoundKind::File { size: 7 }, 2),
		];

		let (out, err) = printed_results(&results, exact(3), Resync::NotStarted, true);

		assert_eq!(
			serde_json::from_str::<serde_json::Value>(&out).unwrap(),
			json!({
				"results": [
					{
						"path": "/needle",
						"type": "directory",
						"uuid": "00000000-0000-0000-0000-000000000001",
					},
					{
						"path": "/needle.txt",
						"type": "file",
						"size": 7,
						"uuid": "00000000-0000-0000-0000-000000000002",
					},
				],
				"total": 3,
				"complete": false,
			})
		);
		assert_eq!(
			err,
			"⚠ The search index did not start syncing within 30 seconds, so results may be \
			 incomplete\n⚠ Showing 2 of 3 results. Use --limit to show more"
		);
	}

	#[test]
	fn no_json_results_are_an_empty_list() {
		let (out, err) = printed_results(&[], exact(0), Resync::Converged, true);

		assert_eq!(
			serde_json::from_str::<serde_json::Value>(&out).unwrap(),
			json!({ "results": [], "total": 0, "complete": true })
		);
		assert_eq!(err, "");
	}

	#[test]
	fn the_type_filter_takes_file_dir_and_directory() {
		for (arg, expected) in [
			("file", SearchItemType::File),
			("dir", SearchItemType::Dir),
			("directory", SearchItemType::Dir),
		] {
			let Args {
				command: SearchCommands::Search { item_type, .. },
			} = Args::try_parse_from(["filen", "search", "a", "--type", arg]).unwrap();

			assert_eq!(search_item_type(item_type), expected, "--type {arg}");
		}
	}

	#[test]
	fn a_search_is_recursive_by_default() {
		let Args {
			command: SearchCommands::Search {
				item_type,
				no_recursive,
				..
			},
		} = Args::try_parse_from(["filen", "search", "a"]).unwrap();

		assert!(search_filter(item_type, no_recursive).recursive);
	}

	#[test]
	fn no_recursive_searches_only_the_working_directorys_own_items() {
		let Args {
			command: SearchCommands::Search {
				item_type,
				no_recursive,
				..
			},
		} = Args::try_parse_from(["filen", "search", "a", "--no-recursive"]).unwrap();

		assert_eq!(
			search_filter(item_type, no_recursive),
			SearchConfig::new().with_recursive(false)
		);
	}

	#[test]
	fn no_recursive_applies_to_an_interactive_search_too() {
		let Args {
			command: SearchCommands::Search {
				query,
				no_recursive,
				..
			},
		} = Args::try_parse_from(["filen", "search", "--no-recursive"]).unwrap();

		assert_eq!((query, no_recursive), (None, true));
	}

	#[test]
	fn no_type_filter_matches_every_item() {
		let Args {
			command: SearchCommands::Search { item_type, .. },
		} = Args::try_parse_from(["filen", "search", "a"]).unwrap();

		assert_eq!(search_item_type(item_type), SearchItemType::All);
	}
}
