use std::time::Duration;

use super::*;
use crate::consts::FULL_CHUNK_BYTES;

const FLOOR: u64 = TRANSFER_BODY_RATE_FLOOR;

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
fn a_timer_is_late_only_past_the_slack() {
	let due = Instant::now();
	assert!(!fired_late(due, due + LATE_FIRE));
	assert!(fired_late(due, due + LATE_FIRE + Duration::from_millis(1)));
}

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
mod native_timers {
	use std::pin::pin;

	use bytes::Bytes;
	use futures::StreamExt;
	use http_body::Frame;
	use reqwest::ResponseBuilderExt;

	use super::*;
	use crate::{auth::http::fetch_timeout::FetchTimeout, network::set_online};

	#[tokio::test(start_paused = true)]
	async fn a_response_within_its_deadline_is_awaited() {
		let net = TransferNet::new(None);
		let response = await_response(Duration::from_secs(120), &net, async {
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
		let response =
			await_response(Duration::from_secs(120), &net, std::future::pending::<()>()).await;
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
		let mut waiting = pin!(await_response(
			Duration::from_secs(120),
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
		clock.attempted(Some(start_before(&net, Duration::from_secs(720))));
		assert!(
			clock
				.after_failure(&net, crate::ErrorKind::Reqwest)
				.is_some()
		);
		assert!(clock.stretch() <= Duration::from_secs(240) + Duration::from_secs(1));
	}

	/// An attempt start `ago` before now, with `net` stopped for none of it.
	fn start_before(net: &TransferNet, ago: Duration) -> crate::network::AttemptStart {
		let _ = net;
		crate::network::AttemptStart::for_test(Instant::now() - ago, true, Duration::ZERO)
	}

	/// A request stopped over and over is armed again only so often.
	#[tokio::test(start_paused = true)]
	async fn a_deadline_is_armed_again_only_so_often() {
		let net = TransferNet::new(None);
		let mut waiting = pin!(await_response(
			Duration::from_secs(120),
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
