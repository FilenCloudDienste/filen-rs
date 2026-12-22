use std::time::Duration;

use super::*;
use crate::consts::FULL_CHUNK_BYTES;

const FLOOR: u64 = TRANSFER_BODY_RATE_FLOOR;

fn chunk() -> u64 {
	u64::try_from(FULL_CHUNK_BYTES).unwrap()
}

/// A body of a whole number of KiB, whose pace is kept exactly.
const MIB: u64 = 1024 * 1024;

/// A MiB chunk's upload among 48 transfer places, the web's default, at the floor rate: it waits
/// up to 2087 s, as a full chunk does.
fn chunk_upload(pace: &Arc<UploadPace>) -> ResponseDeadline {
	ResponseDeadline::transfer(MIB, 48, FLOOR, pace)
}

#[test]
fn a_download_waits_the_base_for_its_response() {
	assert_eq!(response_deadline(0, 16, FLOOR), Duration::from_secs(120));
}

#[test]
fn an_upload_waits_for_its_body_to_go_out_with_every_transfer_place_sharing_the_link() {
	let chunk = u64::try_from(FULL_CHUNK_BYTES).unwrap();
	// 1_048_604 bytes, 16 of them at 25 600 B/s: 655.4 s, rounded up
	assert_eq!(
		response_deadline(chunk, 16, FLOOR),
		Duration::from_secs(120 + 656)
	);
	assert_eq!(
		response_deadline(chunk, 1, FLOOR),
		Duration::from_secs(120 + 41)
	);
	// none is no transfer place at all, counted as one
	assert_eq!(
		response_deadline(chunk, 0, FLOOR),
		response_deadline(chunk, 1, FLOOR)
	);
}

#[test]
fn an_upload_limit_below_the_floor_is_what_the_body_goes_out_at() {
	assert_eq!(body_rate(None), FLOOR);
	assert_eq!(body_rate(Some(10 * FLOOR)), FLOOR);
	assert_eq!(body_rate(Some(1000)), 1000);
	assert_eq!(body_rate(Some(0)), 1);
	let chunk = u64::try_from(FULL_CHUNK_BYTES).unwrap();
	// 16 chunks at 1 kB/s: 16 777 s
	assert_eq!(
		response_deadline(chunk, 16, body_rate(Some(1000))),
		Duration::from_secs(120 + 16_778)
	);
}

#[test]
fn the_largest_response_deadline_does_not_overflow() {
	assert!(response_deadline(u64::MAX, usize::MAX, 1) > Duration::from_secs(120));
}

#[test]
fn a_chunk_upload_among_48_transfer_places_waits_up_to_about_35_minutes() {
	// 1_048_604 bytes, 48 of them at 25 600 B/s: 1966.1 s, rounded up
	assert_eq!(
		response_deadline(chunk(), 48, FLOOR),
		Duration::from_secs(120 + 1967)
	);
}

/// An attempt of `pace`'s client that starts now, with a MiB of body, is answered `took` later.
fn answered_after_it(pace: &UploadPace, took: Duration) {
	answered_on(pace, None, took);
}

/// The same, to `host`.
fn answered_on(pace: &UploadPace, host: Option<usize>, took: Duration) {
	let (place, streams) = pace.begin(host);
	pace.note(place, MIB, took, streams, host);
	pace.end(host);
}

/// What an upload with a body of `body_len` bytes, alone on its host, takes at `pace`, if an
/// attempt that started at or after the one at `place` was answered.
fn expected(pace: &UploadPace, body_len: u64, place: u64) -> Option<Duration> {
	pace.answered_after(place, body_len, None)
		.then(|| pace.at_pace(body_len, 1, None))
		.flatten()
}

/// `wait`'s request is answered now, and its envelope says it succeeded.
fn answer(wait: &ResponseWait) {
	let pending = PendingAnswer::default();
	wait.answered(&pending);
	pending.succeeded();
}

#[test]
fn the_pace_rises_at_once_to_a_slower_answer_and_falls_an_eighth_of_the_way_to_a_faster_one() {
	let pace = UploadPace::default();
	let first = pace.next_place();
	assert_eq!(expected(&pace, PACE_SAMPLE_MIN, first), None);
	pace.note(first, PACE_SAMPLE_MIN, Duration::from_secs(2), 1, None);
	assert_eq!(
		expected(&pace, PACE_SAMPLE_MIN, first),
		Some(Duration::from_secs(2))
	);
	let second = pace.next_place();
	pace.note(second, PACE_SAMPLE_MIN, Duration::from_secs(10), 1, None);
	assert_eq!(
		expected(&pace, PACE_SAMPLE_MIN, first),
		Some(Duration::from_secs(10))
	);
	let third = pace.next_place();
	pace.note(third, PACE_SAMPLE_MIN, Duration::from_secs(2), 1, None);
	// 10 s less an eighth of the 8 s down to 2 s
	assert_eq!(
		expected(&pace, PACE_SAMPLE_MIN, first),
		Some(Duration::from_secs(9))
	);
	// per byte of body: twice the body, twice the time
	assert_eq!(
		expected(&pace, 2 * PACE_SAMPLE_MIN, first),
		Some(Duration::from_secs(18))
	);
	// none started after the third was answered
	assert_eq!(expected(&pace, PACE_SAMPLE_MIN, third + 1), None);
}

#[test]
fn only_an_answer_of_an_attempt_started_at_or_after_one_paces_it() {
	let pace = UploadPace::default();
	let earlier = pace.next_place();
	let waiting = pace.next_place();
	pace.note(earlier, MIB, Duration::from_secs(2), 1, None);
	assert_eq!(expected(&pace, MIB, waiting), None);
	answered_after_it(&pace, Duration::from_secs(2));
	assert_eq!(expected(&pace, MIB, waiting), Some(Duration::from_secs(2)));
}

#[test]
fn an_answer_with_a_small_body_neither_sets_the_pace_nor_paces_another() {
	let pace = UploadPace::default();
	let waiting = pace.next_place();
	let small = pace.next_place();
	pace.note(
		small,
		PACE_SAMPLE_MIN - 1,
		Duration::from_millis(300),
		1,
		None,
	);
	pace.note(small, 0, Duration::from_secs(1), 1, None);
	assert_eq!(pace.per_kib_for_test(None), 0);
	assert_eq!(expected(&pace, MIB, waiting), None);
}

#[test]
fn the_slowest_answer_does_not_overflow_the_pace() {
	let pace = UploadPace::default();
	let place = pace.next_place();
	pace.note(place, MIB, Duration::MAX, 1, None);
	assert_eq!(
		expected(&pace, u64::MAX, place),
		Some(Duration::from_nanos(u64::MAX))
	);
}

#[test]
fn a_download_is_never_paced() {
	let pace = Arc::new(UploadPace::default());
	let download = ResponseDeadline::transfer(0, 48, FLOOR, &pace);
	assert!(download.pace.is_none());
	answer(&download.start_on(None));
	assert_eq!(pace.per_kib_for_test(None), 0);
}

#[tokio::test(start_paused = true)]
async fn an_answered_chunk_upload_paces_its_client() {
	let pace = Arc::new(UploadPace::default());
	answer(&chunk_upload(&pace).start_on(None));
	// answered at once: the least pace, a nanosecond per KiB
	assert_eq!(expected(&pace, MIB, 0), Some(Duration::from_nanos(1024)));
}

#[test]
fn a_wait_counts_with_its_host_until_it_is_dropped() {
	let pace = Arc::new(UploadPace::default());
	let first = chunk_upload(&pace).start_on(Some(0));
	let second = chunk_upload(&pace).start_on(Some(0));
	let elsewhere = chunk_upload(&pace).start_on(Some(7));
	assert_eq!(
		(first.streams, second.streams, elsewhere.streams),
		(1, 2, 1)
	);
	assert_eq!(pace.in_flight(), 3);
	drop(second);
	assert_eq!(pace.in_flight(), 2);
	assert_eq!(pace.streams_on(Some(0)), 1);
	assert_eq!(pace.streams_on(None), 1);
}

#[test]
fn a_change_of_the_upload_limit_forgets_the_pace() {
	let pace = UploadPace::default();
	let (before, _) = pace.begin(None);
	answered_after_it(&pace, Duration::from_secs(2));
	assert!(pace.answered_after(before, MIB, None));
	pace.forget();
	assert!(!pace.answered_after(before, MIB, None));
	assert_eq!(pace.per_kib_for_test(None), 0);
	// an answer of an attempt sent before the change is not noted
	pace.note(before, MIB, Duration::from_secs(1), 1, None);
	assert_eq!(pace.per_kib_for_test(None), 0);
	// nor do answers after it pace one sent before it
	answered_after_it(&pace, Duration::from_secs(2));
	assert!(!pace.answered_after(before, MIB, None));
	let (after, _) = pace.begin(None);
	answered_after_it(&pace, Duration::from_secs(4));
	assert_eq!(expected(&pace, MIB, after), Some(Duration::from_secs(4)));
}

#[test]
fn only_an_uploads_host_is_looked_up() {
	let pace = Arc::new(UploadPace::default());
	let url: reqwest::Url = "https://ingest.filen-1.net/v3/upload".parse().unwrap();
	assert_eq!(chunk_upload(&pace).start(&url).host, Some(2));
	let download = ResponseDeadline::transfer(0, 48, FLOOR, &pace);
	assert_eq!(download.start(&url).host, None);
	assert_eq!(pace.in_flight(), 0);
}

#[tokio::test(start_paused = true)]
async fn an_attempt_that_started_over_leaves_no_earlier_answer_to_be_noted() {
	let pace = Arc::new(UploadPace::default());
	let pending = PendingAnswer::default();
	let first = chunk_upload(&pace).start_on(None);
	tokio::time::advance(Duration::from_secs(2)).await;
	// answered, but its envelope asks for the request again
	first.answered(&pending);
	drop(first);
	let mut second = chunk_upload(&pace).start_on(None);
	second.restart(Instant::now());
	second.answered(&pending);
	pending.succeeded();
	assert_eq!(pace.per_kib_for_test(None), 0);
}

#[test]
fn an_answer_noted_across_a_change_of_the_limit_leaves_a_later_ones_pace() {
	let pace = UploadPace::default();
	let (before, _) = pace.begin(None);
	pace.forget();
	answered_after_it(&pace, Duration::from_secs(2));
	let after = pace.per_kib_for_test(None);
	// the answer of the attempt sent before the change, which passed its check before it
	assert!(!pace.sample(
		&pace.heard(None).per_kib,
		before,
		MIB,
		Duration::from_secs(10),
		1
	));
	assert_eq!(pace.per_kib_for_test(None), after);
}

#[test]
fn a_timer_is_late_only_past_the_slack() {
	let due = Instant::now();
	assert!(!fired_late(due, due + LATE_FIRE));
	assert!(fired_late(due, due + LATE_FIRE + Duration::from_millis(1)));
}

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
mod native_timers {
	use std::{cell::RefCell, pin::pin};

	use bytes::Bytes;
	use futures::StreamExt;
	use http_body::Frame;
	use reqwest::ResponseBuilderExt;

	use super::*;
	use crate::{
		auth::http::fetch_timeout::FetchTimeout,
		network::{PauseClock, polled_with_pause, set_online},
	};

	#[tokio::test(start_paused = true)]
	async fn a_response_within_its_deadline_is_awaited() {
		let net = TransferNet::new(None);
		let mut wait = ResponseDeadline::fixed(Duration::from_secs(120)).start_on(None);
		let response = await_response(&mut wait, &net, async {
			tokio::time::sleep(Duration::from_secs(119)).await;
			7
		})
		.await;
		assert_eq!(response, Ok(7));
	}

	#[tokio::test(start_paused = true)]
	async fn a_response_past_its_deadline_times_out_at_it() {
		let begin = Instant::now();
		let net = TransferNet::new(None);
		let mut wait = ResponseDeadline::fixed(Duration::from_secs(120)).start_on(None);
		let response = await_response(&mut wait, &net, std::future::pending::<()>()).await;
		assert_eq!(
			response,
			Err(FetchTimeout::NoResponse(Duration::from_secs(120)))
		);
		assert_eq!(begin.elapsed(), Duration::from_secs(120));
	}

	/// A deadline the request was stopped through is armed again, the stop noted with its
	/// transfer, so that no budget is charged for it.
	#[tokio::test(start_paused = true)]
	async fn a_deadline_the_request_was_stopped_through_is_armed_again() {
		let net = TransferNet::new(None);
		let start = crate::network::AttemptStart::for_test(Instant::now(), true, Duration::ZERO);
		let mut wait = ResponseDeadline::fixed(Duration::from_secs(120)).start_on(None);
		let mut waiting = pin!(await_response(
			&mut wait,
			&net,
			std::future::pending::<()>()
		));
		assert!(futures::poll!(waiting.as_mut()).is_pending());
		// not polled while its deadline passes, as a paused transfer is not
		tokio::time::advance(Duration::from_secs(600)).await;
		let resumed = Instant::now();
		assert_eq!(
			waiting.await,
			Err(FetchTimeout::NoResponse(Duration::from_secs(120)))
		);
		assert_eq!(resumed.elapsed(), Duration::from_secs(120));
		// the 480 s it was stopped past its deadline, charged to no budget
		let mut clock = crate::network::OutageClock::default();
		// started 720 s ago: 600 s stopped, 120 s waited for again
		clock.attempted(Some(start));
		assert!(
			clock
				.after_failure(&net, crate::ErrorKind::Reqwest)
				.is_some()
		);
		assert!(clock.stretch() <= Duration::from_secs(240) + Duration::from_secs(1));
	}

	/// A request stopped over and over is armed again only so often.
	#[tokio::test(start_paused = true)]
	async fn a_deadline_is_armed_again_only_so_often() {
		let net = TransferNet::new(None);
		let mut wait = ResponseDeadline::fixed(Duration::from_secs(120)).start_on(None);
		let mut waiting = pin!(await_response(
			&mut wait,
			&net,
			std::future::pending::<()>()
		));
		for _ in 0..=MAX_REARMS {
			assert!(futures::poll!(waiting.as_mut()).is_pending());
			tokio::time::advance(Duration::from_secs(600)).await;
		}
		assert!(futures::poll!(waiting.as_mut()).is_ready());
	}

	/// A request still waiting for its response ends when the network returns from an outage; a
	/// blip, or an answer bringing it back, leaves it alone.
	#[tokio::test(start_paused = true)]
	async fn only_a_return_from_a_real_outage_ends_a_request_waiting_for_its_response() {
		let mut waiting = pin!(unless_returned(std::future::pending::<()>()));
		assert!(futures::poll!(waiting.as_mut()).is_pending());
		set_online(false);
		tokio::time::advance(Duration::from_secs(1)).await;
		set_online(true);
		assert!(futures::poll!(waiting.as_mut()).is_pending(), "a blip");
		set_online(false);
		tokio::time::advance(Duration::from_secs(60)).await;
		crate::network::note_answered();
		assert!(futures::poll!(waiting.as_mut()).is_pending(), "an answer");
		set_online(false);
		tokio::time::advance(Duration::from_secs(60)).await;
		set_online(true);
		assert!(matches!(
			futures::poll!(waiting.as_mut()),
			std::task::Poll::Ready(Err(NetworkReturned))
		));
	}

	/// How long a request of `deadline` waits for a response that never comes, and what it times
	/// out with; `meanwhile` runs once it waits.
	async fn no_response_after(
		deadline: ResponseDeadline,
		meanwhile: impl FnOnce(),
	) -> (Duration, FetchTimeout) {
		let begin = Instant::now();
		let net = TransferNet::new(None);
		let mut wait = deadline.start_on(None);
		let mut waiting = pin!(await_response(
			&mut wait,
			&net,
			std::future::pending::<()>()
		));
		assert!(futures::poll!(waiting.as_mut()).is_pending());
		meanwhile();
		let timed_out = waiting.await.unwrap_err();
		(begin.elapsed(), timed_out)
	}

	/// A time out after `secs`, which reports as long.
	fn lost_after(secs: u64) -> (Duration, FetchTimeout) {
		(
			Duration::from_secs(secs),
			FetchTimeout::NoResponse(Duration::from_secs(secs)),
		)
	}

	#[tokio::test(start_paused = true)]
	async fn a_chunk_upload_no_answer_paces_waits_its_whole_deadline() {
		let pace = Arc::new(UploadPace::default());
		assert_eq!(
			no_response_after(chunk_upload(&pace), || {}).await,
			lost_after(2087)
		);
	}

	/// The dead path: uploads sent after it are answered in seconds while it gets nothing. Found at
	/// its first check, it is lost the base after it.
	#[tokio::test(start_paused = true)]
	async fn a_chunk_upload_with_no_response_while_later_ones_are_answered_is_lost_after_the_grace()
	{
		let pace = Arc::new(UploadPace::default());
		let answered = || {
			for _ in 0..3 {
				answered_after_it(&pace, Duration::from_secs(2));
			}
		};
		assert_eq!(
			no_response_after(chunk_upload(&pace), answered).await,
			lost_after(240)
		);
	}

	#[tokio::test(start_paused = true)]
	async fn answers_from_before_a_chunk_upload_was_sent_leave_its_wait_whole() {
		let pace = Arc::new(UploadPace::default());
		answered_after_it(&pace, Duration::from_secs(2));
		assert_eq!(
			no_response_after(chunk_upload(&pace), || {}).await,
			lost_after(2087)
		);
	}

	/// A file's chunk sent alone is answered just after a burst of others starts, at the pace of
	/// the link it had to itself: the burst's chunks, which share it, are not cut by that pace.
	#[tokio::test(start_paused = true)]
	async fn an_answer_sent_before_a_burst_does_not_cut_the_bursts_chunks() {
		let pace = Arc::new(UploadPace::default());
		let alone = chunk_upload(&pace).start_on(None);
		tokio::time::advance(Duration::from_secs(20)).await;
		let net = TransferNet::new(None);
		let mut burst = chunk_upload(&pace).start_on(None);
		let _beside = chunk_upload(&pace).start_on(None);
		let mut sharing = pin!(await_response(&mut burst, &net, async {
			tokio::time::sleep(Duration::from_secs(200)).await;
			7
		}));
		assert!(futures::poll!(sharing.as_mut()).is_pending());
		tokio::time::advance(Duration::from_secs(10)).await;
		answer(&alone);
		// 30 s for its MiB: four times that is below the base, which would cut every chunk of
		// the burst at 120 s
		assert_eq!(pace.per_kib_for_test(None), 30_000_000_000 / 1024);
		assert_eq!(sharing.await, Ok(7));
	}

	#[tokio::test(start_paused = true)]
	async fn a_chunk_upload_on_a_slow_link_waits_four_times_what_the_others_took_from_its_check() {
		let pace = Arc::new(UploadPace::default());
		let answered = || answered_after_it(&pace, Duration::from_secs(300));
		assert_eq!(
			no_response_after(chunk_upload(&pace), answered).await,
			lost_after(1320)
		);
	}

	#[tokio::test(start_paused = true)]
	async fn answers_slower_than_the_deadline_allows_leave_it_whole() {
		let pace = Arc::new(UploadPace::default());
		let answered = || answered_after_it(&pace, Duration::from_secs(1000));
		assert_eq!(
			no_response_after(chunk_upload(&pace), answered).await,
			lost_after(2087)
		);
	}

	#[tokio::test(start_paused = true)]
	async fn a_small_body_answered_after_a_chunk_upload_leaves_its_wait_whole() {
		let pace = Arc::new(UploadPace::default());
		let answered = || {
			answer(&ResponseDeadline::transfer(100, 48, FLOOR, &pace).start_on(None));
		};
		assert_eq!(
			no_response_after(chunk_upload(&pace), answered).await,
			lost_after(2087)
		);
	}

	/// Looked at again as its wait doubles while an upload sent after it is in flight: at 120 s
	/// none was answered, at 240 s one was, and it is cut the base later. It reports the 360 s it
	/// waited.
	#[tokio::test(start_paused = true)]
	async fn an_answer_after_the_first_check_cuts_the_wait_the_base_after_the_next() {
		let pace = Arc::new(UploadPace::default());
		let begin = Instant::now();
		let net = TransferNet::new(None);
		let mut wait = chunk_upload(&pace).start_on(None);
		let _later = chunk_upload(&pace).start_on(None);
		let mut waiting = pin!(await_response(
			&mut wait,
			&net,
			std::future::pending::<()>()
		));
		assert!(futures::poll!(waiting.as_mut()).is_pending());
		// polled at its first check, which finds none answered
		tokio::time::advance(Duration::from_secs(120)).await;
		assert!(futures::poll!(waiting.as_mut()).is_pending());
		tokio::time::advance(Duration::from_secs(80)).await;
		answered_after_it(&pace, Duration::from_secs(2));
		assert_eq!(
			waiting.await,
			Err(FetchTimeout::NoResponse(Duration::from_secs(360)))
		);
		assert_eq!(begin.elapsed(), Duration::from_secs(360));
	}

	/// Alone at its first check with nothing answered since it started, it is still looked at as
	/// its wait doubles: an upload sent and answered after that check is found at the next, and
	/// cuts it the base later.
	#[tokio::test(start_paused = true)]
	async fn a_wait_alone_at_a_check_is_looked_at_again_as_it_doubles() {
		let pace = Arc::new(UploadPace::default());
		let begin = Instant::now();
		let net = TransferNet::new(None);
		let mut wait = chunk_upload(&pace).start_on(None);
		let mut waiting = pin!(await_response(
			&mut wait,
			&net,
			std::future::pending::<()>()
		));
		assert!(futures::poll!(waiting.as_mut()).is_pending());
		tokio::time::advance(Duration::from_secs(120)).await;
		assert!(futures::poll!(waiting.as_mut()).is_pending());
		tokio::time::advance(Duration::from_secs(80)).await;
		answered_after_it(&pace, Duration::from_secs(2));
		assert_eq!(
			waiting.await,
			Err(FetchTimeout::NoResponse(Duration::from_secs(360)))
		);
		assert_eq!(begin.elapsed(), Duration::from_secs(360));
	}

	#[tokio::test(start_paused = true)]
	async fn a_paced_chunk_upload_answered_before_its_deadline_is_awaited() {
		let pace = Arc::new(UploadPace::default());
		let net = TransferNet::new(None);
		// later ones took 300 s, it takes 1199 s: within four times theirs
		let mut wait = chunk_upload(&pace).start_on(None);
		answered_after_it(&pace, Duration::from_secs(300));
		let response = await_response(&mut wait, &net, async {
			tokio::time::sleep(Duration::from_secs(1199)).await;
			7
		})
		.await;
		assert_eq!(response, Ok(7));
		// later ones took a second, it takes 119 s: within the base
		let mut wait = chunk_upload(&pace).start_on(None);
		for _ in 0..64 {
			answered_after_it(&pace, Duration::from_secs(1));
		}
		let response = await_response(&mut wait, &net, async {
			tokio::time::sleep(Duration::from_secs(119)).await;
			7
		})
		.await;
		assert_eq!(response, Ok(7));
	}

	#[tokio::test(start_paused = true)]
	async fn fewer_transfer_places_bound_a_paced_wait() {
		let pace = Arc::new(UploadPace::default());
		let answered = || answered_after_it(&pace, Duration::from_secs(300));
		// one place: 120 s and 41 s for the body, below the 1200 s of the pace
		assert_eq!(
			no_response_after(ResponseDeadline::transfer(MIB, 1, FLOOR, &pace), answered).await,
			lost_after(161)
		);
	}

	#[tokio::test(start_paused = true)]
	async fn an_upload_limit_still_sets_the_whole_deadline() {
		let pace = Arc::new(UploadPace::default());
		let limited = ResponseDeadline::transfer(MIB, 16, body_rate(Some(1000)), &pace);
		assert_eq!(
			no_response_after(limited, || {}).await,
			lost_after(120 + 16_778)
		);
	}

	/// A wait its host stopped starts over, and only uploads sent after that pace it: what was
	/// answered before no longer says the link is alive.
	#[tokio::test(start_paused = true)]
	async fn a_paced_wait_the_request_was_stopped_through_starts_over_whole() {
		let pace = Arc::new(UploadPace::default());
		let net = TransferNet::new(None);
		let mut wait = chunk_upload(&pace).start_on(None);
		let mut waiting = pin!(await_response(
			&mut wait,
			&net,
			std::future::pending::<()>()
		));
		assert!(futures::poll!(waiting.as_mut()).is_pending());
		answered_after_it(&pace, Duration::from_secs(2));
		// not polled while its first check passes, as a paused transfer is not
		tokio::time::advance(Duration::from_secs(600)).await;
		let resumed = Instant::now();
		assert_eq!(
			waiting.await,
			Err(FetchTimeout::NoResponse(Duration::from_secs(2087)))
		);
		assert_eq!(resumed.elapsed(), Duration::from_secs(2087));
	}

	/// A response a wait gets after starting over may have come while it was stopped: its few
	/// milliseconds would crush the pace, so its answer is not noted.
	#[tokio::test(start_paused = true)]
	async fn the_answer_of_a_wait_that_started_over_does_not_set_the_pace() {
		let pace = Arc::new(UploadPace::default());
		let earlier = pace.next_place();
		let net = TransferNet::new(None);
		let mut wait = chunk_upload(&pace).start_on(None);
		{
			let mut waiting = pin!(await_response(&mut wait, &net, async {
				tokio::time::sleep(Duration::from_secs(601)).await;
				7
			}));
			assert!(futures::poll!(waiting.as_mut()).is_pending());
			// stopped through its first check, then answered a second after it starts over
			tokio::time::advance(Duration::from_secs(600)).await;
			assert!(futures::poll!(waiting.as_mut()).is_pending());
			assert_eq!(waiting.await, Ok(7));
		}
		answer(&wait);
		assert_eq!(pace.per_kib_for_test(None), 0);
		assert_eq!(expected(&pace, MIB, earlier), None);
	}

	/// Holds `count` chunk uploads of `pace`'s client waiting on `host`.
	fn waiting_on(pace: &Arc<UploadPace>, host: usize, count: usize) -> Vec<ResponseWait> {
		(0..count)
			.map(|_| chunk_upload(pace).start_on(Some(host)))
			.collect()
	}

	/// Over HTTP/2 a host's uploads share its connection. One answered in 10 s while 3 were on
	/// the host took 10/3 s per stream; with 12 on it now, an upload there gets a twelfth of the
	/// connection and is due at 160 s, not at the base.
	#[tokio::test(start_paused = true)]
	async fn on_shared_connections_an_upload_waits_for_its_share_of_its_host() {
		let pace = Arc::new(UploadPace::new(true));
		let net = TransferNet::new(None);
		let mut busy = chunk_upload(&pace).start_on(Some(0));
		let _beside = waiting_on(&pace, 0, 1);
		let quick = chunk_upload(&pace).start_on(Some(0));
		let _joined = waiting_on(&pace, 0, 9);
		let mut waiting = pin!(await_response(&mut busy, &net, async {
			tokio::time::sleep(Duration::from_secs(150)).await;
			7
		}));
		assert!(futures::poll!(waiting.as_mut()).is_pending());
		tokio::time::advance(Duration::from_secs(10)).await;
		answer(&quick);
		assert_eq!(waiting.await, Ok(7));
	}

	/// Over HTTP/2 another host's connection may carry streams the client cannot see: its pace
	/// never paces an upload to this one, which has none and waits its whole deadline.
	#[tokio::test(start_paused = true)]
	async fn on_shared_connections_another_hosts_pace_never_paces_an_upload() {
		let pace = Arc::new(UploadPace::new(true));
		let net = TransferNet::new(None);
		let mut waiting_one = chunk_upload(&pace).start_on(Some(0));
		let elsewhere = chunk_upload(&pace).start_on(Some(1));
		let mut waiting = pin!(await_response(
			&mut waiting_one,
			&net,
			std::future::pending::<()>()
		));
		assert!(futures::poll!(waiting.as_mut()).is_pending());
		tokio::time::advance(Duration::from_secs(2)).await;
		answer(&elsewhere);
		assert_eq!(pace.per_kib_for_test(Some(0)), 0);
		assert_eq!(
			waiting.await,
			Err(FetchTimeout::NoResponse(Duration::from_secs(2087)))
		);
	}

	/// Over HTTP/2 only a later answer on its own host paces an upload: another host's says
	/// nothing of a host whose pace may be long stale. Host 0 answered in 2 s before it, host 1
	/// after it: it is not cut at 120 s, and host 0 answering anew at 250 s is found at its 480 s
	/// check and cuts it the base later.
	#[tokio::test(start_paused = true)]
	async fn on_shared_connections_only_a_later_answer_on_its_own_host_paces_an_upload() {
		let pace = Arc::new(UploadPace::new(true));
		let net = TransferNet::new(None);
		answered_on(&pace, Some(0), Duration::from_secs(2));
		let begin = Instant::now();
		let mut stale = chunk_upload(&pace).start_on(Some(0));
		let _elsewhere = chunk_upload(&pace).start_on(Some(2));
		let mut waiting = pin!(await_response(
			&mut stale,
			&net,
			std::future::pending::<()>()
		));
		assert!(futures::poll!(waiting.as_mut()).is_pending());
		tokio::time::advance(Duration::from_secs(10)).await;
		answered_on(&pace, Some(1), Duration::from_secs(2));
		// its checks at 120 s and 240 s
		tokio::time::advance(Duration::from_secs(110)).await;
		assert!(futures::poll!(waiting.as_mut()).is_pending());
		tokio::time::advance(Duration::from_secs(120)).await;
		assert!(futures::poll!(waiting.as_mut()).is_pending());
		tokio::time::advance(Duration::from_secs(10)).await;
		answered_on(&pace, Some(0), Duration::from_secs(2));
		assert_eq!(
			waiting.await,
			Err(FetchTimeout::NoResponse(Duration::from_secs(600)))
		);
		assert_eq!(begin.elapsed(), Duration::from_secs(600));
	}

	/// The alone rule cannot see uploads of other tabs, apps or clients, and may cut a healthy last
	/// chunk once: the attempt sent again is not alone-paced on the answer that cut the one before,
	/// and waits its whole deadline unless its link answers anew.
	#[tokio::test(start_paused = true)]
	async fn an_attempt_sent_again_after_an_alone_cut_waits_its_whole_deadline() {
		let pace = Arc::new(UploadPace::new(true));
		let net = TransferNet::new(None);
		let earlier = chunk_upload(&pace).start_on(Some(0));
		let mut last = chunk_upload(&pace).start_on(Some(0));
		{
			let mut waiting = pin!(await_response(
				&mut last,
				&net,
				std::future::pending::<()>()
			));
			assert!(futures::poll!(waiting.as_mut()).is_pending());
			tokio::time::advance(Duration::from_secs(2)).await;
			answer(&earlier);
			drop(earlier);
			assert_eq!(
				waiting.await,
				Err(FetchTimeout::NoResponse(Duration::from_secs(240)))
			);
		}
		drop(last);
		let begin = Instant::now();
		let mut again = chunk_upload(&pace).start_on(Some(0));
		assert_eq!(
			await_response(&mut again, &net, std::future::pending::<()>()).await,
			Err(FetchTimeout::NoResponse(Duration::from_secs(2087)))
		);
		assert_eq!(begin.elapsed(), Duration::from_secs(2087));
	}

	/// A host's pause that ends before the next check is due leaves the timer on time: the check
	/// finds the resume and waits again from there, rather than taking the pause for waiting.
	/// Paused from 5 s to 115 s, with a later upload answered meanwhile, it is not cut at 120 s.
	#[tokio::test(start_paused = true)]
	async fn a_pause_that_ends_before_a_check_is_not_waiting() {
		let pace = Arc::new(UploadPace::default());
		let net = TransferNet::new(None);
		let clock = RefCell::new(PauseClock::default());
		let mut wait = chunk_upload(&pace).start_on(None);
		let mut waiting = pin!(await_response(
			&mut wait,
			&net,
			std::future::pending::<()>()
		));
		let mut polled = pin!(std::future::poll_fn(|cx| {
			polled_with_pause(&mut clock.borrow_mut(), || waiting.as_mut().poll(cx))
		}));
		assert!(futures::poll!(polled.as_mut()).is_pending());
		tokio::time::advance(Duration::from_secs(5)).await;
		clock.borrow_mut().set(true);
		tokio::time::advance(Duration::from_secs(110)).await;
		clock.borrow_mut().set(false);
		answered_after_it(&pace, Duration::from_secs(2));
		let resumed = Instant::now();
		assert_eq!(
			polled.await,
			Err(FetchTimeout::NoResponse(Duration::from_secs(2087)))
		);
		assert_eq!(resumed.elapsed(), Duration::from_secs(2087));
	}

	/// The body goes out while the host pauses the future, so its response may be ready when the
	/// host resumes it, taken before any timer: its time is mostly the pause, and sets no pace.
	#[tokio::test(start_paused = true)]
	async fn a_response_ready_at_a_resume_sets_no_pace() {
		let pace = Arc::new(UploadPace::default());
		let net = TransferNet::new(None);
		let clock = RefCell::new(PauseClock::default());
		let mut wait = chunk_upload(&pace).start_on(None);
		{
			let mut waiting = pin!(await_response(&mut wait, &net, async {
				tokio::time::sleep(Duration::from_secs(50)).await;
				7
			}));
			let mut polled = pin!(std::future::poll_fn(|cx| {
				polled_with_pause(&mut clock.borrow_mut(), || waiting.as_mut().poll(cx))
			}));
			assert!(futures::poll!(polled.as_mut()).is_pending());
			tokio::time::advance(Duration::from_secs(5)).await;
			clock.borrow_mut().set(true);
			tokio::time::advance(Duration::from_secs(95)).await;
			clock.borrow_mut().set(false);
			assert_eq!(polled.await, Ok(7));
		}
		polled_with_pause(&mut clock.borrow_mut(), || answer(&wait));
		assert_eq!(pace.per_kib_for_test(None), 0);
	}

	/// The streams on a host fall while its uploads finish: one answered in 100 s with 48 on its
	/// host took 100 s, not 100/48 s, and the last chunk, alone with it at its start and alone
	/// now, is due four times what it took, not four times its share at its start.
	#[tokio::test(start_paused = true)]
	async fn a_chunk_left_alone_on_its_host_is_not_cut_by_a_share_of_many() {
		let pace = Arc::new(UploadPace::new(true));
		let net = TransferNet::new(None);
		let mut last = chunk_upload(&pace).start_on(Some(0));
		let beside = waiting_on(&pace, 0, 46);
		let answered = chunk_upload(&pace).start_on(Some(0));
		assert_eq!(answered.streams, 48);
		let mut waiting = pin!(await_response(&mut last, &net, async {
			tokio::time::sleep(Duration::from_secs(300)).await;
			7
		}));
		assert!(futures::poll!(waiting.as_mut()).is_pending());
		tokio::time::advance(Duration::from_secs(100)).await;
		answer(&answered);
		drop(answered);
		drop(beside);
		assert_eq!(waiting.await, Ok(7));
	}

	/// The alone rule goes by what an answer took, not its share at its start: one sent before the
	/// last chunk with 47 on its host took 100 s, so the last chunk, alone at its first check, is
	/// due 400 s from there, not the base.
	#[tokio::test(start_paused = true)]
	async fn a_last_chunk_alone_is_due_what_an_answer_took_not_its_share() {
		let pace = Arc::new(UploadPace::new(true));
		let net = TransferNet::new(None);
		let beside = waiting_on(&pace, 0, 46);
		let answered = chunk_upload(&pace).start_on(Some(0));
		let mut last = chunk_upload(&pace).start_on(Some(0));
		assert_eq!((answered.streams, last.streams), (47, 48));
		let mut waiting = pin!(await_response(&mut last, &net, async {
			tokio::time::sleep(Duration::from_secs(300)).await;
			7
		}));
		assert!(futures::poll!(waiting.as_mut()).is_pending());
		tokio::time::advance(Duration::from_secs(100)).await;
		answer(&answered);
		drop(answered);
		drop(beside);
		assert_eq!(waiting.await, Ok(7));
	}

	/// A later upload answered a second before its check does not cut it there: it waits the base
	/// from the check that found the answer, and its own response a second after is awaited.
	#[tokio::test(start_paused = true)]
	async fn an_answer_just_before_a_check_leaves_a_grace() {
		let pace = Arc::new(UploadPace::default());
		let net = TransferNet::new(None);
		let mut wait = chunk_upload(&pace).start_on(None);
		let _beside = chunk_upload(&pace).start_on(None);
		let mut waiting = pin!(await_response(&mut wait, &net, async {
			tokio::time::sleep(Duration::from_secs(121)).await;
			7
		}));
		assert!(futures::poll!(waiting.as_mut()).is_pending());
		tokio::time::advance(Duration::from_secs(115)).await;
		let later = chunk_upload(&pace).start_on(None);
		tokio::time::advance(Duration::from_secs(4)).await;
		answer(&later);
		assert_eq!(waiting.await, Ok(7));
	}

	/// A response taken first though its check is overdue came while the request was stopped with
	/// no pause of the host's, the app suspended say: its time is mostly the stop, and sets no
	/// pace.
	#[tokio::test(start_paused = true)]
	async fn a_response_ready_past_an_overdue_check_sets_no_pace() {
		let pace = Arc::new(UploadPace::default());
		let net = TransferNet::new(None);
		let mut wait = chunk_upload(&pace).start_on(None);
		{
			let mut waiting = pin!(await_response(&mut wait, &net, async {
				tokio::time::sleep(Duration::from_secs(130)).await;
				7
			}));
			assert!(futures::poll!(waiting.as_mut()).is_pending());
			// stopped through its 120 s check and its response
			tokio::time::advance(Duration::from_secs(200)).await;
			assert_eq!(waiting.await, Ok(7));
		}
		answer(&wait);
		assert_eq!(pace.per_kib_for_test(None), 0);
	}

	/// A whole chunk is paced by whole chunks only: a later smaller body is through sooner once
	/// the link frees up.
	#[tokio::test(start_paused = true)]
	async fn a_smaller_body_answered_after_a_whole_chunk_does_not_pace_it() {
		let pace = Arc::new(UploadPace::default());
		let answered = || {
			let smaller = ResponseDeadline::transfer(PACE_SAMPLE_MIN, 48, FLOOR, &pace);
			answer(&smaller.start_on(None));
		};
		let _beside = pace.begin(None);
		assert_eq!(
			no_response_after(chunk_upload(&pace), answered).await,
			lost_after(2087)
		);
	}

	/// An upload answered with an error envelope, as Filen answers one with a success status too,
	/// says nothing of the link: it neither sets the pace nor paces another.
	#[tokio::test(start_paused = true)]
	async fn an_answer_whose_envelope_failed_neither_sets_the_pace_nor_paces_another() {
		let pace = Arc::new(UploadPace::default());
		let answered = || {
			// its envelope is never said to have succeeded
			chunk_upload(&pace)
				.start_on(None)
				.answered(&PendingAnswer::default());
		};
		assert_eq!(
			no_response_after(chunk_upload(&pace), answered).await,
			lost_after(2087)
		);
		assert_eq!(pace.per_kib_for_test(None), 0);
	}

	/// Alone at its first check and due at 240 s, then the upload limit changes: neither what the
	/// link did before nor the pace set after says when an upload sent before is lost, and it
	/// waits its whole deadline.
	#[tokio::test(start_paused = true)]
	async fn a_change_of_the_upload_limit_ends_an_alone_wait_early_no_more() {
		let pace = Arc::new(UploadPace::default());
		let net = TransferNet::new(None);
		let earlier = chunk_upload(&pace).start_on(None);
		let begin = Instant::now();
		let mut last = chunk_upload(&pace).start_on(None);
		let mut waiting = pin!(await_response(
			&mut last,
			&net,
			std::future::pending::<()>()
		));
		assert!(futures::poll!(waiting.as_mut()).is_pending());
		tokio::time::advance(Duration::from_secs(2)).await;
		answer(&earlier);
		drop(earlier);
		tokio::time::advance(Duration::from_secs(118)).await;
		assert!(futures::poll!(waiting.as_mut()).is_pending());
		tokio::time::advance(Duration::from_secs(10)).await;
		pace.forget();
		// paced anew by an upload sent after the change, which this one did not see
		answered_after_it(&pace, Duration::from_secs(2));
		assert_eq!(
			waiting.await,
			Err(FetchTimeout::NoResponse(Duration::from_secs(2087)))
		);
		assert_eq!(begin.elapsed(), Duration::from_secs(2087));
	}

	/// Natively every upload has a connection of its own, all sharing the link alike: the host
	/// weighs nothing, and the same answer puts it at the base, from its first check.
	#[tokio::test(start_paused = true)]
	async fn on_connections_of_their_own_uploads_share_the_link_alike() {
		let pace = Arc::new(UploadPace::new(false));
		let net = TransferNet::new(None);
		let mut busy = chunk_upload(&pace).start_on(Some(0));
		let _beside_busy = waiting_on(&pace, 0, 11);
		let _beside_quick = waiting_on(&pace, 1, 1);
		let quick = chunk_upload(&pace).start_on(Some(1));
		let mut waiting = pin!(await_response(
			&mut busy,
			&net,
			std::future::pending::<()>()
		));
		assert!(futures::poll!(waiting.as_mut()).is_pending());
		tokio::time::advance(Duration::from_secs(10)).await;
		answer(&quick);
		assert_eq!(
			waiting.await,
			Err(FetchTimeout::NoResponse(Duration::from_secs(240)))
		);
	}

	/// The tail: nothing is sent after the last upload, but one answered while it waited, and at
	/// its first check it is the only one in flight: due the base from then, as its body alone
	/// takes 2 s at the pace.
	#[tokio::test(start_paused = true)]
	async fn a_dead_last_upload_is_cut_once_the_link_answered_while_it_waited() {
		let pace = Arc::new(UploadPace::default());
		let net = TransferNet::new(None);
		let earlier = chunk_upload(&pace).start_on(None);
		let begin = Instant::now();
		let mut last = chunk_upload(&pace).start_on(None);
		let mut waiting = pin!(await_response(
			&mut last,
			&net,
			std::future::pending::<()>()
		));
		assert!(futures::poll!(waiting.as_mut()).is_pending());
		tokio::time::advance(Duration::from_secs(2)).await;
		answer(&earlier);
		drop(earlier);
		assert_eq!(
			waiting.await,
			Err(FetchTimeout::NoResponse(Duration::from_secs(240)))
		);
		assert_eq!(begin.elapsed(), Duration::from_secs(240));
	}

	/// The last upload on a slow link: the one before it took 300 s and was answered at 300 s;
	/// alone from its 480 s check on, it is due four times that from there, and its response at
	/// 1500 s is awaited.
	#[tokio::test(start_paused = true)]
	async fn a_slow_but_healthy_last_upload_is_not_cut() {
		let pace = Arc::new(UploadPace::default());
		let net = TransferNet::new(None);
		let earlier = chunk_upload(&pace).start_on(None);
		let mut last = chunk_upload(&pace).start_on(None);
		let mut waiting = pin!(await_response(&mut last, &net, async {
			tokio::time::sleep(Duration::from_secs(1500)).await;
			7
		}));
		assert!(futures::poll!(waiting.as_mut()).is_pending());
		// its checks at 120 s and 240 s, the other still in flight
		for _ in 0..2 {
			tokio::time::advance(Duration::from_secs(120)).await;
			assert!(futures::poll!(waiting.as_mut()).is_pending());
		}
		tokio::time::advance(Duration::from_secs(60)).await;
		answer(&earlier);
		drop(earlier);
		assert_eq!(waiting.await, Ok(7));
	}

	/// Alone at a check, then joined by another upload: it waits as any other again.
	#[tokio::test(start_paused = true)]
	async fn a_last_upload_joined_by_another_is_alone_no_more() {
		let pace = Arc::new(UploadPace::default());
		let net = TransferNet::new(None);
		let earlier = chunk_upload(&pace).start_on(None);
		let begin = Instant::now();
		let mut last = chunk_upload(&pace).start_on(None);
		let mut waiting = pin!(await_response(
			&mut last,
			&net,
			std::future::pending::<()>()
		));
		assert!(futures::poll!(waiting.as_mut()).is_pending());
		tokio::time::advance(Duration::from_secs(2)).await;
		answer(&earlier);
		drop(earlier);
		// alone at its first check
		tokio::time::advance(Duration::from_secs(118)).await;
		assert!(futures::poll!(waiting.as_mut()).is_pending());
		tokio::time::advance(Duration::from_secs(10)).await;
		let _joined = chunk_upload(&pace).start_on(None);
		assert_eq!(
			waiting.await,
			Err(FetchTimeout::NoResponse(Duration::from_secs(2087)))
		);
		assert_eq!(begin.elapsed(), Duration::from_secs(2087));
	}

	/// A last upload stopped through its first check starts over: the answer before that no
	/// longer says the link is alive while it waits.
	#[tokio::test(start_paused = true)]
	async fn a_last_upload_that_started_over_is_not_alone_on_an_earlier_answer() {
		let pace = Arc::new(UploadPace::default());
		let net = TransferNet::new(None);
		let earlier = chunk_upload(&pace).start_on(None);
		let mut last = chunk_upload(&pace).start_on(None);
		let mut waiting = pin!(await_response(
			&mut last,
			&net,
			std::future::pending::<()>()
		));
		assert!(futures::poll!(waiting.as_mut()).is_pending());
		tokio::time::advance(Duration::from_secs(2)).await;
		answer(&earlier);
		drop(earlier);
		tokio::time::advance(Duration::from_secs(600)).await;
		assert!(futures::poll!(waiting.as_mut()).is_pending());
		let resumed = Instant::now();
		assert_eq!(
			waiting.await,
			Err(FetchTimeout::NoResponse(Duration::from_secs(2087)))
		);
		assert_eq!(resumed.elapsed(), Duration::from_secs(2087));
	}

	/// Once its re-arms are spent, a late fire at a check is a check like any other: the paced
	/// wait still lasts its deadline from where it last started over.
	#[tokio::test(start_paused = true)]
	async fn a_late_fire_past_the_rearms_does_not_end_a_wait_before_its_deadline() {
		let pace = Arc::new(UploadPace::default());
		let net = TransferNet::new(None);
		let mut wait = chunk_upload(&pace).start_on(None);
		let mut waiting = pin!(await_response(
			&mut wait,
			&net,
			std::future::pending::<()>()
		));
		assert!(futures::poll!(waiting.as_mut()).is_pending());
		for _ in 0..MAX_REARMS {
			tokio::time::advance(Duration::from_secs(600)).await;
			assert!(futures::poll!(waiting.as_mut()).is_pending());
		}
		let last_restart = Instant::now();
		tokio::time::advance(Duration::from_secs(600)).await;
		assert!(futures::poll!(waiting.as_mut()).is_pending());
		assert_eq!(
			waiting.await,
			Err(FetchTimeout::NoResponse(Duration::from_secs(2087)))
		);
		assert_eq!(last_restart.elapsed(), Duration::from_secs(2087));
	}

	/// A response whose body sends `frames`, each after its gap, and then nothing.
	fn response_sending(frames: Vec<Duration>) -> reqwest::Response {
		let stream = futures::stream::unfold(frames.into_iter(), |mut frames| async move {
			let gap = frames.next()?;
			tokio::time::sleep(gap).await;
			Some((
				Ok::<_, std::io::Error>(Frame::data(Bytes::from_static(b"x"))),
				frames,
			))
		})
		.chain(futures::stream::pending());
		let body = reqwest::Body::wrap(http_body_util::StreamBody::new(stream));
		reqwest::Response::from(
			http::Response::builder()
				.url("https://egest.filen.io/chunk".parse().unwrap())
				.body(body)
				.unwrap(),
		)
	}

	#[tokio::test(start_paused = true)]
	async fn a_bounded_body_that_keeps_arriving_never_times_out_and_keeps_its_url() {
		let response = bound_body(
			response_sending(vec![Duration::from_secs(299); 4]),
			Duration::from_secs(300),
			TransferNet::new(None),
		);
		assert_eq!(response.url().as_str(), "https://egest.filen.io/chunk");
		let mut body = response.bytes_stream();
		for _ in 0..4 {
			assert!(body.next().await.unwrap().is_ok());
		}
		let begin = Instant::now();
		let stalled = body.next().await.unwrap().unwrap_err();
		assert!(stalled.is_timeout());
		assert_eq!(begin.elapsed(), Duration::from_secs(300));
	}

	/// A body not read while its idle time passes (its transfer paused) is given its idle time
	/// again from the read that comes after.
	#[tokio::test(start_paused = true)]
	async fn a_bounded_body_not_read_while_paused_gets_its_idle_time_again() {
		let response = bound_body(
			response_sending(vec![]),
			Duration::from_secs(300),
			TransferNet::new(None),
		);
		let mut body = response.bytes_stream();
		let mut next = pin!(body.next());
		assert!(futures::poll!(next.as_mut()).is_pending());
		tokio::time::advance(Duration::from_secs(1000)).await;
		let resumed = Instant::now();
		assert!(next.await.unwrap().unwrap_err().is_timeout());
		assert_eq!(resumed.elapsed(), Duration::from_secs(300));
	}
}

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
mod client_pace {
	use std::net::SocketAddr;

	use bytes::Bytes;
	use tokio::{
		io::{AsyncReadExt, AsyncWriteExt},
		net::{TcpListener, TcpStream},
		task::JoinHandle,
	};

	use super::*;
	use crate::auth::http::{
		AuthClient, ClientConfig,
		test_support::{client_via_proxy, read_head, single_attempt_client},
	};

	/// The least chunk upload that sets the pace.
	const BODY: usize = 256 * 1024;
	const BODY_U64: u64 = PACE_SAMPLE_MIN;

	async fn upload(client: &AuthClient, addr: SocketAddr) -> Result<(), crate::Error> {
		client
			.post_raw_bytes_auth::<()>(
				Bytes::from(vec![b'x'; BODY]),
				&format!("http://{addr}/"),
				"v3/upload".into(),
				TransferNet::new(None),
			)
			.await
	}

	/// Reads the rest of a request whose head is `head`: its body, whole or chunked.
	async fn read_body(socket: &mut TcpStream, head: &str) {
		let length = head.lines().find_map(|line| {
			let (name, value) = line.split_once(':')?;
			name.eq_ignore_ascii_case("content-length")
				.then(|| value.trim().parse::<usize>().unwrap())
		});
		let mut body = Vec::new();
		let mut buf = [0u8; 16 * 1024];
		while length.map_or(!body.ends_with(b"0\r\n\r\n"), |length| body.len() < length) {
			let read = socket.read(&mut buf).await.unwrap();
			assert!(read > 0, "the request ended before its body");
			body.extend_from_slice(buf.get(..read).unwrap());
		}
	}

	/// Answers one request, read whole, with `answer` (a status line and the rest) once `delay`
	/// has passed.
	async fn serve(
		answer: &'static str,
		delay: std::time::Duration,
	) -> (SocketAddr, JoinHandle<()>) {
		let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
		let addr = listener.local_addr().unwrap();
		let server = tokio::spawn(async move {
			let (mut socket, _) = listener.accept().await.unwrap();
			let head = read_head(&mut socket).await;
			read_body(&mut socket, &head).await;
			tokio::time::sleep(delay).await;
			socket.write_all(answer.as_bytes()).await.unwrap();
			// held until the client has read the answer
			let _ = socket.read(&mut [0u8; 1]).await;
		});
		(addr, server)
	}

	#[tokio::test]
	async fn only_a_chunk_upload_answered_with_a_success_paces_its_client() {
		let client = single_attempt_client(ClientConfig::default());
		let pace = Arc::clone(&client.unauthed.state.upload_pace);

		let (addr, server) = serve(
			"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n",
			std::time::Duration::ZERO,
		)
		.await;
		upload(&client, addr).await.unwrap_err();
		drop(client);
		server.await.unwrap();
		assert_eq!(expected(&pace, BODY_U64, 0), None);

		let client = single_attempt_client(ClientConfig::default());
		let pace = Arc::clone(&client.unauthed.state.upload_pace);
		let (addr, server) = serve(
			"HTTP/1.1 200 OK\r\nContent-Length: 15\r\n\r\n{\"status\":true}",
			std::time::Duration::ZERO,
		)
		.await;
		upload(&client, addr).await.unwrap();
		drop(client);
		server.await.unwrap();
		assert!(expected(&pace, BODY_U64, 0).is_some());
	}

	#[tokio::test]
	async fn setting_the_bandwidth_limits_forgets_the_upload_pace() {
		let client = single_attempt_client(ClientConfig::default());
		let pace = Arc::clone(&client.unauthed.state.upload_pace);
		let (before, _) = pace.begin(None);
		answered_after_it(&pace, Duration::from_secs(2));
		assert!(pace.answered_after(before, MIB, None));
		client
			.set_bandwidth_limits(std::num::NonZeroU32::new(1000), None)
			.await;
		assert!(!pace.answered_after(before, MIB, None));
	}

	/// Filen answers an error with a success status and a failed envelope, perhaps before it
	/// reads the body: such an answer sets no pace.
	#[tokio::test]
	async fn an_upload_answered_with_an_error_envelope_sets_no_pace() {
		let client = single_attempt_client(ClientConfig::default());
		let pace = Arc::clone(&client.unauthed.state.upload_pace);
		let (addr, server) = serve(
			concat!(
				"HTTP/1.1 200 OK\r\nContent-Length: 44\r\n\r\n",
				r#"{"status":false,"code":"upload_key_invalid"}"#,
			),
			std::time::Duration::ZERO,
		)
		.await;
		upload(&client, addr).await.unwrap_err();
		drop(client);
		server.await.unwrap();
		assert_eq!(pace.per_kib_for_test(None), 0);
		assert_eq!(expected(&pace, BODY_U64, 0), None);
	}

	/// Each attempt is counted on the host it goes to: a chunk whose first attempt fails is sent
	/// again on another ingest host, and counted there alone.
	#[tokio::test]
	async fn a_chunk_sent_again_is_counted_on_its_rotated_host() {
		let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
		let client = client_via_proxy(ClientConfig::default(), proxy.local_addr().unwrap());
		let pace = Arc::clone(&client.unauthed.state.upload_pace);
		let sending = client.post_raw_bytes_auth::<()>(
			Bytes::from(vec![b'x'; BODY]),
			"https://ingest.filen.io/v3/upload",
			"v3/upload".into(),
			TransferNet::new(None),
		);
		let proxying = async {
			let (mut first, _) = proxy.accept().await.unwrap();
			assert!(
				read_head(&mut first)
					.await
					.starts_with("CONNECT ingest.filen.io:443")
			);
			assert_eq!(pace.streams_on(Some(0)), 1);
			// the connection dies before it is set up: sent again elsewhere
			drop(first);
			let (mut second, _) = proxy.accept().await.unwrap();
			let head = read_head(&mut second).await;
			let host = head
				.strip_prefix("CONNECT ")
				.and_then(|rest| rest.split(':').next())
				.unwrap()
				.to_owned();
			let place = crate::consts::transfer_hosts(&host)
				.unwrap()
				.iter()
				.position(|candidate| *candidate == host)
				.unwrap();
			assert_ne!(place, 0);
			assert_eq!(
				(pace.streams_on(Some(0)), pace.streams_on(Some(place))),
				(0, 1)
			);
			second
		};
		tokio::select! {
			biased;
			_ = sending => panic!("the proxy answers nothing"),
			second = proxying => drop(second),
		}
	}

	/// A change of the download limit alone leaves the upload pace as it was: the uploads go out
	/// under the same limit.
	#[tokio::test]
	async fn setting_the_same_upload_limit_keeps_the_upload_pace() {
		let client = single_attempt_client(ClientConfig::default());
		let pace = Arc::clone(&client.unauthed.state.upload_pace);
		let (before, _) = pace.begin(None);
		answered_after_it(&pace, Duration::from_secs(2));
		client
			.set_bandwidth_limits(None, std::num::NonZeroU32::new(1000))
			.await;
		assert!(pace.answered_after(before, MIB, None));
	}

	/// The time noted runs from the attempt's own start to its response: a server that answers
	/// 300 ms after reading the body is noted at 300 ms at least.
	#[tokio::test]
	async fn an_answer_is_timed_from_its_attempts_start() {
		let client = single_attempt_client(ClientConfig::default());
		let pace = Arc::clone(&client.unauthed.state.upload_pace);
		let delay = std::time::Duration::from_millis(300);
		let (addr, server) = serve(
			"HTTP/1.1 200 OK\r\nContent-Length: 15\r\n\r\n{\"status\":true}",
			delay,
		)
		.await;
		upload(&client, addr).await.unwrap();
		drop(client);
		server.await.unwrap();
		let took = expected(&pace, BODY_U64, 0).unwrap();
		assert!(
			took >= delay && took < std::time::Duration::from_secs(10),
			"noted {took:?}"
		);
	}
}
