//! Pausing a pair, and what that does to the pass already in flight.
//!
//! [`pause_pair`](super::SyncEngine::pause_pair) stops the NEXT pass; on its own that leaves a pass
//! already running to finish — minutes of uploading for a big pass, all of it under the
//! drive-write lock. A pause therefore also reaches into the running pass, in one of two flavours
//! ([`PauseMode`]):
//!
//! * [`Suspend`](PauseMode::Suspend) — the pass PARKS. Its action loop awaits the resume before
//!   starting the next action, so nothing new begins; a transfer already running finishes (the
//!   native upload/download paths poll no pause signal of their own, so there is no mid-transfer
//!   park to take). Resuming continues the same pass exactly where it stopped — a Rust future that
//!   nobody polls simply waits, so the pass keeps its plan and everything it has already done. It
//!   lets its drive lock go meanwhile, once no upload of it still runs, and takes it again for its
//!   next remote write; an upload parked across that checks its target before it registers. Only
//!   where a release would split actions that depend on one another does it keep the lock.
//! * [`Cancel`](PauseMode::Cancel) — the transfer in flight is DROPPED, every remaining action is
//!   skipped, and the pass returns a report whose [`interrupted`](super::SyncReport::interrupted)
//!   says how many actions it did not carry out. Nothing an interrupted action did is recorded
//!   half-way: a download writes to a `.filendl` temp file that its drop guard removes and puts
//!   back any local copy it had stashed out of its way, an upload
//!   becomes a file on the server only at its final `upload/done`, and the cancel covers a
//!   transfer's NETWORK op only — one that got as far as finishing still writes its baseline row
//!   and counts as applied, so the remote is never ahead of the baseline describing it. The one
//!   thing a drop cannot take back is an upload the server committed while its response was still
//!   in flight: that file exists, recorded nowhere, and its action counts as interrupted — the next
//!   pass uploads it again, over the same name, which versions it rather than duplicating it. The
//!   next pass re-plans whatever was left.
//!
//! A [`Suspend`](PauseMode::Suspend) ESCALATES into a [`Cancel`](PauseMode::Cancel) after
//! [`PauseOptions::cancel_after`], counted from the PAUSE CALL, which is what makes the default safe
//! to leave in a UI: a short pause resumes its transfers where they were, a pause nobody comes back
//! to gives them up rather than sitting on a plan that goes stale, its connections and, where the
//! pass keeps it, the drive-write lock for as long as the app is open. The deadline is stamped
//! once, on the pause itself, so "transfers will be dropped in five minutes" means five minutes from
//! the button press — not from whenever an action next happens to park on it, which for a big
//! transfer can be minutes later still.

use std::{cell::LazyCell, future::Future, time::Duration};

use filen_macros::js_type;
use tokio::{sync::watch, time::Instant};

use crate::network::TransferNet;

/// How long a [`Suspend`](PauseMode::Suspend) pause parks before it converts itself into a
/// [`Cancel`](PauseMode::Cancel) — the default [`PauseOptions::cancel_after`]. Long enough that a
/// pause a user reverses within a few minutes keeps its transfers, short enough that a forgotten
/// pause does not hold its open connections (or a drive-write lock the pass could not let go)
/// indefinitely.
pub const DEFAULT_CANCEL_AFTER: Duration = Duration::from_secs(300);

/// What pausing a pair does to the pass that is already running (see the [module
/// docs](self)). Neither flavour changes what pausing does to the NEXT pass: it does not run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[js_type(import, export, no_default, napi)]
pub enum PauseMode {
	/// Park the pass between actions and keep it alive; resuming continues it where it stopped.
	Suspend,
	/// Drop the transfer in flight, skip the rest of the plan, and return an
	/// [`interrupted`](super::SyncReport::interrupted) report.
	Cancel,
}

/// How to pause a pair — see [`SyncEngine::pause_pair_with`](super::SyncEngine::pause_pair_with).
/// [`Default`] is what plain [`pause_pair`](super::SyncEngine::pause_pair) uses:
/// [`Suspend`](PauseMode::Suspend), escalating after [`DEFAULT_CANCEL_AFTER`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PauseOptions {
	/// What happens to the pass in flight.
	pub mode: PauseMode,
	/// How long AFTER THE PAUSE CALL a [`Suspend`](PauseMode::Suspend) becomes a
	/// [`Cancel`](PauseMode::Cancel) — not how long an action must sit parked, so the countdown a UI
	/// shows is the one the pass keeps. `None` never escalates: the pass then parks until the pair
	/// is resumed or its actions are cancelled, holding the drive-write lock throughout if it parks
	/// where letting it go would split actions that depend on one another. Ignored by
	/// [`Cancel`](PauseMode::Cancel), which has nothing left to escalate.
	pub cancel_after: Option<Duration>,
}

impl Default for PauseOptions {
	fn default() -> Self {
		Self {
			mode: PauseMode::Suspend,
			cancel_after: Some(DEFAULT_CANCEL_AFTER),
		}
	}
}

/// The live control state of one pair: what a pass of it may do right now. `Run` is the only
/// non-paused value, so it doubles as the in-memory mirror of the persisted `paused` flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PassControl {
	/// Not paused: passes run.
	Run,
	/// Paused, parking the pass in flight (see [`PauseMode::Suspend`]).
	Suspended {
		/// When this suspension turns itself into a [`Cancelled`](Self::Cancelled) — stamped by
		/// [`pausing`](Self::pausing) from [`PauseOptions::cancel_after`], so every action of the
		/// pass shares ONE deadline set at the pause call. `None` never escalates.
		escalate_at: Option<Instant>,
	},
	/// Paused, unwinding the pass in flight (see [`PauseMode::Cancel`]).
	Cancelled,
	/// The pair is being REMOVED: like [`Cancelled`](Self::Cancelled) for the pass, and FINAL — a
	/// pause, a resume or a cancel of the paused actions landing while
	/// [`remove_pair`](super::SyncEngine::remove_pair) waits for that pass is refused rather than
	/// allowed to take the cancel back, or to report a conversion of it. Reviving the pass there would
	/// either park it on a state nothing left in the engine can change — its channel and its row go
	/// with the pair moments later — or let it apply the rest of its plan against a pair that is
	/// being taken away.
	Retired,
}

impl PassControl {
	/// The state a pause puts the pair in, with its escalation deadline stamped HERE — at the pause
	/// call — rather than measured from wherever the pass happens to park afterwards. Re-issuing a
	/// pause stamps a fresh deadline, so new options restart the window rather than inheriting the
	/// old one's remainder.
	///
	/// A window the clock cannot hold (`Duration::MAX`, and anything else past the end of it) reads
	/// as no deadline at all: it is a moment nothing reaches, which is what `None` already means.
	pub(super) fn pausing(options: PauseOptions) -> Self {
		match options.mode {
			PauseMode::Suspend => Self::Suspended {
				escalate_at: options
					.cancel_after
					.and_then(|after| Instant::now().checked_add(after)),
			},
			PauseMode::Cancel => Self::Cancelled,
		}
	}

	/// Whether this state means the pair is paused — every state but [`Run`](Self::Run).
	pub(super) fn is_paused(self) -> bool {
		!matches!(self, Self::Run)
	}
}

/// The pause checkpoint an apply pass consults: one per pass, shared (cloned) by its concurrent
/// transfers. It holds a SENDER as well as reading the state, because an escalation observed by one
/// parked action converts the pause for the whole pair — otherwise every other parked action would
/// wait out its own window and the pass would unwind one lonely action at a time.
#[derive(Clone, Default)]
pub(super) struct PassGate {
	/// `None` for a pass nothing can pause (unit tests, and any caller that has no pair state).
	control: Option<watch::Sender<PassControl>>,
	/// A receiver held for as long as the pass (and every transfer that cloned this gate) lives,
	/// and never read: it makes [`watch::Sender::closed`] on the pair's channel resolve exactly
	/// when the pass has ended, which is how
	/// [`remove_pair`](super::SyncEngine::remove_pair) waits for the pass it just cancelled.
	_alive: Option<watch::Receiver<PassControl>>,
}

impl PassGate {
	pub(super) fn new(control: watch::Sender<PassControl>) -> Self {
		let alive = control.subscribe();
		Self {
			control: Some(control),
			_alive: Some(alive),
		}
	}

	/// Wait until the next action may begin. `false` means the pass was CANCELLED: nothing further
	/// may start, and the caller reports what it did not do.
	///
	/// A suspended pass parks here — the future is simply not resolved — until the pair is resumed
	/// (`true`), its actions are cancelled (`false`), or the pause outlives its
	/// [`cancel_after`](PauseOptions::cancel_after) window and this converts it (`false`). The
	/// window runs from the PAUSE CALL, not from the moment this action reached the checkpoint: an
	/// action that ran on for most of it gives up on the pause's schedule, not on its own. A pause
	/// re-issued with new options carries a new deadline and so restarts it.
	pub(super) async fn wait_to_start(&self) -> bool {
		self.wait_to_start_with(|| ()).await
	}

	/// [`wait_to_start`](Self::wait_to_start), running `park` once the pass is found suspended and
	/// keeping what it gives for as long as the pass parks. A pass that does not park never runs it.
	pub(super) async fn wait_to_start_with<G>(&self, park: impl FnOnce() -> G) -> bool {
		let Some(control) = &self.control else {
			return true;
		};
		let parked = LazyCell::new(park);
		let mut state = control.subscribe();
		loop {
			let current = *state.borrow_and_update();
			match current {
				PassControl::Run => return true,
				PassControl::Cancelled | PassControl::Retired => return false,
				PassControl::Suspended { escalate_at } => {
					LazyCell::force(&parked);
					await_change(control, &mut state, escalate_at).await;
				}
			}
		}
	}

	/// Whether the pass's pair is being REMOVED, as opposed to merely cancelled — the two ways
	/// [`guard`](Self::guard) can come back empty, which the pass answers differently: a cancel
	/// leaves a paused pair to report on, a removal leaves no pair at all.
	pub(super) fn retired(&self) -> bool {
		self.control
			.as_ref()
			.is_some_and(|control| *control.borrow() == PassControl::Retired)
	}

	/// Whether the pass may go on right now: its pair is neither paused nor cancelled nor being
	/// removed. A cheap synchronous look, for work between steps that cannot await
	/// [`wait_to_start`](Self::wait_to_start) — housekeeping on a blocking thread, which stops at
	/// a pause rather than park there.
	pub(super) fn running(&self) -> bool {
		self.control
			.as_ref()
			.is_none_or(|control| *control.borrow() == PassControl::Run)
	}

	/// Whether the pass has been neither cancelled nor had its pair removed: unlike
	/// [`running`](Self::running), `true` through a suspension. For work before the pass reads that
	/// a suspension lets run on, as [`guard`](Self::guard) lets the read run on: stopping it there
	/// would leave it behind a read that goes on to write rows anyway.
	pub(super) fn not_cancelled(&self) -> bool {
		self.control.as_ref().is_none_or(|control| {
			!matches!(
				*control.borrow(),
				PassControl::Cancelled | PassControl::Retired
			)
		})
	}

	/// Resolves once the pair is paused in either flavour, cancelled or being removed — any state but
	/// [`Run`](PassControl::Run) — and never for a pass nothing can pause. For work that has nothing
	/// in flight for a suspension to keep, which [`guard`](Self::guard) would let run on: the wait
	/// for the cache to finish listing the pair's remote folder, and a hold of the drive lock no
	/// remote write uses.
	pub(super) async fn halted(&self) {
		let Some(control) = &self.control else {
			return std::future::pending().await;
		};
		let mut state = control.subscribe();
		if state.wait_for(|control| control.is_paused()).await.is_err() {
			// Nobody can change this pass's state any more — impossible while the gate holds a
			// sender. Never resolve, as `await_change` does not.
			std::future::pending::<()>().await;
		}
	}

	/// Race `work` against a cancel of the pass. `None` means it was DROPPED where it stood, which
	/// is safe only for work that has left nothing behind when it is dropped part-way — so this
	/// wraps an action's NETWORK op alone, never the baseline/journal row that records it: a
	/// transfer that finished must get to write its row even if the pass is cancelled while it
	/// waits for the store, or the remote ends up ahead of the baseline that describes it.
	///
	/// Unlike [`wait_to_start`](Self::wait_to_start), this does not park a suspended pass — the
	/// work is already running and the suspension's job is to start nothing NEW — but it does run
	/// that suspension's escalation timer, so a pause that lands while every action is in flight
	/// still gives them up after its window instead of waiting for one to finish first.
	pub(super) async fn guard<F>(&self, work: F) -> Option<F::Output>
	where
		F: Future,
	{
		let Some(control) = &self.control else {
			return Some(work.await);
		};
		let cancelled = cancelled(control);
		tokio::select! {
			output = work => Some(output),
			() = cancelled => None,
		}
	}
}

impl PassGate {
	/// [`guard`](Self::guard) for a transfer of `net`, which a pause (either kind) also drops while
	/// every request of it in flight waits for a retry or for the network: such a transfer moves
	/// nothing, and the next pass continues it. A transfer with a request still moving finishes, as
	/// under [`guard`](Self::guard).
	pub(super) async fn guard_transfer<F>(&self, net: &TransferNet, work: F) -> Option<F::Output>
	where
		F: Future,
	{
		let Some(control) = &self.control else {
			return Some(work.await);
		};
		let paused_while_waiting = async {
			let mut state = control.subscribe();
			let mut waiting = net.waiting();
			loop {
				let paused = state.borrow_and_update().is_paused();
				waiting.borrow_and_update();
				// none of its requests moves: each waits for a retry or for the network
				if paused && net.all_waiting() {
					return;
				}
				// Both senders outlive the transfer: the gate holds one, the transfer the other.
				tokio::select! {
					changed = state.changed() => if changed.is_err() {
						std::future::pending::<()>().await;
					},
					changed = waiting.changed() => if changed.is_err() {
						std::future::pending::<()>().await;
					},
				}
			}
		};
		tokio::select! {
			output = work => Some(output),
			() = cancelled(control) => None,
			() = paused_while_waiting => None,
		}
	}
}

/// Wait for the pair's control state to change, converting a suspension that outlives its
/// [`escalate_at`](PassControl::Suspended::escalate_at) deadline into a cancel — for the WHOLE pair,
/// so every action waiting on it unwinds at the same moment.
///
/// The deadline is absolute (it was stamped at the pause call), so an action that reaches this after
/// the window has already elapsed converts the pause immediately instead of waiting out a fresh one.
async fn await_change(
	control: &watch::Sender<PassControl>,
	state: &mut watch::Receiver<PassControl>,
	escalate_at: Option<Instant>,
) {
	let changed = async {
		if state.changed().await.is_err() {
			// Nobody can change this pass's state any more — impossible while the gate holds a
			// sender. Never resolve, rather than spin on a channel that has nothing left to say.
			std::future::pending::<()>().await;
		}
	};
	match escalate_at {
		Some(deadline) => {
			if tokio::time::timeout_at(deadline, changed).await.is_err() {
				cancel_suspension(control);
			}
		}
		None => changed.await,
	}
}

/// Turn a suspension into a cancel, leaving every other state alone: a pair that is running has no
/// parked pass to unwind, and one already cancelling is where this would put it anyway.
pub(super) fn cancel_suspension(control: &watch::Sender<PassControl>) {
	control.send_if_modified(|control| {
		let suspended = matches!(control, PassControl::Suspended { .. });
		if suspended {
			*control = PassControl::Cancelled;
		}
		suspended
	});
}

/// Resolves once the pass is cancelled, and never otherwise — running the escalation timer of any
/// suspension it sees on the way, so a pause lands on the work in flight on its own schedule.
async fn cancelled(control: &watch::Sender<PassControl>) {
	let mut state = control.subscribe();
	loop {
		let current = *state.borrow_and_update();
		match current {
			PassControl::Cancelled | PassControl::Retired => return,
			PassControl::Run => await_change(control, &mut state, None).await,
			PassControl::Suspended { escalate_at } => {
				await_change(control, &mut state, escalate_at).await;
			}
		}
	}
}

#[cfg(test)]
mod tests;
