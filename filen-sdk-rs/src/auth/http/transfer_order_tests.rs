//! Transfers through the parts that order them, as a file's chunks go through them: its file
//! slot, then memory for each chunk, then each chunk's request through the retry layer and the
//! transfer gate. The server is a service answering after a pause on the paused clock.

use std::{
	collections::HashSet,
	num::{NonZeroU32, NonZeroUsize},
	pin::Pin,
	sync::{Mutex, PoisonError},
	time::Duration,
};

use futures::{StreamExt, stream::FuturesUnordered};
use tokio::sync::watch;
use tower::{ServiceBuilder, ServiceExt};

use super::{
	ClientConfig, FULL_CHUNK_BYTES, SharedClientState,
	class_limit::RequestClass,
	retry::{Replayable, RetryError, RetryMapLayer, RetryPolicy},
	tower_wasm_time::tps_budget::TpsBudget,
};
use crate::{
	fs::file::chunk::{Chunk, Way},
	network::{Pausable, PauseClock, TransferNet, polled_with_pause},
	schedule::Lane,
};

/// A chunk's request, of the transfer it belongs to.
#[derive(Clone)]
struct ChunkRequest(TransferNet);

impl Replayable for ChunkRequest {
	fn is_replay_safe(&self) -> bool {
		true
	}

	fn transfer(&self) -> Option<&TransferNet> {
		Some(&self.0)
	}

	fn rotate_host(&mut self) -> Option<&'static str> {
		None
	}
}

/// How long the server takes to answer a chunk.
const ANSWER: Duration = Duration::from_millis(100);

fn full_chunk() -> NonZeroU32 {
	NonZeroU32::new(u32::try_from(FULL_CHUNK_BYTES).expect("a chunk fits a u32")).expect("not 0")
}

/// The smallest memory budget a client takes, in chunks: with the HTTP provider, half of it must
/// hold one.
const SMALLEST: usize = if cfg!(feature = "http-provider") {
	2
} else {
	1
};

/// A client's state with `chunks` chunks of memory, `concurrency` chunks in flight and at most
/// `files` files at once.
fn state(chunks: usize, concurrency: usize, files: Option<usize>) -> SharedClientState {
	SharedClientState::new(
		ClientConfig::default()
			.with_memory_budget(chunks * FULL_CHUNK_BYTES)
			.with_concurrency(concurrency)
			.with_max_concurrent_files(files.and_then(NonZeroUsize::new)),
	)
	.expect("a valid config")
}

/// Sends `request` through the retry layer and the transfer gate of `state` to a server that
/// answers after [`ANSWER`], failing every attempt of a transfer in `failing`.
async fn send(state: &SharedClientState, request: ChunkRequest, failing: &Mutex<HashSet<u64>>) {
	let fails = |net: &TransferNet| {
		failing
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.contains(&seq_of(net))
	};
	let _ = ServiceBuilder::new()
		.layer(RetryMapLayer::new(RetryPolicy::new(TpsBudget::default())))
		.layer(state.limits.layer(RequestClass::Transfer))
		.service(tower::service_fn(|ChunkRequest(net)| async move {
			tokio::time::sleep(ANSWER).await;
			if fails(&net) {
				Err(RetryError::RetryLostTransport("the server is away"))
			} else {
				net.note_answered();
				Ok(())
			}
		}))
		.oneshot(request)
		.await;
}

/// Which transfer a test's `net` is, by the order the test started it in.
fn seq_of(net: &TransferNet) -> u64 {
	net.seq_for_test()
}

/// Moves a file of `chunks` chunks in `net`, as a writer does: its slot, then memory for each
/// chunk while the chunks before it are in flight, each chunk's memory held until it is answered.
async fn transfer(
	state: &SharedClientState,
	net: TransferNet,
	chunks: usize,
	failing: &Mutex<HashSet<u64>>,
) {
	let slot = net.file_slot(state.file_slots());
	let mut in_flight = FuturesUnordered::new();
	let mut reserved = 0;
	let mut reserve: Option<Pin<Box<_>>> = None;
	loop {
		if reserve.is_none() && reserved < chunks {
			reserve = Some(Box::pin(Chunk::reserve(
				full_chunk(),
				state,
				slot.clone(),
				net.clone(),
				Way::Up,
			)));
		}
		tokio::select! {
			biased;
			Some(()) = in_flight.next(), if !in_flight.is_empty() => {}
			chunk = async { reserve.as_mut().expect("armed").as_mut().await }, if reserve.is_some() => {
				reserve = None;
				reserved += 1;
				let request = ChunkRequest(net.clone());
				in_flight.push(async move {
					send(state, request, failing).await;
					drop(chunk);
				});
			}
			else => break,
		}
	}
}

/// Starts `count` transfers of `chunks` chunks each, one after the other, and returns the order
/// they finished in, each by the order it started in.
async fn finish_order(state: &SharedClientState, count: u64, chunks: usize) -> Vec<u64> {
	let finished = Mutex::new(Vec::new());
	let failing = Mutex::new(HashSet::new());
	let mut transfers = FuturesUnordered::new();
	for started in 0..count {
		let net = TransferNet::new(None);
		let (finished, failing) = (&finished, &failing);
		transfers.push(async move {
			transfer(state, net, chunks, failing).await;
			finished
				.lock()
				.unwrap_or_else(PoisonError::into_inner)
				.push(started);
		});
	}
	while transfers.next().await.is_some() {}
	drop(transfers);
	finished
		.into_inner()
		.unwrap_or_else(PoisonError::into_inner)
}

#[tokio::test(start_paused = true)]
async fn forty_files_on_a_small_budget_finish_in_the_order_they_started() {
	let state = state(4, 3, None);
	assert_eq!(
		finish_order(&state, 40, 3).await,
		(0..40).collect::<Vec<_>>()
	);
	assert_eq!(
		state.memory_semaphore().available_permits(),
		4 * FULL_CHUNK_BYTES
	);
}

#[tokio::test(start_paused = true)]
async fn forty_files_one_at_a_time_on_the_smallest_budget_finish_in_order() {
	let state = state(SMALLEST, 16, Some(1));
	assert_eq!(
		finish_order(&state, 40, 2).await,
		(0..40).collect::<Vec<_>>()
	);
	assert_eq!(state.file_slots().running(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_directory_of_files_at_a_limit_of_one_moves_them_one_after_the_other() {
	let state = state(4, 4, Some(1));
	let directory = TransferNet::new(None);
	let failing = Mutex::new(HashSet::new());
	let moving = Mutex::new((0usize, 0usize));
	let mut files = FuturesUnordered::new();
	for _ in 0..10 {
		let net = directory.next_file();
		let (moving, failing, state) = (&moving, &failing, &state);
		files.push(async move {
			let slot = net.file_slot(state.file_slots());
			let first =
				Chunk::reserve(full_chunk(), state, slot.clone(), net.clone(), Way::Up).await;
			{
				let mut moving = moving.lock().unwrap_or_else(PoisonError::into_inner);
				moving.0 += 1;
				moving.1 = moving.1.max(moving.0);
			}
			send(state, ChunkRequest(net.clone()), failing).await;
			drop((first, slot));
			moving.lock().unwrap_or_else(PoisonError::into_inner).0 -= 1;
		});
	}
	while files.next().await.is_some() {}
	drop(files);
	assert_eq!(
		moving.into_inner().unwrap_or_else(PoisonError::into_inner),
		(0, 1)
	);
}

#[tokio::test(start_paused = true)]
async fn a_stream_goes_ahead_of_files_and_past_a_full_limit() {
	let state = state(4, 2, Some(1));
	let failing = Mutex::new(HashSet::new());
	let bulk = TransferNet::new(None);
	let mut file = Box::pin(transfer(&state, bulk, 20, &failing));
	assert!(futures::poll!(file.as_mut()).is_pending());
	assert_eq!(state.file_slots().running(), 1);

	let stream = TransferNet::new(None).in_lane(Lane::Interactive);
	let mut read = Box::pin(transfer(&state, stream, 2, &failing));
	tokio::select! {
		() = &mut read => {}
		() = &mut file => panic!("the file finished before the stream"),
	}
	// the stream took no slot: the file still holds the only one
	assert_eq!(state.file_slots().running(), 1);
	file.await;
	assert_eq!(state.file_slots().running(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_paused_file_at_a_limit_of_one_on_the_smallest_budget_never_deadlocks() {
	let state = state(SMALLEST, 16, Some(1));
	let failing = Mutex::new(HashSet::new());
	let mut clock = PauseClock::default();
	let mut paused = Box::pin(transfer(&state, TransferNet::new(None), 3, &failing));
	let cx = &mut std::task::Context::from_waker(std::task::Waker::noop());
	assert!(polled_with_pause(&mut clock, || paused.as_mut().poll(cx)).is_pending());
	assert_eq!(state.file_slots().running(), 1);

	// the paused file holds what it took; the next takes its slot
	clock.set(true);
	let mut next = Box::pin(transfer(&state, TransferNet::new(None), 3, &failing));
	assert!(futures::poll!(next.as_mut()).is_pending());
	assert_eq!(state.file_slots().running(), 1);

	clock.set(false);
	assert_eq!(state.file_slots().running(), 2);
	let resumed = async {
		std::future::poll_fn(|cx| polled_with_pause(&mut clock, || paused.as_mut().poll(cx))).await;
	};
	futures::join!(resumed, next);
	assert_eq!(state.file_slots().running(), 0);
	assert_eq!(
		state.memory_semaphore().available_permits(),
		SMALLEST * FULL_CHUNK_BYTES
	);
}

/// Two files of a directory hold all the memory and all the transfer places between them, which
/// one alone may not.
#[tokio::test(start_paused = true)]
async fn the_files_of_a_paused_directory_give_back_all_they_hold_until_they_are_resumed() {
	const CHUNKS: usize = 8;
	let state = state(CHUNKS, CHUNKS, Some(2));
	let failing = Mutex::new(HashSet::new());
	let (pause, signal) = watch::channel(false);
	let directory = Pausable::new(
		async { TransferNet::current_for_tasks() },
		Some(signal.clone()),
	)
	.await
	.expect("a host can pause the directory");
	let mut files: FuturesUnordered<_> = (0..3)
		.map(|_| {
			let file = transfer(&state, directory.next_file(), 20, &failing);
			Pausable::draining(file, Some(signal.clone()))
		})
		.collect();
	assert!(futures::poll!(files.next()).is_pending());
	assert_eq!(state.memory_semaphore().available_permits(), 0);
	assert_eq!(state.file_slots().running(), 2);

	pause.send_replace(true);
	let paused = tokio::time::timeout(Duration::from_secs(3600), files.next()).await;
	assert!(paused.is_err(), "a paused file finished");
	assert_eq!(
		state.memory_semaphore().available_permits(),
		CHUNKS * FULL_CHUNK_BYTES
	);
	assert_eq!(state.file_slots().running(), 0);
	assert_eq!(state.file_slots().queued(), 0);
	transfer(&state, TransferNet::new(None), 20, &failing).await;

	pause.send_replace(false);
	assert_eq!(files.collect::<Vec<_>>().await.len(), 3);
	assert_eq!(state.file_slots().running(), 0);
}

#[tokio::test(start_paused = true)]
async fn files_behind_an_oldest_one_its_server_never_answers_still_finish() {
	let state = state(4, 2, None);
	let failing = Mutex::new(HashSet::new());
	let stuck = TransferNet::new(None);
	failing
		.lock()
		.unwrap_or_else(PoisonError::into_inner)
		.insert(seq_of(&stuck));
	let mut oldest = Box::pin(transfer(&state, stuck, 10, &failing));
	assert!(futures::poll!(oldest.as_mut()).is_pending());

	let others = async {
		let mut others = FuturesUnordered::new();
		for _ in 0..5 {
			others.push(transfer(&state, TransferNet::new(None), 3, &failing));
		}
		while others.next().await.is_some() {}
	};
	tokio::select! {
		() = others => {}
		() = &mut oldest => panic!("a transfer its server never answers finished"),
	}
	// it holds no more than its share while the others wait: they all finished beside it
	assert!(futures::poll!(oldest.as_mut()).is_pending());
}

/// A writer takes its slot with its first chunk's memory, and one waiting for a slot holds none.
#[tokio::test]
async fn a_writer_waiting_for_its_slot_holds_no_memory_and_moves_once_the_one_before_is_gone() {
	use futures::AsyncWriteExt;

	let client = crate::auth::test_support::offline_client();
	client.set_max_concurrent_files(NonZeroUsize::new(1));
	let file = |name: &str| {
		client
			.make_file_builder(name, filen_types::fs::Uuid::from_u128(1))
			.expect("a valid name")
	};
	let memory = client.client().state().memory_semaphore();
	let budget = memory.available_permits();
	let mut first = client.get_file_writer(file("first.bin"));
	assert_eq!(first.write(b"bytes").await.expect("written"), 5);
	assert_eq!(memory.available_permits(), budget - FULL_CHUNK_BYTES);

	let mut second = client.get_file_writer(file("second.bin"));
	let mut waiting = Box::pin(second.write(b"more"));
	assert!(futures::poll!(waiting.as_mut()).is_pending());
	assert_eq!(memory.available_permits(), budget - FULL_CHUNK_BYTES);
	assert_eq!(client.client().state().file_slots().queued(), 1);

	drop(first);
	assert_eq!(waiting.await.expect("written"), 4);
	assert_eq!(client.client().state().file_slots().running(), 1);
}

/// A chunk waiting for a place at the gate counts as a waiting request, so a transfer whose
/// requests all wait there counts as moving nothing.
#[tokio::test(start_paused = true)]
async fn a_chunk_waiting_at_the_gate_counts_as_its_transfer_waiting() {
	let state = state(4, 1, None);
	let failing = Mutex::new(HashSet::new());
	let mut first = Box::pin(send(&state, ChunkRequest(TransferNet::new(None)), &failing));
	assert!(futures::poll!(first.as_mut()).is_pending());

	let group = std::sync::Arc::new(tokio::sync::watch::Sender::new(0));
	let queued = TransferNet::in_group(None, std::sync::Arc::clone(&group));
	let mut second = Box::pin(send(&state, ChunkRequest(queued.clone()), &failing));
	assert!(futures::poll!(second.as_mut()).is_pending());
	// its request is in flight, held at the gate: it moves nothing
	assert!(queued.all_waiting());
	assert_eq!(*group.borrow(), 0);

	first.await;
	second.await;
	assert!(!queued.all_waiting());
}

/// Raising the limit while a large file moves starts a file waiting for a place at once.
#[tokio::test(start_paused = true)]
async fn raising_the_limit_mid_transfer_starts_a_waiting_file_at_once() {
	let state = state(8, 4, Some(1));
	let failing = Mutex::new(HashSet::new());
	let mut large = Box::pin(transfer(&state, TransferNet::new(None), 40, &failing));
	assert!(futures::poll!(large.as_mut()).is_pending());
	let mut small = Box::pin(transfer(&state, TransferNet::new(None), 1, &failing));
	assert!(futures::poll!(small.as_mut()).is_pending());
	assert_eq!(state.file_slots().queued(), 1);

	state.set_max_concurrent_files(NonZeroUsize::new(2));
	assert_eq!(state.file_slots().running(), 2);
	tokio::select! {
		() = &mut small => {}
		() = &mut large => panic!("the large file finished before the one let go"),
	}
	large.await;
}

/// The kilobytes a full chunk is paced for, and the time they take at [`PACED_KBPS`].
const PACED_KBPS: u32 = 100;
fn full_chunk_pace() -> Duration {
	let kilobytes = u64::try_from(FULL_CHUNK_BYTES.div_ceil(1024)).expect("small");
	Duration::from_millis(kilobytes * 1000 / u64::from(PACED_KBPS))
}

/// A client's state pacing a file's chunks whole at [`PACED_KBPS`] both ways, as on the web.
fn paced_state() -> SharedClientState {
	let mut state = SharedClientState::new(
		ClientConfig::default()
			.with_memory_budget(8 * FULL_CHUNK_BYTES)
			.with_upload(NonZeroU32::new(PACED_KBPS))
			.with_download(NonZeroU32::new(PACED_KBPS)),
	)
	.expect("a valid config");
	state.paces_whole_chunks = true;
	state
}

/// How long `fut` took on the paused clock.
async fn took(fut: impl Future) -> Duration {
	let start = tokio::time::Instant::now();
	fut.await;
	start.elapsed()
}

/// A chunk reserved was paced before its memory was taken, and its use costs nothing more; the
/// next chunk waits for it.
#[tokio::test(start_paused = true)]
async fn a_downloads_reserved_chunk_is_paced_once_before_its_memory() {
	let state = paced_state();
	let file = TransferNet::new(None);
	let mut first = Chunk::reserve(full_chunk(), &state, None, file.clone(), Way::Down).await;
	let cost = u64::try_from(FULL_CHUNK_BYTES).expect("small");
	assert_eq!(
		took(state.settle_chunk(Way::Down, first.take_paid(), cost)).await,
		Duration::ZERO
	);
	let next = took(Chunk::reserve(full_chunk(), &state, None, file, Way::Down)).await;
	assert_eq!(next, full_chunk_pace());
}

/// A chunk used again, or taken at once, owes its whole pace as it goes.
#[tokio::test(start_paused = true)]
async fn a_recycled_or_eagerly_taken_chunk_is_paced_as_it_goes() {
	let state = paced_state();
	let file = TransferNet::new(None);
	let cost = u64::try_from(FULL_CHUNK_BYTES).expect("small");
	let mut reserved = Chunk::reserve(full_chunk(), &state, None, file.clone(), Way::Down).await;
	state
		.settle_chunk(Way::Down, reserved.take_paid(), cost)
		.await;
	// used again: nothing was taken ahead for this use
	assert_eq!(
		took(state.settle_chunk(Way::Down, reserved.take_paid(), cost)).await,
		full_chunk_pace()
	);
	let mut eager = Chunk::try_acquire(full_chunk(), &state, file.priority()).expect("free memory");
	assert_eq!(
		took(state.settle_chunk(Way::Down, eager.take_paid(), cost)).await,
		full_chunk_pace()
	);
}

/// An upload's short last chunk, reserved as a full one, gives the difference back: the next
/// chunk waits only for what was sent.
#[tokio::test(start_paused = true)]
async fn an_uploads_short_last_chunk_pays_only_what_it_sends() {
	let state = paced_state();
	let file = TransferNet::new(None);
	let mut last = Chunk::reserve(full_chunk(), &state, None, file.clone(), Way::Up).await;
	// 100 kilobytes sent of the 1025 paid
	state
		.settle_chunk(Way::Up, last.take_paid(), 100 * 1024)
		.await;
	let next = took(Chunk::reserve(full_chunk(), &state, None, file, Way::Up)).await;
	assert_eq!(next, Duration::from_secs(1));
}

/// A zip's entries' first chunks are paced as any chunk of a file.
#[tokio::test(start_paused = true)]
async fn a_files_first_chunk_is_paced() {
	let mut client = crate::auth::unauth::UnauthClient::from_config(ClientConfig::default())
		.expect("a valid config");
	client.state = paced_state();
	let file = TransferNet::new(None);
	let first = file
		.clone()
		.scope(crate::fs::file::read::first_chunk_reservation(
			&client,
			full_chunk(),
		));
	assert_eq!(took(first).await, Duration::ZERO);
	let second = file.scope(crate::fs::file::read::first_chunk_reservation(
		&client,
		full_chunk(),
	));
	assert_eq!(took(second).await, full_chunk_pace());
}

/// A chunk reserved while no limit was set took nothing: once a limit is set, its use pays.
#[tokio::test(start_paused = true)]
async fn a_chunk_reserved_without_a_limit_pays_once_one_is_set() {
	let state = paced_state();
	state
		.download_limiter
		.limiter
		.change_rate_per_sec(None)
		.await;
	let file = TransferNet::new(None);
	let mut chunk = Chunk::reserve(full_chunk(), &state, None, file.clone(), Way::Down).await;
	state
		.download_limiter
		.limiter
		.change_rate_per_sec(NonZeroU32::new(PACED_KBPS))
		.await;
	let cost = u64::try_from(FULL_CHUNK_BYTES).expect("small");
	// the new limiter starts with a second's worth taken, as any
	assert_eq!(
		took(state.settle_chunk(Way::Down, chunk.take_paid(), cost)).await,
		Duration::ZERO
	);
	let after = took(Chunk::reserve(full_chunk(), &state, None, file, Way::Down)).await;
	assert_eq!(after, full_chunk_pace());
}

/// A change of the rate while a chunk paid ahead is not yet settled charges it once: the new
/// limiter took over what was paid as owed, and the use paces only a shortfall.
#[tokio::test(start_paused = true)]
async fn a_rate_change_before_a_paid_chunk_is_used_charges_it_once() {
	let state = paced_state();
	let file = TransferNet::new(None);
	let mut chunk = Chunk::reserve(full_chunk(), &state, None, file.clone(), Way::Down).await;
	state
		.download_limiter
		.limiter
		.change_paced_rate_per_sec(NonZeroU32::new(2 * PACED_KBPS))
		.await;
	let cost = u64::try_from(FULL_CHUNK_BYTES).expect("small");
	assert_eq!(
		took(state.settle_chunk(Way::Down, chunk.take_paid(), cost)).await,
		Duration::ZERO
	);
	// what the chunk paid, owed at twice the rate: half its pace
	let next = took(Chunk::reserve(full_chunk(), &state, None, file, Way::Down)).await;
	assert_eq!(next, full_chunk_pace() / 2);
}

/// A chunk paid ahead and dropped unused gives what it paid back: the next chunk waits no more
/// than if it had never been taken.
#[tokio::test(start_paused = true)]
async fn a_paid_chunk_dropped_unused_gives_its_pace_back() {
	let state = paced_state();
	let file = TransferNet::new(None);
	let unused = Chunk::reserve(full_chunk(), &state, None, file.clone(), Way::Down).await;
	drop(unused);
	let next = took(Chunk::reserve(full_chunk(), &state, None, file, Way::Down)).await;
	assert_eq!(next, Duration::ZERO);
}

/// A paid chunk taken apart and put together again before its use is charged once: what it paid
/// ahead is given back, and the use pays in full.
#[tokio::test(start_paused = true)]
async fn a_paid_chunk_taken_apart_and_rebuilt_is_charged_once() {
	let state = paced_state();
	let file = TransferNet::new(None);
	let chunk = Chunk::reserve(full_chunk(), &state, None, file.clone(), Way::Up).await;
	let (data, permit) = chunk.into_parts();
	let mut rebuilt = Chunk::from_parts(data, permit);
	let cost = u64::try_from(FULL_CHUNK_BYTES).expect("small");
	assert_eq!(
		took(state.settle_chunk(Way::Up, rebuilt.take_paid(), cost)).await,
		Duration::ZERO
	);
	let next = took(Chunk::reserve(full_chunk(), &state, None, file, Way::Up)).await;
	assert_eq!(next, full_chunk_pace());
}
