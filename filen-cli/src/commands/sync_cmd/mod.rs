//! [cli-doc] sync-modes
//! `sync` keeps local directories in sync with directories in your Filen drive. Each sync pair is a
//! local directory, a remote directory and a mode, which says which way changes go and whether
//! deletions do:
//!
//! - `twoWay` (or `tw`), the default: what changes on either side is changed on the other,
//!   deletions included. A file changed on both sides since the last pass is a conflict, which the
//!   passes leave alone until it is resolved.
//! - `localToRemote` (or `localToCloud`, `ltc`): the remote directory mirrors the local one. What is
//!   created, changed, moved or deleted locally is done on the remote, and what only the remote has
//!   is deleted there. Nothing is downloaded.
//! - `remoteToLocal` (or `cloudToLocal`, `ctl`): the local directory mirrors the remote one, the
//!   other way round. Nothing is uploaded.
//! - `localBackup` (or `lb`): as `localToRemote`, but nothing is ever deleted on the remote: a file
//!   deleted locally stays on the remote. A path where the two sides hold a file and a directory is
//!   a conflict (see below).
//! - `remoteBackup` (or `cloudBackup`, `cb`): as `remoteToLocal`, but nothing is ever deleted
//!   locally. A path where the two sides hold a file and a directory is a conflict (see below).
//!
//! Mode names are case-sensitive. A remote file or directory that a sync deletes goes to the trash
//! of your Filen drive; a local one goes to the sync pair's `.filen-sync-trash` (see below).
//!
//! A sync pair is given as `<local>:<remote>` (two-way) or `<local>:<mode>:<remote>`, as an
//! argument or with `--pair`, or as a sync pairs file. The remote path is what follows the last
//! `:`, so a remote path with a `:` in it can only be given in a sync pairs file. `sync` without
//! sync pairs syncs the sync pairs of the default sync pairs file (see below); it does not sync the
//! sync pairs earlier runs set up and the sync database still holds, unless they are given again.
//!
//! [cli-doc] sync-pairs-file
//! A sync pairs file is YAML, or JSON as the TypeScript CLI's syncPairs.json was. It lists sync
//! pairs under `syncPairs`, or is a list of them, or is a single sync pair:
//!
//! ```yaml
//! syncPairs:
//!   - local: ~/Documents
//!     remote: /Documents
//!     mode: twoWay
//!     alias: docs
//!     ignore:
//!       - "*.tmp"
//!       - build/
//!     excludeDotFiles: true
//!   - local: photos
//!     remote: /Backups/Photos
//!     syncMode: localBackup
//! ```
//!
//! Each sync pair has:
//!
//! - `local`: the local directory. A leading `~` is the home directory, and a relative path is
//!   relative to the file's directory.
//! - `remote`: the remote directory, which may contain a `:`.
//! - `mode`, or `syncMode` as the TypeScript CLI called it: a mode name or its short form, `twoWay`
//!   if not given. Giving both is an error.
//! - `alias`, optional: a word, without `:` or a path separator, by which `filen sync <alias>`
//!   selects the sync pair of the default sync pairs file, and by which the commands that manage
//!   sync pairs name it. A file that gives any other alias is refused.
//! - `ignore`, optional: a list of ignore rules, in `.filenignore` syntax, which are added to the
//!   `.filenignore` at the local root (see below).
//! - `excludeDotFiles: true`, optional: stands for the rules `.*` and `!/.filenignore`, so every
//!   dot file and dot directory is left out of the sync, but the `.filenignore` itself.
//! - `disableLocalTrash`, the TypeScript CLI's key, is read but only gives a warning, since the
//!   local trash cannot be turned off.
//!
//! Any other key is an error.
//!
//! `sync` without sync pairs reads syncPairs.yaml in the config directory, or else syncPairs.json
//! there. With the default config directory, it then falls back to `~/.filen-cli/syncPairs.json`,
//! where the TypeScript CLI kept its sync pairs when its install script had set it up; with
//! `--config-dir`, it does not look in the home directory. That file is also where an alias is
//! looked up.
//!
//! [cli-doc] sync-running
//! By default, `sync` keeps syncing until you press Ctrl+C: a change on either side is synced
//! shortly after it is made, and a full pass runs every few minutes as well. `--continuous` says
//! the same and is accepted for the TypeScript CLI's sake. With `--once`, it runs one sync pass for
//! each sync pair and exits when they are done.
//!
//! A continuous sync waits until a burst of changes has gone quiet for 800 milliseconds before a
//! pass syncs it; `--debounce-ms` sets that wait. It also runs a full pass at least every 300
//! seconds, whatever has changed, to catch a change it was not told about; `--safety-net-secs`
//! sets that time. A sync pair whose full pass takes long waits longer between them: up to 6
//! hours, or the time given if that is longer. The safety net must be longer than the debounce.
//!
//! The first Ctrl+C stops the sync once the passes in flight have finished. A second Ctrl+C quits
//! at once, without waiting for them, and exits with 130.
//!
//! When the local or the remote directory of a sync pair does not exist, `sync` asks whether to
//! create it, and creates it with any missing directory above it; `--yes` answers yes. Without a
//! terminal to ask at and without `--yes`, the command fails instead. A local path that is a file
//! is an error. `sync` looks up every sync pair's directories, and asks about each missing one
//! once, before it creates any. A sync pair the sync database then refuses, such as one that
//! overlaps another, leaves behind the directories created for it.
//!
//! `sync` says which sync pairs it starts on, then prints a line for each thing a pass does, with
//! the time and the sync pair; failures go to stderr. A path that fails the same way again on a
//! later pass is not named again: that pass's summary counts it. With `--quiet`, it prints only
//! failures, what needs attention or was settled, and what each pass did. Every line also goes to
//! the log files (unless `--no-log-file` is given), so a sync nobody watches leaves a record. When
//! stderr is a terminal, a line at its bottom shows what the running transfers have moved, redrawn
//! in place; `--quiet` leaves it out.
//!
//! While it watches, `sync` also says when a sync pair's passes keep failing (and when they work
//! again), and when it cannot hear about local or remote changes as they happen, which the
//! periodic full pass then picks up instead. On Linux, a tree with more directories than
//! `fs.inotify.max_user_watches` allows is one cause. With `--json`, each change of a watch's
//! health is a `watch_status` object, which gives why the last pass failed as `last_failure`, an
//! object like those of a completed pass's `failures` (see below).
//!
//! With `--json`, `sync` prints one JSON object per line for each event instead, such as
//! `{"pair":1,"label":"...","event":"uploaded","path":"a.txt"}`. A transfer's `progress` comes at
//! most once a second for each sync pair, with the bytes the pass has moved each way so far
//! (`pass_uploaded_bytes`, `pass_downloaded_bytes`), and `pass_completed` carries the pass's counts,
//! its conflicts, its `failures` (each with its `path`, the `step` it failed at, its `cause`, the
//! `kind` of its error, the SDK's name for it such as `IO` or `FileNotFound`, and its `message`),
//! the condition it `halted` on and what became of a decision about held deletions it did not
//! carry out whole (`deletion_decision`), each an object or `null`, its unsyncable paths, and the
//! bytes it moved. `halted` has a `code`, one of `local_storage_full`, `remote_storage_full`,
//! `remote_unavailable` and `unauthenticated`, and a `message`, the line saying the pass halted.
//! `deletion_decision` has a `code`, `approval_refused` (an approval released none of the held
//! deletions), `approval_partial` (it released some) or `restore_refused` (a restoration was not
//! carried out), the `reason` code, and a `message`, the line it reads as. The `reason` of an
//! approval is why the rest stay held: `scan_incomplete`, `first_sync_with_deletions`,
//! `remote_unconverged`, `remote_emptied`, `exceeded_threshold` or `restore_unfinished`. That of a
//! restoration is one of `scan_incomplete`, `remote_unconverged` and `remote_emptied` (the
//! deletions are held for that, so they may not be real), `untrusted_scan_incomplete`,
//! `untrusted_remote_unconverged` and `untrusted_remote_empty` (the pass's own reading of what is
//! gone cannot be acted on), or `no_batch` (the pass holds no deletions). A failure's `step` is one
//! of `upload`, `download`, `create_remote_dir`, `create_local_dir`, `move_remote`, `move_local`,
//! `trash_remote`, `delete_local`, `adopt_baseline`, `drive_lock`, `read_plan`, `record_written`,
//! `record_outcome`, `local_scan`, `ignore_rules`, `forget_mismatch`, `forget_failures`,
//! `untrack_ignored`, `first_pass`, `restore`, `end_restore`, `record_conflict`, `pass`, `watch`
//! and `protected_links`, and its `cause` one of `access_denied`, `file_in_use`, `write_refused`,
//! `read_only_disk`, `file_changing`, `link_unusable`, `outside_link`, `name_not_allowed`,
//! `name_collision`, `name_unusable_here`, `remote_item_unreadable`, `content_mismatch`,
//! `server_error`, `ignore_line_invalid`, `ignore_file_unusable`, `sync_folder_unavailable`,
//! `cloud_folder_missing`, `device_full`, `account_full`, `server_unreachable`,
//! `certificate_rejected`, `signed_out`, `drive_busy`, `cloud_loading`, `internal` and `unknown`.
//! `uploaded` and `downloaded` come once a file has landed; the other actions
//! (`creating_remote_dir`, `trashing_remote`, `deleting_local`, `moving_remote` and so on) as they
//! start. What the flags settle is an `approved` object with a `message`, and a conflict they could
//! not resolve a `resolve_failed` object with its `path` and a `message`. A `conflict` object
//! carries its `reason` (`diverged`, `remote_keeps_dir`, `remote_keeps_file`, `local_keeps_dir` or
//! `local_keeps_file`) and the `resolutions` that can resolve it (`keep_local`, `keep_remote`,
//! `keep_both`). There is no banner and no status line. A failed action, a failed pass and a
//! refused pass are their objects on stdout, like every other event, and nothing of them goes to
//! stderr; failures that are not an event's still go to stderr as text. `--json` takes precedence
//! over `--quiet`: every event is printed.
//!
//! With `--dry-run`, `sync` prints what a pass of each sync pair would do: what it would transfer,
//! create, move or delete, the deletions the delete guard would hold back and why, the conflicts it
//! would leave and the paths it cannot sync. It syncs nothing, but sets the sync pairs up as `sync`
//! does: they are registered, and the ignore rules of their sync pairs file are added to their
//! `.filenignore`. It does not create a local or remote directory that does not exist. A paused
//! sync pair is not planned, as `sync` runs no pass of it: it says on stderr that the pair is
//! paused instead. With `--json`, it prints one `plan` object per sync pair it plans.
//!
//! `sync --once` exits with 0 when the last pass of every sync pair completed and left nothing
//! undone: no errors, no held deletions, no conflicts and no paused sync pair. Otherwise it exits
//! with 1, after naming each sync pair and what it left. `sync` without `--once` exits with 0 when
//! Ctrl+C stops it and the last pass of every sync pair left nothing undone, and with 1 when a sync
//! pair could not be synced or its last pass left something. Ctrl+C exits `sync --once` with 130,
//! and a second Ctrl+C, which quits without waiting for the passes in flight, exits either with
//! 130. An invalid command line, such as an unknown mode, exits with 2.
//!
//! [cli-doc] sync-deletions-and-conflicts
//! Before a pass deletes anything, the delete guard looks at what it would delete, and holds every
//! deletion of the pass back when:
//!
//! - the local scan did not complete, as when a directory could not be read,
//! - the sync pair has not completed a pass yet, or tracks nothing yet, so that a first sync cannot
//!   wipe a destination that already holds files,
//! - the remote directory is listed as empty while the sync pair still tracks files in it, and the
//!   pass would delete more than one of them,
//! - or the pass would delete more than 10 items and more than half of the items the sync pair
//!   tracks.
//!
//! The rest of the pass still runs. The held deletions are printed as needing attention, and wait
//! until they are approved; a missing mount or a fault on the server can look like a mass deletion,
//! so check before approving.
//!
//! A conflict is a path changed on both sides since the last pass. The passes leave it alone until
//! it is resolved: by keeping the local version, which is uploaded, the remote version, which is
//! downloaded, or both, the local one being renamed aside to `<name>.old.<ext>` and synced as a file
//! of its own.
//!
//! In `localBackup` and `remoteBackup`, a path where one side holds a file and the other a directory
//! is a conflict too, whichever side made them differ: the source changed the item's kind, another
//! client replaced the destination's, or a first sync met a destination that already held the other
//! kind. A backup never deletes on its destination, so the destination's item stays, and only what
//! moves the local item off the path resolves it: keeping both, which renames the local item to
//! `<name>.old.<ext>`, or, where the local item is a file, keeping the remote version, which moves
//! it into `.filen-sync-trash`. Renaming or moving either item yourself, or giving one side the
//! other's kind, makes it an ordinary conflict once a pass has seen that, which any `--keep-*` then
//! resolves. Keeping the local version cannot resolve it, nor can keeping the remote version over a
//! local directory: `sync` and `resolve-sync-conflict` refuse those, leave the conflict as it is and
//! say what would resolve it, and the question at the terminal offers only what does.
//!
//! `--approve-mass-deletions` approves the deletions the delete guard holds back, and
//! `--keep-local`, `--keep-remote` and `--keep-both` resolve conflicts. A `--keep-*` path is
//! relative to the root of a sync pair, and covers the conflicts at that path and under it as a
//! directory: `dir` covers `dir/f`, while `a.txt` does not cover `a.txt.bak`. Where two paths cover
//! a conflict, the longer one decides, and `.` covers the whole sync pair. These flags apply to
//! every sync pair of the run, and only to what the first pass of each sync pair finds; a pass
//! that failed before it planned found nothing for them, so they also apply to the next one. A
//! flag that cannot resolve the conflict it covers is a failure for that path, which stays a
//! conflict; with `--once`, one more pass then applies what was settled before the command exits.
//! What a later pass holds back or finds in conflict is printed as needing attention, or asked
//! about. Deletions an approval leaves held, since the local scan could not read what they are
//! in, or the cloud's listing could not be trusted, are printed as such, and not asked about:
//! approving them again does not apply them while that lasts.
//!
//! What the flags leave is asked about at the terminal once the pass that found it has ended, when
//! stdout and stderr are terminals, there is a terminal to answer at (stdin, or the controlling
//! terminal), without `--json` and without `--no-input`: whether to
//! apply a held batch of deletions, listing up to 20 of them, and which version of a conflicting
//! file to keep, or neither for now. A batch or a conflict is asked about once while it lasts, and
//! neither what the flags settle nor what an approval left held is asked about. The approval of
//! deletions only lives in this `filen sync`, so there is no command to give it later; a conflict
//! can also be resolved later with `resolve-sync-conflict`. `--yes` does not answer these
//! questions. While a question is open, `sync` keeps syncing and prints what happened once it is
//! answered; Ctrl-C at the question answers "not now", and a further Ctrl-C stops the sync. With
//! `--once`, the questions come after the passes, and one more pass applies what the answers
//! settled.
//!
//! A local file or directory that a sync deletes, or replaces with the remote's version, is not
//! destroyed but moved into `.filen-sync-trash` at the sync pair's local root, under the day it was
//! moved (`.filen-sync-trash/YYYY-MM-DD/<path>`), and deleted from there after 30 days. That
//! folder is never synced. The trash is always on, and there is no flag to turn it off.
//!
//! [cli-doc] sync-ignore
//! A `.filenignore` file in any directory of a sync pair lists, in gitignore syntax, the files and
//! directories under it that are not synced.
//!
//! Before a sync pair is synced, the rules of its sync pairs file that the `.filenignore`
//! at its local root lacks are added to the end of that file, which is created if there is none.
//! No line is ever removed: a rule taken out of the sync pairs file stays in `.filenignore` until
//! you remove it there. A mode that uploads (`twoWay`, `localToRemote`, `localBackup`) syncs that
//! `.filenignore` like any other file, so the rules apply on the remote side too; in a mode that
//! only downloads (`remoteToLocal`, `remoteBackup`), a `.filenignore` at the local root that was
//! never synced stays local and applies on top of the remote's. There is no `--ignore` flag:
//! ignore rules belong to a sync pair, in its `.filenignore` or its sync pairs file.
//!
//! [cli-doc] sync-database
//! What each sync pair last synced is kept in the sync database, `sync-engine.db` in the config
//! directory. Sync pairs stay registered there after the run that set them up, so the next run
//! of the same sync pair only syncs what changed meanwhile. A run that cannot set up one of its
//! sync pairs registers none of them. Only one `filen sync`, or one of the commands that manage sync
//! pairs, can use that database at a time.
//!
//! A sync pair the TypeScript CLI synced keeps what that CLI last synced: when `sync` sets up a
//! sync pair that has not finished a pass yet, it imports the state the TypeScript CLI kept for the
//! same `<local>:<remote>`, written as that CLI was given it, from `sync/state/v2` in that CLI's data
//! directory (the config directory, or `~/.filen-cli`), and says how many synced files it took
//! over. The first pass then takes a file that neither side has changed since for synced, instead
//! of weighing both copies as new.

use std::{
	borrow::Cow,
	collections::{HashMap, HashSet},
	path::Path,
	sync::Arc,
	time::{Duration, Instant},
};

use anyhow::{Context, Result};
use clap::{ArgGroup, Subcommand};
use console::style;
use filen_sdk_rs::{
	auth::Client,
	network::TransferNetState,
	sync_engine::{
		BaselineInUse, ConflictReason, ConflictResolution, ConflictResolved, GuardReason, PairId,
		PairRecord, PlannedActionKind, ResolutionRefused, SyncEngine, SyncEvent, SyncMode,
		SyncReport, UnsyncablePath, UnsyncableReason, WatchConfig, WatchStatus,
	},
};
use log::info;

use crate::{
	CliConfig, CommandResult, auth::LazyClient, commands::CommandContext, docs::DocElement,
	error::CliError, ui::UI, util::RemotePath,
};

mod conflict_resolutions;
mod continuous;
mod dry_run;
mod failures;
mod ignore_file;
mod json_events;
mod manage;
mod once;
mod outcome;
mod pair_address;
mod questions;
mod status_line;
mod sync_pairs;
mod transfers;
mod watch_status;
mod watch_timings;

use conflict_resolutions::ConflictResolutions;
use failures::Failures;
use outcome::error_count;
use questions::{Decision, Question, Questions};
use status_line::{StatusLine, Throttle};
use sync_pairs::SyncDirs;
use transfers::Transfers;

#[derive(Debug, Subcommand)]
pub(crate) enum SyncCommands {
	/// Sync one or more sync pairs, continuously until Ctrl-C or once with --once
	Sync {
		/// Pair of local and remote directories to sync.
		/// Format: `<local>:<remote>` (two-way) or `<local>:<mode>:<remote>`, where `<mode>` is one of `twoWay` (or `tw`), `localToRemote` (or `localToCloud`, `ltc`), `remoteToLocal` (or `cloudToLocal`, `ctl`), `localBackup` (or `lb`), `remoteBackup` (or `cloudBackup`, `cb`).
		/// The remote path is what follows the last `:`, so a remote path with a `:` in it can only be given in a sync pairs file.
		/// Alternatively, the path to a sync pairs file: YAML, or JSON as the TypeScript CLI's syncPairs.json.
		/// If none are given, the pairs of syncPairs.yaml in the config dir, or else of syncPairs.json there, or else, with the default config dir, of the TypeScript CLI's ~/.filen-cli/syncPairs.json.
		/// Or the alias a pair has (its `alias` key) in that default sync pairs file.
		#[arg(value_name = "PAIR")]
		pairs: Vec<String>,
		/// A sync pair, as a PAIR argument gives it.
		#[arg(short = 'p', long = "pair", value_name = "PAIR")]
		pair_options: Vec<String>,
		/// Run one sync pass for each sync pair, then exit.
		#[arg(long)]
		once: bool,
		/// Keep syncing until Ctrl-C, which is what `sync` does without --once.
		/// Kept for compatibility with the TypeScript CLI.
		#[arg(long, conflicts_with = "once")]
		continuous: bool,
		/// Print what a pass of each sync pair would do, and sync nothing.
		/// The sync pairs are registered as without it.
		#[arg(long, conflicts_with_all = ["once", "continuous", "approve_mass_deletions", "keep_local", "keep_remote", "keep_both", "debounce_ms", "safety_net_secs"])]
		dry_run: bool,
		/// How long, in milliseconds, a burst of changes must go quiet before a pass syncs it (1 to 60000; 800 by default).
		/// Applies to a continuous sync only.
		#[arg(long, value_name = "MS", value_parser = watch_timings::parse_debounce_ms, conflicts_with = "once")]
		debounce_ms: Option<Duration>,
		/// The fewest seconds between the full passes a continuous sync runs whatever has changed (1 to 86400; 300 by default).
		/// A sync pair whose full pass takes long waits longer. Applies to a continuous sync only.
		#[arg(long, value_name = "SECS", value_parser = watch_timings::parse_safety_net_secs, conflicts_with = "once")]
		safety_net_secs: Option<Duration>,
		/// Approve the deletions the delete guard holds back.
		/// Applies to every sync pair, in its first sync pass only.
		#[arg(long)]
		approve_mass_deletions: bool,
		/// When a conflict occurs at the given path or under it, keep the local side.
		/// The path is relative to the root of each sync pair, and applies to every sync pair, in its first sync pass only.
		#[arg(long, value_name = "RELATIVE_PATH")]
		keep_local: Vec<String>,
		/// When a conflict occurs at the given path or under it, keep the remote side.
		/// The path is relative to the root of each sync pair, and applies to every sync pair, in its first sync pass only.
		#[arg(long, value_name = "RELATIVE_PATH")]
		keep_remote: Vec<String>,
		/// When a conflict occurs at the given path or under it, keep both sides.
		/// The path is relative to the root of each sync pair, and applies to every sync pair, in its first sync pass only.
		#[arg(long, value_name = "RELATIVE_PATH")]
		keep_both: Vec<String>,
	},
	/// List the registered sync pairs
	ListSyncPairs,
	/// Remove a sync pair from the sync database; its files stay as they are on both sides
	RemoveSyncPair {
		#[arg(help = PAIR_HELP)]
		pair: String,
	},
	/// Change the mode of a sync pair, from its next pass on
	///
	/// By default, what the destination still holds of what the source no longer has is kept: the
	/// switch deletes nothing, and in a one-way mode those copies stay on the destination. A switch
	/// from a backup mode to one that deletes would otherwise delete them.
	SetSyncMode {
		#[arg(help = PAIR_HELP)]
		pair: String,
		/// The new mode: `twoWay` (or `tw`), `localToRemote` (or `localToCloud`, `ltc`), `remoteToLocal` (or `cloudToLocal`, `ctl`), `localBackup` (or `lb`), `remoteBackup` (or `cloudBackup`, `cb`)
		#[arg(value_parser = sync_pairs::parse_sync_mode_arg)]
		mode: SyncMode,
		/// Let the next pass delete, on the destination, what the source no longer has, as the new mode says.
		/// The delete guard still holds a large batch of deletions back for approval.
		#[arg(long)]
		propagate_deletions: bool,
	},
	/// List the conflicts a sync pair holds, which its passes leave alone: paths changed on both sides, or holding a file and a directory in a backup mode
	ListSyncConflicts {
		#[arg(help = PAIR_HELP)]
		pair: String,
	},
	/// Resolve a conflict of a sync pair; the next pass of the sync pair applies it
	#[command(group = ArgGroup::new("side").required(true).multiple(false))]
	ResolveSyncConflict {
		#[arg(help = PAIR_HELP)]
		pair: String,
		/// The path of the conflict, relative to the root of the sync pair, as list-sync-conflicts prints it
		path: String,
		/// Keep the local version, which the next pass uploads
		#[arg(long, group = "side")]
		keep_local: bool,
		/// Keep the remote version, which the next pass downloads. A local version that differs is moved into the sync pair's .filen-sync-trash first
		#[arg(long, group = "side")]
		keep_remote: bool,
		/// Keep both: the local version is renamed aside, to `<name>.old.<ext>`, and synced as a file of its own
		#[arg(long, group = "side")]
		keep_both: bool,
	},
	/// Let the next pass of a sync pair try again the paths it stopped trying after they failed repeatedly
	RetrySync {
		#[arg(help = PAIR_HELP)]
		pair: String,
		/// Only this path, relative to the root of the sync pair
		path: Option<String>,
	},
	/// Pause a sync pair: `sync` leaves it alone until it is resumed
	PauseSyncPair {
		#[arg(help = PAIR_HELP)]
		pair: String,
	},
	/// Resume a paused sync pair; its next pass catches up on what changed meanwhile
	ResumeSyncPair {
		#[arg(help = PAIR_HELP)]
		pair: String,
	},
}

/// The help of the PAIR argument of the commands that manage a registered sync pair.
const PAIR_HELP: &str = "The sync pair: its id, as list-sync-pairs prints it, its alias in the default sync pairs file, or its local directory";

/// The commands that close the docs' "Transferring Files" section.
pub(crate) const DOCS: &[DocElement] = &[
	DocElement::Heading1("Syncing"),
	DocElement::DocFragment("sync-modes"),
	DocElement::CommandHelp("sync"),
	DocElement::Heading1("Sync pairs files"),
	DocElement::DocFragment("sync-pairs-file"),
	DocElement::Heading1("Running a sync"),
	DocElement::DocFragment("sync-running"),
	DocElement::Heading1("Deletions, conflicts and the local trash"),
	DocElement::DocFragment("sync-deletions-and-conflicts"),
	DocElement::Heading1("Ignoring files"),
	DocElement::DocFragment("sync-ignore"),
	DocElement::Heading1("The sync database"),
	DocElement::DocFragment("sync-database"),
	DocElement::Heading1("Managing sync pairs"),
	DocElement::DocFragment("sync-pairs"),
	DocElement::CommandHelp("list-sync-pairs"),
	DocElement::CommandHelp("remove-sync-pair"),
	DocElement::CommandHelp("set-sync-mode"),
	DocElement::CommandHelp("list-sync-conflicts"),
	DocElement::CommandHelp("resolve-sync-conflict"),
	DocElement::CommandHelp("retry-sync"),
	DocElement::CommandHelp("pause-sync-pair"),
	DocElement::CommandHelp("resume-sync-pair"),
];

impl SyncCommands {
	pub(super) async fn execute(self, ctx: CommandContext<'_>) -> Result<CommandResult> {
		let CommandContext {
			config,
			ui,
			client,
			working_path,
		} = ctx;
		match self {
			Self::Sync {
				pairs,
				pair_options,
				once,
				// the default, which `--once` turns off
				continuous: _,
				dry_run,
				debounce_ms,
				safety_net_secs,
				approve_mass_deletions,
				keep_local,
				keep_remote,
				keep_both,
			} => {
				let settle = Settle {
					approve_mass_deletions,
					conflict_resolutions: ConflictResolutions::new(
						keep_local,
						keep_remote,
						keep_both,
					)?,
				};
				let pairs = given_pairs(pairs, pair_options);
				let passes = passes_of(dry_run, once, debounce_ms, safety_net_secs)?;
				sync(config, ui, client, working_path, &pairs, passes, &settle).await?;
			}
			Self::ListSyncPairs => manage::list_sync_pairs(config, ui, client).await?,
			Self::RemoveSyncPair { pair } => {
				manage::remove_sync_pair(config, ui, client, &pair).await?;
			}
			Self::SetSyncMode {
				pair,
				mode,
				propagate_deletions,
			} => {
				manage::set_sync_mode(config, ui, client, &pair, mode, propagate_deletions).await?;
			}
			Self::ListSyncConflicts { pair } => {
				manage::list_sync_conflicts(config, ui, client, &pair).await?;
			}
			Self::ResolveSyncConflict {
				pair,
				path,
				keep_local,
				keep_remote,
				keep_both: _,
			} => {
				// the group lets exactly one of them through
				let resolution = if keep_local {
					ConflictResolution::KeepLocal
				} else if keep_remote {
					ConflictResolution::KeepRemote
				} else {
					ConflictResolution::KeepBoth
				};
				manage::resolve_sync_conflict(config, ui, client, &pair, &path, resolution).await?;
			}
			Self::RetrySync { pair, path } => {
				manage::retry_sync(config, ui, client, &pair, path.as_deref()).await?;
			}
			Self::PauseSyncPair { pair } => {
				manage::pause_sync_pair(config, ui, client, &pair, true).await?;
			}
			Self::ResumeSyncPair { pair } => {
				manage::pause_sync_pair(config, ui, client, &pair, false).await?;
			}
		}
		Ok(CommandResult::default())
	}
}

/// The sync pairs given as arguments, then those given with `--pair`.
fn given_pairs(pairs: Vec<String>, pair_options: Vec<String>) -> Vec<String> {
	pairs.into_iter().chain(pair_options).collect()
}

/// How long `sync` runs.
#[derive(Clone, Copy, PartialEq)]
enum Passes {
	/// Until Ctrl-C, on these timings.
	Continuous(WatchConfig),
	/// One pass of each pair (`--once`).
	Once,
	/// No pass: what a pass of each pair would do (`--dry-run`).
	DryRun,
}

/// How long `sync` runs, as `--dry-run`, `--once` and the watch timings given say.
fn passes_of(
	dry_run: bool,
	once: bool,
	debounce: Option<Duration>,
	safety_net: Option<Duration>,
) -> Result<Passes, CliError> {
	Ok(if dry_run {
		Passes::DryRun
	} else if once {
		Passes::Once
	} else {
		Passes::Continuous(watch_timings::watch_config(debounce, safety_net)?)
	})
}

/// What the flags settle of what the first pass of each pair finds.
struct Settle {
	approve_mass_deletions: bool,
	conflict_resolutions: ConflictResolutions,
}

async fn sync(
	config: &CliConfig,
	ui: &mut UI,
	client: &mut LazyClient,
	working_path: &RemotePath,
	pair_definitions: &[String],
	passes: Passes,
	settle: &Settle,
) -> Result<()> {
	// before logging in, so that a bad definition fails at once
	let sync_dirs = sync_dirs(config);
	let parsed = sync_pairs::parse_sync_pairs(&sync_dirs, pair_definitions)?;
	for warning in sync_pairs::local_trash_warnings(&parsed) {
		ui.print_warning(&warning);
	}
	let client = client.get(ui).await?;

	// before the engine is opened, so that a bad definition leaves its database as it was
	let pair_definitions = sync_pairs::resolve_sync_pairs(
		ui,
		client,
		working_path,
		&sync_dirs,
		parsed,
		passes != Passes::DryRun,
	)
	.await?;

	let engine = Arc::new(open_engine(config, client).await?);
	let pair_ids = sync_pairs::register_sync_pairs(ui, &engine, client, &pair_definitions)
		.await
		.context("Failed to add sync pairs")?;

	// only this run's pairs: the database also holds every pair earlier runs registered
	let pairs = sync_pairs::records_of(
		engine
			.list_pairs()
			.await
			.context("Failed to list sync pairs")?,
		&pair_ids,
	)?;
	// once, before the passes start: labelling an event must not ask the server for anything
	let labels = sync_pairs::pair_labels(client, &pairs).await;
	// the watch timings, or none for a single pass
	let timings = match passes {
		Passes::DryRun => return dry_run::print_plans(ui, &engine, &pairs, &labels).await,
		Passes::Once => None,
		Passes::Continuous(timings) => Some(timings),
	};
	let can_ask = questions::can_ask(ui);
	let mut log = EventLog::new(&labels, settle, Output::of(ui));
	log.asks = can_ask;
	log.print_banners(ui, &pairs, timings.is_none());
	match timings {
		None => once::sync_once(ui, &engine, &pairs, log, settle, Questions::new(can_ask)).await,
		Some(timings) => {
			let questions = Questions::new(can_ask);
			continuous::sync_continuously(ui, engine, &pairs, timings, log, questions).await
		}
	}
}

/// Prints the events of a run's pairs, and says which of them the flags settle.
///
/// Every line it prints is also logged, so that an unattended sync leaves a record in the log
/// files. Unlike most printed output, which can hold secrets, a sync's lines hold only paths.
struct EventLog<'a> {
	labels: &'a HashMap<PairId, String>,
	settle: &'a Settle,
	/// The pairs that have completed a pass. Mass deletion approvals and conflict resolutions are
	/// only applied on a pair's first pass, where we can be sure they were intentional. A pass
	/// that failed counts only when it got as far as its plan.
	passed: HashSet<PairId>,
	/// The pairs whose running pass has planned: it sent [`SyncEvent::Planned`], or what planning
	/// finds, a conflict or deletions held back.
	planned: HashSet<PairId>,
	/// What the running transfers have moved, for the status line.
	transfers: Transfers,
	/// The failures printed, so that one that comes back on every pass is printed once.
	failures: Failures,
	/// Whether what a pass leaves for a person to settle is asked about at the terminal once the
	/// pass has ended ([`questions`]), rather than left to the flags of a later run.
	asks: bool,
	/// The last held batch this sync approved for each pair, while its passes may still hold some
	/// of it ([`EventLog::note_approval`]).
	approved: HashMap<PairId, Approved>,
	/// For each pair, the deletions its last ended pass held back for an incomplete local scan: what
	/// a batch the sync approves after that pass holds.
	scan_holds: HashMap<PairId, ScanHold>,
	/// For each pair, the deletions its running or last pass held back that are, or may be, what an
	/// approval left, which are not asked about ([`EventLog::raise_questions`]).
	left_held: HashMap<PairId, LeftHeld>,
	output: Output,
}

/// Deletions a pass held back for an incomplete local scan.
struct ScanHold {
	/// What the engine's approval names them by.
	token: String,
	deletions: HashSet<HeldDeletion>,
}

impl ScanHold {
	/// The deletions `report`'s pass held back, where it held them for an incomplete local scan.
	fn of(report: &SyncReport) -> Option<Self> {
		if report.guard != Some(GuardReason::ScanIncomplete) {
			return None;
		}
		// owned, as it outlives the report
		let token = report.deletion_token.clone()?;
		let deletions = report
			.held
			.iter()
			.filter_map(|action| {
				let side = match action.kind {
					PlannedActionKind::TrashRemote => DeletedFrom::Remote,
					PlannedActionKind::DeleteLocal => DeletedFrom::Local,
					// the create half of a held type flip
					PlannedActionKind::UploadFile
					| PlannedActionKind::DownloadFile
					| PlannedActionKind::CreateRemoteDir
					| PlannedActionKind::CreateLocalDir
					| PlannedActionKind::MoveRemote { .. }
					| PlannedActionKind::MoveLocal { .. }
					| PlannedActionKind::AdoptBaseline => return None,
				};
				Some(HeldDeletion {
					side,
					// owned, as it outlives the report
					rel_path: action.rel_path.clone(),
				})
			})
			.collect();
		Some(Self { token, deletions })
	}
}

/// A deletion the guard held back.
#[derive(Debug, PartialEq, Eq, Hash)]
struct HeldDeletion {
	side: DeletedFrom,
	rel_path: String,
}

/// The side of a pair a deletion deletes its item from.
#[derive(Debug, PartialEq, Eq, Hash)]
enum DeletedFrom {
	Local,
	Remote,
}

/// Deletions a pass held back that are, or may be, what an approval left.
struct LeftHeld {
	/// What the engine's approval names them by.
	token: String,
	line: LeftLine,
}

/// Whether the line of deletions that may be what an approval left was printed.
enum LeftLine {
	/// Printed as what the approval left ([`ApprovalLeft`]).
	Printed,
	/// Not yet: the `count` deletions were held under another token than the approved one, and
	/// are fewer than it held, which makes them what the approval left only if each of them is one
	/// of its deletions. Only the report of the pass lists them, so their line waits for its end.
	Unconfirmed { count: usize },
}

/// A held batch of deletions the sync approved.
struct Approved {
	/// The token of the batch, which the engine holds again where it applied none of it.
	token: String,
	/// The deletions of the batch, once the report of a pass that held it back for an incomplete
	/// local scan was read; none are known of a batch held for another reason, of which an approval
	/// leaves nothing held.
	deletions: Option<HashSet<HeldDeletion>>,
	/// The token of the rest of the batch, once a pass that started after the approval held it
	/// back: what the approval applied part of is held under a token of its own.
	left: Option<String>,
	/// Whether a pass of the pair has started since: one that started before may have screened
	/// its deletions before the approval was given.
	pass_started: bool,
}

/// Why deletions a pass holds back are what an approval left of a batch held for an incomplete
/// local scan: the engine leaves held those in, under or above what the scan could not read, and
/// all of them while the cloud's listing cannot be trusted. Approving them again does not apply
/// them while that lasts, so they are printed as held until it ends, not as deletions to approve
/// with `--approve-mass-deletions` or at the question, and the question is not asked about them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ApprovalLeft {
	/// Held under another token, which is what an approval that applied part of the batch leaves:
	/// the rest, all of it under what the scan could not read, under a token of its own, which the
	/// passes after hold it under too. Only a batch of fewer deletions, each of them one of the
	/// approved ones, is taken for the rest, and only the first such batch held back after the
	/// approval: a batch that changed since the approval is held whole under a token of its own, and
	/// one that holds a deletion nobody approved is offered for approval as ever. A batch that
	/// changed only by losing some of the approved deletions is not told apart from the rest: the
	/// engine's approval names the batch as it was, so none of it is applied, and it too stays held
	/// until the scan reads what it could not.
	Unread,
	/// The batch is held again under the approved token: none of it was applied, as the scan could
	/// not read what it is under, or the cloud's listing could not be trusted.
	Unapplied,
}

/// What deletions a pass holds back are, as far as their event tells ([`EventLog::held_as`]).
enum HeldAs {
	/// What an approval left.
	Left(ApprovalLeft),
	/// Perhaps the rest of an approved batch ([`ApprovalLeft::Unread`]), which only the pass's
	/// report tells.
	MaybeLeft,
	/// A batch of their own, offered for approval.
	Batch,
}

/// How often `--json` prints a transfer's progress at most, for each pair.
const JSON_PROGRESS_INTERVAL: Duration = Duration::from_secs(1);

/// How the events are shown.
enum Output {
	/// A line for each event. With `quiet`, only the lines that must be read: failures, what
	/// needs attention or was settled, and what each pass did. A transfer's progress shows on the
	/// `status` line, when there is one, rather than on a line of its own.
	Text {
		quiet: bool,
		status: Option<StatusLine>,
	},
	/// A JSON object on a line of its own for each event, and for each pair a transfer's progress
	/// as often as its `progress` throttle lets through.
	Json { progress: HashMap<PairId, Throttle> },
}

impl Output {
	/// The output `ui`'s flags ask for.
	fn of(ui: &UI) -> Self {
		if ui.json {
			return Self::Json {
				progress: HashMap::new(),
			};
		}
		let quiet = ui.is_quiet();
		let status = if quiet { None } else { StatusLine::on_stderr() };
		Self::Text { quiet, status }
	}
}

/// Where the line of an event goes.
#[derive(Debug, PartialEq)]
enum LineKind {
	/// To stdout, unless `--quiet` leaves it out.
	Detail,
	/// To stdout, even with `--quiet`.
	Kept,
	/// To stderr.
	Failure,
}

/// What a line of an event is to a reader.
fn line_kind(event: &SyncEvent) -> LineKind {
	match event {
		SyncEvent::ActionFailed(_) | SyncEvent::PassFailed { .. } => LineKind::Failure,
		// a copy moved aside is named nowhere else
		SyncEvent::PassCompleted { .. }
		| SyncEvent::Interrupted { .. }
		| SyncEvent::Quarantined { .. } => LineKind::Kept,
		// what needs attention of a conflict or a held deletion has a line of its own
		SyncEvent::PassStarted { .. }
		| SyncEvent::Planned { .. }
		| SyncEvent::Conflict { .. }
		| SyncEvent::DeletionsHeld { .. }
		| SyncEvent::Uploading { .. }
		| SyncEvent::Downloading { .. }
		| SyncEvent::Progress { .. }
		| SyncEvent::NetworkState { .. }
		| SyncEvent::CreatingRemoteDir { .. }
		| SyncEvent::CreatingLocalDir { .. }
		| SyncEvent::TrashingRemote { .. }
		| SyncEvent::DeletingLocal { .. }
		| SyncEvent::MovingRemote { .. }
		| SyncEvent::MovingLocal { .. }
		| SyncEvent::AdoptedBaseline { .. }
		| SyncEvent::AwaitingRemote
		| SyncEvent::Scanning { .. } => LineKind::Detail,
	}
}

/// What the flags settle of what a pass found.
enum Settlement<'e> {
	ApproveDeletions {
		count: usize,
		pass_token: &'e str,
	},
	ResolveConflict {
		rel_path: &'e str,
		resolution: ConflictResolution,
	},
}

impl<'a> EventLog<'a> {
	fn new(labels: &'a HashMap<PairId, String>, settle: &'a Settle, output: Output) -> Self {
		Self {
			labels,
			settle,
			passed: HashSet::new(),
			planned: HashSet::new(),
			transfers: Transfers::default(),
			failures: Failures::default(),
			asks: false,
			approved: HashMap::new(),
			scan_holds: HashMap::new(),
			left_held: HashMap::new(),
			output,
		}
	}

	/// The label [`sync_pairs::pair_labels`] gave `pair`. Every pair of the run has one; should
	/// an event name another, it is named by its id rather than ending the sync.
	fn label(&self, pair: PairId) -> Cow<'a, str> {
		match self.labels.get(&pair) {
			Some(label) => Cow::Borrowed(label),
			None => Cow::Owned(format!("sync pair {pair}")),
		}
	}

	/// Says which pairs the sync starts on, and how long it runs.
	fn print_banners(&self, ui: &mut UI, pairs: &[PairRecord], once: bool) {
		// a paused pair is said to be paused instead
		for pair in pairs.iter().filter(|pair| !pair.paused) {
			self.print_banner(ui, pair.id, once);
		}
	}

	/// Says that the sync starts on `pair`, and how long it runs. Not with `--quiet`.
	fn print_banner(&self, ui: &mut UI, pair: PairId, once: bool) {
		let until = if once { "once" } else { "Ctrl-C to stop" };
		let banner = format!("Syncing {} ({until})", self.label(pair));
		info!("{banner}");
		if let Output::Text { quiet: false, .. } = self.output {
			ui.print(&banner);
		}
	}

	/// Prints `event` of `pair`, with what needs the user's attention, and returns what the flags
	/// settle of it, which the caller carries out.
	fn print<'e>(
		&mut self,
		ui: &mut UI,
		pair: PairId,
		event: &'e SyncEvent,
	) -> Option<Settlement<'e>> {
		self.print_at(ui, pair, event, Instant::now())
	}

	/// [`EventLog::print`], at `now`.
	fn print_at<'e>(
		&mut self,
		ui: &mut UI,
		pair: PairId,
		event: &'e SyncEvent,
		now: Instant,
	) -> Option<Settlement<'e>> {
		self.transfers.note(pair, event);
		let label = self.label(pair);
		if let Output::Json { progress } = &mut self.output {
			let due = match event {
				SyncEvent::Progress { .. } => progress
					.entry(pair)
					.or_insert_with(|| Throttle::new(JSON_PROGRESS_INTERVAL))
					.due(now),
				_ => true,
			};
			if due {
				ui.print(&json_events::event_line(
					pair,
					&label,
					event,
					&self.transfers,
				));
			}
		}
		let repeat = self.failures.is_repeat(pair, event);
		match format_sync_event(event) {
			// in the log files, which keep every pass, but not printed again
			Some(line) if repeat => info!("[{label}] {}", console::strip_ansi_codes(&line)),
			Some(line) => {
				let line = match (event, self.failures.repeated(pair)) {
					(SyncEvent::PassCompleted { .. }, repeated @ 1..) => {
						with_repeated_failures(&line, repeated)
					}
					_ => line,
				};
				self.print_line(ui, pair, line_kind(event), &line);
			}
			// a transfer's progress shows on the status line
			None => self.tick(now),
		}
		match event {
			SyncEvent::PassStarted { .. } => {
				self.planned.remove(&pair);
				// a pass ends before the next starts, so this only guards against an engine that
				// sent neither its end nor its failure
				self.print_unconfirmed(ui, pair, None);
				self.left_held.remove(&pair);
				if let Some(approved) = self.approved.get_mut(&pair) {
					approved.pass_started = true;
				}
			}
			SyncEvent::Planned { .. }
			| SyncEvent::Conflict { .. }
			| SyncEvent::DeletionsHeld { .. } => {
				self.planned.insert(pair);
			}
			SyncEvent::PassCompleted { report } => {
				self.planned.remove(&pair);
				self.passed.insert(pair);
				let hold = ScanHold::of(report);
				self.print_unconfirmed(ui, pair, hold.as_ref());
				// a pass that held nothing for an incomplete scan left nothing of the approval,
				// whenever it started: one that started before the approval and acted on it held
				// none of it back either
				if report.guard != Some(GuardReason::ScanIncomplete) {
					self.approved.remove(&pair);
				}
				self.note_scan_hold(pair, hold);
			}
			// one that failed before it planned found nothing for the flags, so they are kept for
			// the next one
			SyncEvent::PassFailed { .. } => {
				if self.planned.remove(&pair) {
					self.passed.insert(pair);
				}
				self.print_unconfirmed(ui, pair, None);
			}
			_ => {}
		}
		let is_first_pass = !self.passed.contains(&pair);
		match event {
			SyncEvent::DeletionsHeld {
				count,
				reason,
				pass_token,
			} => {
				if is_first_pass && self.settle.approve_mass_deletions {
					return Some(Settlement::ApproveDeletions {
						count: *count,
						pass_token,
					});
				}
				let line = match self.held_as(pair, reason, pass_token, *count) {
					HeldAs::Left(left) => {
						self.print_held(ui, pair, *count, Some(left));
						LeftLine::Printed
					}
					HeldAs::MaybeLeft => LeftLine::Unconfirmed { count: *count },
					HeldAs::Batch => {
						self.left_held.remove(&pair);
						self.print_held(ui, pair, *count, None);
						return None;
					}
				};
				let held = LeftHeld {
					// owned, as it is read once the pass has ended
					token: pass_token.clone(),
					line,
				};
				self.left_held.insert(pair, held);
			}
			// paths the engine leaves alone, which no other event names
			SyncEvent::PassCompleted { report } => {
				for notice in unsyncable_notices(&report.unsyncable) {
					self.print_needs_attention(ui, pair, &notice);
				}
			}
			SyncEvent::Conflict { rel_path, reason } => {
				if is_first_pass
					&& let Some(resolution) = self.settle.conflict_resolutions.for_path(rel_path)
				{
					return Some(Settlement::ResolveConflict {
						rel_path,
						resolution,
					});
				}
				let message = if self.asks {
					format!(
						"Conflict detected at {rel_path}. You are asked which version to keep once the pass has ended"
					)
				} else {
					let detected = match reason {
						ConflictReason::Diverged => "Conflict detected".to_owned(),
						ConflictReason::RemoteKeepsDir
						| ConflictReason::RemoteKeepsFile
						| ConflictReason::LocalKeepsDir
						| ConflictReason::LocalKeepsFile => format!("Conflict detected: {reason}"),
					};
					format!(
						"{detected}. To resolve it, re-run the command with {} \"{rel_path}\"",
						conflict_resolutions::resolution_flags(*reason)
					)
				};
				self.print_needs_attention(ui, pair, &message);
			}
			// every other event says all there is to say in its line
			_ => {}
		}
		None
	}

	/// Logs `msg`, a line of `pair` of the given kind, and prints it with the time and the pair's
	/// label, where its kind says.
	fn print_line(&mut self, ui: &mut UI, pair: PairId, kind: LineKind, msg: &str) {
		let label = self.label(pair);
		info!("[{label}] {}", console::strip_ansi_codes(msg));
		// with `--json`, the event's object was printed instead
		let Output::Text { quiet, status } = &mut self.output else {
			return;
		};
		if *quiet && kind == LineKind::Detail {
			return;
		}
		if let Some(status) = status {
			status.clear();
		}
		let line = format!(
			"{} {}: {}",
			style(format!(
				"[{}]",
				chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
			))
			.dim(),
			style(format!("[{label}]")).bold(),
			msg,
		);
		match kind {
			LineKind::Detail | LineKind::Kept => ui.print(&line),
			LineKind::Failure => ui.print_to_stderr(&line),
		}
		if let Some(status) = status {
			status.draw(&self.transfers);
		}
	}

	/// Notes that the sync approved the held batch `token` of `pair`, so that what its passes hold
	/// back of it is printed as what the approval left ([`ApprovalLeft`]), and not asked about
	/// ([`EventLog::raise_questions`]). The caller notes it after printing the start of every pass of
	/// `pair` that began before the engine had the approval, so that only a pass that began after
	/// it counts as acting on it, and either as the pass that held the batch holds it, or once that
	/// pass has ended: its report lists the deletions, which tell the rest of the batch.
	fn note_approval(&mut self, pair: PairId, token: &str) {
		// the last ended pass of `pair` held the batch, unless a pass that started before the
		// approval held another since, whose deletions the approval does not name
		let deletions = self
			.scan_holds
			.remove(&pair)
			.filter(|hold| hold.token == token)
			.map(|hold| hold.deletions);
		self.approved.insert(
			pair,
			Approved {
				token: token.to_owned(),
				deletions,
				left: None,
				pass_started: false,
			},
		);
	}

	/// Keeps `hold`, what the ended pass of `pair` held back for an incomplete scan, for the
	/// approval of its batch: the approval noted as the pass held it, or one noted later.
	fn note_scan_hold(&mut self, pair: PairId, hold: Option<ScanHold>) {
		let Some(hold) = hold else {
			self.scan_holds.remove(&pair);
			return;
		};
		if let Some(approved) = self.approved.get_mut(&pair)
			&& approved.deletions.is_none()
			&& approved.token == hold.token
		{
			approved.deletions = Some(hold.deletions);
			self.scan_holds.remove(&pair);
		} else {
			self.scan_holds.insert(pair, hold);
		}
	}

	/// What the `count` deletions `pair`'s pass holds back for `reason` under `token` are, as far as
	/// their event tells. Only a pass started after the approval has acted on it, and the engine
	/// leaves deletions of an approved batch held only for an incomplete scan, the reason they stay
	/// held under. The approved batch held again under its token is what the approval left, and so is
	/// the rest of it: the first batch held back under another token that holds fewer deletions,
	/// each of them one of the approved ones, which only the pass's report lists, and that batch
	/// when a later pass holds it back again.
	fn held_as(&self, pair: PairId, reason: &GuardReason, token: &str, count: usize) -> HeldAs {
		let Some(approved) = self.approved.get(&pair) else {
			return HeldAs::Batch;
		};
		if !approved.pass_started || *reason != GuardReason::ScanIncomplete {
			return HeldAs::Batch;
		}
		if approved.token == token {
			return HeldAs::Left(ApprovalLeft::Unapplied);
		}
		match (&approved.left, &approved.deletions) {
			(Some(left), _) if left == token => HeldAs::Left(ApprovalLeft::Unread),
			(None, Some(deletions)) if count < deletions.len() => HeldAs::MaybeLeft,
			_ => HeldAs::Batch,
		}
	}

	/// Prints the deletions `pair`'s pass held back under another token than the approved one, whose
	/// line waited for the end of the pass ([`LeftLine::Unconfirmed`]): as what the approval left
	/// where `hold`, what the pass's report lists, shows them to be the rest of the approved batch,
	/// and as a batch of their own otherwise, also where the pass failed and left no report.
	fn print_unconfirmed(&mut self, ui: &mut UI, pair: PairId, hold: Option<&ScanHold>) {
		let Some(held) = self.left_held.get_mut(&pair) else {
			return;
		};
		let LeftLine::Unconfirmed { count } = held.line else {
			return;
		};
		let approved = self.approved.get_mut(&pair);
		let is_rest = match (approved, hold) {
			(Some(approved), Some(hold)) if hold.token == held.token => {
				let is_rest = approved.deletions.as_ref().is_some_and(|deletions| {
					hold.deletions.len() < deletions.len() && hold.deletions.is_subset(deletions)
				});
				if is_rest {
					// owned, as both the approval and the line keep it
					approved.left = Some(held.token.clone());
					held.line = LeftLine::Printed;
				}
				is_rest
			}
			_ => false,
		};
		if is_rest {
			self.print_held(ui, pair, count, Some(ApprovalLeft::Unread));
		} else {
			self.left_held.remove(&pair);
			self.print_held(ui, pair, count, None);
		}
	}

	/// Says that a pass of `pair` held back `count` deletions, and what is to be done about them:
	/// nothing for now where they are what an approval `left`.
	fn print_held(&mut self, ui: &mut UI, pair: PairId, count: usize, left: Option<ApprovalLeft>) {
		let message = match left {
			Some(ApprovalLeft::Unread) => format!(
				"Held back {count} deletions the approval did not apply, since some local \
				 files could not be read. They stay held until the sync can read those files"
			),
			Some(ApprovalLeft::Unapplied) => format!(
				"Held back {count} deletions the approval did not apply, since some local \
				 files could not be read or the cloud's listing could not be trusted. They stay \
				 held until the sync can read those files or trust that listing"
			),
			None if self.asks => format!(
				"Held back {count} deletions. You are asked whether to apply them once the pass has ended"
			),
			None => format!(
				"Held back {count} deletions. If you wish to execute them, re-run the command with --approve-mass-deletions"
			),
		};
		self.print_needs_attention(ui, pair, &message);
	}

	/// Queues in `questions` what the ended pass of `pair` that `report` is of leaves to ask about,
	/// once this log has printed its events: all of it but the deletions it printed as what an
	/// approval left ([`ApprovalLeft`]), which approving again would not apply.
	fn raise_questions<T>(&self, questions: &mut Questions<T>, pair: PairId, report: &SyncReport) {
		let left = self.left_held.get(&pair).and_then(|held| match held.line {
			LeftLine::Printed => Some(held.token.as_str()),
			LeftLine::Unconfirmed { .. } => None,
		});
		questions.raise(pair, report, left);
	}

	fn print_needs_attention(&mut self, ui: &mut UI, pair: PairId, msg: &str) {
		self.print_line(
			ui,
			pair,
			LineKind::Kept,
			&format!("{} {}", style("[NEEDS ATTENTION]").yellow().bold(), msg),
		);
	}

	/// Prints what `question` is about, before its prompt, and clears the status line, since the
	/// prompt has the terminal until it is answered.
	fn print_intro(&mut self, ui: &mut UI, question: &Question) {
		let pair = question.pair();
		let mut intro = question.intro().into_iter();
		if let Some(first) = intro.next() {
			self.print_needs_attention(ui, pair, &first);
		}
		for line in intro {
			self.print_line(ui, pair, LineKind::Kept, &line);
		}
		self.clear_status();
	}

	/// Says that `decision` leaves its question unsettled: it was left for now, could not be asked,
	/// or came too late. A decision that settles something prints nothing here, as the caller
	/// carries it out and says what it did.
	fn print_unanswered(&mut self, ui: &mut UI, decision: &Decision) {
		match decision {
			Decision::Left(question) => {
				self.print_needs_attention(ui, question.pair(), &questions::left_line(question));
			}
			Decision::Failed { question, error } => {
				let line = questions::failed_line(question, error);
				self.print_line(ui, question.pair(), LineKind::Failure, &line);
			}
			Decision::TooLate(question) => {
				self.print_needs_attention(
					ui,
					question.pair(),
					&questions::too_late_line(question),
				);
			}
			Decision::Approve(_) | Decision::Resolve { .. } => {}
		}
	}

	fn print_approved(&mut self, ui: &mut UI, pair: PairId, msg: &str) {
		if let Output::Json { .. } = self.output {
			ui.print(&json_events::approved_line(pair, &self.label(pair), msg));
		}
		self.print_line(
			ui,
			pair,
			LineKind::Kept,
			&format!("{} {}", style("[APPROVED]").green().bold(), msg),
		);
	}

	/// Says what changed from `last` to `current`, the health of `pair`'s watch: with `--json`,
	/// the whole status; otherwise a line for each change worth knowing about.
	fn print_watch_status(
		&mut self,
		ui: &mut UI,
		pair: PairId,
		last: &WatchStatus,
		current: &WatchStatus,
	) {
		if watch_status::unchanged(last, current) {
			return;
		}
		if let Output::Json { .. } = self.output {
			ui.print(&json_events::watch_status_line(
				pair,
				&self.label(pair),
				current,
			));
		}
		for notice in watch_status::notices(last, current, cfg!(target_os = "linux")) {
			let kind = if notice.failure {
				LineKind::Failure
			} else {
				LineKind::Kept
			};
			self.print_line(ui, pair, kind, &notice.text);
		}
	}

	/// Prints `msg`, a line of the sync's own rather than a pair's, dimmed.
	fn print_note(&mut self, ui: &mut UI, msg: &str) {
		info!("{msg}");
		self.clear_status();
		ui.print_muted(msg);
		self.redraw_status();
	}

	/// Says that the conflict at `rel_path` of `pair` could not be resolved, as `error` says: with
	/// `--json`, as a `resolve_failed` object; otherwise as a failure.
	fn print_resolve_failure(
		&mut self,
		ui: &mut UI,
		pair: PairId,
		rel_path: &str,
		error: &filen_sdk_rs::Error,
	) {
		let label = self.label(pair);
		let message = resolve_failure_message(rel_path, Cow::Borrowed(&label), error);
		if let Output::Json { .. } = self.output {
			info!("[{label}] {message}");
			ui.print(&json_events::resolve_failed_line(
				pair, &label, rel_path, &message,
			));
			return;
		}
		self.print_failure(ui, &message);
	}

	/// Prints a failure that is not an event's, such as a paused pair.
	fn print_failure(&mut self, ui: &mut UI, msg: &str) {
		self.clear_status();
		ui.print_failure(msg);
		self.redraw_status();
	}

	/// Redraws the status line, if there is one, as after a line printed above it.
	fn redraw_status(&mut self) {
		if let Output::Text {
			status: Some(status),
			..
		} = &mut self.output
		{
			status.draw(&self.transfers);
		}
	}

	/// Redraws the status line, if there is one, at most as often as it redraws for progress.
	fn tick(&mut self, now: Instant) {
		if let Output::Text {
			status: Some(status),
			..
		} = &mut self.output
		{
			status.tick(&self.transfers, now);
		}
	}

	/// Clears the status line, if there is one, for what is printed next.
	fn clear_status(&mut self) {
		if let Output::Text {
			status: Some(status),
			..
		} = &mut self.output
		{
			status.clear();
		}
	}
}

/// `summary`, a pass's, saying that `repeated` of its failures were left out.
fn with_repeated_failures(summary: &str, repeated: usize) -> String {
	format!("{summary} ({repeated} not printed again, as an earlier pass failed the same way)")
}

fn approved_deletions_line(count: usize) -> String {
	format!("Approved {count} deletions")
}

/// What resolving the conflict at `rel_path` with `resolution` did, `resolved` saying where the
/// losing local copy went, if anywhere: kept beside the winner, or moved aside into the trash.
fn resolved_conflict_lines(
	rel_path: &str,
	resolution: ConflictResolution,
	resolved: ConflictResolved,
) -> Vec<String> {
	let kept = match resolution {
		ConflictResolution::KeepLocal => "kept local version",
		ConflictResolution::KeepRemote => "kept remote version",
		ConflictResolution::KeepBoth => "kept both versions",
	};
	let mut lines = vec![format!("Conflict resolved for {rel_path}, {kept}")];
	if let Some(kept_as) = resolved.kept_as {
		lines.push(format!(
			"Conflict resolved for {rel_path}, local copy kept as {kept_as}"
		));
	}
	if let Some(quarantined) = resolved.quarantined {
		lines.push(format!(
			"Conflict resolved for {rel_path}, moved aside to {}",
			quarantined.display()
		));
	}
	lines
}

/// Why the conflict at `rel_path` of the pair labelled `label` could not be resolved, as `e` says:
/// for a resolution that cannot clear it, why and which can.
fn resolve_failure_message(rel_path: &str, label: Cow<'_, str>, e: &filen_sdk_rs::Error) -> String {
	match e.downcast_ref::<ResolutionRefused>() {
		Some(refused) => format!(
			"{} cannot resolve the conflict at {rel_path} in the sync pair {label}: {}. Resolve it \
			 with {} instead",
			conflict_resolutions::flag_name(refused.resolution),
			questions::held_for(refused.reason),
			conflict_resolutions::resolution_flags(refused.reason)
		),
		None => {
			format!("Failed to resolve the conflict for {rel_path} in the sync pair {label}: {e}")
		}
	}
}

fn paused_message(pair: PairId, label: Cow<'_, str>) -> String {
	format!(
		"The sync pair {label} is paused, so it is not synced. Resume it with `filen \
		 resume-sync-pair {pair}`."
	)
}

/// The directories `sync` reads sync pairs files from, for the config directory of `config`.
fn sync_dirs(config: &CliConfig) -> SyncDirs<'_> {
	SyncDirs::new(
		&config.config_dir,
		config.config_dir_is_default,
		dirs::home_dir().as_deref(),
	)
}

/// Opens the sync engine on its database in the config directory, which only one engine can hold
/// at a time: a failure says so when another holds it.
async fn open_engine(config: &CliConfig, client: &Arc<Client>) -> Result<SyncEngine> {
	let db_path = config.config_dir.join("sync-engine.db");
	SyncEngine::open(Arc::clone(client), db_path.clone())
		.await
		.map_err(|e| UI::failure(&open_failure(&e, &db_path)))
}

/// Why the sync engine's database at `db_path` could not be opened, as `error` says.
fn open_failure(error: &filen_sdk_rs::Error, db_path: &Path) -> String {
	if error.downcast_ref::<BaselineInUse>().is_some() {
		format!(
			"Another `filen sync` (or another program using {}) is running; only one can use the \
			 sync database at a time",
			db_path.display()
		)
	} else {
		format!(
			"Failed to open the sync engine at {}: {error}",
			db_path.display()
		)
	}
}

/// One line for each path the pass left alone and why, so files that go unsynced, a name
/// collision's above all, do not hide behind a pass that otherwise completed without errors.
fn unsyncable_notices(unsyncable: &[UnsyncablePath]) -> Vec<String> {
	unsyncable
		.iter()
		.map(|path| {
			let hint = match path.reason {
				UnsyncableReason::LocalNameCollision | UnsyncableReason::RemoteNameCollision => {
					". Rename one of them to sync both"
				}
				UnsyncableReason::RemoteNameNotStorable { .. } => {
					". Rename it in the cloud to sync it"
				}
				UnsyncableReason::InvalidName { .. }
				| UnsyncableReason::RepeatedFailure { .. }
				| UnsyncableReason::RemoteUndecodable
				| UnsyncableReason::RemoteInvalidName { .. }
				| UnsyncableReason::RemoteBrokenParent
				| UnsyncableReason::LocalAlias { .. }
				| UnsyncableReason::RemoteContentHashMismatch { .. } => "",
			};
			format!("Cannot sync {}: {}{hint}", path.rel_path, path.reason)
		})
		.collect()
}

/// The line of `event`, or `None` for a transfer's progress, which has none.
fn format_sync_event(event: &SyncEvent) -> Option<String> {
	Some(match event {
		SyncEvent::PassStarted { .. } => "Sync pass started".to_string(),
		SyncEvent::Planned { actions } => format!("Planned {actions} action(s)"),
		SyncEvent::Conflict { rel_path, reason } => match reason {
			ConflictReason::Diverged => {
				format!("Conflict: {rel_path} changed on both sides, left untouched")
			}
			ConflictReason::RemoteKeepsDir
			| ConflictReason::RemoteKeepsFile
			| ConflictReason::LocalKeepsDir
			| ConflictReason::LocalKeepsFile => {
				format!("Conflict: {rel_path} left untouched, as {reason}")
			}
		},
		SyncEvent::DeletionsHeld {
			count,
			reason,
			pass_token: _,
		} => format!("Held back {count} deletion(s): {reason}"),
		// A transfer runs alongside others and reports its event once it has landed.
		SyncEvent::Uploading { rel_path } => format!("Uploaded {rel_path}"),
		SyncEvent::Downloading { rel_path } => format!("Downloaded {rel_path}"),
		SyncEvent::Progress { .. } => return None,
		SyncEvent::NetworkState {
			rel_path, state, ..
		} => match state {
			TransferNetState::Retrying { next_in_ms, .. } => {
				format!("Retrying {rel_path} in {}s", next_in_ms.div_ceil(1000))
			}
			TransferNetState::WaitingForNetwork => {
				format!("Waiting for the network to go on with {rel_path}")
			}
			TransferNetState::Resumed => format!("Resumed {rel_path}"),
			TransferNetState::Ended => return None,
		},
		// The other actions report their event before they run, so an `ActionFailed` can follow; the
		// pass's summary counts what was done.
		SyncEvent::CreatingRemoteDir { rel_path } => {
			format!("Creating remote directory {rel_path}")
		}
		SyncEvent::CreatingLocalDir { rel_path } => {
			format!("Creating local directory {rel_path}")
		}
		SyncEvent::TrashingRemote { rel_path } => format!("Trashing remote {rel_path}"),
		SyncEvent::DeletingLocal { rel_path } => format!("Deleting local {rel_path}"),
		SyncEvent::MovingRemote { from, to } => format!("Moving remote {from} -> {to}"),
		SyncEvent::MovingLocal { from, to } => format!("Moving local {from} -> {to}"),
		SyncEvent::Quarantined { rel_path, bin_path } => format!(
			"Moved the local copy of {rel_path} aside to {}",
			bin_path.display()
		),
		SyncEvent::ActionFailed(failure) => {
			format!("Failed to sync {}: {}", failure.rel_path, failure.error)
		}
		SyncEvent::Interrupted { actions } => {
			format!("Sync pass interrupted, {actions} action(s) not carried out")
		}
		SyncEvent::AdoptedBaseline { rel_path } => {
			format!("{rel_path} is already in sync")
		}
		SyncEvent::PassCompleted { report } => format!(
			"Sync pass completed: {} uploaded, {} downloaded, {} remote / {} local dir(s) created, \
				 {} trashed remotely, {} deleted locally, {} moved remotely, {} moved locally, \
				 {} conflict(s), {} error(s)",
			report.uploaded,
			report.downloaded,
			report.remote_dirs_created,
			report.local_dirs_created,
			report.remotely_trashed,
			report.locally_deleted,
			report.moved_remote,
			report.moved_local,
			report.conflicts.len(),
			error_count(report),
		),
		SyncEvent::PassFailed { error, .. } => format!("Sync pass failed: {error}"),
		SyncEvent::AwaitingRemote => "Waiting for the remote folder to finish indexing".to_string(),
		SyncEvent::Scanning { progress } => format!(
			"Scanning local files: {} found, {}/{} file(s) hashed ({}/{} bytes)",
			progress.entries,
			progress.files_hashed,
			progress.files_to_hash,
			progress.bytes_hashed,
			progress.bytes_to_hash,
		),
	})
}

#[cfg(test)]
mod tests {
	use std::{
		borrow::Cow,
		collections::HashMap,
		path::Path,
		sync::Arc,
		time::{Duration, Instant},
	};

	use filen_sdk_rs::{
		Error, ErrorKind,
		sync_engine::{
			BaselineInUse, ConflictReason, ConflictResolution, DeletionDecisionOutcome,
			GuardReason, HaltReason, PlannedAction, PlannedActionKind, PlannedNodeKind,
			ResolutionRefused, SyncFailure, SyncFailureStep, SyncMode, SyncProblemCause,
			SyncReport, TransferDirection, UnsyncablePath, UnsyncableReason,
		},
	};
	use serde_json::{Value, json};

	use super::{
		ConflictResolutions, EventLog, Output, PairId, Passes, Question, Questions, Settle,
		Settlement, SyncCommands, SyncEvent, WatchConfig, format_sync_event, given_pairs,
		open_failure, passes_of, paused_message, unsyncable_notices,
	};
	use crate::{commands::Commands, parse_repl_line, ui::test_support::Printed};

	/// The pairs the REPL line `line`, a `sync` command, gives.
	fn pairs_of(line: &str) -> Vec<String> {
		match parse_repl_line(line).unwrap().command {
			Some(Commands::Sync(SyncCommands::Sync {
				pairs,
				pair_options,
				..
			})) => given_pairs(pairs, pair_options),
			other => panic!("expected a sync command, got {other:?}"),
		}
	}

	/// The command of the REPL line `line`.
	fn command_of(line: &str) -> SyncCommands {
		match parse_repl_line(line).unwrap().command {
			Some(Commands::Sync(command)) => command,
			other => panic!("expected a sync command, got {other:?}"),
		}
	}

	#[test]
	fn set_sync_mode_takes_any_name_of_a_mode_and_deletes_nothing_by_default() {
		let SyncCommands::SetSyncMode {
			pair,
			mode,
			propagate_deletions,
		} = command_of("set-sync-mode docs lb")
		else {
			panic!("expected set-sync-mode");
		};

		assert_eq!(
			(pair.as_str(), mode, propagate_deletions),
			("docs", SyncMode::LocalBackup, false)
		);
	}

	#[test]
	fn set_sync_mode_with_an_unknown_mode_is_a_usage_error() {
		assert!(parse_repl_line("set-sync-mode docs mirror").is_err());
	}

	#[test]
	fn resolve_sync_conflict_takes_exactly_one_side() {
		assert!(matches!(
			command_of("resolve-sync-conflict 2 a.txt --keep-remote"),
			SyncCommands::ResolveSyncConflict {
				keep_local: false,
				keep_remote: true,
				keep_both: false,
				..
			}
		));
		assert!(parse_repl_line("resolve-sync-conflict 2 a.txt").is_err());
		assert!(parse_repl_line("resolve-sync-conflict 2 a.txt --keep-local --keep-both").is_err());
	}

	#[test]
	fn a_dry_run_runs_no_pass_so_takes_no_flag_about_passes() {
		assert!(matches!(
			command_of("sync /a:/b --dry-run"),
			SyncCommands::Sync { dry_run: true, .. }
		));
		for flags in [
			"--once",
			"--continuous",
			"--approve-mass-deletions",
			"--keep-local a",
			"--debounce-ms 100",
			"--safety-net-secs 60",
		] {
			assert!(
				parse_repl_line(&format!("sync /a:/b --dry-run {flags}")).is_err(),
				"{flags}"
			);
		}
	}

	#[test]
	fn the_watch_timings_are_given_in_milliseconds_and_seconds() {
		let SyncCommands::Sync {
			debounce_ms,
			safety_net_secs,
			..
		} = command_of("sync /a:/b --debounce-ms 250 --safety-net-secs 60")
		else {
			panic!("expected sync");
		};
		assert_eq!(debounce_ms, Some(Duration::from_millis(250)));
		assert_eq!(safety_net_secs, Some(Duration::from_secs(60)));
		let SyncCommands::Sync {
			debounce_ms,
			safety_net_secs,
			..
		} = command_of("sync /a:/b")
		else {
			panic!("expected sync");
		};
		assert_eq!((debounce_ms, safety_net_secs), (None, None));
	}

	/// The watch timings given reach the watches, which `sync_continuously` hands them to.
	#[test]
	fn a_continuous_sync_watches_on_the_timings_given() {
		let SyncCommands::Sync {
			dry_run,
			once,
			debounce_ms,
			safety_net_secs,
			..
		} = command_of("sync /a:/b --debounce-ms 250 --safety-net-secs 60")
		else {
			panic!("expected sync");
		};

		assert!(
			passes_of(dry_run, once, debounce_ms, safety_net_secs).unwrap()
				== Passes::Continuous(WatchConfig {
					debounce: Duration::from_millis(250),
					safety_net: Duration::from_secs(60),
				})
		);
		assert!(
			passes_of(false, false, None, None).unwrap()
				== Passes::Continuous(WatchConfig::default())
		);
		assert!(passes_of(false, true, None, None).unwrap() == Passes::Once);
		assert!(passes_of(true, false, None, None).unwrap() == Passes::DryRun);
	}

	#[test]
	fn the_watch_timings_take_only_numbers_in_range_and_only_without_once() {
		for flags in [
			"--debounce-ms 0",
			"--debounce-ms 600001",
			"--safety-net-secs 0",
			"--safety-net-secs 86401",
			"--safety-net-secs 1m",
			"--once --debounce-ms 100",
			"--once --safety-net-secs 60",
		] {
			assert!(
				parse_repl_line(&format!("sync /a:/b {flags}")).is_err(),
				"{flags}"
			);
		}
		assert!(parse_repl_line("sync /a:/b --continuous --debounce-ms 100").is_ok());
	}

	#[test]
	fn a_sync_pair_can_be_an_argument() {
		assert_eq!(
			pairs_of("sync /home/me/docs:/docs"),
			["/home/me/docs:/docs"]
		);
	}

	#[test]
	fn sync_pairs_given_as_arguments_and_with_pair_are_all_synced() {
		assert_eq!(
			pairs_of("sync /a:/b --pair /c:lb:/d /e:/f"),
			["/a:/b", "/e:/f", "/c:lb:/d"]
		);
	}

	/// A pass that held case twins back completes with no errors, so the twins are named on their
	/// own lines, with what resolves them.
	#[test]
	fn a_pass_that_held_back_name_collisions_names_each_path() {
		let unsyncable = [
			UnsyncablePath {
				rel_path: "docs/Report.txt".to_string(),
				reason: UnsyncableReason::LocalNameCollision,
			},
			UnsyncablePath {
				rel_path: "docs/report.txt".to_string(),
				reason: UnsyncableReason::LocalNameCollision,
			},
			UnsyncablePath {
				rel_path: "R.txt".to_string(),
				reason: UnsyncableReason::RemoteNameCollision,
			},
		];

		assert_eq!(
			unsyncable_notices(&unsyncable),
			[
				"Cannot sync docs/Report.txt: another local item's name is the same once case and \
				 Unicode form are folded. Rename one of them to sync both",
				"Cannot sync docs/report.txt: another local item's name is the same once case and \
				 Unicode form are folded. Rename one of them to sync both",
				"Cannot sync R.txt: another remote item's name is the same once case is folded. \
				 Rename one of them to sync both",
			]
		);
	}

	/// Every other reason a path is left alone is named the same way, without the rename hint.
	#[test]
	fn a_pass_that_left_a_path_alone_for_another_reason_names_it() {
		let unsyncable = [UnsyncablePath {
			rel_path: "nul".to_string(),
			reason: UnsyncableReason::InvalidName {
				detail: "reserved".to_string(),
			},
		}];

		assert_eq!(
			unsyncable_notices(&unsyncable),
			["Cannot sync nul: the remote would reject this name: reserved"]
		);
	}

	/// A second sync on the same database is told what holds it, not shown the engine's error.
	#[test]
	fn a_database_another_sync_holds_says_so() {
		let db_path = Path::new("/config/sync-engine.db");
		let error = Error::custom_with_source(
			ErrorKind::IO,
			BaselineInUse {
				path: db_path.to_path_buf(),
			},
			None::<&str>,
		);

		assert_eq!(
			open_failure(&error, db_path),
			"Another `filen sync` (or another program using /config/sync-engine.db) is running; \
			 only one can use the sync database at a time"
		);
	}

	/// The engine reports a transfer once it has landed.
	#[test]
	fn a_transfer_is_named_once_it_is_done() {
		assert_eq!(
			format_sync_event(&SyncEvent::Uploading {
				rel_path: "a.txt".to_string()
			})
			.as_deref(),
			Some("Uploaded a.txt")
		);
		assert_eq!(
			format_sync_event(&SyncEvent::Downloading {
				rel_path: "b.txt".to_string()
			})
			.as_deref(),
			Some("Downloaded b.txt")
		);
	}

	/// A pass's summary counts its failures and the condition it halted on, not what became of an
	/// approval of its held batch, which its held deletions tell of.
	#[test]
	fn a_pass_summary_counts_a_halt_but_not_a_refused_approval() {
		let mut report = SyncReport::default();
		report.failures = vec![SyncFailure {
			rel_path: "a.txt".to_owned(),
			step: SyncFailureStep::Download,
			cause: SyncProblemCause::DeviceFull,
			error: Arc::new(Error::custom(ErrorKind::IO, "no space left on device")),
		}];
		report.halted = Some(HaltReason::LocalStorageFull);
		report.deletion_decision = Some(DeletionDecisionOutcome::ApprovalRefused(
			GuardReason::RemoteUnconverged { deletions: 2 },
		));

		assert_eq!(
			format_sync_event(&SyncEvent::PassCompleted { report }).as_deref(),
			Some(
				"Sync pass completed: 0 uploaded, 0 downloaded, 0 remote / 0 local dir(s) created, 0 \
				 trashed remotely, 0 deleted locally, 0 moved remotely, 0 moved locally, 0 \
				 conflict(s), 2 error(s)"
			)
		);
	}

	/// The engine reports any other action before it runs it, so the line does not claim it is done.
	#[test]
	fn any_other_action_is_named_as_it_starts() {
		let path = || "d".to_string();
		let lines = [
			SyncEvent::CreatingRemoteDir { rel_path: path() },
			SyncEvent::CreatingLocalDir { rel_path: path() },
			SyncEvent::TrashingRemote { rel_path: path() },
			SyncEvent::DeletingLocal { rel_path: path() },
			SyncEvent::MovingRemote {
				from: path(),
				to: "e".to_string(),
			},
			SyncEvent::MovingLocal {
				from: path(),
				to: "e".to_string(),
			},
		]
		.map(|event| format_sync_event(&event).unwrap());

		assert_eq!(
			lines,
			[
				"Creating remote directory d",
				"Creating local directory d",
				"Trashing remote d",
				"Deleting local d",
				"Moving remote d -> e",
				"Moving local d -> e",
			]
		);
	}

	/// Each line `events` of pair 1, labelled `L`, print to stdout and to stderr with `output`,
	/// from the label on.
	fn printed(output: Output, events: &[SyncEvent]) -> (Vec<String>, Vec<String>) {
		let out = Printed::default();
		let err = Printed::default();
		let mut ui = Printed::split_ui(&out, &err);
		let labels = HashMap::from([(1, "L".to_string())]);
		let settle = Settle {
			approve_mass_deletions: false,
			conflict_resolutions: ConflictResolutions::new(vec![], vec![], vec![]).unwrap(),
		};
		let mut log = EventLog::new(&labels, &settle, output);
		for event in events {
			let _ = log.print(&mut ui, 1, event);
		}
		let lines = |printed: &Printed| {
			console::strip_ansi_codes(&printed.lines_or_empty())
				.lines()
				// after the time
				.map(|line| line.split_once("] ").unwrap().1.to_owned())
				.collect()
		};
		(lines(&out), lines(&err))
	}

	/// The upload of `b` failed, denied.
	fn b_denied() -> SyncEvent {
		SyncEvent::ActionFailed(SyncFailure {
			rel_path: "b".to_string(),
			step: SyncFailureStep::Upload,
			cause: SyncProblemCause::Unknown,
			error: Arc::new(Error::custom(ErrorKind::IO, "denied")),
		})
	}

	/// The line [`b_denied`] prints.
	const B_DENIED: &str = "[L]: Failed to sync b: Error of kind IO: context: denied";

	/// A pass that uploaded a file, failed another and held back a conflict.
	fn a_pass() -> Vec<SyncEvent> {
		vec![
			SyncEvent::PassStarted {
				mode: SyncMode::TwoWay,
			},
			SyncEvent::Conflict {
				rel_path: "c".to_string(),
				reason: ConflictReason::Diverged,
			},
			SyncEvent::Uploading {
				rel_path: "a".to_string(),
			},
			b_denied(),
			SyncEvent::PassCompleted {
				report: SyncReport::default(),
			},
		]
	}

	#[test]
	fn every_event_has_a_line_and_failures_go_to_stderr() {
		let (out, err) = printed(
			Output::Text {
				quiet: false,
				status: None,
			},
			&a_pass(),
		);

		assert_eq!(
			out,
			[
				"[L]: Sync pass started",
				"[L]: Conflict: c changed on both sides, left untouched",
				"[L]: [NEEDS ATTENTION] Conflict detected. To resolve it, re-run the command with \
				 --keep-local/--keep-remote/--keep-both \"c\"",
				"[L]: Uploaded a",
				"[L]: Sync pass completed: 0 uploaded, 0 downloaded, 0 remote / 0 local dir(s) \
				 created, 0 trashed remotely, 0 deleted locally, 0 moved remotely, 0 moved locally, \
				 0 conflict(s), 0 error(s)",
			]
		);
		assert_eq!(err, [B_DENIED]);
	}

	/// A path that fails the same way on the next pass is not named again, but counted.
	#[test]
	fn a_failure_that_comes_back_is_printed_once_and_counted() {
		let pass = || {
			[
				SyncEvent::PassStarted {
					mode: SyncMode::TwoWay,
				},
				b_denied(),
				SyncEvent::PassCompleted {
					report: SyncReport::default(),
				},
			]
		};
		let (out, err) = printed(
			Output::Text {
				quiet: false,
				status: None,
			},
			&[pass(), pass()].concat(),
		);

		let summary = "[L]: Sync pass completed: 0 uploaded, 0 downloaded, 0 remote / 0 local dir(s) \
			 created, 0 trashed remotely, 0 deleted locally, 0 moved remotely, 0 moved locally, 0 \
			 conflict(s), 0 error(s)";
		assert_eq!(
			out,
			[
				"[L]: Sync pass started".to_owned(),
				summary.to_owned(),
				"[L]: Sync pass started".to_owned(),
				format!("{summary} (1 not printed again, as an earlier pass failed the same way)"),
			]
		);
		assert_eq!(err, [B_DENIED]);
	}

	/// When the sync can ask at the terminal, what needs attention says that it will.
	#[test]
	fn what_needs_attention_says_it_is_asked_about_when_it_can_be() {
		let out = Printed::default();
		let mut ui = Printed::split_ui(&out, &Printed::default());
		let labels = HashMap::from([(1, "L".to_string())]);
		let settle = Settle {
			approve_mass_deletions: false,
			conflict_resolutions: ConflictResolutions::new(vec![], vec![], vec![]).unwrap(),
		};
		let mut log = EventLog::new(
			&labels,
			&settle,
			Output::Text {
				quiet: true,
				status: None,
			},
		);
		log.asks = true;

		for event in [
			SyncEvent::Conflict {
				rel_path: "c".to_string(),
				reason: ConflictReason::Diverged,
			},
			SyncEvent::DeletionsHeld {
				count: 3,
				reason: GuardReason::FirstSyncWithDeletions { deletions: 3 },
				pass_token: "t".to_string(),
			},
		] {
			let _ = log.print(&mut ui, 1, &event);
		}

		let lines = console::strip_ansi_codes(&out.lines())
			.lines()
			.map(|line| line.split_once("] ").unwrap().1.to_owned())
			.collect::<Vec<_>>();
		assert_eq!(
			lines,
			[
				"[L]: [NEEDS ATTENTION] Conflict detected at c. You are asked which version to keep \
				 once the pass has ended",
				"[L]: [NEEDS ATTENTION] Held back 3 deletions. You are asked whether to apply them \
				 once the pass has ended",
			]
		);
	}

	#[test]
	fn quiet_keeps_what_needs_attention_failures_and_the_pass_summary() {
		let (out, err) = printed(
			Output::Text {
				quiet: true,
				status: None,
			},
			&a_pass(),
		);

		assert_eq!(
			out,
			[
				"[L]: [NEEDS ATTENTION] Conflict detected. To resolve it, re-run the command with \
				 --keep-local/--keep-remote/--keep-both \"c\"",
				"[L]: Sync pass completed: 0 uploaded, 0 downloaded, 0 remote / 0 local dir(s) \
				 created, 0 trashed remotely, 0 deleted locally, 0 moved remotely, 0 moved locally, \
				 0 conflict(s), 0 error(s)",
			]
		);
		assert_eq!(err, [B_DENIED]);
	}

	/// With `--json`, each event is a line of JSON, a transfer's progress at most once a second for
	/// each pair, and what needs attention is left to the events' objects.
	#[test]
	fn json_prints_an_object_for_each_event_and_throttles_progress() {
		let out = Printed::default();
		let err = Printed::default();
		let mut ui = Printed::split_ui(&out, &err);
		let labels = HashMap::from([(1, "L".to_string())]);
		let settle = Settle {
			approve_mass_deletions: false,
			conflict_resolutions: ConflictResolutions::new(vec![], vec![], vec![]).unwrap(),
		};
		let mut log = EventLog::new(
			&labels,
			&settle,
			Output::Json {
				progress: HashMap::new(),
			},
		);
		let progress = |bytes| SyncEvent::Progress {
			rel_path: "a".to_string(),
			direction: TransferDirection::Upload,
			bytes,
			total: 10,
		};
		let start = Instant::now();
		for (event, at) in [
			(
				SyncEvent::Conflict {
					rel_path: "c".to_string(),
					reason: ConflictReason::Diverged,
				},
				0,
			),
			(progress(1), 0),
			(progress(2), 999),
			(progress(3), 1000),
		] {
			let _ = log.print_at(&mut ui, 1, &event, start + Duration::from_millis(at));
		}
		log.print_approved(&mut ui, 1, "Approved 3 deletions");

		let lines = out
			.lines()
			.lines()
			.map(|line| serde_json::from_str::<Value>(line).unwrap())
			.collect::<Vec<_>>();
		let progress = |bytes: u64| {
			json!({
				"pair": 1, "label": "L", "event": "progress", "path": "a", "direction": "upload",
				"bytes": bytes, "total": 10, "pass_uploaded_bytes": bytes, "pass_downloaded_bytes": 0,
			})
		};
		assert_eq!(
			lines,
			[
				json!({
					"pair": 1, "label": "L", "event": "conflict", "path": "c", "reason": "diverged",
					"resolutions": ["keep_local", "keep_remote", "keep_both"],
				}),
				progress(1),
				progress(3),
				json!({
					"pair": 1, "label": "L", "event": "approved",
					"message": "Approved 3 deletions",
				}),
			]
		);
		assert_eq!(err.lines_or_empty(), "");
	}

	/// With `--json`, a failure that is an event is its object on stdout, and stderr stays empty.
	#[test]
	fn json_prints_failed_actions_and_passes_as_objects_on_stdout() {
		let out = Printed::default();
		let err = Printed::default();
		let mut ui = Printed::split_ui(&out, &err);
		let labels = HashMap::from([(1, "L".to_string())]);
		let settle = Settle {
			approve_mass_deletions: false,
			conflict_resolutions: ConflictResolutions::new(vec![], vec![], vec![]).unwrap(),
		};
		let mut log = EventLog::new(
			&labels,
			&settle,
			Output::Json {
				progress: HashMap::new(),
			},
		);
		for event in [b_denied(), pass_failed()] {
			let _ = log.print(&mut ui, 1, &event);
		}

		let events = out
			.lines()
			.lines()
			.map(|line| serde_json::from_str::<Value>(line).unwrap()["event"].clone())
			.collect::<Vec<_>>();
		assert_eq!(events, [json!("action_failed"), json!("pass_failed")]);
		assert_eq!(err.lines_or_empty(), "");
	}

	/// Whether `--approve-mass-deletions` approves a batch held back once `before` has been
	/// printed for the same pair.
	fn approves_held_after(before: &[SyncEvent]) -> bool {
		let mut ui = Printed::default().ui();
		let labels = HashMap::from([(1, "L".to_string())]);
		let settle = Settle {
			approve_mass_deletions: true,
			conflict_resolutions: ConflictResolutions::new(vec![], vec![], vec![]).unwrap(),
		};
		let mut log = EventLog::new(
			&labels,
			&settle,
			Output::Text {
				quiet: true,
				status: None,
			},
		);
		let held = SyncEvent::DeletionsHeld {
			count: 3,
			reason: GuardReason::ExceededThreshold {
				deletions: 3,
				limit: 2,
			},
			pass_token: "t".to_string(),
		};

		for event in before {
			let _ = log.print(&mut ui, 1, event);
		}
		matches!(
			log.print(&mut ui, 1, &held),
			Some(Settlement::ApproveDeletions {
				count: 3,
				pass_token: "t",
			})
		)
	}

	fn pass_failed() -> SyncEvent {
		SyncEvent::PassFailed {
			error: Arc::new(Error::custom(ErrorKind::IO, "offline")),
			cause: SyncProblemCause::Unknown,
		}
	}

	/// A pass that failed before it planned found nothing for the flags, so the next pass still
	/// applies them.
	#[test]
	fn a_pass_failed_before_planning_keeps_the_first_pass_flags() {
		let started = SyncEvent::PassStarted {
			mode: SyncMode::TwoWay,
		};

		assert!(approves_held_after(&[started, pass_failed()]));
	}

	/// A pass that failed once it had planned has seen what the flags settle, so a later pass
	/// does not apply them.
	#[test]
	fn a_pass_failed_after_planning_ends_the_first_pass() {
		let planned = SyncEvent::Planned { actions: 2 };

		assert!(!approves_held_after(&[planned, pass_failed()]));
	}

	/// What a sync prints of its pair's passes, and what it approves of them.
	enum Step {
		/// Boxed, as an event is far larger than an approval.
		Event(Box<SyncEvent>),
		/// The sync approved the batch held back under this token.
		Approve(&'static str),
	}

	/// The settings of a sync run with `--approve-mass-deletions`.
	fn approving_settle() -> Settle {
		Settle {
			approve_mass_deletions: true,
			conflict_resolutions: ConflictResolutions::new(vec![], vec![], vec![]).unwrap(),
		}
	}

	/// The log of a sync of the pair labelled in `labels`, run with `settle`, that asks at the
	/// terminal or not (`asks`) and prints only what must be read.
	fn quiet_log<'a>(
		labels: &'a HashMap<PairId, String>,
		settle: &'a Settle,
		asks: bool,
	) -> EventLog<'a> {
		let mut log = EventLog::new(
			labels,
			settle,
			Output::Text {
				quiet: true,
				status: None,
			},
		);
		log.asks = asks;
		log
	}

	/// The messages of the lines that need attention in `out`.
	fn needs_attention(out: &Printed) -> Vec<String> {
		console::strip_ansi_codes(&out.lines_or_empty())
			.lines()
			.filter_map(|line| line.split_once("[NEEDS ATTENTION] "))
			.map(|(_, message)| message.to_owned())
			.collect()
	}

	/// The lines that need attention once `steps` are printed for one pair, by a sync that asks at
	/// the terminal or not (`asks`) and runs with `--approve-mass-deletions`.
	fn attention_after(asks: bool, steps: Vec<Step>) -> Vec<String> {
		let out = Printed::default();
		let mut ui = Printed::split_ui(&out, &Printed::default());
		let labels = HashMap::from([(1, "L".to_string())]);
		let settle = approving_settle();
		let mut log = quiet_log(&labels, &settle, asks);
		for step in steps {
			match step {
				Step::Event(event) => {
					let _ = log.print(&mut ui, 1, &event);
				}
				Step::Approve(token) => log.note_approval(1, token),
			}
		}
		needs_attention(&out)
	}

	/// When a sync raises the questions about what its passes leave.
	#[derive(Clone, Copy)]
	enum Mode {
		/// As each pass ends, the flags' approval noted as the deletions are held, as `continuous`
		/// does.
		Continuous,
		/// Once the last pass has ended, as `once` does, which carries out the flags' approval once
		/// the pass it settles has ended: a step of its own.
		Once,
	}

	/// The tokens of the held batches `questions` asks about from now on, each answered "not now"
	/// unless a later [`Step::Approve`] approves it.
	fn deletions_asked<T>(questions: &mut Questions<T>) -> Vec<String> {
		std::iter::from_fn(|| questions.take_next())
			.filter_map(|question| match question {
				Question::Deletions(batch) => Some(batch.token),
				Question::Conflict { .. } => None,
			})
			.collect()
	}

	/// The lines that need attention once `steps` are printed for one pair, by a sync that asks at
	/// the terminal and runs with `--approve-mass-deletions`, and the tokens of the held batches it
	/// asks about, raised as `mode` says.
	fn asked_after(mode: Mode, steps: Vec<Step>) -> (Vec<String>, Vec<String>) {
		let out = Printed::default();
		let mut ui = Printed::split_ui(&out, &Printed::default());
		let labels = HashMap::from([(1, "L".to_string())]);
		let settle = approving_settle();
		let mut log = quiet_log(&labels, &settle, true);
		let mut questions = Questions::<()>::new(true);
		let mut asked = Vec::new();
		// the event that ended the last pass, which `once` raises the questions of
		let mut last_ended = None;
		for step in steps {
			match step {
				Step::Event(event) => {
					if let (
						Mode::Continuous,
						Some(Settlement::ApproveDeletions { pass_token, .. }),
					) = (mode, log.print(&mut ui, 1, &event))
					{
						questions.settled_batch(1, pass_token);
						log.note_approval(1, pass_token);
					}
					if let SyncEvent::PassCompleted { report } = event.as_ref() {
						match mode {
							Mode::Continuous => log.raise_questions(&mut questions, 1, report),
							Mode::Once => last_ended = Some(event),
						}
					}
				}
				Step::Approve(token) => log.note_approval(1, token),
			}
			asked.extend(deletions_asked(&mut questions));
		}
		if let Some(SyncEvent::PassCompleted { report }) = last_ended.as_deref() {
			log.raise_questions(&mut questions, 1, report);
			asked.extend(deletions_asked(&mut questions));
		}
		(needs_attention(&out), asked)
	}

	fn started() -> Step {
		Step::Event(Box::new(SyncEvent::PassStarted {
			mode: SyncMode::TwoWay,
		}))
	}

	fn held(count: usize, reason: &GuardReason, token: &str) -> Step {
		Step::Event(Box::new(SyncEvent::DeletionsHeld {
			count,
			reason: reason.clone(),
			pass_token: token.to_string(),
		}))
	}

	fn completed(guard: Option<GuardReason>) -> Step {
		// some of its fields are the engine's own, so it is filled in rather than built
		let mut report = SyncReport::default();
		report.guard = guard;
		Step::Event(Box::new(SyncEvent::PassCompleted { report }))
	}

	/// The end of a pass that held back for `reason` under `token` the deletions from the cloud of
	/// the files at `paths`.
	fn completed_holding(reason: GuardReason, token: &str, paths: &[&str]) -> Step {
		// some of its fields are the engine's own, so it is filled in rather than built
		let mut report = SyncReport::default();
		report.guard = Some(reason);
		report.deletion_token = Some(token.to_owned());
		report.held = paths
			.iter()
			.map(|path| PlannedAction {
				kind: PlannedActionKind::TrashRemote,
				rel_path: (*path).to_owned(),
				node: PlannedNodeKind::File,
				size: None,
				transfer: None,
			})
			.collect();
		Step::Event(Box::new(SyncEvent::PassCompleted { report }))
	}

	/// A pass that holds back for `reason` under `token` the deletions from the cloud of the files
	/// at `paths`.
	fn pass_holding(reason: &GuardReason, token: &str, paths: &[&str]) -> [Step; 3] {
		[
			started(),
			held(paths.len(), reason, token),
			completed_holding(reason.clone(), token, paths),
		]
	}

	/// The 5 deletions of a batch the sync approves.
	const APPROVED: [&str; 5] = ["a", "b", "c", "d", "e"];
	/// 2 of [`APPROVED`], which an approval that applied the other 3 leaves.
	const REST: [&str; 2] = ["a", "b"];
	/// 2 deletions, one of [`APPROVED`] and one nobody approved.
	const CHANGED: [&str; 2] = ["a", "x"];

	/// A first pass that held [`APPROVED`] for an incomplete scan under `t1`, which the flag
	/// approved, then the start of the pass that acts on the approval.
	fn approved_scan_incomplete_batch() -> Vec<Step> {
		vec![
			started(),
			held(5, &GuardReason::ScanIncomplete, "t1"),
			completed_holding(GuardReason::ScanIncomplete, "t1", &APPROVED),
			Step::Approve("t1"),
			started(),
		]
	}

	/// The end of the pass that acts on the approval of [`approved_scan_incomplete_batch`], having
	/// held [`REST`] back under `token`, as the rest of the approved batch is.
	fn rest_held(token: &str) -> [Step; 2] {
		[
			held(2, &GuardReason::ScanIncomplete, token),
			completed_holding(GuardReason::ScanIncomplete, token, &REST),
		]
	}

	const ASKED: &str =
		"Held back 2 deletions. You are asked whether to apply them once the pass has ended";
	const ASKED_FIVE: &str =
		"Held back 5 deletions. You are asked whether to apply them once the pass has ended";
	const RE_RUN: &str = "Held back 2 deletions. If you wish to execute them, re-run the command \
						  with --approve-mass-deletions";
	const RE_RUN_FIVE: &str = "Held back 5 deletions. If you wish to execute them, re-run the \
							   command with --approve-mass-deletions";
	const LEFT_UNREAD: &str = "Held back 2 deletions the approval did not apply, since some local \
							   files could not be read. They stay held until the sync can read \
							   those files";
	const LEFT_UNAPPLIED: &str = "Held back 2 deletions the approval did not apply, since some \
								  local files could not be read or the cloud's listing could not \
								  be trusted. They stay held until the sync can read those files \
								  or trust that listing";

	/// What `steps` leave needing attention is `expected`, whether the sync asks at the terminal or
	/// not.
	fn assert_attention_either_way(steps: impl Fn() -> Vec<Step>, expected: &[&str]) {
		for asks in [false, true] {
			assert_eq!(attention_after(asks, steps()), expected, "asks: {asks}");
		}
	}

	/// What `steps` leave needing attention is the hold of 2 deletions, offered for approval as
	/// ever: at the question when the sync asks, or with `--approve-mass-deletions` when not.
	fn assert_offered_for_approval(steps: impl Fn() -> Vec<Step>) {
		assert_eq!(attention_after(false, steps()), [RE_RUN]);
		assert_eq!(attention_after(true, steps()), [ASKED]);
	}

	/// What an approval applied part of is held under a token of its own, under what the scan could
	/// not read: approving it again would apply none of it, so the line says it waits for those
	/// files instead of pointing to the question or the flag.
	#[test]
	fn what_an_approval_left_held_under_unread_files_waits_for_them_to_be_read() {
		assert_attention_either_way(
			|| {
				let mut steps = approved_scan_incomplete_batch();
				steps.extend(rest_held("t2"));
				steps
			},
			&[LEFT_UNREAD],
		);
	}

	/// A batch held back under another token than the approved one with a deletion the approval did
	/// not cover changed since the approval, which the engine then holds whole: it is offered for
	/// approval, once the end of the pass lists what it holds.
	#[test]
	fn a_batch_that_changed_since_the_approval_is_offered_for_approval() {
		assert_offered_for_approval(|| {
			let mut steps = approved_scan_incomplete_batch();
			steps.extend([
				held(2, &GuardReason::ScanIncomplete, "t2"),
				completed_holding(GuardReason::ScanIncomplete, "t2", &CHANGED),
			]);
			steps
		});
	}

	/// A batch held back under another token than the approved one that holds as many deletions as
	/// it is no rest of it, which holds fewer: it is offered for approval as it is held.
	#[test]
	fn a_batch_as_large_as_the_approved_one_is_offered_for_approval() {
		let steps = || {
			let mut steps = approved_scan_incomplete_batch();
			steps.push(held(5, &GuardReason::ScanIncomplete, "t2"));
			steps
		};
		assert_eq!(attention_after(false, steps()), [RE_RUN_FIVE]);
		assert_eq!(attention_after(true, steps()), [ASKED_FIVE]);
	}

	/// What may be the rest of an approved batch, held by a pass that then failed and left no list
	/// of it, is offered for approval.
	#[test]
	fn what_a_failed_pass_held_after_an_approval_is_offered_for_approval() {
		assert_offered_for_approval(|| {
			let mut steps = approved_scan_incomplete_batch();
			steps.extend([
				held(2, &GuardReason::ScanIncomplete, "t2"),
				Step::Event(Box::new(pass_failed())),
			]);
			steps
		});
	}

	/// A batch that changed since the approval is not taken for its rest, so the rest held back once
	/// the change is undone is what the approval left: the engine's approval still names the batch.
	#[test]
	fn the_rest_held_after_a_changed_batch_is_what_the_approval_left() {
		let steps = || {
			let mut steps = approved_scan_incomplete_batch();
			steps.extend([
				held(2, &GuardReason::ScanIncomplete, "t2"),
				completed_holding(GuardReason::ScanIncomplete, "t2", &CHANGED),
				started(),
			]);
			steps.extend(rest_held("t3"));
			steps
		};
		assert_eq!(attention_after(false, steps()), [RE_RUN, LEFT_UNREAD]);
		assert_eq!(attention_after(true, steps()), [ASKED, LEFT_UNREAD]);
	}

	/// A later pass that holds back the rest of the approved batch again, under the same token,
	/// holds what the approval left.
	#[test]
	fn what_an_approval_left_is_named_so_on_every_pass_that_holds_it() {
		assert_attention_either_way(
			|| {
				let mut steps = approved_scan_incomplete_batch();
				steps.extend(rest_held("t2"));
				steps.extend([started(), held(2, &GuardReason::ScanIncomplete, "t2")]);
				steps
			},
			&[LEFT_UNREAD, LEFT_UNREAD],
		);
	}

	/// An approval that applied none of the batch, as the cloud's listing could not be trusted or
	/// the scan could not read what all of it is under, leaves it held under the approved token.
	#[test]
	fn an_approved_batch_held_again_whole_waits_for_the_files_and_the_listing() {
		assert_attention_either_way(
			|| {
				let mut steps = approved_scan_incomplete_batch();
				steps.push(held(2, &GuardReason::ScanIncomplete, "t1"));
				steps
			},
			&[LEFT_UNAPPLIED],
		);
	}

	/// Deletions held back for another reason than an incomplete scan are none an approval left.
	#[test]
	fn deletions_held_for_another_reason_are_offered_for_approval() {
		let threshold = GuardReason::ExceededThreshold {
			deletions: 2,
			limit: 1,
		};
		assert_offered_for_approval(|| {
			let mut steps = approved_scan_incomplete_batch();
			steps.push(held(2, &threshold, "t2"));
			steps
		});
	}

	/// A pass that held nothing back for an incomplete scan ends what the approval left: what a
	/// later pass holds back is a batch of its own.
	#[test]
	fn deletions_held_after_a_pass_that_held_none_are_offered_for_approval() {
		assert_offered_for_approval(|| {
			let mut steps = approved_scan_incomplete_batch();
			steps.extend([
				completed(None),
				started(),
				held(2, &GuardReason::ScanIncomplete, "t2"),
			]);
			steps
		});
	}

	/// A pass that started before the approval may have screened its deletions before it: what it
	/// holds back, under the approved token too, is not known to be what the approval left.
	#[test]
	fn deletions_held_by_a_pass_started_before_the_approval_are_offered_for_approval() {
		assert_offered_for_approval(|| {
			vec![
				started(),
				held(5, &GuardReason::ScanIncomplete, "t1"),
				completed(Some(GuardReason::ScanIncomplete)),
				started(),
				Step::Approve("t1"),
				held(2, &GuardReason::ScanIncomplete, "t1"),
			]
		});
	}

	/// A pass that started before the approval and then applied all of it ends it too: what a
	/// later pass holds back for an incomplete scan is a batch of its own.
	#[test]
	fn deletions_held_after_a_pass_started_before_the_approval_applied_it_are_offered() {
		assert_offered_for_approval(|| {
			vec![
				started(),
				held(5, &GuardReason::ScanIncomplete, "t1"),
				completed(Some(GuardReason::ScanIncomplete)),
				started(),
				Step::Approve("t1"),
				completed(None),
				started(),
				held(2, &GuardReason::ScanIncomplete, "t2"),
			]
		});
	}

	/// Once a pass held back what the approval left, a batch held back under yet another token,
	/// such as one with a deletion made since, is one the approval never saw.
	#[test]
	fn a_new_batch_held_after_what_an_approval_left_is_offered_for_approval() {
		let steps = || {
			let mut steps = approved_scan_incomplete_batch();
			steps.extend(rest_held("t2"));
			steps.extend([started(), held(2, &GuardReason::ScanIncomplete, "t3")]);
			steps
		};
		assert_eq!(attention_after(false, steps()), [LEFT_UNREAD, RE_RUN]);
		assert_eq!(attention_after(true, steps()), [LEFT_UNREAD, ASKED]);
	}

	/// A first pass whose deletions held for an incomplete scan under `t1`, [`APPROVED`], the flag
	/// approved, whole.
	fn flag_approved_pass() -> [Step; 3] {
		pass_holding(&GuardReason::ScanIncomplete, "t1", &APPROVED)
	}

	/// What the flag's approval left is not asked about in a continuous sync, as approving it again
	/// would not apply it: neither the rest held under a token of its own nor the batch held again
	/// under the approved one, which was settled by the flag and so never asked about anyway.
	#[test]
	fn a_continuous_sync_does_not_ask_about_what_the_flags_approval_left() {
		let mut steps = Vec::from(flag_approved_pass());
		steps.extend(pass_holding(&GuardReason::ScanIncomplete, "t2", &REST));
		assert_eq!(
			asked_after(Mode::Continuous, steps),
			(vec![LEFT_UNREAD.to_owned()], vec![])
		);

		let mut steps = Vec::from(flag_approved_pass());
		steps.extend(pass_holding(&GuardReason::ScanIncomplete, "t1", &REST));
		assert_eq!(
			asked_after(Mode::Continuous, steps),
			(vec![LEFT_UNAPPLIED.to_owned()], vec![])
		);
	}

	/// What an approval given at the question left is not asked about either, once a pass that
	/// started after the answer holds it.
	#[test]
	fn a_continuous_sync_does_not_ask_about_what_an_answers_approval_left() {
		let mut steps = vec![started(), completed(None)];
		steps.extend(pass_holding(&GuardReason::ScanIncomplete, "t1", &APPROVED));
		steps.push(Step::Approve("t1"));
		steps.extend(pass_holding(&GuardReason::ScanIncomplete, "t2", &REST));
		assert_eq!(
			asked_after(Mode::Continuous, steps),
			(
				vec![ASKED_FIVE.to_owned(), LEFT_UNREAD.to_owned()],
				vec!["t1".to_owned()]
			)
		);
	}

	/// A batch held back under yet another token after what the approval left is one the approval
	/// never saw, and is asked about.
	#[test]
	fn a_continuous_sync_asks_about_a_new_batch_held_after_what_an_approval_left() {
		let mut steps = Vec::from(flag_approved_pass());
		steps.extend(pass_holding(&GuardReason::ScanIncomplete, "t2", &REST));
		steps.extend(pass_holding(&GuardReason::ScanIncomplete, "t3", &REST));
		assert_eq!(
			asked_after(Mode::Continuous, steps),
			(
				vec![LEFT_UNREAD.to_owned(), ASKED.to_owned()],
				vec!["t3".to_owned()]
			)
		);
	}

	/// A pass that started while the question was open, whose events are printed once it is
	/// answered and before the approval is noted, holds back what it holds as ever, and is asked
	/// about.
	#[test]
	fn a_continuous_sync_asks_about_what_a_pass_started_before_the_answer_held() {
		let mut steps = vec![started(), completed(None)];
		steps.extend(pass_holding(&GuardReason::ScanIncomplete, "t1", &APPROVED));
		steps.extend(pass_holding(&GuardReason::ScanIncomplete, "t2", &REST));
		steps.push(Step::Approve("t1"));
		assert_eq!(
			asked_after(Mode::Continuous, steps),
			(
				vec![ASKED_FIVE.to_owned(), ASKED.to_owned()],
				vec!["t1".to_owned(), "t2".to_owned()]
			)
		);
	}

	/// With `--once`, what the flag's approval left is not asked about once the pass that applies
	/// the approval has ended: neither the batch held again under the approved token, which the
	/// flag settled in an earlier pass only, nor the rest held under a token of its own.
	#[test]
	fn a_sync_once_does_not_ask_about_what_the_flags_approval_left() {
		let approved = || {
			let mut steps = Vec::from(flag_approved_pass());
			steps.push(Step::Approve("t1"));
			steps
		};
		let mut steps = approved();
		steps.extend(pass_holding(&GuardReason::ScanIncomplete, "t1", &REST));
		assert_eq!(
			asked_after(Mode::Once, steps),
			(vec![LEFT_UNAPPLIED.to_owned()], vec![])
		);

		let mut steps = approved();
		steps.extend(pass_holding(&GuardReason::ScanIncomplete, "t2", &REST));
		assert_eq!(
			asked_after(Mode::Once, steps),
			(vec![LEFT_UNREAD.to_owned()], vec![])
		);
	}

	/// With `--once`, deletions the pass that applies the flag's approval holds back for another
	/// reason are none the approval left, and are asked about.
	#[test]
	fn a_sync_once_asks_about_deletions_held_after_the_flags_approval_for_another_reason() {
		let threshold = GuardReason::ExceededThreshold {
			deletions: 2,
			limit: 1,
		};
		let mut steps = Vec::from(flag_approved_pass());
		steps.push(Step::Approve("t1"));
		steps.extend(pass_holding(&threshold, "t2", &REST));
		assert_eq!(
			asked_after(Mode::Once, steps),
			(vec![ASKED.to_owned()], vec!["t2".to_owned()])
		);
	}

	/// With `--once`, the flag's approval of a batch held for another reason than an incomplete scan
	/// leaves nothing held: what the next pass holds back for an incomplete scan, under a token of
	/// its own, is a batch of its own, and is asked about.
	#[test]
	fn a_sync_once_asks_about_deletions_held_for_an_incomplete_scan_after_approving_others() {
		let threshold = GuardReason::ExceededThreshold {
			deletions: 5,
			limit: 1,
		};
		let mut steps = Vec::from(pass_holding(&threshold, "t1", &APPROVED));
		steps.push(Step::Approve("t1"));
		steps.extend(pass_holding(&GuardReason::ScanIncomplete, "t2", &REST));
		assert_eq!(
			asked_after(Mode::Once, steps),
			(vec![ASKED.to_owned()], vec!["t2".to_owned()])
		);
	}

	/// The approval given at the question of a batch held for another reason than an incomplete
	/// scan leaves nothing held either.
	#[test]
	fn a_continuous_sync_asks_about_deletions_held_for_an_incomplete_scan_after_approving_others() {
		let threshold = GuardReason::ExceededThreshold {
			deletions: 5,
			limit: 1,
		};
		let mut steps = vec![started(), completed(None)];
		steps.extend(pass_holding(&threshold, "t1", &APPROVED));
		steps.push(Step::Approve("t1"));
		steps.extend(pass_holding(&GuardReason::ScanIncomplete, "t2", &REST));
		assert_eq!(
			asked_after(Mode::Continuous, steps),
			(
				vec![ASKED_FIVE.to_owned(), ASKED.to_owned()],
				vec!["t1".to_owned(), "t2".to_owned()]
			)
		);
	}

	/// A batch held back for an incomplete scan that changed since the approval, by a deletion
	/// nobody approved, is asked about in a continuous sync.
	#[test]
	fn a_continuous_sync_asks_about_a_batch_that_changed_since_the_approval() {
		let mut steps = Vec::from(flag_approved_pass());
		steps.extend(pass_holding(&GuardReason::ScanIncomplete, "t2", &CHANGED));
		assert_eq!(
			asked_after(Mode::Continuous, steps),
			(vec![ASKED.to_owned()], vec!["t2".to_owned()])
		);
	}

	/// With `--once` too.
	#[test]
	fn a_sync_once_asks_about_a_batch_that_changed_since_the_approval() {
		let mut steps = Vec::from(flag_approved_pass());
		steps.push(Step::Approve("t1"));
		steps.extend(pass_holding(&GuardReason::ScanIncomplete, "t2", &CHANGED));
		assert_eq!(
			asked_after(Mode::Once, steps),
			(vec![ASKED.to_owned()], vec!["t2".to_owned()])
		);
	}

	/// Deletions held back by a sync that approved none are offered for approval.
	#[test]
	fn deletions_held_without_an_approval_are_offered_for_approval() {
		assert_offered_for_approval(|| {
			vec![
				started(),
				completed(None),
				started(),
				held(2, &GuardReason::ScanIncomplete, "t1"),
			]
		});
	}

	#[test]
	fn a_kind_mismatch_conflict_says_why_it_was_left_untouched() {
		assert_eq!(
			format_sync_event(&SyncEvent::Conflict {
				rel_path: "x".to_string(),
				reason: ConflictReason::RemoteKeepsDir,
			})
			.as_deref(),
			Some(
				"Conflict: x left untouched, as the local side holds a file where the remote \
				 backup keeps a directory"
			)
		);
	}

	#[test]
	fn a_kind_mismatch_conflict_names_only_the_flags_that_resolve_it() {
		let (out, _) = printed(
			Output::Text {
				quiet: true,
				status: None,
			},
			&[SyncEvent::Conflict {
				rel_path: "x".to_string(),
				reason: ConflictReason::LocalKeepsFile,
			}],
		);

		assert_eq!(
			out,
			[
				"[L]: [NEEDS ATTENTION] Conflict detected: the remote side holds a directory where \
			  the local backup keeps a file. To resolve it, re-run the command with \
			  --keep-remote/--keep-both \"x\""
			]
		);
	}

	/// The error the engine refuses keeping the local version of `x` with, where the remote backup
	/// keeps a directory.
	fn refused_keep_local() -> Error {
		Error::custom_with_source(
			ErrorKind::InvalidState,
			ResolutionRefused {
				rel_path: "x".to_string(),
				resolution: ConflictResolution::KeepLocal,
				reason: ConflictReason::RemoteKeepsDir,
			},
			None::<&str>,
		)
	}

	/// A flag the engine refused is a failure for its path, saying why and what would resolve it.
	#[test]
	fn a_refused_resolution_is_a_failure_that_names_what_resolves_it() {
		let out = Printed::default();
		let err = Printed::default();
		let mut ui = Printed::split_ui(&out, &err);
		let labels = HashMap::from([(1, "L".to_string())]);
		let settle = Settle {
			approve_mass_deletions: false,
			conflict_resolutions: ConflictResolutions::new(vec!["x".to_string()], vec![], vec![])
				.unwrap(),
		};
		let mut log = EventLog::new(
			&labels,
			&settle,
			Output::Text {
				quiet: false,
				status: None,
			},
		);

		log.print_resolve_failure(&mut ui, 1, "x", &refused_keep_local());

		assert_eq!(out.lines_or_empty(), "");
		assert!(
			console::strip_ansi_codes(&err.lines()).ends_with(
				"--keep-local cannot resolve the conflict at x in the sync pair L: the local side \
				 holds a file where the remote backup keeps a directory, and the backup does not \
				 delete its directory. Resolve it with --keep-remote/--keep-both instead"
			),
			"{}",
			err.lines()
		);
	}

	#[test]
	fn json_prints_a_refused_resolution_as_a_resolve_failed_object() {
		let out = Printed::default();
		let err = Printed::default();
		let mut ui = Printed::split_ui(&out, &err);
		let labels = HashMap::from([(1, "L".to_string())]);
		let settle = Settle {
			approve_mass_deletions: false,
			conflict_resolutions: ConflictResolutions::new(vec![], vec![], vec![]).unwrap(),
		};
		let mut log = EventLog::new(
			&labels,
			&settle,
			Output::Json {
				progress: HashMap::new(),
			},
		);

		log.print_resolve_failure(&mut ui, 1, "x", &refused_keep_local());

		assert_eq!(
			serde_json::from_str::<Value>(&out.lines()).unwrap(),
			json!({
				"pair": 1, "label": "L", "event": "resolve_failed", "path": "x",
				"message": "--keep-local cannot resolve the conflict at x in the sync pair L: the \
					local side holds a file where the remote backup keeps a directory, and the \
					backup does not delete its directory. Resolve it with --keep-remote/--keep-both \
					instead",
			})
		);
		assert_eq!(err.lines_or_empty(), "");
	}

	#[test]
	fn json_takes_precedence_over_quiet() {
		let mut ui = Printed::default().ui();
		ui.set_quiet_and_json(true, true);

		assert!(matches!(Output::of(&ui), Output::Json { .. }));
	}

	/// Without a terminal for the status line, a transfer's progress is not printed.
	#[test]
	fn progress_has_no_line() {
		let (out, err) = printed(
			Output::Text {
				quiet: false,
				status: None,
			},
			&[SyncEvent::Progress {
				rel_path: "a".to_string(),
				direction: TransferDirection::Upload,
				bytes: 1,
				total: 2,
			}],
		);

		assert_eq!((out, err), (Vec::<String>::new(), Vec::<String>::new()));
	}

	#[test]
	fn a_banner_names_each_pair_and_how_long_it_syncs() {
		let out = Printed::default();
		let mut ui = Printed::split_ui(&out, &Printed::default());
		let labels = HashMap::from([(1, "L".to_string())]);
		let settle = Settle {
			approve_mass_deletions: false,
			conflict_resolutions: ConflictResolutions::new(vec![], vec![], vec![]).unwrap(),
		};
		let log = EventLog::new(
			&labels,
			&settle,
			Output::Text {
				quiet: false,
				status: None,
			},
		);

		log.print_banner(&mut ui, 1, true);
		log.print_banner(&mut ui, 1, false);
		let quiet = EventLog::new(
			&labels,
			&settle,
			Output::Text {
				quiet: true,
				status: None,
			},
		);
		quiet.print_banner(&mut ui, 1, false);

		assert_eq!(out.lines(), "Syncing L (once)\nSyncing L (Ctrl-C to stop)");
	}

	#[test]
	fn a_paused_pair_says_how_to_resume_it() {
		assert_eq!(
			paused_message(4, Cow::Borrowed("L")),
			"The sync pair L is paused, so it is not synced. Resume it with `filen \
			 resume-sync-pair 4`."
		);
	}

	#[test]
	fn a_pass_that_left_nothing_alone_has_no_notices() {
		assert!(unsyncable_notices(&[]).is_empty());
	}
}
