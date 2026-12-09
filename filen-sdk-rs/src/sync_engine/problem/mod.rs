//! What is wrong with a pair, for an app to explain: each thing once, with its cause
//! ([`SyncReport::problems`](super::SyncReport::problems)).

use std::{
	borrow::Cow,
	collections::{HashMap, HashSet, hash_map::Entry},
	fmt,
	sync::Arc,
};

use filen_macros::js_type;

pub(super) use self::{
	cause::{of_action, of_lock, of_pass, of_read},
	failure::{FailureLine, NotRecorded},
	known::{
		KnownProblems, Landed, LoadedProblem, MAX_STORED, PairEvidence, PassEnd, PassProblems,
		ProblemChange, Ran, Remembered, StoredProblem, Streak,
	},
};
pub use self::{
	failure::{SyncFailure, SyncFailureStep},
	known::{SyncKnownProblem, SyncProblemGroup, SyncProblemPage},
};
use super::{
	SyncMode,
	apply::{FailedPath, SyncReport},
	baseline::NodeKind,
	ignore::{FILENIGNORE, IgnoreLevel, IgnoreParseError, RuleError},
	outcome::{HaltReason, UnsyncablePath, UnsyncableReason},
	plan::{SyncAction, ancestors, moved_path},
	scan::{ReadFailure, ScanError, ScanGap, ScanGapCause},
};

mod cause;
mod failure;
pub(super) mod known;

/// How many problems a pass lists at most (see [`SyncReport::problems`](super::SyncReport::problems)),
/// and how many are remembered of a pair (see [`known`]).
pub(super) const MAX_PROBLEMS: usize = 10_000;

/// One thing that is wrong with a pair.
#[derive(Hash)]
#[js_type(export, no_deser, napi)]
pub struct SyncProblem {
	/// Why it is wrong.
	pub cause: SyncProblemCause,
	/// What it is about.
	pub subject: SyncProblemSubject,
	/// The path of `subject` relative to the pair's roots, `/`-joined; `""` is the pair's root, and
	/// what has no path. For a name that is not valid UTF-8, its lossy rendering. For an item in the
	/// cloud whose own path was never known, the directory it is in, or else its bare name.
	pub rel_path: String,
	/// The side to open `rel_path` on; `None` where neither can.
	pub side: Option<SyncSide>,
	/// The first bad line of an ignore file, counted from 1.
	pub line: Option<u32>,
	/// Whether it may end by itself.
	pub outlook: SyncProblemOutlook,
	/// Whether trying again at once may end it.
	pub retry: SyncProblemRetry,
	/// Whether an ignore rule for `rel_path` would end it.
	pub ignorable: bool,
	/// Whether it holds up every deletion of the pair (see
	/// [`GuardReason::ScanIncomplete`](super::GuardReason::ScanIncomplete)). Others may hold them too.
	pub holds_deletions: bool,
	/// The error in its own words, for a person to copy. Not to be parsed.
	pub detail: String,
}

/// Why something is wrong.
// New causes go last: the bindings number them by position.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[js_type(import, export, no_default, napi)]
pub enum SyncProblemCause {
	/// The operating system denies access to the item.
	AccessDenied,
	/// Another program has the file open (Windows).
	FileInUse,
	/// Windows refused to replace, move or delete the item: it denies access, or another program has
	/// the file open.
	WriteRefused,
	/// The disk is read-only.
	ReadOnlyDisk,
	/// The file changed while it was synced, three times running or more.
	FileChanging,
	/// A link that leads nowhere, or back onto a directory above it.
	LinkUnusable,
	/// Writing the item was refused, as a link on its path leads outside the pair's local folder.
	OutsideLink,
	/// A local name Filen cannot store.
	NameNotAllowed,
	/// Another item in the same directory has the same name but for its case.
	NameCollision,
	/// A name in the cloud this device cannot store.
	NameUnusableHere,
	/// An item in the cloud that cannot be read, placed or named.
	RemoteItemUnreadable,
	/// The content in the cloud does not match its hash.
	ContentMismatch,
	/// The server answered, but failed this item.
	ServerError,
	/// A line of an ignore file is not a pattern, and is skipped.
	IgnoreLineInvalid,
	/// An ignore file cannot be used, so nothing it applies to is synced.
	IgnoreFileUnusable,
	/// The pair's local folder is missing or cannot be read.
	SyncFolderUnavailable,
	/// The pair's folder in the cloud is gone or in the trash.
	CloudFolderMissing,
	/// The local disk is full.
	DeviceFull,
	/// The account's storage is full.
	AccountFull,
	/// The server could not be reached, or is unavailable.
	ServerUnreachable,
	/// The server's certificate was rejected.
	CertificateRejected,
	/// The server no longer accepts this session.
	SignedOut,
	/// The account's drive lock could not be taken, or was lost.
	DriveBusy,
	/// The listing of the cloud is not ready.
	CloudLoading,
	/// The sync engine failed: it panicked, or its database did.
	Internal,
	/// Nothing the engine can name; [`SyncProblem::detail`] says what it knows.
	Unknown,
}

impl SyncProblemCause {
	fn outlook(self) -> SyncProblemOutlook {
		match self {
			Self::FileInUse | Self::ServerUnreachable | Self::DriveBusy | Self::CloudLoading => {
				SyncProblemOutlook::KeepsTrying
			}
			Self::AccessDenied
			| Self::ReadOnlyDisk
			| Self::LinkUnusable
			| Self::OutsideLink
			| Self::NameNotAllowed
			| Self::NameCollision
			| Self::NameUnusableHere
			| Self::ContentMismatch
			| Self::IgnoreLineInvalid
			| Self::IgnoreFileUnusable
			| Self::SyncFolderUnavailable
			| Self::CloudFolderMissing
			| Self::DeviceFull
			| Self::AccountFull
			| Self::CertificateRejected
			| Self::SignedOut => SyncProblemOutlook::NeedsUser,
			Self::WriteRefused
			| Self::FileChanging
			| Self::RemoteItemUnreadable
			| Self::ServerError
			| Self::Internal
			| Self::Unknown => SyncProblemOutlook::Unclear,
		}
	}

	fn retry(self) -> SyncProblemRetry {
		match self {
			Self::OutsideLink
			| Self::NameNotAllowed
			| Self::NameCollision
			| Self::NameUnusableHere
			| Self::RemoteItemUnreadable
			| Self::ContentMismatch
			| Self::CloudFolderMissing
			| Self::SignedOut
			| Self::CloudLoading => SyncProblemRetry::Pointless,
			Self::AccessDenied
			| Self::ReadOnlyDisk
			| Self::LinkUnusable
			| Self::IgnoreLineInvalid
			| Self::IgnoreFileUnusable
			| Self::SyncFolderUnavailable
			| Self::DeviceFull
			| Self::AccountFull
			| Self::CertificateRejected => SyncProblemRetry::AfterFix,
			Self::FileInUse
			| Self::WriteRefused
			| Self::FileChanging
			| Self::ServerError
			| Self::ServerUnreachable
			| Self::DriveBusy
			| Self::Internal
			| Self::Unknown => SyncProblemRetry::Useful,
		}
	}

	/// Whether an ignore rule ends a problem of this cause at an item, unless the item says otherwise.
	fn ignorable(self) -> bool {
		match self {
			Self::AccessDenied
			| Self::FileInUse
			| Self::WriteRefused
			| Self::ReadOnlyDisk
			| Self::FileChanging
			| Self::LinkUnusable
			| Self::OutsideLink
			| Self::NameNotAllowed
			| Self::NameUnusableHere
			| Self::RemoteItemUnreadable
			| Self::ContentMismatch
			| Self::ServerError
			| Self::Unknown => true,
			Self::NameCollision
			| Self::IgnoreLineInvalid
			| Self::IgnoreFileUnusable
			| Self::SyncFolderUnavailable
			| Self::CloudFolderMissing
			| Self::DeviceFull
			| Self::AccountFull
			| Self::ServerUnreachable
			| Self::CertificateRejected
			| Self::SignedOut
			| Self::DriveBusy
			| Self::CloudLoading
			| Self::Internal => false,
		}
	}

	/// Whether a failed action of this cause is the pair's problem rather than its item's. A database
	/// that fails is too, which [`Internal`](Self::Internal) alone does not say.
	pub(super) fn is_pair_wide(self) -> bool {
		match self {
			Self::SyncFolderUnavailable
			| Self::CloudFolderMissing
			| Self::DeviceFull
			| Self::AccountFull
			| Self::ServerUnreachable
			| Self::CertificateRejected
			| Self::SignedOut
			| Self::DriveBusy
			| Self::CloudLoading => true,
			Self::AccessDenied
			| Self::FileInUse
			| Self::WriteRefused
			| Self::ReadOnlyDisk
			| Self::FileChanging
			| Self::LinkUnusable
			| Self::OutsideLink
			| Self::NameNotAllowed
			| Self::NameCollision
			| Self::NameUnusableHere
			| Self::RemoteItemUnreadable
			| Self::ContentMismatch
			| Self::ServerError
			| Self::IgnoreLineInvalid
			| Self::IgnoreFileUnusable
			| Self::Internal
			| Self::Unknown => false,
		}
	}
}

/// Name each variant of an enum as the engine's database stores it. A name once given stays, and
/// stays that variant's.
macro_rules! stored_codes {
	($type:ident { $($variant:ident = $code:literal,)+ }) => {
		impl $type {
			/// What the engine's database stores it as.
			pub(super) fn code(self) -> &'static str {
				match self {
					$(Self::$variant => $code,)+
				}
			}

			/// The one stored as `code`; `None` for one this build does not know.
			pub(super) fn from_code(code: &str) -> Option<Self> {
				match code {
					$($code => Some(Self::$variant),)+
					_ => None,
				}
			}
		}
	};
}

stored_codes! { SyncProblemCause {
	AccessDenied = "access_denied",
	FileInUse = "file_in_use",
	WriteRefused = "write_refused",
	ReadOnlyDisk = "read_only_disk",
	FileChanging = "file_changing",
	LinkUnusable = "link_unusable",
	OutsideLink = "outside_link",
	NameNotAllowed = "name_not_allowed",
	NameCollision = "name_collision",
	NameUnusableHere = "name_unusable_here",
	RemoteItemUnreadable = "remote_item_unreadable",
	ContentMismatch = "content_mismatch",
	ServerError = "server_error",
	IgnoreLineInvalid = "ignore_line_invalid",
	IgnoreFileUnusable = "ignore_file_unusable",
	SyncFolderUnavailable = "sync_folder_unavailable",
	CloudFolderMissing = "cloud_folder_missing",
	DeviceFull = "device_full",
	AccountFull = "account_full",
	ServerUnreachable = "server_unreachable",
	CertificateRejected = "certificate_rejected",
	SignedOut = "signed_out",
	DriveBusy = "drive_busy",
	CloudLoading = "cloud_loading",
	Internal = "internal",
	Unknown = "unknown",
} }

stored_codes! { SyncProblemSubject {
	Pair = "pair",
	File = "file",
	Directory = "directory",
	Item = "item",
	IgnoreFile = "ignore_file",
	UserIgnore = "user_ignore",
} }

stored_codes! { SyncSide {
	Local = "local",
	Remote = "remote",
} }

stored_codes! { SyncProblemRetry {
	Pointless = "pointless",
	AfterFix = "after_fix",
	Useful = "useful",
} }

stored_codes! { Effect {
	WritesLocal = "writes_local",
	WritesRemote = "writes_remote",
	DeletesLocal = "deletes_local",
	DeletesRemote = "deletes_remote",
} }

stored_codes! { Kind {
	Pair = "pair",
	Root = "root",
	Unread = "unread",
	UserIgnore = "user_ignore",
	Checked = "checked",
	Cloud = "cloud",
	Action = "action",
} }

/// What a [`SyncProblem`] is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[js_type(export, no_deser, no_default, napi)]
pub enum SyncProblemSubject {
	/// The pair as a whole.
	Pair,
	/// A file.
	File,
	/// A directory.
	Directory,
	/// A file or a directory: which is not known.
	Item,
	/// A `.filenignore`.
	IgnoreFile,
	/// The device-wide ignore patterns.
	UserIgnore,
}

/// One side of a pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[js_type(export, no_deser, no_default, napi)]
pub enum SyncSide {
	/// The folder on this device.
	Local,
	/// The folder in the cloud.
	Remote,
}

/// Whether a [`SyncProblem`] may end by itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[js_type(export, no_deser, no_default, napi)]
pub enum SyncProblemOutlook {
	/// It may: the engine keeps trying.
	KeepsTrying,
	/// Only a person can end it.
	NeedsUser,
	/// It may do either.
	Unclear,
}

/// Whether trying again at once (see [`SyncEngine::retry_path`](super::SyncEngine::retry_path) and
/// [`SyncEngine::request_pass`](super::SyncEngine::request_pass)) may end a [`SyncProblem`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[js_type(export, no_deser, no_default, napi)]
pub enum SyncProblemRetry {
	/// It cannot: the engine tries again by itself once there is a point.
	Pointless,
	/// Once somebody fixed the cause.
	AfterFix,
	/// It may.
	Useful,
}

impl SyncProblem {
	pub(super) fn new(
		cause: SyncProblemCause,
		subject: SyncProblemSubject,
		rel_path: String,
		detail: String,
	) -> Self {
		let ignorable = match subject {
			SyncProblemSubject::File | SyncProblemSubject::Directory | SyncProblemSubject::Item => {
				cause.ignorable() && !rel_path.is_empty()
			}
			SyncProblemSubject::Pair
			| SyncProblemSubject::IgnoreFile
			| SyncProblemSubject::UserIgnore => false,
		};
		Self {
			cause,
			subject,
			rel_path,
			side: None,
			line: None,
			outlook: cause.outlook(),
			retry: cause.retry(),
			ignorable,
			holds_deletions: false,
			detail,
		}
	}

	/// A problem of the pair as a whole.
	fn pair_wide(cause: SyncProblemCause, detail: String) -> Self {
		Self::new(cause, SyncProblemSubject::Pair, String::new(), detail)
	}

	fn on(self, side: SyncSide) -> Self {
		Self {
			side: Some(side),
			..self
		}
	}

	fn not_ignorable(self) -> Self {
		Self {
			ignorable: false,
			..self
		}
	}
}

/// What a failed action is as a problem of its path (see [`FailedPath::problem`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ActionProblem {
	cause: SyncProblemCause,
	subject: SyncProblemSubject,
	/// The side that holds the item at the action's path, where the action was to carry it from.
	side: SyncSide,
	effect: Option<Effect>,
	/// How many times running it has failed at its path now.
	attempts: u32,
}

impl ActionProblem {
	pub(super) fn new(action: &SyncAction, cause: SyncProblemCause) -> Self {
		let (subject, side) = match action {
			SyncAction::UploadFile { .. } => (SyncProblemSubject::File, SyncSide::Local),
			SyncAction::DownloadFile { .. } => (SyncProblemSubject::File, SyncSide::Remote),
			SyncAction::CreateRemoteDir { .. } => (SyncProblemSubject::Directory, SyncSide::Local),
			SyncAction::CreateLocalDir { .. } => (SyncProblemSubject::Directory, SyncSide::Remote),
			SyncAction::MoveRemote { kind, .. } | SyncAction::DeleteLocal { kind, .. } => {
				(subject_of(Some(*kind)), SyncSide::Local)
			}
			SyncAction::MoveLocal { kind, .. } | SyncAction::TrashRemote { kind, .. } => {
				(subject_of(Some(*kind)), SyncSide::Remote)
			}
			SyncAction::Conflict { .. } | SyncAction::AdoptBaseline { .. } => {
				(SyncProblemSubject::Item, SyncSide::Local)
			}
		};
		Self {
			cause,
			subject,
			side,
			effect: Effect::of(action),
			attempts: 1,
		}
	}

	/// The same, of a path that had failed `failures` times running before.
	pub(super) fn after(self, failures: u32) -> Self {
		Self {
			attempts: failures.saturating_add(1),
			..self
		}
	}
}

/// What an action does to a side: what a failed one is remembered by, as a later pass may plan the
/// same for its path in another way.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(super) enum Effect {
	WritesLocal,
	WritesRemote,
	DeletesLocal,
	DeletesRemote,
}

impl Effect {
	/// What `action` does; `None` for one that does nothing to either side.
	pub(super) fn of(action: &SyncAction) -> Option<Self> {
		match action {
			SyncAction::CreateLocalDir { .. }
			| SyncAction::DownloadFile { .. }
			| SyncAction::MoveLocal { .. } => Some(Self::WritesLocal),
			SyncAction::CreateRemoteDir { .. }
			| SyncAction::UploadFile { .. }
			| SyncAction::MoveRemote { .. } => Some(Self::WritesRemote),
			SyncAction::DeleteLocal { .. } => Some(Self::DeletesLocal),
			SyncAction::TrashRemote { .. } => Some(Self::DeletesRemote),
			SyncAction::Conflict { .. } | SyncAction::AdoptBaseline { .. } => None,
		}
	}
}

/// A problem of the pair as a whole that a pass met (see [`SyncReport::pair_wide`]).
#[derive(Debug, Clone)]
pub(super) struct PairWide {
	pub(super) cause: SyncProblemCause,
	pub(super) detail: PairDetail,
}

/// What tells of a problem of the whole pair, rendered as its [`SyncProblem::detail`] only when the
/// pass lists it.
#[derive(Debug, Clone)]
pub(super) enum PairDetail {
	/// The error of an action that met it, shared with the action's failure.
	Error(Arc<crate::Error>),
	/// A failure that is no action's, one of the pass's own in [`SyncReport::failures`]: told of as
	/// it reads there.
	Failure(SyncFailure),
	/// A side found full before a download that would not fit was started, which no action failed
	/// at: told of as [`HaltReason::held_line`] has it.
	Halt(HaltReason),
}

impl fmt::Display for PairDetail {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Error(error) => error.fmt(f),
			Self::Failure(failure) => failure.fmt(f),
			Self::Halt(reason) => f.write_str(&reason.held_line()),
		}
	}
}

fn subject_of(kind: Option<NodeKind>) -> SyncProblemSubject {
	match kind {
		Some(NodeKind::File) => SyncProblemSubject::File,
		Some(NodeKind::Dir) => SyncProblemSubject::Directory,
		None => SyncProblemSubject::Item,
	}
}

/// An item, and a side that holds it (see [`ReadProblems::blocked`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ItemOn {
	pub(super) kind: NodeKind,
	pub(super) side: SyncSide,
}

/// What went wrong as a pass read the two sides, kept for the list it ends with.
pub(super) struct ReadProblems {
	/// Shared with the pass's [`failures`](SyncReport::failures), each of which is one of these.
	pub(super) scan: Vec<Arc<ScanError>>,
	/// Shared as `scan` is.
	pub(super) rules: Vec<Arc<RuleError>>,
	/// The pair's local root failed when it was read again, after a scan error that may be the root's.
	pub(super) root_unavailable: bool,
	/// What is at each path the pass does not try any more, where a side holds anything: the local
	/// one, if both do.
	pub(super) blocked: HashMap<String, ItemOn>,
	/// Each path skipped for a remote file that does not match its hash whose last failure was
	/// another, that of an upload over the file, with its cause.
	pub(super) failed_over_mismatch: HashMap<String, SyncProblemCause>,
	pub(super) mode: SyncMode,
}

impl ReadProblems {
	/// Whether the read failed at the pair's local root, or somewhere it could not name, which looks
	/// the same: only reading the root again tells which.
	pub(super) fn may_be_the_root(&self, gaps: &[ScanGap]) -> bool {
		self.scan.iter().any(|error| at_root(error).is_some())
			|| gaps.iter().any(|gap| gap.rel_path.is_empty())
	}

	/// What was wrong in the pass that read this and ended with `report`, and how many things that is.
	/// [`MAX_PROBLEMS`] of them at most: the pair's own and those of the ignore rules that apply to all
	/// of it, then those that hold its deletions, then the rest, each in path order.
	pub(super) fn list(&self, report: &SyncReport) -> Listed {
		if self.scan.is_empty()
			&& self.rules.is_empty()
			&& report.pair_wide.is_empty()
			&& report.scan_gaps.is_empty()
			&& report.failed_paths.is_empty()
			&& report.transient_failures.is_empty()
			&& report.unsyncable.is_empty()
		{
			return Listed::default();
		}
		let mut list = Listing::default();
		// What is listed first is what the cap keeps, and what an item is listed as.
		for PairWide { cause, detail } in &report.pair_wide {
			list.add(Key::Pair(*cause), Kind::Pair, || {
				SyncProblem::pair_wide(*cause, detail.to_string())
			});
		}
		for error in &self.rules {
			if let Some(cause) = pair_wide_rule_error(error) {
				list.add(Key::Pair(cause), Kind::Pair, || {
					SyncProblem::pair_wide(cause, error.to_string())
				});
			}
		}
		self.list_root(report, &mut list);
		// The rule file at the pair's root, where the read missed that, is listed as what it missed.
		self.list_missed(report, &mut list, |path| path == FILENIGNORE);
		for error in self.scan.iter().filter(|error| of_the_pairs_rules(error)) {
			list_scan_error(error, false, &mut list);
		}
		let (pairs, others): (Vec<_>, Vec<_>) = self
			.rules
			.iter()
			.partition(|error| is_the_pairs(level_of(error)));
		for error in pairs {
			list_rule_error(error, &mut list);
		}
		self.list_scan(report, &mut list);
		for error in others {
			list_rule_error(error, &mut list);
		}
		self.list_failures(report, &mut list);
		list.finish()
	}

	/// The pair's local root, where that is what the read failed at.
	fn list_root(&self, report: &SyncReport, list: &mut Listing<'_>) {
		if !self.root_unavailable {
			return;
		}
		let cause = SyncProblemCause::SyncFolderUnavailable;
		list.add(Key::Pair(cause), Kind::Root, || SyncProblem {
			holds_deletions: self.mode.propagates_deletes(),
			..SyncProblem::pair_wide(
				cause,
				self.scan
					.iter()
					.find_map(|error| at_root(error))
					.map(ToString::to_string)
					.or_else(|| {
						report
							.scan_gaps
							.iter()
							.find(|gap| gap.rel_path.is_empty())
							.map(gap_detail)
					})
					.unwrap_or_default(),
			)
		});
	}

	/// What the local scan could not read: what it missed before the rest.
	fn list_scan<'a>(&'a self, report: &'a SyncReport, list: &mut Listing<'a>) {
		self.list_missed(report, list, |_| true);
		for error in self
			.scan
			.iter()
			.filter(|error| !error.missed() && self.lists_with_scan(error))
		{
			list_scan_error(error, false, list);
		}
	}

	/// Whether `error` is listed as one of the scan's, and not with the pair's own.
	fn lists_with_scan(&self, error: &ScanError) -> bool {
		!(of_the_pairs_rules(error) || self.root_unavailable && at_root(error).is_some())
	}

	/// What the local scan missed at the paths `at` picks, which holds the pair's deletions.
	fn list_missed<'a>(
		&'a self,
		report: &'a SyncReport,
		list: &mut Listing<'a>,
		at: impl Fn(&str) -> bool,
	) {
		let holds_deletions = self.mode.propagates_deletes();
		for error in self.scan.iter().filter(|error| {
			error.missed() && self.lists_with_scan(error) && path_of(error).is_some_and(&at)
		}) {
			list_scan_error(error, holds_deletions, list);
		}
		// The errors say more of the same paths. Only the gaps name one that changed under the read,
		// and those an earlier pass left a change-scoped one.
		for gap in &report.scan_gaps {
			if !at(&gap.rel_path) || self.root_unavailable && gap.rel_path.is_empty() {
				continue;
			}
			let key = Key::At(Cow::Borrowed(&gap.rel_path));
			list.add(key, Kind::Unread, || SyncProblem {
				holds_deletions,
				..of_gap(gap)
			});
		}
	}

	/// What the pass failed at, or does not try any more, but for what failed only because a directory
	/// above it did.
	fn list_failures<'a>(&self, report: &'a SyncReport, list: &mut Listing<'a>) {
		let failures = || report.failed_paths.iter().chain(&report.transient_failures);
		// Nothing under a directory that could not be created or moved, or that is not tried any more,
		// can be carried out. Where that was for the pair's problem, so was the rest.
		let failed: HashSet<&str> = failures()
			.map(|failed| failed.rel_path.as_str())
			.chain(
				report
					.unsyncable
					.iter()
					.filter(|path| matches!(path.reason, UnsyncableReason::RepeatedFailure { .. }))
					.map(|path| path.rel_path.as_str()),
			)
			.collect();
		let under_failed = |path: &str| ancestors(path).any(|at| failed.contains(at));
		let mut own: Vec<(&FailedPath, ActionProblem)> = failures()
			.filter_map(|failed| Some((failed, failed.problem?)))
			.filter(|(failed, _)| !under_failed(&failed.rel_path))
			.collect();
		// They failed in no order, and the cap would keep others every pass.
		own.sort_by(|(a, _), (b, _)| a.rel_path.cmp(&b.rel_path));
		for (failed, problem) in own {
			let tried = Tried {
				effect: problem.effect,
				attempts: Some(problem.attempts),
				retries_at_ms: None,
				in_this_pass: true,
			};
			list.add_tried(Key::At(Cow::Borrowed(&failed.rel_path)), tried, || {
				SyncProblem::new(
					problem.cause,
					problem.subject,
					failed.rel_path.clone(),
					failed.error.to_string(),
				)
				.on(problem.side)
			});
		}
		let mismatched: HashSet<&str> = report
			.mismatched
			.iter()
			.map(|download| download.rel_path.as_str())
			.collect();
		for path in &report.unsyncable {
			let rel_path = Cow::Borrowed(path.rel_path.as_str());
			let (key, kind) = match path.reason {
				UnsyncableReason::RepeatedFailure {
					attempts,
					retries_at_ms,
					..
				} => {
					if !under_failed(&path.rel_path) {
						let tried = Tried {
							effect: None,
							attempts: Some(attempts),
							retries_at_ms: Some(retries_at_ms),
							in_this_pass: false,
						};
						list.add_tried(Key::At(rel_path), tried, || self.of_unsyncable(path));
					}
					continue;
				}
				UnsyncableReason::RemoteContentHashMismatch { .. } => {
					let tried = Tried {
						effect: None,
						attempts: None,
						retries_at_ms: None,
						in_this_pass: mismatched.contains(path.rel_path.as_str()),
					};
					list.add_tried(Key::At(rel_path), tried, || self.of_unsyncable(path));
					continue;
				}
				// Synced, under its other path.
				UnsyncableReason::LocalAlias { .. } => continue,
				UnsyncableReason::RemoteUndecodable => (Key::Undecodable(rel_path), Kind::Cloud),
				UnsyncableReason::RemoteBrokenParent => (Key::Misplaced(rel_path), Kind::Cloud),
				UnsyncableReason::InvalidName { .. } | UnsyncableReason::LocalNameCollision => {
					(Key::At(rel_path), Kind::Checked)
				}
				UnsyncableReason::RemoteInvalidName { .. }
				| UnsyncableReason::RemoteNameNotStorable { .. }
				| UnsyncableReason::RemoteNameCollision => (Key::At(rel_path), Kind::Cloud),
			};
			list.add(key, kind, || self.of_unsyncable(path));
		}
	}

	fn of_unsyncable(&self, path: &UnsyncablePath) -> SyncProblem {
		let problem = |cause, subject, detail| {
			SyncProblem::new(cause, subject, path.rel_path.clone(), detail)
		};
		let item = |cause| problem(cause, SyncProblemSubject::Item, path.reason.to_string());
		// Whatever it failed on may have ended since, and a condition of the whole pair is listed as the
		// pair's while it lasts.
		let not_tried = |cause: SyncProblemCause, subject, detail| SyncProblem {
			retry: SyncProblemRetry::Useful,
			..problem(
				if cause.is_pair_wide() {
					SyncProblemCause::Unknown
				} else {
					cause
				},
				subject,
				detail,
			)
		};
		match &path.reason {
			UnsyncableReason::InvalidName { .. } => {
				item(SyncProblemCause::NameNotAllowed).on(SyncSide::Local)
			}
			UnsyncableReason::RepeatedFailure {
				last_error, cause, ..
			} => {
				let found = self.blocked.get(&path.rel_path);
				let subject = subject_of(found.map(|item| item.kind));
				SyncProblem {
					side: found.map(|item| item.side),
					..not_tried(*cause, subject, last_error.clone())
				}
			}
			// Its own name is not known, so no rule can match it alone.
			UnsyncableReason::RemoteUndecodable => item(SyncProblemCause::RemoteItemUnreadable)
				.on(SyncSide::Remote)
				.not_ignorable(),
			UnsyncableReason::RemoteInvalidName { .. } => {
				item(SyncProblemCause::RemoteItemUnreadable).on(SyncSide::Remote)
			}
			UnsyncableReason::RemoteNameNotStorable { .. } => {
				item(SyncProblemCause::NameUnusableHere).on(SyncSide::Remote)
			}
			// It has no path of its own to open or match.
			UnsyncableReason::RemoteBrokenParent => {
				item(SyncProblemCause::RemoteItemUnreadable).not_ignorable()
			}
			// Not listed (see `list_failures`).
			UnsyncableReason::LocalAlias { .. } => item(SyncProblemCause::Unknown),
			UnsyncableReason::LocalNameCollision => {
				item(SyncProblemCause::NameCollision).on(SyncSide::Local)
			}
			UnsyncableReason::RemoteNameCollision => {
				item(SyncProblemCause::NameCollision).on(SyncSide::Remote)
			}
			UnsyncableReason::RemoteContentHashMismatch { last_error } => {
				let subject = SyncProblemSubject::File;
				// Owned by the problem.
				let detail = last_error.clone();
				match self.failed_over_mismatch.get(&path.rel_path) {
					Some(cause) => not_tried(*cause, subject, detail).on(SyncSide::Local),
					None => problem(SyncProblemCause::ContentMismatch, subject, detail)
						.on(SyncSide::Remote),
				}
			}
		}
	}
}

/// Say of the gap at the pair's local root, which was found to be what the read failed at, that the
/// root is unavailable.
pub(super) fn name_the_root(gaps: &mut [ScanGap]) {
	for gap in gaps {
		if let ScanGapCause::Unreadable { cause, .. } = &mut gap.cause
			&& gap.rel_path.is_empty()
		{
			*cause = SyncProblemCause::SyncFolderUnavailable;
		}
	}
}

/// `error`, if it is one at the pair's local root, or one the scan could not place.
fn at_root(error: &ScanError) -> Option<&ScanError> {
	match error {
		ScanError::Io { rel_path, .. } => rel_path.is_empty().then_some(error),
		ScanError::Loop { .. } | ScanError::NonUtf8Name { .. } | ScanError::IgnoreRules(_) => None,
	}
}

/// Where `error` is, unless it is of what a rule file says.
fn path_of(error: &ScanError) -> Option<&str> {
	match error {
		ScanError::Io { rel_path, .. }
		| ScanError::Loop { rel_path, .. }
		| ScanError::NonUtf8Name { rel_path, .. } => Some(rel_path),
		ScanError::IgnoreRules(_) => None,
	}
}

/// What `error` says is wrong, as its problem has it (see [`list_scan_error`]). A read that failed at
/// the pair's local root is listed as [`SyncFolderUnavailable`](SyncProblemCause::SyncFolderUnavailable)
/// where the root then failed to read again too, which only the pass's end tells.
fn scan_cause(error: &ScanError) -> SyncProblemCause {
	match error {
		ScanError::Io { source, failed, .. } => match failed {
			ReadFailure::Item { .. } | ReadFailure::LinkTarget => of_read(source),
			ReadFailure::DanglingLink { .. } => SyncProblemCause::LinkUnusable,
			ReadFailure::RuleFile => SyncProblemCause::IgnoreFileUnusable,
		},
		ScanError::Loop { .. } => SyncProblemCause::LinkUnusable,
		ScanError::NonUtf8Name { .. } => SyncProblemCause::NameNotAllowed,
		ScanError::IgnoreRules(parse) => of_parse(parse).0,
	}
}

/// What the rules `error` could not use say is wrong, as its problem has it (see
/// [`list_rule_error`]).
fn rule_cause(error: &RuleError) -> SyncProblemCause {
	match error {
		RuleError::User(parse) | RuleError::Remote(parse) => of_parse(parse).0,
		RuleError::NotDownloaded {
			error: download, ..
		} => match of_pass(download) {
			SyncProblemCause::Unknown => SyncProblemCause::IgnoreFileUnusable,
			cause => cause,
		},
		RuleError::ListedTwice { .. } => SyncProblemCause::CloudLoading,
	}
}

/// What rules that did not parse are wrong for, and what that is about.
fn of_parse(error: &IgnoreParseError) -> (SyncProblemCause, SyncProblemSubject) {
	match (&error.level, error.line) {
		(IgnoreLevel::File { .. }, Some(_)) => (
			SyncProblemCause::IgnoreLineInvalid,
			SyncProblemSubject::IgnoreFile,
		),
		(IgnoreLevel::File { .. }, None) => (
			SyncProblemCause::IgnoreFileUnusable,
			SyncProblemSubject::IgnoreFile,
		),
		// One bad line refuses them all.
		(IgnoreLevel::User | IgnoreLevel::Default, _) => (
			SyncProblemCause::IgnoreFileUnusable,
			SyncProblemSubject::UserIgnore,
		),
	}
}

fn list_scan_error<'a>(error: &'a ScanError, holds_deletions: bool, list: &mut Listing<'a>) {
	let ends_as = if error.missed() {
		Kind::Unread
	} else {
		Kind::Checked
	};
	let item = |cause, subject, rel_path: &String| {
		SyncProblem {
			holds_deletions,
			..SyncProblem::new(cause, subject, rel_path.clone(), error.to_string())
		}
		.on(SyncSide::Local)
	};
	let cause = scan_cause(error);
	match error {
		ScanError::Io {
			rel_path, failed, ..
		} => list.add(Key::At(Cow::Borrowed(rel_path)), ends_as, || match failed {
			// A path that may be anywhere, as the root itself was found to be readable.
			ReadFailure::Item { .. } if rel_path.is_empty() => SyncProblem {
				side: None,
				..item(cause, SyncProblemSubject::Item, rel_path)
			},
			ReadFailure::Item { kind } => item(cause, subject_of(*kind), rel_path),
			// The walk meets a link it cannot follow before it asks the ignore rules about it.
			ReadFailure::LinkTarget | ReadFailure::DanglingLink { .. } => {
				item(cause, SyncProblemSubject::Item, rel_path).not_ignorable()
			}
			ReadFailure::RuleFile => item(cause, SyncProblemSubject::IgnoreFile, rel_path),
		}),
		ScanError::Loop { rel_path, .. } => {
			list.add(Key::At(Cow::Borrowed(rel_path)), ends_as, || {
				item(cause, SyncProblemSubject::Directory, rel_path)
			})
		}
		ScanError::NonUtf8Name { rel_path, .. } => {
			list.add(Key::At(Cow::Borrowed(rel_path)), ends_as, || SyncProblem {
				holds_deletions,
				..of_non_utf8_name(rel_path, error.to_string())
			});
		}
		ScanError::IgnoreRules(parse) => {
			list.add_rules(parse, Kind::Checked, Some(SyncSide::Local), || {
				error.to_string()
			});
		}
	}
}

/// A local name that is not valid UTF-8, whose `rel_path` nothing can open or match.
fn of_non_utf8_name(rel_path: &str, detail: String) -> SyncProblem {
	SyncProblem::new(
		SyncProblemCause::NameNotAllowed,
		SyncProblemSubject::Item,
		rel_path.to_owned(),
		detail,
	)
	.not_ignorable()
}

fn of_gap(gap: &ScanGap) -> SyncProblem {
	let item = |cause| {
		SyncProblem::new(
			cause,
			SyncProblemSubject::Item,
			gap.rel_path.clone(),
			gap_detail(gap),
		)
		.on(SyncSide::Local)
	};
	match gap.cause {
		// As `item` has it of a scan error at no path.
		ScanGapCause::Unreadable { cause, .. } if gap.rel_path.is_empty() => SyncProblem {
			side: None,
			..item(cause)
		},
		// A link the walk could not follow, or one that loops, and the two are not told apart here.
		ScanGapCause::Unreadable {
			cause: cause @ SyncProblemCause::LinkUnusable,
			..
		} => item(cause).not_ignorable(),
		ScanGapCause::Unreadable { cause, .. } => item(cause),
		// Changing once is no file that keeps changing, and the next pass reads it again.
		ScanGapCause::ChangedDuringScan => item(SyncProblemCause::Unknown),
		ScanGapCause::NonUtf8Name => of_non_utf8_name(&gap.rel_path, gap_detail(gap)),
	}
}

fn gap_detail(gap: &ScanGap) -> String {
	match gap.cause {
		ScanGapCause::Unreadable { kind, .. } => kind.to_string(),
		ScanGapCause::ChangedDuringScan => "it changed while it was read".to_owned(),
		ScanGapCause::NonUtf8Name => "the name is not valid UTF-8".to_owned(),
	}
}

/// Where the rules `error` is of come from.
fn level_of(error: &RuleError) -> &IgnoreLevel {
	match error {
		RuleError::User(parse) | RuleError::Remote(parse) => &parse.level,
		RuleError::NotDownloaded { level, .. } | RuleError::ListedTwice { level } => level,
	}
}

/// Whether the rules of `level` apply to the whole pair, which they block where they cannot be used.
fn is_the_pairs(level: &IgnoreLevel) -> bool {
	match level {
		IgnoreLevel::User | IgnoreLevel::Default => true,
		IgnoreLevel::File { dir } => dir.is_empty(),
	}
}

/// Whether `error` is of the `.filenignore` at the pair's local root.
fn of_the_pairs_rules(error: &ScanError) -> bool {
	match error {
		ScanError::IgnoreRules(parse) => is_the_pairs(&parse.level),
		ScanError::Io {
			rel_path,
			failed: ReadFailure::RuleFile,
			..
		} => rel_path == FILENIGNORE,
		ScanError::Io {
			failed:
				ReadFailure::Item { .. } | ReadFailure::LinkTarget | ReadFailure::DanglingLink { .. },
			..
		}
		| ScanError::Loop { .. }
		| ScanError::NonUtf8Name { .. } => false,
	}
}

/// The cause of `error`, where that is the whole pair's problem rather than the rule file's.
fn pair_wide_rule_error(error: &RuleError) -> Option<SyncProblemCause> {
	let RuleError::NotDownloaded { error, .. } = error else {
		return None;
	};
	let cause = of_pass(error);
	cause.is_pair_wide().then_some(cause)
}

fn list_rule_error(error: &RuleError, list: &mut Listing<'_>) {
	match error {
		RuleError::User(parse) => {
			list.add_rules(parse, Kind::UserIgnore, None, || error.to_string());
		}
		RuleError::Remote(parse) => {
			list.add_rules(parse, Kind::Cloud, Some(SyncSide::Remote), || {
				error.to_string()
			});
		}
		RuleError::NotDownloaded { level, .. } => {
			// Listed as the pair's, which says nothing of what was wrong with the file before.
			if pair_wide_rule_error(error).is_some() {
				list.unanswered.push((rule_key(level), Kind::Cloud));
				return;
			}
			list.add_remote_rule_file(level, rule_cause(error), || error.to_string());
		}
		RuleError::ListedTwice { level } => {
			list.add_remote_rule_file(level, rule_cause(error), || error.to_string());
		}
	}
}

/// What a problem is one of: the list holds one of each.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Key<'a> {
	Pair(SyncProblemCause),
	UserIgnore,
	At(Cow<'a, str>),
	/// An item in the cloud that cannot be decoded, by its directory's path if it was never synced. It
	/// is none of that directory's own problems.
	Undecodable(Cow<'a, str>),
	/// An item in the cloud that cannot be placed, by its bare name if it was never synced. It is none
	/// of the problems of what is at that path.
	Misplaced(Cow<'a, str>),
}

impl Key<'_> {
	fn into_owned(self) -> Key<'static> {
		let owned = |path: Cow<'_, str>| Cow::Owned(path.into_owned());
		match self {
			Key::Pair(cause) => Key::Pair(cause),
			Key::UserIgnore => Key::UserIgnore,
			Key::At(path) => Key::At(owned(path)),
			Key::Undecodable(path) => Key::Undecodable(owned(path)),
			Key::Misplaced(path) => Key::Misplaced(owned(path)),
		}
	}

	/// What it is called outside the engine, which keeps it: no two are called the same, and none is
	/// ever called otherwise.
	fn name(&self) -> String {
		match self {
			Key::Pair(cause) => format!("pair:{}", cause.code()),
			Key::UserIgnore => "ignore-patterns".to_owned(),
			Key::At(path) => format!("at:{path}"),
			Key::Undecodable(path) => format!("undecodable:{path}"),
			Key::Misplaced(path) => format!("misplaced:{path}"),
		}
	}

	/// What is [called](Self::name) `name`, if that is an item.
	fn of_item(name: &str) -> Option<Key<'static>> {
		let (what, path) = name.split_once(':')?;
		let path = Cow::Owned(path.to_owned());
		match what {
			"at" => Some(Key::At(path)),
			"undecodable" => Some(Key::Undecodable(path)),
			"misplaced" => Some(Key::Misplaced(path)),
			_ => None,
		}
	}

	/// The same thing once the directory at `from` is at `to`; `None` where that changes nothing.
	fn moved(&self, from: &str, to: &str) -> Option<Key<'static>> {
		let moved = |path: &str| moved_path(path, from, to).map(Cow::Owned);
		match self {
			Key::Pair(_) | Key::UserIgnore => None,
			Key::At(path) => moved(path).map(Key::At),
			Key::Undecodable(path) => moved(path).map(Key::Undecodable),
			Key::Misplaced(path) => moved(path).map(Key::Misplaced),
		}
	}
}

/// What ends a remembered problem (see [`known`]). Several can be wrong at one path, and the first
/// of these is what the path's problem is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(super) enum Kind {
	/// A condition of the whole pair: what ends it is its cause's to say (see [`PairEvidence`]).
	Pair,
	/// The local root could not be read: until it is.
	Root,
	/// A local item that could not be read, which left the scan incomplete: until a whole read does.
	Unread,
	/// The device-wide ignore patterns, which every pass reads.
	UserIgnore,
	/// A local name, link or ignore file: until a pass looks at it again.
	Checked,
	/// An item of the cloud: until a whole read of the cloud that can be believed has it no more.
	Cloud,
	/// A failed action: until it lands, or a whole read plans no such thing for its path any more.
	Action,
}

impl Kind {
	/// Whether what is wrong is wrong with one item of the pair.
	fn is_of_an_item(self) -> bool {
		match self {
			Self::Unread | Self::Checked | Self::Cloud | Self::Action => true,
			Self::Pair | Self::Root | Self::UserIgnore => false,
		}
	}
}

/// What a listed problem says of the action that failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Tried {
	effect: Option<Effect>,
	/// How many times running it has failed, where that is known.
	attempts: Option<u32>,
	/// When its path may be tried again, where the engine has stopped trying.
	retries_at_ms: Option<u64>,
	/// Whether it was this pass that failed at it.
	in_this_pass: bool,
}

/// A problem of a pass's list, and what it is remembered by.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ListedProblem {
	key: Key<'static>,
	kind: Kind,
	tried: Option<Tried>,
	problem: SyncProblem,
}

/// What was wrong in a pass (see [`ReadProblems::list`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Listed {
	problems: Vec<ListedProblem>,
	total: usize,
	/// All that was wrong, by the [name](Key::name) of what it is wrong with: what is listed, what that
	/// stands in front of, and what is past the cap. With it, what the pass could not ask about.
	standing: HashSet<(String, Kind)>,
}

impl Listed {
	/// Name what the local scan met under the directory at `from` by where that moves, `to`.
	fn rename_local(&mut self, from: &str, to: &str) {
		for listed in &mut self.problems {
			if matches!(listed.kind, Kind::Unread | Kind::Checked)
				&& let Some(key) = listed.key.moved(from, to)
			{
				self.standing.remove(&(listed.key.name(), listed.kind));
				self.standing.insert((key.name(), listed.kind));
				listed.key = key;
				if let Some(rel_path) = moved_path(&listed.problem.rel_path, from, to) {
					listed.problem.rel_path = rel_path;
				}
			}
		}
	}

	/// The list as a report has it, and how many problems there are.
	pub(super) fn into_report(self) -> (Vec<SyncProblem>, usize) {
		let problems = self
			.problems
			.into_iter()
			.map(|listed| listed.problem)
			.collect();
		(problems, self.total)
	}
}

/// What a [`Listing`] has of one key.
struct Slot {
	/// Where its problem is; `None` for one past the cap, which is only counted.
	at: Option<usize>,
	/// All it was added as.
	kinds: Vec<Kind>,
}

/// A list of problems as it is put together.
#[derive(Default)]
struct Listing<'a> {
	at: HashMap<Key<'a>, Slot>,
	problems: Vec<(Option<Tried>, SyncProblem)>,
	/// What the pass had no way to ask about, which is not listed.
	unanswered: Vec<(Key<'a>, Kind)>,
}

impl<'a> Listing<'a> {
	/// Add `problem` as the one of `key`, unless there is one.
	fn add(&mut self, key: Key<'a>, kind: Kind, problem: impl FnOnce() -> SyncProblem) {
		self.insert(key, kind, None, problem);
	}

	/// [`add`](Self::add) a failed action's.
	fn add_tried(&mut self, key: Key<'a>, tried: Tried, problem: impl FnOnce() -> SyncProblem) {
		self.insert(key, Kind::Action, Some(tried), problem);
	}

	fn insert(
		&mut self,
		key: Key<'a>,
		kind: Kind,
		tried: Option<Tried>,
		problem: impl FnOnce() -> SyncProblem,
	) {
		match self.at.entry(key) {
			Entry::Occupied(entry) => entry.into_mut().note(kind),
			Entry::Vacant(entry) => {
				let at = (self.problems.len() < MAX_PROBLEMS).then_some(self.problems.len());
				entry.insert(Slot {
					at,
					kinds: vec![kind],
				});
				if at.is_some() {
					self.problems.push((tried, problem()));
				}
			}
		}
	}

	/// The problem of `key`, if it is listed.
	fn get_mut(&mut self, key: &Key<'a>) -> Option<&mut SyncProblem> {
		let at = self.at.get(key)?.at?;
		self.problems.get_mut(at).map(|(_, problem)| problem)
	}

	/// Add that the ignore patterns `error` is of could not be read whole, where they are kept on
	/// `side`: one problem for the whole file, which says all that is wrong with it.
	fn add_rules(
		&mut self,
		error: &IgnoreParseError,
		kind: Kind,
		side: Option<SyncSide>,
		detail: impl FnOnce() -> String,
	) {
		let (cause, subject) = of_parse(error);
		let line = error.line.and_then(|line| u32::try_from(line).ok());
		self.add_rule_problem(&error.level, kind, || SyncProblem {
			side,
			line,
			..SyncProblem::new(cause, subject, rule_path(&error.level), detail())
		});
	}

	/// Add that the remote `.filenignore` of `level` could not be had, for `cause`.
	fn add_remote_rule_file(
		&mut self,
		level: &IgnoreLevel,
		cause: SyncProblemCause,
		detail: impl FnOnce() -> String,
	) {
		self.add_rule_problem(level, Kind::Cloud, || {
			SyncProblem::new(
				cause,
				SyncProblemSubject::IgnoreFile,
				rule_path(level),
				detail(),
			)
			.on(SyncSide::Remote)
		});
	}

	fn add_rule_problem(
		&mut self,
		level: &IgnoreLevel,
		kind: Kind,
		problem: impl FnOnce() -> SyncProblem,
	) {
		let key = rule_key(level);
		let Some(slot) = self.at.get_mut(&key) else {
			return self.add(key, kind, problem);
		};
		slot.note(kind);
		let Some(listed) = self.get_mut(&key) else {
			return;
		};
		match listed.subject {
			SyncProblemSubject::IgnoreFile | SyncProblemSubject::UserIgnore => {}
			// The file itself could not be read, which says why.
			SyncProblemSubject::Pair
			| SyncProblemSubject::File
			| SyncProblemSubject::Directory
			| SyncProblemSubject::Item => return,
		}
		let more = problem();
		listed.line = listed.line.or(more.line);
		listed.detail.push('\n');
		listed.detail.push_str(&more.detail);
		// A file not used at all is worse than one used but for a line.
		if listed.cause == SyncProblemCause::IgnoreLineInvalid {
			listed.cause = more.cause;
			listed.outlook = more.outlook;
			listed.retry = more.retry;
		}
	}

	fn finish(self) -> Listed {
		let Self {
			at,
			problems,
			unanswered,
		} = self;
		let total = at.len();
		let mut standing: HashSet<(String, Kind)> = unanswered
			.into_iter()
			.map(|(key, kind)| (key.name(), kind))
			.collect();
		let mut keys: Vec<Option<(Key<'static>, Kind)>> = vec![None; problems.len()];
		for (key, Slot { at, kinds }) in at {
			let name = key.name();
			// A name for each of them, of which there is mostly one.
			standing.extend(kinds.iter().map(|kind| (name.clone(), *kind)));
			if let Some(listed) = at.and_then(|at| keys.get_mut(at)) {
				*listed = kinds.first().map(|kind| (key.into_owned(), *kind));
			}
		}
		let mut problems: Vec<ListedProblem> = keys
			.into_iter()
			.zip(problems)
			.filter_map(|(key, (tried, problem))| {
				let (key, kind) = key?;
				Some(ListedProblem {
					key,
					kind,
					tried,
					problem,
				})
			})
			.collect();
		problems.sort_by(|a, b| {
			let (a, b) = (&a.problem, &b.problem);
			rank(a, a.holds_deletions)
				.cmp(&rank(b, b.holds_deletions))
				.then_with(|| a.rel_path.cmp(&b.rel_path))
		});
		Listed {
			problems,
			total,
			standing,
		}
	}
}

impl Slot {
	fn note(&mut self, kind: Kind) {
		if !self.kinds.contains(&kind) {
			self.kinds.push(kind);
		}
	}
}

/// Where in the list `problem` goes: before every one of a higher rank.
fn rank(problem: &SyncProblem, holds_deletions: bool) -> u8 {
	match problem.subject {
		SyncProblemSubject::Pair => 0,
		SyncProblemSubject::UserIgnore => 1,
		SyncProblemSubject::IgnoreFile
			if problem.rel_path == FILENIGNORE
				&& problem.cause != SyncProblemCause::IgnoreLineInvalid =>
		{
			1
		}
		SyncProblemSubject::File
		| SyncProblemSubject::Directory
		| SyncProblemSubject::Item
		| SyncProblemSubject::IgnoreFile => {
			if holds_deletions {
				2
			} else {
				3
			}
		}
	}
}

fn rule_key(level: &IgnoreLevel) -> Key<'static> {
	match level {
		IgnoreLevel::File { .. } => Key::At(Cow::Owned(rule_path(level))),
		IgnoreLevel::User | IgnoreLevel::Default => Key::UserIgnore,
	}
}

/// The path of the `.filenignore` of `level`; the device-wide patterns have none.
fn rule_path(level: &IgnoreLevel) -> String {
	match level {
		IgnoreLevel::File { .. } => level.to_string(),
		IgnoreLevel::User | IgnoreLevel::Default => String::new(),
	}
}

#[cfg(test)]
mod tests;
