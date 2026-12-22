//! The timeouts and the reconnect rule of a transfer's requests (see `crate::network`).
//!
//! A chunk transfer waits for its response to start for [`response_deadline`]: a base, and time
//! for its body to go out with every transfer place sharing a slow link, or the upload limit when
//! that is slower. A body that stops arriving times out after the read timeout as any other. A
//! transfer's timeout is sent again on another host (`RetryError::RetryIfTransfer`). Natively a
//! transfer goes out on a client without reqwest's read timeout, which counts from the request's
//! start and so would cut a slow upload short; the timers here take its place, as
//! `fetch_timeout`'s do over fetch.
//!
//! A chunk upload that gets no response while one of its client's uploads sent after it was
//! answered is on a dead path, not a slow link: from the check that finds that answer, it waits
//! [`PACE_SLACK`] times what its client's uploads take for a body of its size ([`UploadPace`]),
//! no less than the base, and no more than that deadline in all. Only an upload sent after it
//! counts, and for a whole chunk only a whole chunk: it met at least the contention this one did,
//! where one sent before a burst of others did not, and a smaller body is through sooner once the
//! link frees up. A smaller last
//! chunk may still be paced by a later one between its size and a whole chunk's, which the pace,
//! per KiB, accounts for but for the round trip. Over fetch the browser multiplexes a host's
//! uploads on one HTTP/2 connection, with streams the client may not see: an upload is paced only
//! by a later answer on its own host, at that host's pace per stream on it, and one to a host that
//! answered nothing since it was sent waits its whole deadline. Natively every upload has a
//! connection of its own, and every answer serves every upload. An answer counts only once its
//! envelope says the request succeeded
//! ([`PendingAnswer`]), and a body under [`PACE_SAMPLE_MIN`] never does: uploads of small files
//! alone are never paced.
//!
//! The last uploads sent have none sent after them: once one is the only upload of its client in
//! flight and its link (its host's, over fetch) answered another since it started, it waits from
//! then on as long as a body of its size takes alone. The client cannot see uploads it does not
//! send: other tabs on the same HTTP/2 connection, other apps, other clients of the SDK. On a slow
//! link shared with them, a healthy last chunk may so be cut and sent again once; the attempt sent
//! again is not alone-paced until its link answers anew after it started, and so waits its whole
//! deadline meanwhile. A request of a paused transfer still counts as in flight, so a pause
//! elsewhere keeps an upload from counting as alone: it then waits its whole deadline, as without
//! the rule.
//!
//! A paced wait is looked at first at the base, then as its wait doubles until its pace applies,
//! then at its pace: a few timers in all, none per answer. The alone rule and the floor of the
//! pace go by what an answer took as it was, not by its share per stream, which falls as a host's
//! uploads finish. A wait that starts over after its request was stopped notes no pace, and only
//! what happens after that paces it. Natively a change of the upload limit forgets the pace
//! ([`UploadPace::forget`]). The pace is a few atomics on the client
//! (`SharedClientState::upload_pace`).
//!
//! A timer that fires long after its deadline was not polled when it was due: its transfer was
//! paused by the host (or, on the web, whose clock runs on, the device slept; a native clock does
//! not). It is armed again, up to [`MAX_REARMS`] times, rather than failing the request, and the
//! time it missed is charged to no budget (`TransferNet::note_stopped`). A host's pause that ends
//! before the next check is due leaves its timer on time: the check finds the resume
//! (`network::resumed_after`) and starts the wait over from it. Over fetch a background tab's
//! timers fire up to a minute late (`THROTTLED_FIRE`); a fire that late is a check, not a stop,
//! so a dead upload there is cut up to a minute after it is due, and only a longer gap starts a
//! wait over. Once a wait was started over [`MAX_REARMS`] times, a late fire no longer starts
//! it over: a gap no host's pause explains, the device asleep, then counts as waiting. A host's
//! resume still starts it over, once per real resume. An answer sets no pace when its time
//! includes a stop the wait saw: a host's pause since it started, or a check overdue when the
//! answer was taken (late natively, past throttling over fetch). A stop inside a gap before a
//! check that was not yet due goes unseen: its answer raises the pace, which then decays an
//! eighth of the way per answer, so pacing cuts nothing for a while, as without it. A sample is
//! not capped to stop that: a link that really slowed must raise the pace at once, or its healthy
//! uploads are cut.
//!
//! A transfer's request still waiting for its response when the network returns from an outage
//! is ended for another attempt (`network::returned`): it may sit on a connection that died with
//! the network. One whose response has started is left to its body's timer.

use std::{
	pin::Pin,
	sync::{
		Arc, Mutex, PoisonError,
		atomic::{AtomicU64, Ordering},
	},
	task::{Context, Poll},
	time::Duration,
};

use tower::{Layer, Service};

use super::{fetch_timeout::FetchTimeout, retry::Replayable};
use crate::{
	clock::Instant,
	consts::{CHUNK_SIZE_U64, TRANSFER_HOSTS, transfer_hosts},
	network::{self, RequestGuard, TransferNet},
};

/// The least a transfer's request waits for its response to start.
const RESPONSE_DEADLINE_BASE: Duration = Duration::from_secs(120);

/// The slowest a transfer's request body is assumed to go out, bytes per second, shared by every
/// transfer place: 200 kbit/s.
const TRANSFER_BODY_RATE_FLOOR: u64 = 25_600;

/// How many times what its client's uploads take for a body of its size a chunk upload waits for
/// its response, once one sent after it was answered.
const PACE_SLACK: u32 = 4;

/// How far a faster answer brings [`UploadPace`] down: an eighth of the way.
const PACE_DECAY: u64 = 8;

/// The least body an answer paces the others by, bytes: a smaller one's time is mostly the round
/// trip.
const PACE_SAMPLE_MIN: u64 = 256 * 1024;

/// How much later than its deadline a timer may fire and still be on time: later, its request was
/// not polled when it was due.
pub(crate) const LATE_FIRE: Duration = Duration::from_secs(10);

/// How much later than its deadline a timer over fetch may fire and still not have been stopped:
/// a background tab's timers are throttled to fire up to a minute late.
#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
const THROTTLED_FIRE: Duration = Duration::from_secs(60);

/// How many times a timer that fired late is armed again before it times out after all: a request
/// stopped that often is better sent again.
pub(crate) const MAX_REARMS: u32 = 16;

/// The rate a transfer's request body is assumed to go out at, bytes per second, shared by every
/// transfer place: the floor, or the upload limit (`upload_limit`, bytes per second) below it.
pub(crate) fn body_rate(upload_limit: Option<u64>) -> u64 {
	upload_limit.map_or(TRANSFER_BODY_RATE_FLOOR, |limit| {
		limit.clamp(1, TRANSFER_BODY_RATE_FLOOR)
	})
}

/// How long a transfer's request with a body of `body_len` bytes waits for its response to start,
/// with `transfers` transfer places sharing a link that sends `rate` bytes per second.
pub(crate) fn response_deadline(body_len: u64, transfers: usize, rate: u64) -> Duration {
	let transfers = u64::try_from(transfers).unwrap_or(u64::MAX).max(1);
	RESPONSE_DEADLINE_BASE.saturating_add(Duration::from_secs(
		body_len.saturating_mul(transfers).div_ceil(rate.max(1)),
	))
}

/// Whether a timer due at `deadline` that fired `now` fired so late that its request was stopped
/// meanwhile (see [`LATE_FIRE`]).
pub(crate) fn fired_late(deadline: Instant, now: Instant) -> bool {
	now.saturating_duration_since(deadline) > LATE_FIRE
}

/// [`fired_late`] for a timer over fetch, which a background tab's throttling alone may hold back
/// by up to [`THROTTLED_FIRE`]: a fire later than both says the device slept.
#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
pub(crate) fn fired_late_unthrottled(deadline: Instant, now: Instant) -> bool {
	now.saturating_duration_since(deadline) > THROTTLED_FIRE.saturating_add(LATE_FIRE)
}

/// The transfer host `url` goes to, as its place in `consts::transfer_hosts`.
fn host_of(url: &reqwest::Url) -> Option<usize> {
	let host = url.host_str()?;
	transfer_hosts(host)?
		.iter()
		.position(|candidate| *candidate == host)
}

/// Whether a body of `body_len` bytes is a whole chunk's: what a later answer must be to pace one.
fn whole_chunk(body_len: u64) -> bool {
	body_len >= CHUNK_SIZE_U64
}

/// What the answers of one connection's uploads, or of all of them, said of the link.
#[derive(Debug, Default)]
struct Heard {
	/// Nanoseconds per KiB of body from an attempt's start to its response, 0 for none yet: per
	/// stream on its host's connection when multiplexed. Raised at once to a slower answer, brought
	/// down an eighth of the way to a faster one ([`PACE_DECAY`]), so that a run of quick answers
	/// does not cut a slow one short.
	per_kib: AtomicU64,
	/// The same, not divided by the streams on its host when it started, when multiplexed: what
	/// an answer took as it was. The streams on a host fall while its uploads finish, so the pace
	/// per stream at their start can be far below what one alone takes; what an answer took with
	/// others beside it is never below what it takes alone.
	whole_per_kib: AtomicU64,
	/// One past the latest place of an attempt whose answer was noted: an attempt is paced once
	/// one that started at or after it was.
	answered_from: AtomicU64,
	/// The same, of whole chunks only, which alone pace a whole chunk: a later smaller body is
	/// through sooner after the link frees up.
	whole_answered_from: AtomicU64,
	/// How many answers were noted.
	answers: AtomicU64,
}

/// What a client's chunk uploads took to be answered of late, shared by every client cloned from
/// it: the link's pace, which a request that gets no response while others are answered is far
/// behind.
#[derive(Debug, Default)]
pub(crate) struct UploadPace {
	/// Whether the uploads to one host share one connection, as over fetch, where the browser
	/// multiplexes them on HTTP/2 with streams the client does not see (other tabs, say): a host's
	/// uploads are then paced by its own answers alone, per stream on it. Natively each upload
	/// has a connection of its own (HTTP/1.1), every one sharing the link alike whatever its host,
	/// and the upload limit hands its bandwidth out in arrival order: one pace serves them all.
	multiplexed: bool,
	/// How many attempts started: the next one's place among them.
	started: AtomicU64,
	/// How many attempts wait for their response now.
	in_flight: AtomicU64,
	/// How many of them wait on each transfer host.
	on_host: [AtomicU64; TRANSFER_HOSTS],
	/// What was heard of the link: from every upload natively, from each host's own when
	/// multiplexed ([`heard_on_host`](Self::heard_on_host)).
	heard: Heard,
	/// [`heard`](Self::heard) per transfer host, when multiplexed: only an answer on its own
	/// connection says anything of an upload's.
	heard_on_host: [Heard; TRANSFER_HOSTS],
	/// The first place paced since the upload limit last changed: what an attempt took before
	/// says nothing of the link since.
	paced_from: AtomicU64,
}

impl UploadPace {
	pub(crate) fn new(multiplexed: bool) -> Self {
		Self {
			multiplexed,
			..Self::default()
		}
	}

	/// The upload limit changed: no attempt started before paces or is paced. Natively only: over
	/// fetch a chunk waits for the limit before it is sent, so the limit is no part of its pace.
	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	pub(crate) fn forget(&self) {
		self.paced_from
			.store(self.started.load(Ordering::SeqCst), Ordering::SeqCst);
		for heard in self.heard_on_host.iter().chain([&self.heard]) {
			heard.per_kib.store(0, Ordering::SeqCst);
			heard.whole_per_kib.store(0, Ordering::SeqCst);
		}
	}

	/// An attempt to `host` starts: its place, and how many attempts wait on its host with it.
	fn begin(&self, host: Option<usize>) -> (u64, u64) {
		self.in_flight.fetch_add(1, Ordering::AcqRel);
		let streams = host
			.and_then(|host| self.on_host.get(host))
			.map_or(1, |count| count.fetch_add(1, Ordering::AcqRel) + 1);
		(self.next_place(), streams)
	}

	/// An attempt to `host` that [`begin`](Self::begin) counted waits no longer.
	fn end(&self, host: Option<usize>) {
		self.in_flight.fetch_sub(1, Ordering::AcqRel);
		if let Some(count) = host.and_then(|host| self.on_host.get(host)) {
			count.fetch_sub(1, Ordering::AcqRel);
		}
	}

	fn next_place(&self) -> u64 {
		self.started.fetch_add(1, Ordering::SeqCst)
	}

	fn in_flight(&self) -> u64 {
		self.in_flight.load(Ordering::Acquire)
	}

	/// How many attempts wait on `host` now.
	fn streams_on(&self, host: Option<usize>) -> u64 {
		host.and_then(|host| self.on_host.get(host))
			.map_or(1, |count| count.load(Ordering::Acquire))
	}

	/// What `streams` attempts on one host weigh against each other: their number when they
	/// share a connection, else none.
	fn share(&self, streams: u64) -> u64 {
		if self.multiplexed { streams.max(1) } else { 1 }
	}

	/// What was heard of the link an upload to `host` goes over.
	fn heard(&self, host: Option<usize>) -> &Heard {
		match host.and_then(|host| self.heard_on_host.get(host)) {
			Some(heard) if self.multiplexed => heard,
			_ => &self.heard,
		}
	}

	/// How many answers were heard of the link an upload to `host` goes over.
	fn answers(&self, host: Option<usize>) -> u64 {
		self.heard(host).answers.load(Ordering::Acquire)
	}

	/// Whether the attempt at `place` may be paced: it started since the upload limit last
	/// changed.
	fn paceable(&self, place: u64) -> bool {
		place >= self.paced_from.load(Ordering::SeqCst)
	}

	/// Whether an attempt over the same link that started at or after the one at `place` to
	/// `host`, with a body of `body_len` bytes, was answered: a whole chunk's, for a whole chunk.
	fn answered_after(&self, place: u64, body_len: u64, host: Option<usize>) -> bool {
		let heard = self.heard(host);
		let from = if whole_chunk(body_len) {
			&heard.whole_answered_from
		} else {
			&heard.answered_from
		};
		self.paceable(place) && from.load(Ordering::Acquire) > place
	}

	/// The attempt at `place` to `host`, with a body of `body_len` bytes and `streams` attempts on
	/// its host when it started, was answered `took` after it was sent, and its envelope says it
	/// succeeded. A body under [`PACE_SAMPLE_MIN`] is not noted at all: its time is mostly the
	/// round trip, which says nothing of a chunk's.
	fn note(&self, place: u64, body_len: u64, took: Duration, streams: u64, host: Option<usize>) {
		if body_len < PACE_SAMPLE_MIN || !self.paceable(place) {
			return;
		}
		let heard = self.heard(host);
		let shared = self.share(streams);
		if !self.sample(&heard.per_kib, place, body_len, took, shared)
			|| (self.multiplexed && !self.sample(&heard.whole_per_kib, place, body_len, took, 1))
		{
			return;
		}
		// Release: the pace above is seen by whoever sees these
		heard.answers.fetch_add(1, Ordering::Release);
		let from = place.saturating_add(1);
		heard.answered_from.fetch_max(from, Ordering::Release);
		if whole_chunk(body_len) {
			heard.whole_answered_from.fetch_max(from, Ordering::Release);
		}
	}

	/// Folds an answer's time, `took` for a body of `body_len` bytes weighing `weight`, into
	/// `per_kib`. Whether it stands: not when the upload limit changed meanwhile.
	fn sample(
		&self,
		per_kib: &AtomicU64,
		place: u64,
		body_len: u64,
		took: Duration,
		weight: u64,
	) -> bool {
		// rounded up, as what it expects: no wait is cut short by a rounding
		let sample = u64::try_from(
			(took.as_nanos() * 1024).div_ceil(u128::from(body_len) * u128::from(weight)),
		)
		.unwrap_or(u64::MAX)
		.max(1);
		let next = |pace: u64| {
			if sample >= pace {
				sample
			} else {
				pace - (pace - sample) / PACE_DECAY
			}
		};
		// `fetch_update` only fails when the closure answers `None`, which this one never does.
		let before = per_kib
			.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |pace| Some(next(pace)))
			.unwrap_or_default();
		if self.paceable(place) {
			return true;
		}
		// The limit changed since it was checked: what it wrote is of before that. What was there
		// is put back, 0 if the change cleared it, or an answer's since the change.
		let _ = per_kib.compare_exchange(next(before), before, Ordering::SeqCst, Ordering::SeqCst);
		false
	}

	/// What a body of `body_len` bytes takes at `per_kib` times `weight`, if any answer set it.
	fn at(per_kib: &AtomicU64, body_len: u64, weight: u64) -> Option<Duration> {
		let per_kib = per_kib.load(Ordering::SeqCst);
		if per_kib == 0 {
			return None;
		}
		let nanos =
			(u128::from(per_kib) * u128::from(body_len) * u128::from(weight)).div_ceil(1024);
		Some(Duration::from_nanos(
			u64::try_from(nanos).unwrap_or(u64::MAX),
		))
	}

	/// What an upload to `host` with a body of `body_len` bytes, sharing its host with `streams`,
	/// takes at the pace, if any answer set it: its share of the pace per stream, and no less
	/// than an answer took as it was.
	fn at_pace(&self, body_len: u64, streams: u64, host: Option<usize>) -> Option<Duration> {
		let heard = self.heard(host);
		let shared = Self::at(&heard.per_kib, body_len, self.share(streams))?;
		Some(shared.max(self.at_whole(body_len, host).unwrap_or_default()))
	}

	/// What an upload to `host` with a body of `body_len` bytes takes alone at the pace: what an
	/// answer took as it was, which is never less (see [`Heard::whole_per_kib`]).
	fn at_whole(&self, body_len: u64, host: Option<usize>) -> Option<Duration> {
		let heard = self.heard(host);
		let per_kib = if self.multiplexed {
			&heard.whole_per_kib
		} else {
			&heard.per_kib
		};
		Self::at(per_kib, body_len, 1)
	}

	/// The pace an upload to `host` goes by, nanoseconds per KiB, for a test.
	#[cfg(test)]
	pub(crate) fn per_kib_for_test(&self, host: Option<usize>) -> u64 {
		self.heard(host).per_kib.load(Ordering::SeqCst)
	}
}

/// How long a wait at `expected` lasts: [`PACE_SLACK`] times it, the base at least.
fn slack(expected: Duration) -> Duration {
	expected
		.saturating_mul(PACE_SLACK)
		.max(RESPONSE_DEADLINE_BASE)
}

/// How long a request waits for its response to start: `upper` at most, and for a chunk upload
/// less once the link is seen to answer others (see [`UploadPace`]).
#[derive(Clone, Debug)]
pub(crate) struct ResponseDeadline {
	/// The longest it waits.
	upper: Duration,
	/// Its body's length, bytes.
	body_len: u64,
	/// A chunk upload's client's pace. `Arc`: every attempt notes its answer in it.
	pace: Option<Arc<UploadPace>>,
}

impl ResponseDeadline {
	/// `upper`, whatever the link does.
	#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
	pub(crate) fn fixed(upper: Duration) -> Self {
		Self {
			upper,
			body_len: 0,
			pace: None,
		}
	}

	/// A chunk transfer's: [`response_deadline`] at most, shortened by `pace` for an upload. A
	/// download's is the base already.
	pub(crate) fn transfer(
		body_len: u64,
		transfers: usize,
		rate: u64,
		pace: &Arc<UploadPace>,
	) -> Self {
		Self {
			upper: response_deadline(body_len, transfers, rate),
			body_len,
			pace: (body_len > 0).then(|| Arc::clone(pace)),
		}
	}

	/// An attempt sent to `url` starts waiting now. Only an upload's host is looked up.
	pub(crate) fn start(&self, url: &reqwest::Url) -> ResponseWait {
		self.start_on(self.pace.as_ref().and_then(|_| host_of(url)))
	}

	/// An attempt to `host`, the place of its transfer host, starts waiting now.
	pub(crate) fn start_on(&self, host: Option<usize>) -> ResponseWait {
		let (place, streams, answers) = self.pace.as_deref().map_or((0, 1, 0), |pace| {
			let (place, streams) = pace.begin(host);
			(place, streams, pace.answers(host))
		});
		ResponseWait {
			deadline: self.clone(),
			start: Instant::now(),
			place,
			host,
			streams,
			answers_at_start: answers,
			alone_since: None,
			paced_since: None,
			restarted: false,
		}
	}
}

/// An attempt's wait for its response (see [`ResponseDeadline`]). Counted with its client's pace
/// until dropped.
#[derive(Debug)]
pub(crate) struct ResponseWait {
	deadline: ResponseDeadline,
	/// When it started, or started over after its request was stopped.
	start: Instant,
	/// Its place among its client's attempts, taken again when it starts over.
	place: u64,
	/// The transfer host it went to.
	host: Option<usize>,
	/// How many attempts waited on its host when it started, itself included.
	streams: u64,
	/// How many answers its client's pace had noted when it started.
	answers_at_start: u64,
	/// Since when, as a check found, it is its client's only upload in flight with the link
	/// having answered since it started: the tail of a transfer, which no later upload paces.
	alone_since: Option<Instant>,
	/// Since when, as a check found, an upload sent after it was answered over its link: what it
	/// waits from at the pace, as the alone rule waits from [`alone_since`](Self::alone_since).
	/// From its own start, an answer just before a check would cut it at that check, though its
	/// response may be a second away.
	paced_since: Option<Instant>,
	/// Whether it started over: its time then says nothing of the link's pace, a response it gets
	/// perhaps one that came while it was stopped.
	restarted: bool,
}

impl Drop for ResponseWait {
	fn drop(&mut self) {
		if let Some(pace) = &self.deadline.pace {
			pace.end(self.host);
		}
	}
}

impl ResponseWait {
	/// When it started, or last started over.
	#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
	pub(crate) fn started(&self) -> Instant {
		self.start
	}

	/// When it is first looked at: a paced one at the base, which it is never cut before, any
	/// other at its deadline.
	pub(crate) fn first_check(&self) -> Instant {
		let first = match self.deadline.pace {
			Some(_) => RESPONSE_DEADLINE_BASE.min(self.deadline.upper),
			None => self.deadline.upper,
		};
		self.start + first
	}

	/// Its response came after its request was stopped, its check overdue by more than a late
	/// fire ([`fired_late`] natively, `fired_late_unthrottled` over fetch): its time says nothing
	/// of the link's pace.
	pub(crate) fn stopped(&mut self) {
		self.restarted = true;
	}

	/// Starts it over `now`, its request stopped until then: only what happens after now paces
	/// it.
	pub(crate) fn restart(&mut self, now: Instant) {
		self.start = now;
		self.restarted = true;
		self.alone_since = None;
		self.paced_since = None;
		if let Some(pace) = &self.deadline.pace {
			self.place = pace.next_place();
			self.answers_at_start = pace.answers(self.host);
		}
	}

	/// How long it waits at its host's pace, if that applies and an answer set it: an upload
	/// sent after it was answered, at its share of its host; or it is alone, from then on, at the
	/// whole link. Neither before the upload limit last changed.
	fn paced(&self) -> Option<Duration> {
		let pace = self.deadline.pace.as_deref()?;
		if !pace.paceable(self.place) {
			return None;
		}
		let body_len = self.deadline.body_len;
		// From when a check found it so, as long again as the pace gives a body of its size, the
		// base at least: the least any transfer's request waits for its response, which covers the
		// server's own time to answer one whose body is all but out.
		let behind_later = self.paced_since.and_then(|since| {
			let streams = self.streams.max(pace.streams_on(self.host));
			let behind = pace.at_pace(body_len, streams, self.host)?;
			Some(
				since
					.saturating_duration_since(self.start)
					.saturating_add(slack(behind)),
			)
		});
		let alone = self.alone_since.and_then(|since| {
			let alone = pace.at_whole(body_len, self.host)?;
			Some(
				since
					.saturating_duration_since(self.start)
					.saturating_add(slack(alone)),
			)
		});
		let due = match (behind_later, alone) {
			(Some(behind_later), Some(alone)) => behind_later.min(alone),
			(due, None) | (None, due) => due?,
		};
		Some(due.min(self.deadline.upper))
	}

	/// When it is looked at next, looked at `now`, or its time out (as long as it waited) once it
	/// has waited as long as it is due to. A paced one that no answer paces yet is looked at again
	/// once it has waited twice as long: a few timers in all, none per answer.
	pub(crate) fn next_check(&mut self, now: Instant) -> Result<Instant, FetchTimeout> {
		if let Some(resumed) = network::resumed_after(self.start) {
			// Its host paused it since it started, and the pause ended before this check was due,
			// so the timer did not fire late: it waits again from the resume.
			self.restart(resumed);
			return Ok(self.first_check().max(now));
		}
		if let Some(pace) = self.deadline.pace.as_deref() {
			if pace.in_flight() > 1 {
				self.alone_since = None;
			} else if self.alone_since.is_none() && pace.answers(self.host) > self.answers_at_start
			{
				self.alone_since = Some(now);
			}
			if self.paced_since.is_none()
				&& pace.answered_after(self.place, self.deadline.body_len, self.host)
			{
				self.paced_since = Some(now);
			}
		}
		let waited = now.saturating_duration_since(self.start);
		let paced = self.paced();
		let due = paced.unwrap_or(self.deadline.upper);
		if waited >= due {
			return Err(FetchTimeout::NoResponse(waited));
		}
		let next = match (paced, &self.deadline.pace) {
			(None, Some(_)) => waited.saturating_mul(2).min(due),
			_ => due,
		};
		Ok(self.start + next)
	}

	/// Its response came with a success status: its answer waits in `pending` for the request's
	/// envelope, which notes it only if it says the request succeeded (see [`PendingAnswer`]). One
	/// that started over has none, and leaves none of an earlier attempt's there.
	pub(crate) fn answered(&self, pending: &PendingAnswer) {
		let answer = self
			.deadline
			.pace
			.as_ref()
			// a host's pause since it started is in its time
			.filter(|_| !self.restarted && network::resumed_after(self.start).is_none())
			.map(|pace| Answer {
				pace: Arc::clone(pace),
				place: self.place,
				body_len: self.deadline.body_len,
				took: self.start.elapsed(),
				streams: self.streams,
				host: self.host,
			});
		// replaces an earlier attempt's, whose envelope asked for this one
		*pending.0.lock().unwrap_or_else(PoisonError::into_inner) = answer;
	}
}

/// An upload's answer, before its envelope is read.
#[derive(Debug)]
struct Answer {
	pace: Arc<UploadPace>,
	place: u64,
	body_len: u64,
	took: Duration,
	streams: u64,
	host: Option<usize>,
}

/// The answer of a chunk upload's last attempt, until the request's envelope is read: Filen
/// answers an error with a success status too, perhaps before reading the body, and such an
/// answer says nothing of the link. Lives with the request, an attempt sent again replacing it.
#[derive(Debug, Default)]
pub(crate) struct PendingAnswer(Mutex<Option<Answer>>);

impl PendingAnswer {
	/// The request's envelope says it succeeded: its answer is noted in its client's pace.
	pub(crate) fn succeeded(&self) {
		let answer = self.0.lock().unwrap_or_else(PoisonError::into_inner).take();
		if let Some(answer) = answer {
			answer.pace.note(
				answer.place,
				answer.body_len,
				answer.took,
				answer.streams,
				answer.host,
			);
		}
	}
}

/// How an attempt waits for its response.
#[derive(Clone, Debug)]
pub(crate) enum Timing {
	/// As any request: the client's read timeout natively, `fetch_timeout`'s over fetch.
	Standard,
	/// A chunk of `net`: its response is due within `response`, an upload's answer waits in
	/// `answer` for its envelope, and natively its body may go quiet for `body_idle` at most (over
	/// fetch, as any other's).
	Transfer {
		response: ResponseDeadline,
		net: TransferNet,
		/// `Arc`: the request's attempts each go through a stack that holds no borrow.
		answer: Option<Arc<PendingAnswer>>,
		#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
		body_idle: Option<Duration>,
	},
}

/// A request of a transfer still waiting for its response when the network returned from an
/// outage (see `network::returned`).
#[derive(Debug, thiserror::Error)]
#[error("the network came back while the request waited for its response")]
pub(crate) struct NetworkReturned;

/// `fut`, a transfer's request waiting for its response, unless the network returns from an
/// outage first.
pub(crate) async fn unless_returned<T>(fut: impl Future<Output = T>) -> Result<T, NetworkReturned> {
	let returned = network::returned();
	tokio::select! {
		biased;
		output = fut => Ok(output),
		() = returned => {
			tracing::info!("the network came back; sending the transfer's request again");
			Err(NetworkReturned)
		}
	}
}

/// Counts each request of a transfer as in flight with its transfer for as long as it lives, its
/// waits included (see `TransferNet::request`). Sits above the retry layer.
#[derive(Clone, Copy, Default)]
pub(crate) struct CountRequestsLayer;

impl<S> Layer<S> for CountRequestsLayer {
	type Service = CountRequests<S>;

	fn layer(&self, inner: S) -> Self::Service {
		CountRequests { inner }
	}
}

/// See [`CountRequestsLayer`].
#[derive(Clone)]
pub(crate) struct CountRequests<S> {
	inner: S,
}

impl<S, Req> Service<Req> for CountRequests<S>
where
	S: Service<Req>,
	Req: Replayable,
{
	type Response = S::Response;
	type Error = S::Error;
	type Future = Counted<S::Future>;

	fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
		self.inner.poll_ready(cx)
	}

	fn call(&mut self, req: Req) -> Self::Future {
		let guard = req.transfer().map(TransferNet::request);
		Counted {
			inner: self.inner.call(req),
			_guard: guard,
		}
	}
}

#[pin_project::pin_project]
pub(crate) struct Counted<F> {
	#[pin]
	inner: F,
	_guard: Option<RequestGuard>,
}

impl<F: Future> Future for Counted<F> {
	type Output = F::Output;

	fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
		self.project().inner.poll(cx)
	}
}

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
pub(crate) use native::*;

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
mod native {
	use std::{
		pin::{Pin, pin},
		task::{Context, Poll},
		time::Duration,
	};

	use bytes::Bytes;
	use http_body::{Body, Frame, SizeHint};
	use reqwest::ResponseBuilderExt;

	use super::{MAX_REARMS, ResponseWait, fired_late};
	use crate::{
		auth::http::fetch_timeout::FetchTimeout,
		clock::{Instant, Sleep, sleep_until},
		network::TransferNet,
	};

	/// Awaits `response`, a request of `net`, until `wait` is over, started over after a late fire
	/// (see [`fired_late`]).
	pub(crate) async fn await_response<T>(
		wait: &mut ResponseWait,
		net: &TransferNet,
		response: impl Future<Output = T>,
	) -> Result<T, FetchTimeout> {
		let mut until = wait.first_check();
		let mut timer = pin!(sleep_until(until));
		let mut response = pin!(response);
		let mut rearms = 0;
		loop {
			tokio::select! {
				biased;
				response = response.as_mut() => {
					// Taken first though its check was overdue: it came while the request was
					// stopped with no pause of the host's, the app suspended say.
					if fired_late(until, Instant::now()) {
						wait.stopped();
					}
					return Ok(response);
				}
				() = timer.as_mut() => {
					let now = Instant::now();
					if fired_late(until, now) && rearms < MAX_REARMS {
						net.note_stopped(until, now);
						rearms += 1;
						wait.restart(now);
						until = wait.first_check();
					} else {
						until = wait.next_check(now)?;
					}
					timer.as_mut().reset(until);
				}
			}
		}
	}

	/// `response`, of a request of `net`, with a body that fails once it sends nothing for
	/// `idle`.
	pub(crate) fn bound_body(
		response: reqwest::Response,
		idle: Duration,
		net: TransferNet,
	) -> reqwest::Response {
		let url = response.url().clone();
		let (mut parts, body) = http::Response::<reqwest::Body>::from(response).into_parts();
		// The URL is what a failed read of the body names (see `download_body`), and the only way
		// to set it again is the builder's.
		if let Ok(with_url) = http::Response::builder().url(url).body(()) {
			parts.extensions.extend(with_url.into_parts().0.extensions);
		}
		let body = reqwest::Body::wrap(IdleBody::new(body, idle, net));
		reqwest::Response::from(http::Response::from_parts(parts, body))
	}

	/// A response body that fails with a timeout once it sends nothing for `idle`. The timer is
	/// moved only when it fires, not on every frame.
	#[pin_project::pin_project]
	struct IdleBody {
		#[pin]
		inner: reqwest::Body,
		#[pin]
		timer: Sleep,
		idle: Duration,
		last_frame: Instant,
		rearms: u32,
		net: TransferNet,
	}

	impl IdleBody {
		fn new(inner: reqwest::Body, idle: Duration, net: TransferNet) -> Self {
			let now = Instant::now();
			Self {
				inner,
				timer: sleep_until(now + idle),
				idle,
				last_frame: now,
				rearms: 0,
				net,
			}
		}
	}

	impl Body for IdleBody {
		type Data = Bytes;
		type Error = Box<dyn std::error::Error + Send + Sync>;

		fn poll_frame(
			self: Pin<&mut Self>,
			cx: &mut Context<'_>,
		) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
			let mut this = self.project();
			if let Poll::Ready(frame) = this.inner.poll_frame(cx) {
				*this.last_frame = Instant::now();
				return Poll::Ready(frame.map(|frame| frame.map_err(Into::into)));
			}
			loop {
				if this.timer.as_mut().poll(cx).is_pending() {
					return Poll::Pending;
				}
				let now = Instant::now();
				let due = *this.last_frame + *this.idle;
				let late = fired_late(this.timer.deadline(), now);
				if now >= due && (!late || *this.rearms == MAX_REARMS) {
					return Poll::Ready(Some(Err(Box::new(std::io::Error::new(
						std::io::ErrorKind::TimedOut,
						FetchTimeout::BodyStalled(*this.idle),
					)))));
				}
				// A frame came since the timer was set, or the body was not polled when it was due.
				let next = if now >= due {
					this.net.note_stopped(this.timer.deadline(), now);
					*this.rearms += 1;
					*this.last_frame = now;
					now + *this.idle
				} else {
					due
				};
				this.timer.as_mut().reset(next);
			}
		}

		fn is_end_stream(&self) -> bool {
			self.inner.is_end_stream()
		}

		fn size_hint(&self) -> SizeHint {
			self.inner.size_hint()
		}
	}
}

#[cfg(test)]
mod tests;
