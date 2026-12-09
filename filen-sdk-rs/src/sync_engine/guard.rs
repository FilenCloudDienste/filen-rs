//! The mass-delete guard: a safety screen between the reconciler's plan and the apply layer.
//!
//! Two distinct failure modes warrant holding deletions back:
//! 1. an INCOMPLETE local scan (a missing/unreadable root, an unreadable subtree, a name
//!    collision) — a half-read source must never be read as "everything was deleted"; and
//! 2. a deletion VOLUME beyond a configurable threshold — a legitimately large delete is allowed
//!    up to a point, past which it is held for explicit approval.
//!
//! When the guard trips it holds the deletions (non-destructive creates/transfers still apply)
//! and reports them so the caller can approve the batch or adjust the threshold. The one exception
//! is a delete paired with a create at the SAME path — a file<->dir type flip — which is held as a
//! unit: executing half of it only produces a server rejection every pass. Pure and synchronous so
//! the policy is fully unit-testable.
//!
//! The policy is a COUNT and a rule, not a pass over a list: [`reason_for`] decides from how many
//! items a pass deletes, and what it holds is every deletion and every create at a path one of
//! them empties. A pass applies that rule to its plan where the plan is staged (see
//! `stage::Screen::hold`).

use std::fmt;

use filen_macros::js_type;
use num_traits::ToPrimitive;

use crate::{Error, ErrorKind};

/// Deletion-volume policy for one sync pair. The limit for a pass is
/// `max(floor, ratio × tracked_items)`: small deletes are always allowed (the floor), and beyond
/// that up to a fraction of the tracked set.
///
/// It is per-pair persistent state: [`confirm_pair`](super::SyncEngine::confirm_pair) starts a pair
/// on [`default`](Self::default), and [`set_delete_guard`](super::SyncEngine::set_delete_guard)
/// changes it for every later pass. A pair's current setting is on its
/// [`PairRecord`](super::PairRecord).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DeleteGuard {
	floor: usize,
	ratio: f64,
}

impl Default for DeleteGuard {
	fn default() -> Self {
		// Always allow up to `floor` deletions (routine small cleanups never prompt); beyond that,
		// hold once the deletion count exceeds `ratio` of the tracked set. The floor is small on
		// purpose: a larger floor (e.g. 100) makes the ratio inert for normal-sized folders —
		// deleting 100% of a 50-item sync would never trip — defeating the guard.
		Self {
			floor: 10,
			ratio: 0.5,
		}
	}
}

impl DeleteGuard {
	/// A guard allowing up to `max(floor, ratio × tracked)` deletions per pass.
	///
	/// `ratio` must be a real number in `0.0..=1.0`. A ratio above 1 could only ever exceed the
	/// tracked-item count — i.e. never trip — which [`unlimited`](Self::unlimited) says explicitly
	/// instead, and NaN would silently compare false against every limit. A `floor` of 0 is allowed
	/// and means "the ratio alone decides".
	pub fn new(floor: usize, ratio: f64) -> Result<Self, Error> {
		if !(0.0..=1.0).contains(&ratio) {
			return Err(Error::custom(
				ErrorKind::InvalidState,
				format!(
					"a delete-guard ratio must be between 0.0 and 1.0 (got {ratio}); use \
					 DeleteGuard::unlimited() to disable the volume check entirely"
				),
			));
		}
		Ok(Self { floor, ratio })
	}

	/// A guard that never trips on volume (a power-user opt-out).
	///
	/// The scan-incomplete, first-sync, un-converged and wholly-empty-remote holds still apply:
	/// those are about whether the pass's evidence can be TRUSTED, not about how much it would
	/// delete, and no threshold setting can make an unread tree readable.
	pub fn unlimited() -> Self {
		Self {
			floor: usize::MAX,
			ratio: 1.0,
		}
	}

	/// The minimum number of deletions always allowed, whatever the ratio works out to.
	pub fn floor(&self) -> usize {
		self.floor
	}

	/// The fraction of the tracked set allowed beyond the floor.
	pub fn ratio(&self) -> f64 {
		self.ratio
	}

	fn limit(&self, tracked: usize) -> usize {
		// Rounded down, and never NaN or negative: `new` keeps the ratio in `0.0..=1.0`. Only a
		// product past `usize::MAX` has no value, and it saturates.
		let ratio_limit = (self.ratio * tracked as f64)
			.to_usize()
			.unwrap_or(usize::MAX);
		self.floor.max(ratio_limit)
	}
}

/// Why the guard held this pass's deletions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuardReason {
	/// The local scan did not complete, so apparent deletions may be phantom (an unmounted root,
	/// an unreadable subtree). All deletions are held unconditionally, and an approval leaves those
	/// held that may be of what was not read, or all of them while the remote view is one the guard
	/// would hold them for too (see [`approve_deletions`](super::SyncEngine::approve_deletions)). The
	/// pass's report names the paths behind it in
	/// [`SyncReport::scan_gaps`](super::SyncReport::scan_gaps).
	ScanIncomplete,
	/// First sync of the pair (no pass of it has completed cleanly, see
	/// [`PairRecord::first_pass_completed`](super::PairRecord::first_pass_completed), or it tracks
	/// no item at the start of the pass): with no established sync relationship, a "deletion" is
	/// really a pre-existing destination item the source happens to lack — not a propagated
	/// removal. Held so a first sync against a non-empty destination cannot wipe it (the locked
	/// "start from an empty destination" expectation; surfaced rather than silently destroyed).
	FirstSyncWithDeletions { deletions: usize },
	/// The remote view has never converged (the cache snapshot carries no watermark), so its
	/// apparent emptiness is untrustworthy — a "remote deletion" may just be an un-observed item.
	/// Held until the cache converges at least once. A backstop: a pass whose snapshot the cache
	/// has not converged fails before it plans (see
	/// [`SyncEngine::sync_once`](super::SyncEngine::sync_once)), so no plan reaches the guard on such
	/// a view.
	RemoteUnconverged { deletions: usize },
	/// The remote view came back COMPLETELY empty while the baseline still tracks remote items,
	/// and this pass would delete MORE THAN ONE of them. A converged-but-empty listing is exactly
	/// what a transient backend/cache fault looks like (the cache logs "every sync root listed
	/// EMPTY but the cache holds N item(s)" and converges to that), and a small pair sails under
	/// the volume threshold, so the wipe would apply unchallenged. In effect the volume floor
	/// drops to one item while the remote lists nothing at all.
	///
	/// Deleting the last remaining item is deliberately NOT held: an empty remote is the normal,
	/// permanent end state of that deletion, so holding it would never release and the pair would
	/// keep the local copy forever.
	RemoteEmptied { deletions: usize },
	/// The deletion count exceeded the configured limit for the tracked-item count (see
	/// [`DeleteGuard`]).
	ExceededThreshold { deletions: usize, limit: usize },
	/// The caller chose to restore a held batch
	/// ([`restore_deletions`](super::SyncEngine::restore_deletions)) and the restoration has not
	/// landed whole yet: a transfer of it failed, the pass stopped part of the way, or a type flip
	/// in it could not be put back. Until it lands, every deletion the pair plans is held, however
	/// few, so what the caller asked to keep is never deleted under the volume limit; the caller
	/// restores or approves the batch again. On trustworthy evidence it names the hold ahead of a
	/// first sync and the volume limit, so the batch keeps one token from pass to pass; on an
	/// incomplete scan or an untrustworthy remote view, that reason names it instead.
	RestoreUnfinished { deletions: usize },
}

impl fmt::Display for GuardReason {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::ScanIncomplete => f.write_str(
				"the local scan did not complete, so an apparently-deleted item may just be unread",
			),
			Self::FirstSyncWithDeletions { deletions } => write!(
				f,
				"first sync of this pair: {deletions} pre-existing destination item(s) would be deleted"
			),
			Self::RemoteUnconverged { deletions } => write!(
				f,
				"the remote view has never converged, so {deletions} apparent remote deletion(s) are untrustworthy"
			),
			Self::RemoteEmptied { deletions } => write!(
				f,
				"the remote listed NOTHING at all while {deletions} item(s) are still tracked"
			),
			Self::ExceededThreshold { deletions, limit } => {
				write!(f, "{deletions} deletion(s) exceed the limit of {limit}")
			}
			Self::RestoreUnfinished { deletions } => write!(
				f,
				"a restoration of held deletions has not finished, so {deletions} deletion(s) are held"
			),
		}
	}
}

/// What the remote view a pass read can say about absence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RemoteEvidence {
	/// The view has never converged (the cache snapshot carried no watermark), so its apparent
	/// emptiness is untrustworthy, whatever it lists.
	Unconverged,
	/// The view has converged and holds NO items at all while the baseline still tracks at least
	/// one item with a remote uuid — an all-empty listing that would delete the whole pair (see
	/// `GuardReason::RemoteEmptied`: a one-item pair's last deletion is still released).
	Emptied,
	/// The view has converged and lists something, or the baseline tracks nothing remote.
	Listed,
}

/// Why a pass's evidence that something is absent cannot be acted on: why a restoration of a held
/// batch is not carried out on it (see [`RestoreRefusal::Untrusted`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[js_type(export, no_deser, no_default, napi)]
pub enum UntrustedAbsence {
	/// The local scan did not complete.
	ScanIncomplete,
	/// The remote view has never converged.
	RemoteUnconverged,
	/// The remote view lists nothing at all while the pair still tracks remote items.
	RemoteEmpty,
}

impl fmt::Display for UntrustedAbsence {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(match self {
			Self::ScanIncomplete => "the local scan is incomplete",
			Self::RemoteUnconverged => "the remote view has never converged",
			Self::RemoteEmpty => "the remote view came back wholly empty",
		})
	}
}

/// A reason the guard holds a batch for whose deletions may not be real, so that a restoration
/// writes nothing of it back (see [`RestoreRefusal::Guard`]): the [`GuardReason`]s a restoration
/// is refused for. Each reads as the guard reason it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnverifiedHold {
	/// The local scan did not complete ([`GuardReason::ScanIncomplete`]).
	ScanIncomplete,
	/// The remote view has never converged ([`GuardReason::RemoteUnconverged`]); `deletions` is how
	/// many deletions the batch holds.
	RemoteUnconverged { deletions: usize },
	/// The remote listed nothing at all while the pair tracks remote items
	/// ([`GuardReason::RemoteEmptied`]); `deletions` is how many deletions the batch holds.
	RemoteEmptied { deletions: usize },
}

impl From<UnverifiedHold> for GuardReason {
	fn from(hold: UnverifiedHold) -> Self {
		match hold {
			UnverifiedHold::ScanIncomplete => Self::ScanIncomplete,
			UnverifiedHold::RemoteUnconverged { deletions } => {
				Self::RemoteUnconverged { deletions }
			}
			UnverifiedHold::RemoteEmptied { deletions } => Self::RemoteEmptied { deletions },
		}
	}
}

impl fmt::Display for UnverifiedHold {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		GuardReason::from(*self).fmt(f)
	}
}

/// Why a restoration of a held batch is not carried out on a pass (see
/// [`restore_deletions`](super::SyncEngine::restore_deletions)). The batch stays held.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestoreRefusal {
	/// The batch is held for a reason whose deletions may not be real, so nothing of it is written
	/// back: an incomplete scan, or a remote view that has never converged or lists nothing.
	Guard(UnverifiedHold),
	/// The batch's deletions are real, but this pass's evidence of absence cannot be acted on.
	Untrusted(UntrustedAbsence),
	/// The pass holds no batch.
	NoBatch,
}

impl fmt::Display for RestoreRefusal {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Guard(reason) => reason.fmt(f),
			Self::Untrusted(untrusted) => untrusted.fmt(f),
			Self::NoBatch => f.write_str("the pass holds no batch"),
		}
	}
}

/// What became of a caller's decision about a held batch on the pass that took it up, when the
/// pass did not carry it out whole (see [`SyncReport::deletion_decision`]). Either way the batch,
/// or what is left of it, stays held, under a token the pass reports.
///
/// [`SyncReport::deletion_decision`]: super::SyncReport::deletion_decision
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeletionDecisionOutcome {
	/// An approval ([`approve_deletions`](super::SyncEngine::approve_deletions)) released none of
	/// the batch, since the pass's remote view would hold it for this reason. The approval is kept
	/// for a later pass.
	ApprovalRefused(GuardReason),
	/// An approval released part of the batch; the rest stays held for this reason.
	ApprovalPartial(GuardReason),
	/// A restoration ([`restore_deletions`](super::SyncEngine::restore_deletions)) was not carried
	/// out, for this reason.
	RestoreRefused(RestoreRefusal),
}

impl fmt::Display for DeletionDecisionOutcome {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::ApprovalRefused(reason) => write!(
				f,
				"the approved deletions were not applied, since {reason}; they stay held"
			),
			Self::ApprovalPartial(reason) => write!(
				f,
				"the approved deletions were not all applied, since {reason}; the rest stay held"
			),
			Self::RestoreRefused(refusal) => write!(
				f,
				"the held deletions were not restored, since {refusal}; they stay held"
			),
		}
	}
}

/// Inputs to [`reason_for`] describing how trustworthy this pass's state is.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ScreenState {
	/// The local scan finished without errors (a partial scan must not be read as deletions).
	pub(crate) scan_complete: bool,
	/// What the remote view can say about absence.
	pub(crate) remote: RemoteEvidence,
	/// This is the pair's first sync: no pass of it has completed cleanly, so there is no
	/// established relationship, whatever rows an earlier pass left; or it tracks no item at all.
	pub(crate) first_sync: bool,
	/// How many items the pair's baseline currently tracks (the ratio denominator).
	pub(crate) tracked: usize,
	/// A restoration the caller chose has not landed whole yet (see
	/// [`GuardReason::RestoreUnfinished`]).
	pub(crate) restore_unfinished: bool,
}

impl ScreenState {
	/// Whether this pass's evidence that something is ABSENT can be acted on: a complete scan, and
	/// a remote view that has converged at least once and is not wholly empty. A baseline row
	/// dropped on untrustworthy absence resurrects the item on the next healthy pass, which reads
	/// the surviving side as a fresh creation.
	///
	/// Convergence is recorded ONCE, so a view stays converged straight through a transient
	/// all-empty listing; [`RemoteEvidence::Emptied`] is what catches that fault. The price is that a
	/// pair whose items all vanished from both sides keeps their rows until the remote lists
	/// something again — dead bookkeeping that costs nothing, where the row the fault would have
	/// dropped costs a resurrected file.
	pub(crate) fn absence_trusted(&self) -> bool {
		self.untrusted_absence().is_none()
	}

	/// Why this pass's evidence that something is ABSENT cannot be acted on, if it cannot (see
	/// [`absence_trusted`](Self::absence_trusted)): an incomplete scan before an untrustworthy remote
	/// view.
	pub(crate) fn untrusted_absence(&self) -> Option<UntrustedAbsence> {
		if !self.scan_complete {
			return Some(UntrustedAbsence::ScanIncomplete);
		}
		match self.remote {
			RemoteEvidence::Unconverged => Some(UntrustedAbsence::RemoteUnconverged),
			RemoteEvidence::Emptied => Some(UntrustedAbsence::RemoteEmpty),
			RemoteEvidence::Listed => None,
		}
	}

	/// Why the remote view alone holds the `deletions` (at least one) of a pass, if it does: it has
	/// never converged, or it lists nothing at all and more than one tracked item would go (see
	/// [`GuardReason::RemoteEmptied`] for why the last one is not held). What [`reason_for`] names
	/// for the view where nothing it checks first holds the batch.
	pub(crate) fn remote_hold(&self, deletions: usize) -> Option<GuardReason> {
		match self.remote {
			RemoteEvidence::Unconverged => Some(GuardReason::RemoteUnconverged { deletions }),
			RemoteEvidence::Emptied if deletions > 1 => {
				Some(GuardReason::RemoteEmptied { deletions })
			}
			RemoteEvidence::Emptied | RemoteEvidence::Listed => None,
		}
	}
}

/// Why the guard holds the deletions of a pass that deletes `deletions` items, if it does: when
/// the pass's state is not trustworthy enough to act on them (incomplete scan, first sync against a
/// non-empty destination, un-converged or wholly empty remote), their volume exceeds the guard's
/// limit, or a restoration of the pair has not landed yet. `None` lets everything through, and so
/// does a pass that deletes nothing.
///
/// What a reason holds is every deletion of the pass and every create at a path one of them
/// empties: a delete whose path is also (re)created this pass is half of a type flip, the create is
/// rejected while the old item still exists, so releasing it alone would fail every pass and never
/// let the baseline advance. Both halves are held together. Every other non-destructive action
/// (creates and transfers) proceeds.
pub(crate) fn reason_for(
	deletions: usize,
	state: ScreenState,
	guard: DeleteGuard,
) -> Option<GuardReason> {
	if deletions == 0 {
		return None;
	}
	if !state.scan_complete {
		Some(GuardReason::ScanIncomplete)
	} else if state.restore_unfinished && state.remote == RemoteEvidence::Listed {
		// Ahead of the first sync and the volume limit, so the batch a restoring pass keeps held
		// (its type flips) is named the same way by the passes after it, whatever its volume.
		Some(GuardReason::RestoreUnfinished { deletions })
	} else if state.first_sync {
		Some(GuardReason::FirstSyncWithDeletions { deletions })
	} else if let Some(reason) = state.remote_hold(deletions) {
		Some(reason)
	} else {
		let limit = guard.limit(state.tracked);
		if deletions > limit {
			Some(GuardReason::ExceededThreshold { deletions, limit })
		} else {
			// A wholly empty remote view's single deletion, which nothing above holds.
			state
				.restore_unfinished
				.then_some(GuardReason::RestoreUnfinished { deletions })
		}
	}
}

/// The guard's rule over a plan held as a list: what the tests hold a staged plan's screen to.
#[cfg(test)]
pub(crate) mod test_support {
	use super::{
		super::plan::{SyncAction, replaced_paths},
		DeleteGuard, GuardReason, ScreenState, reason_for,
	};

	/// A plan screened as a list (see [`screen`]): the actions safe to apply now, plus any
	/// deletions held back (and why).
	#[derive(Debug)]
	pub(crate) struct GuardDecision {
		pub(crate) safe: Vec<SyncAction>,
		pub(crate) held: Vec<SyncAction>,
		pub(crate) reason: Option<GuardReason>,
	}

	/// Screen a plan held as a list: [`reason_for`] its deletions, and what a reason holds (see
	/// there) split out of it. The rule a pass applies to its staged plan, over a `Vec`.
	pub(crate) fn screen(
		actions: Vec<SyncAction>,
		state: ScreenState,
		guard: DeleteGuard,
	) -> GuardDecision {
		let deletions = actions.iter().filter(|a| a.is_delete()).count();
		let Some(reason) = reason_for(deletions, state, guard) else {
			return GuardDecision {
				safe: actions,
				held: Vec::new(),
				reason: None,
			};
		};
		let replaced = replaced_paths(&actions);
		let (held, safe): (Vec<_>, Vec<_>) = actions
			.into_iter()
			.partition(|a| a.is_delete() || (a.is_create() && replaced.contains(a.rel_path())));
		GuardDecision {
			safe,
			held,
			reason: Some(reason),
		}
	}
}

#[cfg(test)]
mod tests {
	use super::{test_support::screen, *};
	use crate::sync_engine::{baseline::NodeKind, plan::SyncAction};

	fn del(rel: &str) -> SyncAction {
		SyncAction::DeleteLocal {
			rel_path: rel.to_string(),
			kind: NodeKind::File,
		}
	}

	fn upload(rel: &str) -> SyncAction {
		SyncAction::UploadFile {
			rel_path: rel.to_string(),
		}
	}

	fn trash_dir(rel: &str) -> SyncAction {
		SyncAction::TrashRemote {
			rel_path: rel.to_string(),
			kind: NodeKind::Dir,
			remote_uuid: uuid::Uuid::nil(),
		}
	}

	fn create_remote_dir(rel: &str) -> SyncAction {
		SyncAction::CreateRemoteDir {
			rel_path: rel.to_string(),
		}
	}

	/// An established, converged, completed-scan state with `tracked` baseline items — the normal
	/// steady-state in which the volume threshold is the only thing that can hold deletions.
	fn established(tracked: usize) -> ScreenState {
		ScreenState {
			scan_complete: true,
			remote: RemoteEvidence::Listed,
			first_sync: false,
			tracked,
			restore_unfinished: false,
		}
	}

	#[test]
	fn passes_everything_when_under_the_limit_and_scan_complete() {
		let actions = vec![upload("a"), del("b")];
		let decision = screen(actions, established(100), DeleteGuard::default());
		assert_eq!(decision.safe.len(), 2);
		assert!(decision.held.is_empty());
		assert!(decision.reason.is_none());
	}

	#[test]
	fn holds_all_deletions_when_the_scan_is_incomplete() {
		// Even a single deletion is held if the scan could not be trusted — but non-destructive
		// actions still pass.
		let actions = vec![upload("keep"), del("a"), del("b")];
		let state = ScreenState {
			scan_complete: false,
			..established(10_000)
		};
		let decision = screen(actions, state, DeleteGuard::default());
		assert_eq!(decision.reason, Some(GuardReason::ScanIncomplete));
		assert_eq!(decision.safe, vec![upload("keep")]);
		assert_eq!(decision.held.len(), 2, "both deletions held");
	}

	#[test]
	fn holds_deletions_on_first_sync_so_a_populated_destination_is_not_wiped() {
		// Empty baseline (first sync): a "deletion" is a pre-existing destination item, not a
		// propagated removal. Held + surfaced; the upload still proceeds.
		let actions = vec![upload("mine"), del("theirs")];
		let state = ScreenState {
			first_sync: true,
			tracked: 0,
			..established(0)
		};
		let decision = screen(actions, state, DeleteGuard::default());
		assert_eq!(
			decision.reason,
			Some(GuardReason::FirstSyncWithDeletions { deletions: 1 })
		);
		assert_eq!(
			decision.safe,
			vec![upload("mine")],
			"additive action still applies"
		);
		assert_eq!(decision.held.len(), 1);
	}

	#[test]
	fn holds_deletions_when_the_remote_has_never_converged() {
		// A non-first sync (baseline exists) but the cache snapshot has no watermark: its emptiness
		// is untrustworthy, so deletions are held until it converges.
		let actions = vec![del("maybe_gone")];
		let state = ScreenState {
			remote: RemoteEvidence::Unconverged,
			..established(5)
		};
		let decision = screen(actions, state, DeleteGuard::default());
		assert_eq!(
			decision.reason,
			Some(GuardReason::RemoteUnconverged { deletions: 1 })
		);
		assert_eq!(decision.held.len(), 1);
	}

	#[test]
	fn holds_deletions_when_the_whole_remote_view_came_back_empty() {
		// A converged snapshot with zero items while the baseline still tracks remote ones: a
		// small pair's wipe (2 deletions) is under the volume floor, so only this reason stops it.
		let actions = vec![del("a"), del("b")];
		let state = ScreenState {
			remote: RemoteEvidence::Emptied,
			..established(2)
		};
		let decision = screen(actions, state, DeleteGuard::default());
		assert_eq!(
			decision.reason,
			Some(GuardReason::RemoteEmptied { deletions: 2 })
		);
		assert_eq!(decision.held.len(), 2, "the whole pair is held");
	}

	#[test]
	fn an_emptied_remote_still_releases_a_single_deletion() {
		// Deleting the last item legitimately empties the remote, and that emptiness is permanent:
		// holding it would never release and the local copy would survive the deletion forever.
		let actions = vec![del("only")];
		let state = ScreenState {
			remote: RemoteEvidence::Emptied,
			..established(1)
		};
		let decision = screen(actions, state, DeleteGuard::default());
		assert!(decision.reason.is_none(), "{:?}", decision.reason);
		assert_eq!(decision.safe.len(), 1);
	}

	#[test]
	fn a_wholly_empty_remote_view_is_not_trusted_absence_evidence() {
		let mut state = established(4);
		assert!(state.absence_trusted(), "a converged, fully scanned pass");
		state.remote = RemoteEvidence::Emptied;
		assert!(
			!state.absence_trusted(),
			"a wholly empty remote view may be a transient fault; the baseline row is the only \
			 record that the item was ever synced"
		);
	}

	#[test]
	fn untrusted_absence_names_an_incomplete_scan_before_the_remote_view() {
		let listed = established(4);
		assert_eq!(listed.untrusted_absence(), None);
		for (state, expected, line) in [
			(
				ScreenState {
					scan_complete: false,
					remote: RemoteEvidence::Unconverged,
					..listed
				},
				UntrustedAbsence::ScanIncomplete,
				"the local scan is incomplete",
			),
			(
				ScreenState {
					remote: RemoteEvidence::Unconverged,
					..listed
				},
				UntrustedAbsence::RemoteUnconverged,
				"the remote view has never converged",
			),
			(
				ScreenState {
					remote: RemoteEvidence::Emptied,
					..listed
				},
				UntrustedAbsence::RemoteEmpty,
				"the remote view came back wholly empty",
			),
		] {
			assert_eq!(state.untrusted_absence(), Some(expected));
			assert!(!state.absence_trusted(), "{expected:?}");
			assert_eq!(expected.to_string(), line);
		}
	}

	#[test]
	fn an_unverified_hold_reads_as_the_guard_reason_it_is() {
		for (hold, reason, line) in [
			(
				UnverifiedHold::ScanIncomplete,
				GuardReason::ScanIncomplete,
				"the local scan did not complete, so an apparently-deleted item may just be unread",
			),
			(
				UnverifiedHold::RemoteUnconverged { deletions: 3 },
				GuardReason::RemoteUnconverged { deletions: 3 },
				"the remote view has never converged, so 3 apparent remote deletion(s) are \
				 untrustworthy",
			),
			(
				UnverifiedHold::RemoteEmptied { deletions: 2 },
				GuardReason::RemoteEmptied { deletions: 2 },
				"the remote listed NOTHING at all while 2 item(s) are still tracked",
			),
		] {
			assert_eq!(GuardReason::from(hold), reason);
			assert_eq!(hold.to_string(), line);
			assert_eq!(RestoreRefusal::Guard(hold).to_string(), line);
		}
	}

	#[test]
	fn a_refused_restoration_reads_as_its_reason() {
		assert_eq!(
			RestoreRefusal::Guard(UnverifiedHold::RemoteEmptied { deletions: 2 }).to_string(),
			"the remote listed NOTHING at all while 2 item(s) are still tracked"
		);
		assert_eq!(
			RestoreRefusal::Untrusted(UntrustedAbsence::ScanIncomplete).to_string(),
			"the local scan is incomplete"
		);
		assert_eq!(
			RestoreRefusal::NoBatch.to_string(),
			"the pass holds no batch"
		);
	}

	#[test]
	fn a_deletion_decision_not_carried_out_reads_as_what_became_of_it() {
		assert_eq!(
			DeletionDecisionOutcome::ApprovalRefused(GuardReason::RemoteUnconverged {
				deletions: 3
			})
			.to_string(),
			"the approved deletions were not applied, since the remote view has never converged, so \
			 3 apparent remote deletion(s) are untrustworthy; they stay held"
		);
		assert_eq!(
			DeletionDecisionOutcome::ApprovalPartial(GuardReason::ScanIncomplete).to_string(),
			"the approved deletions were not all applied, since the local scan did not complete, \
			 so an apparently-deleted item may just be unread; the rest stay held"
		);
		assert_eq!(
			DeletionDecisionOutcome::RestoreRefused(RestoreRefusal::NoBatch).to_string(),
			"the held deletions were not restored, since the pass holds no batch; they stay held"
		);
	}

	#[test]
	fn holds_deletions_past_the_volume_threshold() {
		// 30 deletions against 20 tracked exceeds max(floor=10, 0.5*20=10) = 10.
		let mut actions: Vec<_> = (0..30).map(|i| del(&format!("d{i}"))).collect();
		actions.push(upload("safe"));
		let decision = screen(actions, established(20), DeleteGuard::default());
		assert_eq!(
			decision.reason,
			Some(GuardReason::ExceededThreshold {
				deletions: 30,
				limit: 10,
			})
		);
		assert_eq!(decision.safe, vec![upload("safe")]);
		assert_eq!(decision.held.len(), 30);
	}

	#[test]
	fn holds_a_total_wipe_of_a_normal_sized_tree() {
		// The regression the old floor=100 missed: deleting ALL 20 files of a 20-item sync must
		// trip the guard (max(10, 0.5*20=10) = 10; 20 > 10), not silently trash everything.
		let actions: Vec<_> = (0..20).map(|i| del(&format!("f{i}"))).collect();
		let decision = screen(actions, established(20), DeleteGuard::default());
		assert_eq!(
			decision.reason,
			Some(GuardReason::ExceededThreshold {
				deletions: 20,
				limit: 10,
			})
		);
		assert_eq!(decision.held.len(), 20, "the whole wipe is held");
	}

	#[test]
	fn an_unfinished_restoration_holds_even_a_single_deletion() {
		// What the caller asked to keep and the restoring pass did not land plans as a deletion
		// again, usually far under the limit: it is held, not applied.
		let actions = vec![del("left"), upload("other")];
		let state = ScreenState {
			restore_unfinished: true,
			..established(1000)
		};
		let decision = screen(actions, state, DeleteGuard::unlimited());
		assert_eq!(
			decision.reason,
			Some(GuardReason::RestoreUnfinished { deletions: 1 })
		);
		assert_eq!(decision.safe, vec![upload("other")]);
		assert_eq!(decision.held, vec![del("left")]);

		// On trustworthy evidence it names the hold ahead of the volume limit and a first sync, so
		// a batch keeps its token whatever its volume; a pass that deletes nothing holds nothing.
		let wide: Vec<_> = (0..30).map(|i| del(&format!("d{i}"))).collect();
		let small = ScreenState {
			tracked: 20,
			first_sync: true,
			..state
		};
		assert_eq!(
			screen(wide, small, DeleteGuard::default()).reason,
			Some(GuardReason::RestoreUnfinished { deletions: 30 })
		);
		assert!(
			screen(vec![upload("x")], state, DeleteGuard::default())
				.reason
				.is_none()
		);
		// Untrustworthy evidence is named by its own reason.
		let unread = ScreenState {
			scan_complete: false,
			..state
		};
		assert_eq!(
			screen(vec![del("x")], unread, DeleteGuard::default()).reason,
			Some(GuardReason::ScanIncomplete)
		);
		let unconverged = ScreenState {
			remote: RemoteEvidence::Unconverged,
			..state
		};
		assert_eq!(
			screen(vec![del("x")], unconverged, DeleteGuard::default()).reason,
			Some(GuardReason::RemoteUnconverged { deletions: 1 })
		);
		let emptied = ScreenState {
			remote: RemoteEvidence::Emptied,
			..state
		};
		assert_eq!(
			screen(vec![del("x"), del("y")], emptied, DeleteGuard::default()).reason,
			Some(GuardReason::RemoteEmptied { deletions: 2 })
		);
		assert_eq!(
			screen(vec![del("x")], emptied, DeleteGuard::default()).reason,
			Some(GuardReason::RestoreUnfinished { deletions: 1 }),
			"the single deletion an empty view releases is still held"
		);
	}

	#[test]
	fn allows_a_small_routine_deletion() {
		// Deleting a handful (<= floor) never prompts, even if it is a high fraction of a tiny tree.
		let actions = vec![del("a"), del("b"), upload("c")];
		let decision = screen(actions, established(3), DeleteGuard::default());
		assert!(decision.reason.is_none(), "2 deletions is below the floor");
		assert_eq!(decision.safe.len(), 3);
	}

	#[test]
	fn ratio_raises_the_limit_for_large_trees() {
		// 200 deletions against 1000 tracked items: limit = max(10, 0.5*1000) = 500 -> allowed.
		let actions: Vec<_> = (0..200).map(|i| del(&format!("d{i}"))).collect();
		let decision = screen(actions, established(1000), DeleteGuard::default());
		assert!(decision.reason.is_none(), "within the ratio limit");
		assert_eq!(decision.safe.len(), 200);
	}

	#[test]
	fn holds_a_replace_create_together_with_its_paired_delete() {
		// A file<->dir type flip at "x": the delete and the create at the same path are one
		// operation. Holding the delete while releasing the create would just have the server
		// reject the create every pass, so both are held; unrelated actions still go through.
		let actions = vec![trash_dir("x"), create_remote_dir("x"), upload("unrelated")];
		let state = ScreenState {
			scan_complete: false,
			..established(100)
		};
		let decision = screen(actions, state, DeleteGuard::default());
		assert_eq!(decision.reason, Some(GuardReason::ScanIncomplete));
		assert_eq!(
			decision.safe,
			vec![upload("unrelated")],
			"unrelated safe actions still released"
		);
		assert_eq!(
			decision.held,
			vec![trash_dir("x"), create_remote_dir("x")],
			"the type flip is held as a unit"
		);
	}

	#[test]
	fn a_create_at_an_unrelated_path_is_never_held() {
		let actions = vec![del("gone"), create_remote_dir("other")];
		let state = ScreenState {
			scan_complete: false,
			..established(100)
		};
		let decision = screen(actions, state, DeleteGuard::default());
		assert_eq!(decision.safe, vec![create_remote_dir("other")]);
		assert_eq!(decision.held, vec![del("gone")]);
	}

	#[test]
	fn a_configured_guard_moves_the_threshold_both_ways() {
		// A stricter-than-default guard: 3 deletions against 100 tracked would sail past the
		// default (limit 50) but exceeds max(2, 0.0 * 100) = 2.
		let strict = DeleteGuard::new(2, 0.0).unwrap();
		let actions: Vec<_> = (0..3).map(|i| del(&format!("d{i}"))).collect();
		assert_eq!(
			screen(actions.clone(), established(100), strict).reason,
			Some(GuardReason::ExceededThreshold {
				deletions: 3,
				limit: 2,
			})
		);
		assert!(
			screen(actions, established(100), DeleteGuard::default())
				.reason
				.is_none(),
			"the same batch is routine under the default guard"
		);

		// A looser one: 20 deletions of a 20-item pair trips the default (limit 10) but not a
		// whole-tree ratio.
		let loose = DeleteGuard::new(10, 1.0).unwrap();
		let wipe: Vec<_> = (0..20).map(|i| del(&format!("f{i}"))).collect();
		assert!(screen(wipe, established(20), loose).reason.is_none());
	}

	#[test]
	fn a_guard_ratio_outside_zero_to_one_is_rejected_rather_than_clamped() {
		assert_eq!(DeleteGuard::new(10, 0.5).unwrap().ratio(), 0.5);
		assert_eq!(DeleteGuard::new(7, 1.0).unwrap().floor(), 7);
		for bad in [-0.1, 1.5, f64::NAN, f64::INFINITY] {
			let error = DeleteGuard::new(10, bad)
				.err()
				.unwrap_or_else(|| panic!("ratio {bad} must be refused"))
				.to_string();
			assert!(
				error.contains("between 0.0 and 1.0"),
				"the refusal must name the range: {error}"
			);
		}
	}

	#[test]
	fn unlimited_guard_never_trips_on_volume_but_still_honors_an_incomplete_scan() {
		let actions: Vec<_> = (0..10_000).map(|i| del(&format!("d{i}"))).collect();
		assert!(
			screen(actions, established(1), DeleteGuard::unlimited())
				.reason
				.is_none()
		);

		let actions = vec![del("a")];
		let state = ScreenState {
			scan_complete: false,
			..established(1)
		};
		assert_eq!(
			screen(actions, state, DeleteGuard::unlimited()).reason,
			Some(GuardReason::ScanIncomplete),
			"unlimited still refuses deletions from an incomplete scan"
		);
	}
}
