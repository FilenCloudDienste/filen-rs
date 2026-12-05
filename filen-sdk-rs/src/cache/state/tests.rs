use super::*;
use crate::auth::http::msgpack_stream::{ListingBatch, ListingSink};
use crate::auth::unauth::test_support::offline_client;
use crate::cache::sql::columns::{
	COUNT, FILES_SIZE, ITEM_EXISTS, ITEMS_CONTENT_HASH, ITEMS_ID, ITEMS_UUID, PRAGMA_CACHE_SIZE,
	PRAGMA_FREELIST_COUNT, PRAGMA_MMAP_SIZE, PRAGMA_SYNCHRONOUS, PRAGMA_TEMP_STORE,
};
use crate::cache::sql::diff::StagedItem;
use crate::cache::test_support::rewrite_behind_sqlite;
use crate::fs::categories::collect::ListingDecrypter;
use crate::fs::{
	dir::meta::{DecryptedDirectoryMeta, DirectoryMeta},
	file::meta::{DecryptedFileMeta, FileMeta},
};
use crate::socket::{DecryptedDriveEvent, FolderRestore, FolderSubCreated};
use chrono::DateTime;
use filen_types::{api::v3::dir::color::DirColor, crypto::EncryptedString, fs::ParentUuid};
use futures::executor::block_on;
use rusqlite::functions::FunctionFlags;
use stage::{ListingFailed, StageSink, StageWrite};
use std::borrow::Cow;
use tokio::sync::mpsc::error::TryRecvError;

/// Unit constructors have no resync deps, so these futures never touch the network — a minimal
/// current-thread runtime suffices.
fn drive<F: Future>(fut: F) -> F::Output {
	tokio::runtime::Builder::new_current_thread()
		.build()
		.unwrap()
		.block_on(fut)
}

/// A request to catch up as the safety net asks: a recent catch-up answers it.
fn recent(ack: CatchUpAck) -> CatchUpRequest {
	CatchUpRequest {
		wants: CatchUp::Recent,
		ack,
	}
}

fn item_count(state: &CacheState) -> i64 {
	state
		.db
		.query_row("SELECT COUNT(*) AS count FROM items", [], |row| {
			row.get(COUNT)
		})
		.unwrap()
}

/// A `FrontierAdvance` is persisted as a `NoOp` marker and applied by the drain: it moves
/// the watermark past a non-cacheable drive event but must never mutate `items`.
#[test]
fn frontier_advance_advances_watermark_without_mutating_items() {
	let mut state = CacheState::new_in_memory();
	let before = item_count(&state);

	state.drain_pending(Some(CacheThreadEvent::Socket(
		CacheEventMaybeDecrypted::FrontierAdvance { id: 42 },
	)));

	assert_eq!(
		item_count(&state),
		before,
		"FrontierAdvance must not mutate items"
	);
	assert_eq!(
		state.watermark().unwrap(),
		Some(42),
		"FrontierAdvance advances the watermark"
	);
}

/// A malformed drive event (unknown kind or undecryptable payload upstream) carries only its id;
/// the cache must map it to a `FrontierAdvance` marker so the watermark passes it without a gap.
#[test]
fn drive_malformed_event_maps_to_frontier_advance() {
	use crate::socket::DecryptedSocketEvent;

	let socket_event = DecryptedSocketEvent::DriveMalformed {
		drive_message_id: 99,
	};

	match CacheEventMaybeDecrypted::from_decrypted_event(&socket_event) {
		Some(CacheEventMaybeDecrypted::FrontierAdvance { id: 99 }) => {}
		other => panic!("expected a FrontierAdvance {{ id: 99 }}, got {other:?}"),
	}
}

/// A socket reconnect must NOT be dropped: it maps to a resync signal so the disconnect-window
/// gap is closed. `AuthSuccess` must not be dropped either — it is the subscription-established
/// signal the DEFERRED startup gap-check waits on. A failed auth establishes nothing, so it stays
/// unmapped.
#[test]
fn reconnecting_maps_to_resync_signal_auth_success_to_connected() {
	use crate::socket::DecryptedSocketEvent;

	assert!(matches!(
		CacheEventMaybeDecrypted::from_decrypted_event(&DecryptedSocketEvent::Reconnecting),
		Some(CacheEventMaybeDecrypted::ResyncSignal)
	));
	assert!(
		matches!(
			CacheEventMaybeDecrypted::from_decrypted_event(&DecryptedSocketEvent::AuthSuccess),
			Some(CacheEventMaybeDecrypted::Connected)
		),
		"AuthSuccess is the signal the deferred startup gap-check waits on; dropping it strands \
		 the check forever"
	);
	assert!(
		CacheEventMaybeDecrypted::from_decrypted_event(&DecryptedSocketEvent::AuthFailed).is_none()
	);
}

/// A disconnect owes a gap-check of its window, but NOT now: it waits for the next subscription,
/// as a check read while the socket is still down misses every change that lands before the socket
/// is back. Nor does it touch the durable `needs_resync` flag — a disconnect is a suspicion, not an
/// observed hole, so it must not force a resync.
#[test]
fn a_disconnect_owes_a_gap_check_at_the_next_subscription_without_durable_flag() {
	let mut state = CacheState::new_in_memory();
	state.gap_check = GapCheck::Done;

	state.drain_pending(Some(CacheThreadEvent::Socket(
		CacheEventMaybeDecrypted::ResyncSignal,
	)));

	assert_eq!(
		state.gap_check,
		GapCheck::AwaitingSubscription,
		"a disconnect owes a check, read once the socket subscribes again"
	);
	assert!(
		!state.needs_resync().unwrap(),
		"a disconnect is a suspicion, not an observed hole — it must NOT set the durable flag"
	);

	state.drain_pending(Some(CacheThreadEvent::Socket(
		CacheEventMaybeDecrypted::Connected,
	)));
	assert_eq!(
		state.gap_check,
		GapCheck::Due,
		"the reconnect releases exactly one gap-check of the window"
	);
}

/// A reconnect storm (several disconnects and reconnects in one drain) owes ONE gap-check, and
/// only if the last thing in it is a subscription: a disconnect after it leaves the check waiting
/// for the next one.
#[test]
fn a_reconnect_storm_owes_one_gap_check_after_its_last_subscription() {
	let (mut state, producer) = CacheState::new_in_memory_with_producer();
	state.gap_check = GapCheck::Done;
	for _ in 0..3 {
		for event in [
			CacheEventMaybeDecrypted::ResyncSignal,
			CacheEventMaybeDecrypted::Connected,
		] {
			producer
				.events
				.try_send(CacheThreadEvent::Socket(event))
				.unwrap();
		}
	}
	state.drain_pending(None);
	assert_eq!(state.gap_check, GapCheck::Due);
	assert!(!state.needs_resync().unwrap());

	for event in [
		CacheEventMaybeDecrypted::Connected,
		CacheEventMaybeDecrypted::ResyncSignal,
	] {
		producer
			.events
			.try_send(CacheThreadEvent::Socket(event))
			.unwrap();
	}
	state.drain_pending(None);
	assert_eq!(
		state.gap_check,
		GapCheck::AwaitingSubscription,
		"the socket went down again: the check waits for the subscription after it"
	);
}

/// A drain with neither a disconnect nor a subscription owes no gap-check.
#[test]
fn drain_without_reconnect_owes_no_gap_check() {
	let mut state = CacheState::new_in_memory();
	state.gap_check = GapCheck::Done;
	state.drain_pending(Some(CacheThreadEvent::Socket(
		CacheEventMaybeDecrypted::FrontierAdvance { id: 7 },
	)));
	assert_eq!(state.gap_check, GapCheck::Done);
}

/// The cache's socket callback records whether its listener is live from the socket's own events,
/// as they arrive: live from an `authSuccess`, not live from a disconnect, a refused
/// authentication or the listener's removal, and untouched by anything else. A cache whose socket
/// never connects reads as not live from the start.
#[test]
fn the_socket_callback_records_whether_the_listener_is_live() {
	let reach = ResyncReach::default();
	assert!(!reach.live(), "not live before any connection");
	let mut liveness = reach.liveness();

	note_liveness(&reach, &DecryptedSocketEvent::AuthSuccess);
	assert!(reach.live());
	assert!(liveness.has_changed().unwrap(), "a change is heard");
	liveness.mark_unchanged();

	note_liveness(&reach, &DecryptedSocketEvent::AuthSuccess);
	assert!(
		!liveness.has_changed().unwrap(),
		"a replayed authSuccess wakes nobody"
	);
	note_liveness(
		&reach,
		&DecryptedSocketEvent::DriveMalformed {
			drive_message_id: 3,
		},
	);
	assert!(reach.live(), "a drive event says nothing about liveness");

	for down in [
		DecryptedSocketEvent::Reconnecting,
		DecryptedSocketEvent::AuthFailed,
		DecryptedSocketEvent::Unsubscribed,
	] {
		note_liveness(&reach, &DecryptedSocketEvent::AuthSuccess);
		note_liveness(&reach, &down);
		assert!(!reach.live(), "{down:?}");
	}
}

/// Requests to catch up that queue together are answered by ONE gap-check, and each with what it
/// found: here the server could not be reached, so every asker gets the transport failure of the
/// read of the remote drive id — the request a catch-up sends before anything else.
#[tokio::test(start_paused = true)]
async fn queued_catch_ups_are_answered_by_one_gap_check() {
	let (mut state, _producer) = CacheState::new_in_memory_with_producer();
	state.set_test_resync_client(Arc::new(offline_client()));
	let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
	state.catch_ups = Some(receiver);
	let mut answers = Vec::new();
	for _ in 0..3 {
		let (ack, answer) = tokio::sync::oneshot::channel();
		sender.send(recent(ack)).unwrap();
		answers.push(answer);
	}

	let first = state.catch_ups.as_mut().unwrap().recv().await.unwrap();
	state.catch_up(first).await;

	assert!(
		state.catch_ups.as_mut().unwrap().try_recv().is_err(),
		"the queued requests were taken with the first"
	);
	for mut answer in answers {
		let failure = answer
			.try_recv()
			.expect("every request is answered")
			.expect_err("the server was not reached");
		assert_eq!(failure.kind(), ErrorKind::Reqwest, "{failure}");
		assert!(
			failure
				.to_string()
				.contains(filen_types::api::v3::message_ids::ENDPOINT),
			"the gap-check's read of the remote drive id: {failure}"
		);
	}
	assert_eq!(
		state.gap_check,
		GapCheck::AwaitingSubscription,
		"a catch-up leaves the subscription's own check owed"
	);
}

/// A gap-check that could not read the remote drive id fails the catch-up even when the cache
/// keeps no failure for it: here the socket connects while the read is in flight, so `reach`
/// drops the transport failure as one the connection resolved — and so it does an API error,
/// which is the server answering. A catch-up answered from `reach` alone would have told the pass
/// it was current.
#[cfg(feature = "sync-engine")]
#[tokio::test]
async fn a_catch_up_whose_gap_check_failed_fails_though_reach_keeps_nothing() {
	use std::sync::atomic::Ordering;

	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let client = crate::auth::unauth::test_support::client_via_proxy(
		crate::auth::http::ClientConfig::default(),
		listener.local_addr().unwrap(),
	);
	let connections = Arc::clone(client.unauthed().state().socket_connections());
	let proxy = tokio::spawn(async move {
		loop {
			let (stream, _) = listener.accept().await.unwrap();
			// The socket connects while the request is in flight; the request then fails.
			connections.fetch_add(1, Ordering::SeqCst);
			drop(stream);
		}
	});
	let (mut state, _producer) = CacheState::new_in_memory_with_producer();
	state.set_test_resync_client(Arc::new(client));

	let (ack, mut answer) = tokio::sync::oneshot::channel();
	state.catch_up(recent(ack)).await;
	proxy.abort();

	assert!(
		state.reach.unreachable().is_none(),
		"reach keeps no failure the socket's connection resolved"
	);
	let failure = answer
		.try_recv()
		.expect("the request is answered")
		.expect_err("the gap-check did not read the remote drive id");
	assert!(
		failure
			.to_string()
			.contains(filen_types::api::v3::message_ids::ENDPOINT),
		"the gap-check's read of the remote drive id: {failure}"
	);
	assert!(
		state.caught_up_at.is_none(),
		"a failed catch-up answers none after it"
	);
}

/// A catch-up that reached the server answers every catch-up after it for [`CATCH_UP_REUSE`],
/// with nothing read: N pairs' safety nets asking on their own clocks cost one gap-check, and at
/// most one relist of every root, per window. After the window, or with a hole flagged since, a
/// catch-up reads the server again.
#[tokio::test(start_paused = true)]
async fn a_catch_up_answers_those_after_it_for_a_window() {
	let (mut state, _producer) = CacheState::new_in_memory_with_producer();
	// No client: the gap-check reads nothing and the catch-up succeeds.
	let (ack, mut answer) = tokio::sync::oneshot::channel();
	state.catch_up(recent(ack)).await;
	answer.try_recv().unwrap().unwrap();
	assert!(
		state.caught_up_at.is_some(),
		"a catch-up that worked is kept"
	);

	// From here any read fails at once: a catch-up that succeeds read nothing.
	state.set_test_resync_client(Arc::new(offline_client()));
	for _ in 0..5 {
		tokio::time::advance(CATCH_UP_REUSE / 10).await;
		let (ack, mut answer) = tokio::sync::oneshot::channel();
		state.catch_up(recent(ack)).await;
		answer
			.try_recv()
			.expect("the request is answered")
			.expect("answered by the catch-up before it, with nothing read");
	}

	tokio::time::advance(CATCH_UP_REUSE / 2).await;
	let (ack, mut answer) = tokio::sync::oneshot::channel();
	state.catch_up(recent(ack)).await;
	let failure = answer
		.try_recv()
		.unwrap()
		.expect_err("past the window the catch-up reads the server");
	assert_eq!(failure.kind(), ErrorKind::Reqwest, "{failure}");

	state.caught_up_at = Some(TimerInstant::now());
	state.mark_needs_resync().unwrap();
	let (ack, mut answer) = tokio::sync::oneshot::channel();
	state.catch_up(recent(ack)).await;
	answer
		.try_recv()
		.unwrap()
		.expect_err("a hole flagged since is read for, inside the window too");
}

/// A catch-up for a pass a caller asked for ("sync now") reads the server inside the window too,
/// and so do the safety net's queued with it: the latest catch-up may predate the change the
/// caller is syncing for.
#[tokio::test(start_paused = true)]
async fn a_catch_up_for_a_requested_pass_reads_the_server_inside_the_window() {
	let (mut state, _producer) = CacheState::new_in_memory_with_producer();
	let (ack, mut answer) = tokio::sync::oneshot::channel();
	state.catch_up(recent(ack)).await;
	answer.try_recv().unwrap().unwrap();

	// From here any read fails at once: a catch-up that fails read the server.
	state.set_test_resync_client(Arc::new(offline_client()));
	tokio::time::advance(CATCH_UP_REUSE / 10).await;
	let (ack, mut answer) = tokio::sync::oneshot::channel();
	state
		.catch_up(CatchUpRequest {
			wants: CatchUp::Now,
			ack,
		})
		.await;
	let failure = answer
		.try_recv()
		.unwrap()
		.expect_err("a requested pass's catch-up reads the server");
	assert_eq!(failure.kind(), ErrorKind::Reqwest, "{failure}");

	state.caught_up_at = Some(TimerInstant::now());
	let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
	state.catch_ups = Some(receiver);
	let (ack, mut safety_net) = tokio::sync::oneshot::channel();
	let first = recent(ack);
	let (ack, mut requested) = tokio::sync::oneshot::channel();
	sender
		.send(CatchUpRequest {
			wants: CatchUp::Now,
			ack,
		})
		.unwrap();
	state.catch_up(first).await;
	for answer in [&mut safety_net, &mut requested] {
		answer
			.try_recv()
			.unwrap()
			.expect_err("one request wanting the server read now reads it for all");
	}
}

/// The run loop runs the gap-check a disconnect owes at its top once the socket subscribes again:
/// a `ResyncSignal` then a `Connected` reach the worker, and it reads the remote drive id (here
/// failing against an offline client, which `reach` then records).
#[tokio::test]
async fn run_gap_checks_at_the_subscription_after_a_disconnect() {
	let (mut state, producer) = CacheState::new_in_memory_with_producer();
	state.set_test_resync_client(Arc::new(offline_client()));
	state.gap_check = GapCheck::Done;
	let reach = Arc::clone(&state.reach);
	let worker = tokio::spawn(state.run());

	for event in [
		CacheEventMaybeDecrypted::ResyncSignal,
		CacheEventMaybeDecrypted::Connected,
	] {
		producer
			.events
			.try_send(CacheThreadEvent::Socket(event))
			.unwrap();
	}
	let failure = tokio::time::timeout(Duration::from_secs(30), async {
		loop {
			if let Some(failure) = reach.unreachable() {
				return failure;
			}
			tokio::time::sleep(Duration::from_millis(10)).await;
		}
	})
	.await
	.expect("the run loop never ran the gap-check");
	assert!(
		failure
			.to_string()
			.contains(filen_types::api::v3::message_ids::ENDPOINT),
		"the gap-check's read of the remote drive id: {failure}"
	);

	drop(producer);
	worker.await.unwrap();
}

/// A stop — the worker's last handle gone, or `flush_cache` — ends a resync listing under the drive
/// lock where it stands and lets the lock go, so its release is sent while the worker settles its
/// releases on the way out, instead of after a listing nothing will use: a host quitting
/// meanwhile would leave the lease standing for its TTL. Until then the listing goes on. Here the
/// proxy never answers the listing's read of the drive id, so only the stop ends it.
#[cfg(feature = "sync-engine")]
#[tokio::test]
async fn a_stop_ends_a_listing_under_the_drive_lock_and_releases_the_lock() {
	use crate::auth::http::{ClientConfig, test_support::GATEWAY_CONNECT};

	let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let client = Arc::new(crate::auth::unauth::test_support::client_via_proxy(
		ClientConfig::default(),
		proxy.local_addr().unwrap(),
	));
	let (seen, mut connects) = tokio::sync::mpsc::unbounded_channel();
	// Every request is held unanswered: the listing hangs, and the release stays pending.
	let proxy = tokio::spawn(async move {
		let mut held = Vec::new();
		loop {
			let (mut socket, _) = proxy.accept().await.unwrap();
			let _ = seen.send(crate::auth::http::test_support::read_head(&mut socket).await);
			held.push(socket);
		}
	});
	// The drive lock the resync takes, already held in this process: the resync shares it and
	// asks the server nothing for it.
	let lock = Arc::new(crate::sync::lock::test_support::test_lock_on(
		client.arc_client(),
		None,
	));
	*client.drive_lock.write().await = Some(Arc::downgrade(&lock));
	let (mut state, _producer) = CacheState::new_in_memory_with_producer();
	state.set_test_resync_client(Arc::clone(&client));
	let (stop, stop_receiver) = tokio::sync::watch::channel(false);
	state.stop = Some(stop_receiver);
	let resync = tokio::spawn(async move {
		state.run_resync().await.unwrap();
		state
	});

	let wait = Duration::from_secs(10);
	let first = tokio::time::timeout(wait, connects.recv())
		.await
		.expect("the listing reads the drive id under the lock")
		.unwrap();
	assert!(first.starts_with(GATEWAY_CONNECT), "{first}");
	// The resync now holds the only reference: dropping it releases the lease.
	drop(lock);
	tokio::time::sleep(Duration::from_millis(200)).await;
	assert!(!resync.is_finished(), "the listing goes on until a stop");
	assert!(connects.try_recv().is_err(), "and holds the lock");
	assert!(
		client
			.client()
			.pending_lock_releases
			.settle(Duration::ZERO)
			.await
	);

	stop.send_replace(true);
	let state = tokio::time::timeout(wait, resync)
		.await
		.expect("the stop ends the listing")
		.unwrap();
	let release = tokio::time::timeout(
		crate::sync::lock::LOCK_RELEASE_SETTLE_BOUND,
		connects.recv(),
	)
	.await
	.expect("the lock's release is sent within the bound")
	.unwrap();
	assert!(release.starts_with(GATEWAY_CONNECT), "{release}");
	assert!(
		!client
			.client()
			.pending_lock_releases
			.settle(Duration::ZERO)
			.await,
		"counted in the releases the worker settles before it exits"
	);
	assert!(
		state.needs_resync().unwrap(),
		"nothing listed is committed, and the next worker resyncs"
	);
	assert!(state.stopping());
	proxy.abort();
}

/// A catch-up whose asker has gone is dropped unanswered, and the worker carries on.
#[tokio::test]
async fn a_catch_up_whose_asker_has_gone_is_dropped() {
	let mut state = CacheState::new_in_memory();
	let (ack, answer) = tokio::sync::oneshot::channel();
	drop(answer);
	state.catch_up(recent(ack)).await;
	assert!(!state.needs_resync().unwrap());
}

/// The startup gap-check is DEFERRED, not run at boot: draining the persisted backlog the way
/// `run` does must leave it `AwaitingSubscription`, so the run loop's top-of-loop check does not
/// fire. Reading the remote drive id before the socket subscribes is exactly the race the deferral
/// exists to remove — a change landing between that read and the first subscription would be in
/// neither the check nor the live stream.
#[test]
fn startup_drain_leaves_the_gap_check_awaiting_the_subscription() {
	let (mut state, producer) = CacheState::new_in_memory_with_producer();
	assert_eq!(
		state.gap_check,
		GapCheck::AwaitingSubscription,
		"a fresh worker owes a gap-check but must not run it yet"
	);

	// Everything a boot drain might see EXCEPT a subscription: a persisted-backlog event and a
	// reconnect. Neither means "the socket is subscribed", so neither may release the check.
	producer
		.events
		.try_send(CacheThreadEvent::Socket(
			CacheEventMaybeDecrypted::FrontierAdvance { id: 7 },
		))
		.unwrap();
	producer
		.events
		.try_send(CacheThreadEvent::Socket(
			CacheEventMaybeDecrypted::ResyncSignal,
		))
		.unwrap();

	state.drain_pending(None);

	assert_eq!(
		state.gap_check,
		GapCheck::AwaitingSubscription,
		"only a live subscription may release the startup check — a disconnect signal is a \
		 different trigger and must not stand in for one"
	);
}

/// The first `Connected` releases the deferred check: the run loop then owes exactly ONE
/// gap-check, taken with the subscription already live.
#[test]
fn first_connected_signal_arms_exactly_one_gap_check() {
	let (mut state, producer) = CacheState::new_in_memory_with_producer();

	// A burst of connects in one drain (a replayed authSuccess racing a promotion) still owes one.
	for _ in 0..3 {
		producer
			.events
			.try_send(CacheThreadEvent::Socket(
				CacheEventMaybeDecrypted::Connected,
			))
			.unwrap();
	}

	state.drain_pending(None);

	assert_eq!(
		state.gap_check,
		GapCheck::Due,
		"the first subscription arms the deferred startup gap-check"
	);
	assert!(
		!state.needs_resync().unwrap(),
		"arming the check is a suspicion at most — it must not set the durable resync flag"
	);
}

/// A LATER `Connected` with no disconnect before it (a replayed `authSuccess`) is a no-op for the
/// gap-check: it ran once and stays `Done`. Only a disconnect owes another, and re-arming here would
/// run a redundant check on every replay.
#[test]
fn second_connected_signal_does_not_rearm_the_gap_check() {
	let mut state = CacheState::new_in_memory();

	state.drain_pending(Some(CacheThreadEvent::Socket(
		CacheEventMaybeDecrypted::Connected,
	)));
	assert_eq!(state.gap_check, GapCheck::Due);

	// What the run loop does when it takes the deferred check.
	state.gap_check = GapCheck::Done;

	state.drain_pending(Some(CacheThreadEvent::Socket(
		CacheEventMaybeDecrypted::Connected,
	)));

	assert_eq!(
		state.gap_check,
		GapCheck::Done,
		"a second subscription must not re-arm the startup check"
	);
}

/// a `FileMove` whose new parent is a non-navigable virtual container (here `Links`)
/// takes the file out of the synced tree, so it must convert to `FileEvent::Removed` rather than
/// failing conversion (which would make it a frontier-advance-only event and leave a stale row).
#[test]
fn file_move_to_virtual_parent_becomes_removed() {
	use std::borrow::Cow;

	use crate::{
		crypto::file::FileKey,
		fs::file::meta::{DecryptedFileMeta, FileMeta},
		io::RemoteFile,
		socket::{DecryptedDriveEvent, DecryptedSocketEvent, FileMove},
	};
	use chrono::Utc;
	use filen_types::{
		auth::FileEncryptionVersion,
		fs::{ParentUuid, StableUuid},
	};

	let expected = Uuid::new_v4();
	let file = RemoteFile {
		uuid: expected,
		stable_uuid: StableUuid::new_for_test(expected),
		parent: ParentUuid::Links,
		size: 10,
		favorited: false,
		region: "de-1".to_string(),
		bucket: "bucket-a".to_string(),
		timestamp: Utc::now(),
		chunks: 1,
		meta: FileMeta::Decoded(DecryptedFileMeta {
			name: Cow::Borrowed("moved.txt"),
			size: 10,
			mime: Cow::Borrowed("text/plain"),
			key: FileKey::from_str_with_version(&"a".repeat(64), FileEncryptionVersion::V3)
				.unwrap(),
			last_modified: Utc::now(),
			created: None,
			hash: None,
		}),
	};
	let socket_event = DecryptedSocketEvent::Drive {
		inner: DecryptedDriveEvent::FileMove(FileMove(file)),
		drive_message_id: 5,
	};

	match CacheEventMaybeDecrypted::from_decrypted_event(&socket_event) {
		Some(CacheEventMaybeDecrypted::Decrypted(CacheEvent {
			id: Some(5),
			event: CacheEventType::File(FileEvent::Removed(removed)),
		})) => assert_eq!(removed, expected),
		other => panic!("expected a File(Removed) event, got {other:?}"),
	}
}

/// Symmetric to the file case: a `FolderMove` whose new parent is a non-navigable virtual container
/// (`Links`) leaves the synced tree, so it must convert to `DirEvent::Removed` — otherwise a stale
/// subtree (including any nested sync root) would be left behind.
#[test]
fn folder_move_to_virtual_parent_becomes_removed() {
	use std::borrow::Cow;

	use crate::{
		fs::dir::meta::{DecryptedDirectoryMeta, DirectoryMeta},
		io::RemoteDirectory,
		socket::{DecryptedDriveEvent, DecryptedSocketEvent, FolderMove},
	};
	use chrono::Utc;
	use filen_types::{api::v3::dir::color::DirColor, fs::ParentUuid};

	let expected = Uuid::new_v4();
	let dir = RemoteDirectory::from_meta(
		expected,
		ParentUuid::Links, // moved into a virtual container
		DirColor::Default,
		false,
		Utc::now(),
		DirectoryMeta::Decoded(DecryptedDirectoryMeta {
			name: Cow::Borrowed("moved-folder"),
			created: None,
		}),
	);
	let socket_event = DecryptedSocketEvent::Drive {
		inner: DecryptedDriveEvent::FolderMove(FolderMove(dir)),
		drive_message_id: 7,
	};

	match CacheEventMaybeDecrypted::from_decrypted_event(&socket_event) {
		Some(CacheEventMaybeDecrypted::Decrypted(CacheEvent {
			id: Some(7),
			event: CacheEventType::Dir(DirEvent::Removed(removed)),
		})) => assert_eq!(removed, expected),
		other => panic!("expected a Dir(Removed) event, got {other:?}"),
	}
}

/// A `folderRestore` converts to `Restored` and a `folderSubCreated` to `New`: the trash cascaded
/// a restored folder's contents out of the cache, while a new folder has none to miss.
#[test]
fn folder_restore_converts_to_restored_and_folder_sub_created_to_new() {
	let dir = |uuid: u128| {
		RemoteDirectory::from_meta(
			Uuid::from_u128(uuid),
			ParentUuid::Uuid(Uuid::from_u128(1)),
			DirColor::Default,
			false,
			DateTime::from_timestamp_millis(1_700_000_000_000).expect("valid timestamp"),
			DirectoryMeta::Decoded(DecryptedDirectoryMeta {
				name: Cow::Borrowed("folder"),
				created: None,
			}),
		)
	};
	let restored = DecryptedSocketEvent::Drive {
		inner: DecryptedDriveEvent::FolderRestore(FolderRestore(dir(2))),
		drive_message_id: 7,
	};
	let created = DecryptedSocketEvent::Drive {
		inner: DecryptedDriveEvent::FolderSubCreated(FolderSubCreated(dir(3))),
		drive_message_id: 8,
	};

	match CacheEventMaybeDecrypted::from_decrypted_event(&restored) {
		Some(CacheEventMaybeDecrypted::Decrypted(CacheEvent {
			id: Some(7),
			event: CacheEventType::Dir(DirEvent::Restored(dir)),
		})) => assert_eq!(dir.uuid, Uuid::from_u128(2)),
		other => panic!("expected a Dir(Restored) event, got {other:?}"),
	}
	match CacheEventMaybeDecrypted::from_decrypted_event(&created) {
		Some(CacheEventMaybeDecrypted::Decrypted(CacheEvent {
			id: Some(8),
			event: CacheEventType::Dir(DirEvent::New(dir)),
		})) => assert_eq!(dir.uuid, Uuid::from_u128(3)),
		other => panic!("expected a Dir(New) event, got {other:?}"),
	}
}

fn dir_new_event(id: Option<u64>, uuid: Uuid, parent: Uuid) -> CacheEvent<'static> {
	use std::borrow::Cow;

	use crate::fs::dir::cache::CacheableDir;
	use chrono::Utc;
	use filen_types::api::v3::dir::color::DirColor;

	let dir = CacheableDir {
		uuid,
		parent,
		color: DirColor::Default,
		favorited: false,
		timestamp: Utc::now(),
		name: Cow::Owned(format!("dir-{uuid}")),
		created: None,
	};
	CacheEvent {
		id,
		event: CacheEventType::Dir(DirEvent::New(dir)),
	}
}

fn cache_dir(uuid: u128, parent: Uuid) -> CacheableDir<'static> {
	use std::borrow::Cow;

	use chrono::Utc;
	use filen_types::api::v3::dir::color::DirColor;

	CacheableDir {
		uuid: Uuid::from_u128(uuid),
		parent,
		color: DirColor::Default,
		favorited: false,
		timestamp: Utc::now(),
		name: Cow::Owned(format!("dir-{uuid}")),
		created: None,
	}
}

fn cache_file(uuid: u128, parent: Uuid, size: u64) -> CacheableFile<'static> {
	use std::borrow::Cow;

	use crate::crypto::file::FileKey;
	use chrono::Utc;
	use filen_types::{auth::FileEncryptionVersion, fs::StableUuid};

	CacheableFile {
		uuid: Uuid::from_u128(uuid),
		stable_uuid: StableUuid::new_for_test(Uuid::from_u128(uuid)),
		parent,
		chunks_size: size,
		chunks: 1,
		favorited: false,
		region: Cow::Borrowed("us-east-1"),
		bucket: Cow::Borrowed("bucket"),
		timestamp: Utc::now(),
		name: Cow::Owned(format!("file-{uuid}.txt")),
		size,
		mime: Cow::Borrowed("text/plain"),
		key: FileKey::from_str_with_version(&"a".repeat(64), FileEncryptionVersion::V3).unwrap(),
		last_modified: Utc::now(),
		created: None,
		hash: None,
	}
}

/// One root's raw listing as the island receives it: `(root, the node to materialize, dirs, files)`.
type RawListing = (
	Uuid,
	Option<RemoteDirectory>,
	Vec<RemoteDirectory>,
	Vec<RemoteFile>,
);

/// Stage every raw listing in a fresh stage the way the island's sinks do, converting each record
/// as they do, key it as a resync does once every root is listed, and return what finalizing them
/// takes.
fn staged(state: &CacheState, listings: Vec<RawListing>) -> Vec<ListedRoot> {
	state.reset_resync_stage().unwrap();
	let sync_roots: Vec<Uuid> = state.sync_roots.keys().copied().collect();
	let listed = listings
		.into_iter()
		.map(|(root, node, dirs, files)| {
			let dirs = stage::prepare_dirs(dirs);
			let files = stage::prepare_files(files);
			let mut items = dirs.items;
			items.extend(files.items);
			write_stage(&state.db, root, true, &items, &sync_roots).unwrap();
			let mut errors = dirs.errors;
			errors.extend(files.errors);
			let mut undecodable = dirs.undecodable;
			undecodable.extend(files.undecodable);
			ListedRoot {
				root,
				node,
				listed_any: !items.is_empty(),
				errors,
				undecodable,
			}
		})
		.collect();
	state.key_resync_stage().unwrap();
	listed
}

/// Stage one root's listing of cacheables, replacing what was staged for it, and key it as a resync
/// does once every root is listed.
fn stage_cacheables(
	state: &CacheState,
	root: Uuid,
	dirs: &[CacheableDir<'static>],
	files: &[CacheableFile<'static>],
) {
	let sync_roots: Vec<Uuid> = state.sync_roots.keys().copied().collect();
	let items: Vec<StagedItem> = dirs
		.iter()
		.map(|dir| StagedItem::dir(dir).unwrap())
		.chain(files.iter().map(|file| StagedItem::file(file).unwrap()))
		.collect();
	write_stage(&state.db, root, true, &items, &sync_roots).unwrap();
	state.key_resync_stage().unwrap();
}

/// What the plan of `root` holds, in apply order.
fn planned_events(state: &CacheState, root: Uuid) -> Vec<CacheEvent<'static>> {
	PlanPass::ALL
		.into_iter()
		.flat_map(|pass| {
			state
				.read_plan_chunk(root, pass, pass.start(), usize::MAX)
				.unwrap()
				.events
		})
		.collect()
}

impl CacheState {
	/// [`Self::finalize_resync`], driven to its end on this thread: it awaits nothing but its own
	/// yields between chunks, so it needs no runtime, and runs inside a tokio test's too.
	fn finalize_resync_now(
		&mut self,
		listing: ResyncListing,
	) -> Result<ResyncRetry, Box<CacheError>> {
		block_on(self.finalize_resync(listing))
	}

	/// Apply `synthetics` as one chunk of a root's plan, outside any plan: the chunk apply alone.
	fn apply_synthetics_direct(
		&mut self,
		anchor: Uuid,
		synthetics: Vec<CacheEvent<'static>>,
		all_roots_listed: bool,
	) -> Result<(), Box<CacheError>> {
		let mut anchor_owners = Vec::new();
		self.extend_owning_roots(anchor, &mut anchor_owners);
		self.db.execute_batch("BEGIN").unwrap();
		let mut events = synthetics.into_iter().peekable();
		match self.apply_synthetic_chunk(&mut events, &anchor_owners, all_roots_listed) {
			Ok(dispatch) => {
				self.db.execute_batch("COMMIT").unwrap();
				self.dispatch_batch(dispatch);
				Ok(())
			}
			Err(mut errors) => {
				self.db.execute_batch("ROLLBACK").unwrap();
				Err(Box::new(errors.swap_remove(0)))
			}
		}
	}

	/// Stage each root's listing in a fresh stage, then apply them.
	fn apply_listed(
		&mut self,
		per_root: Vec<(
			Uuid,
			Vec<CacheableDir<'static>>,
			Vec<CacheableFile<'static>>,
		)>,
		partial: &[Uuid],
		file_root_heads: Vec<RemoteFile>,
		remote_under_lock: u64,
		mark_resync: bool,
	) -> Result<ResyncApplied, Box<CacheError>> {
		self.reset_resync_stage().unwrap();
		let roots: Vec<(Uuid, bool)> = per_root
			.iter()
			.map(|(root, dirs, files)| {
				stage_cacheables(self, *root, dirs, files);
				(*root, !dirs.is_empty() || !files.is_empty())
			})
			.collect();
		block_on(self.apply_resync(
			&roots,
			partial,
			file_root_heads,
			remote_under_lock,
			mark_resync,
			&mut ApplyBeat::new(),
		))
	}
}

fn item_exists(state: &CacheState, uuid: Uuid) -> bool {
	state
		.db
		.query_row(
			"SELECT EXISTS (SELECT 1 FROM items WHERE uuid = ?) AS item_exists",
			[uuid],
			|row| row.get(ITEM_EXISTS),
		)
		.unwrap()
}

fn item_parent(state: &CacheState, uuid: Uuid) -> Option<Uuid> {
	state
		.db
		.query_row("SELECT parent FROM items WHERE uuid = ?", [uuid], |row| {
			row.get::<_, Option<Uuid>>(ITEMS_PARENT)
		})
		.unwrap()
}

fn item_content_hash(state: &CacheState, uuid: Uuid) -> Option<Vec<u8>> {
	state
		.db
		.query_row(
			"SELECT content_hash FROM items WHERE uuid = ?",
			[uuid],
			|row| row.get(ITEMS_CONTENT_HASH),
		)
		.unwrap()
}

/// End-to-end self-heal: a divergent cache + a `needs_resync` flag → `apply_resync` converges
/// the cache to the listing, advances the watermark to the snapshot id, clears the flag, and drains
/// the synthetics. A second resync over the same listing is a no-op (idempotent convergence).
#[test]
fn resync_self_heals_cache_to_listing_and_is_idempotent() {
	let mut state = CacheState::new_in_memory();
	let root = state.root_uuid;

	// Cached "before": A under root; F1 under A; F_gone under root.
	let a = cache_dir(1, root);
	let f1_old = cache_file(2, a.uuid, 100);
	let f_gone = cache_file(3, root, 100);
	state.upsert_dirs(once(&a)).unwrap();
	state.upsert_files([&f1_old, &f_gone].into_iter()).unwrap();
	// Simulate a detected gap that triggered the resync.
	state.mark_needs_resync().unwrap();

	// Listing "after": A (unchanged); F1 (changed size); F_new under A; B new under root;
	// F_gone vanished.
	let f1_new = cache_file(2, a.uuid, 999);
	let f_new = cache_file(4, a.uuid, 100);
	let b = cache_dir(5, root);
	let dirs = vec![a.clone(), b.clone()];
	let files = vec![f1_new.clone(), f_new.clone()];

	state
		.apply_listed(
			vec![(root, dirs.clone(), files.clone())],
			&[],
			Vec::new(),
			100,
			false,
		)
		.unwrap();

	// Converged: vanished file removed; new items created; changed file's hash refreshed.
	assert!(item_exists(&state, a.uuid));
	assert!(item_exists(&state, b.uuid), "new dir created");
	assert!(item_exists(&state, f_new.uuid), "new file created");
	assert!(item_exists(&state, f1_new.uuid));
	assert!(!item_exists(&state, f_gone.uuid), "vanished file deleted");
	assert_eq!(
		item_content_hash(&state, f1_new.uuid),
		Some(f1_new.content_fingerprint().to_vec()),
		"changed file's stored fingerprint is refreshed"
	);
	// root + A + B + F1 + F_new = 5 items.
	assert_eq!(item_count(&state), 5);

	// Watermark advanced to the snapshot id; flag cleared; synthetics drained.
	assert_eq!(state.watermark().unwrap(), Some(100));
	assert!(!state.needs_resync().unwrap());
	assert!(
		state.load_event_batch(10).unwrap().0.is_empty(),
		"synthetics were drained"
	);

	// Idempotent convergence: a second resync over the SAME listing plans nothing.
	state.reset_resync_stage().unwrap();
	stage_cacheables(&state, root, &dirs, &files);
	assert_eq!(state.plan_resync(root).unwrap(), 0);
	let planned = planned_events(&state, root);
	assert!(
		planned.is_empty(),
		"a converged listing must yield zero synthetics, got {planned:?}"
	);
}

/// When a parent is removed in the SAME resync that a descendant moves OUT
/// of it, the moved subtree must NOT be lost to the cascade-delete. Creates/moves must apply BEFORE
/// deletes, so the child is re-parented before its old parent (and the cascade) fire.
#[test]
fn resync_move_out_of_deleted_parent_preserves_subtree() {
	let mut state = CacheState::new_in_memory();
	let root = state.root_uuid;

	// Cached: D_old → M → F (a subtree under a dir that will be deleted).
	let d_old = cache_dir(1, root);
	let m = cache_dir(2, d_old.uuid);
	let f = cache_file(3, m.uuid, 100);
	state.upsert_dirs([&d_old, &m].into_iter()).unwrap();
	state.upsert_files(once(&f)).unwrap();
	state.mark_needs_resync().unwrap();

	// Listing: M moved to root (D_old gone); F still under M, unchanged (so F itself emits nothing).
	let m_moved = cache_dir(2, root);
	state
		.apply_listed(
			vec![(root, vec![m_moved], vec![f.clone()])],
			&[],
			Vec::new(),
			100,
			false,
		)
		.unwrap();

	assert!(!item_exists(&state, d_old.uuid), "deleted parent removed");
	assert!(item_exists(&state, m.uuid), "moved dir survives");
	assert!(
		item_exists(&state, f.uuid),
		"a descendant of the moved dir must survive the deleted parent's cascade"
	);
	assert_eq!(item_parent(&state, f.uuid), Some(m.uuid), "F stays under M");
}

/// The gap-check gate shared by the startup check AND the reconnect check: resync iff a hole is
/// flagged OR the remote drive id advanced past the watermark. Crucially, an UNCHANGED drive id
/// (remote == watermark) must NOT resync — this is what makes a reconnect on a quiet account (or a
/// reconnect storm) cheap: the gap-check reads the remote id and skips the re-list.
#[test]
fn should_resync_for_remote_gates_on_drive_id_advance() {
	let state = CacheState::new_in_memory();

	// Fresh cache (watermark None): a non-empty drive resyncs to populate; an empty drive does not.
	assert!(
		state.should_resync_for_remote(5000).unwrap(),
		"fresh cache + non-empty drive → resync"
	);
	assert!(
		!state.should_resync_for_remote(0).unwrap(),
		"fresh cache + empty drive → nothing to populate"
	);

	state.set_watermark(100).unwrap();
	// The reconnect case the owner cares about: reconnect on an unchanged drive → NO resync.
	assert!(
		!state.should_resync_for_remote(100).unwrap(),
		"remote == watermark → NO resync (nothing changed during the disconnect window)"
	);
	// The reconnect case that DOES need a resync: the drive advanced while we were disconnected.
	assert!(
		state.should_resync_for_remote(101).unwrap(),
		"remote > watermark → resync (changes landed while offline)"
	);
	assert!(
		!state.should_resync_for_remote(99).unwrap(),
		"remote < watermark (anomalous) → no resync"
	);

	// A durably-flagged hole (observed elsewhere) forces a resync even when the drive id did not
	// advance — the gate folds `needs_resync` in for both the startup and reconnect paths.
	state.mark_needs_resync().unwrap();
	assert!(
		state.should_resync_for_remote(100).unwrap(),
		"a flagged hole overrides the equal-id skip"
	);
}

/// Membership gate: a `New` whose parent is inside a configured sync root is cached; one whose
/// parent is OUTSIDE every sync root is skipped (the upsert dropped) — but BOTH return `Ok` so the
/// drain treats them as applied and the watermark advances (an out-of-root event must never look
/// like a hole).
#[test]
fn membership_gate_skips_out_of_root_upserts() {
	let mut state = CacheState::new_in_memory();
	let account_root = state.root_uuid;

	// Configure ONE sync root A under the account root (NOT the account root itself), and
	// materialize A so the ancestry walk has an anchor.
	let a = cache_dir(1, account_root);
	state.upsert_dirs(once(&a)).unwrap();
	let mut sync_roots: HashMap<Uuid, SyncRootCallback> = HashMap::new();
	sync_roots.insert(a.uuid, Box::new(|_| {}));
	state.set_test_sync_roots(sync_roots);

	// In-root file (parent = A) → cached.
	let in_root = cache_file(2, a.uuid, 100);
	assert!(
		state
			.apply_event(
				CacheEventType::File(FileEvent::New(in_root.clone())),
				EventTrust::Checked
			)
			.is_ok()
	);
	assert!(item_exists(&state, in_root.uuid), "in-root file is cached");

	// Out-of-root file (parent = the account root, which is NOT a configured sync root) → skipped,
	// but still Ok (so the watermark advances).
	let out_of_root = cache_file(3, account_root, 100);
	assert!(
		state
			.apply_event(
				CacheEventType::File(FileEvent::New(out_of_root.clone())),
				EventTrust::Checked
			)
			.is_ok(),
		"an out-of-root event is treated as applied so the watermark advances"
	);
	assert!(
		!item_exists(&state, out_of_root.uuid),
		"out-of-root file is NOT cached — the gate skipped the upsert"
	);
}

/// A `Move` of a cached item OUT of every sync root must DELETE the stale
/// cached row, not skip it (a skip would leave it under its old parent, where a later cascade-delete
/// of that parent would wrongly remove a still-live item).
#[test]
fn move_out_of_sync_root_deletes_the_stale_row() {
	let mut state = CacheState::new_in_memory();
	let account_root = state.root_uuid;
	let a = cache_dir(1, account_root);
	let file = cache_file(2, a.uuid, 100);
	state.upsert_dirs(once(&a)).unwrap();
	state.upsert_files(once(&file)).unwrap();
	let mut sync_roots: HashMap<Uuid, SyncRootCallback> = HashMap::new();
	sync_roots.insert(a.uuid, Box::new(|_| {}));
	state.set_test_sync_roots(sync_roots);
	assert!(item_exists(&state, file.uuid), "file starts cached under A");

	// Move the file OUT of A — to the account root, which is NOT a configured sync root.
	let moved = cache_file(2, account_root, 100);
	state
		.apply_event(
			CacheEventType::File(FileEvent::Move(moved)),
			EventTrust::Checked,
		)
		.unwrap();

	assert!(
		!item_exists(&state, file.uuid),
		"the moved-out file is deleted, not left stale under A"
	);
}

/// A dir that IS a sync root, moved OUT of its containing root (to a parent outside every root), must
/// be RE-PARENTED (upsert), not deleted — it stays a configured root, so its subtree must survive.
/// (Without the `contains_key` short-circuit the parent gate would wipe the whole root.)
#[test]
fn move_of_a_sync_root_out_of_its_parent_keeps_its_subtree() {
	let mut state = CacheState::new_in_memory();
	let account_root = state.root_uuid;
	// account_root → A(root) → B(nested root) → child.
	let a = cache_dir(1, account_root);
	let b = cache_dir(2, a.uuid);
	let child = cache_file(3, b.uuid, 100);
	state.upsert_dirs([&a, &b].into_iter()).unwrap();
	state.upsert_files(once(&child)).unwrap();
	let mut sync_roots: HashMap<Uuid, SyncRootCallback> = HashMap::new();
	sync_roots.insert(a.uuid, Box::new(|_| {}));
	sync_roots.insert(b.uuid, Box::new(|_| {}));
	state.set_test_sync_roots(sync_roots);

	// Move sync root B out from under A to directly under the account root (NOT a configured root).
	let moved_b = cache_dir(2, account_root);
	state
		.apply_event(
			CacheEventType::Dir(DirEvent::Move(moved_b)),
			EventTrust::Checked,
		)
		.unwrap();

	assert!(
		item_exists(&state, b.uuid),
		"the moved sync root B survives"
	);
	assert!(
		item_exists(&state, child.uuid),
		"B's subtree survives the move"
	);
	assert_eq!(
		item_parent(&state, b.uuid),
		Some(account_root),
		"B is re-parented to its new location"
	);
}

/// A sync-root dir that lives OUT of every other root (its parent is not in a sync root — e.g. it was
/// moved out) must still apply its own `Changed`: the gate's "the item itself is a root" exception
/// covers New/Changed, not only Move. (Without it, a `Changed` on such a root is dropped and its
/// metadata goes stale until the next resync.)
#[test]
fn changed_on_out_of_root_sync_root_dir_applies() {
	let mut state = CacheState::new_in_memory();
	let account_root = state.root_uuid;
	// B is a sync root whose parent is the account root, which is NOT a sync root → B is out-of-root.
	let b = cache_dir(1, account_root);
	state.upsert_dirs(once(&b)).unwrap();
	let mut sync_roots: HashMap<Uuid, SyncRootCallback> = HashMap::new();
	sync_roots.insert(b.uuid, Box::new(|_| {}));
	state.set_test_sync_roots(sync_roots);

	let before = item_content_hash(&state, b.uuid);
	// Same uuid + parent, renamed → the fingerprint changes.
	let mut b_changed = cache_dir(1, account_root);
	b_changed.name = Cow::Owned("renamed".to_string());
	state
		.apply_event(
			CacheEventType::Dir(DirEvent::Changed(b_changed.clone())),
			EventTrust::Checked,
		)
		.unwrap();

	assert_ne!(
		item_content_hash(&state, b.uuid),
		before,
		"the Changed must apply (the root's own metadata refreshes)"
	);
	assert_eq!(
		item_content_hash(&state, b.uuid),
		Some(b_changed.content_fingerprint().to_vec()),
		"the stored fingerprint matches the new state"
	);
}

/// A multi-root resync converges EACH sync root's subtree independently (anchored at that
/// root), and an item OUTSIDE every sync root is never touched by any root's resync.
#[test]
fn apply_resync_converges_each_sync_root_independently() {
	let mut state = CacheState::new_in_memory();
	let account_root = state.root_uuid;

	// Two sibling sync roots A and B under the account root, plus a sibling S outside both.
	let a = cache_dir(1, account_root);
	let b = cache_dir(2, account_root);
	let s = cache_dir(3, account_root);
	// Cached subtrees: A → fA1, fA2 (fA2 will vanish); B → fB1; S → fS1 (out-of-root).
	let fa1 = cache_file(10, a.uuid, 100);
	let fa2 = cache_file(11, a.uuid, 100);
	let fb1 = cache_file(20, b.uuid, 100);
	let fs1 = cache_file(30, s.uuid, 100);
	state.upsert_dirs([&a, &b, &s].into_iter()).unwrap();
	state
		.upsert_files([&fa1, &fa2, &fb1, &fs1].into_iter())
		.unwrap();

	let mut sync_roots: HashMap<Uuid, SyncRootCallback> = HashMap::new();
	sync_roots.insert(a.uuid, Box::new(|_| {}));
	sync_roots.insert(b.uuid, Box::new(|_| {}));
	state.set_test_sync_roots(sync_roots);

	// Listings: A → fA1 + new fA3 (fA2 gone); B → fB1 + new fB2.
	let fa3 = cache_file(12, a.uuid, 100);
	let fb2 = cache_file(21, b.uuid, 100);
	let per_root = vec![
		(a.uuid, vec![], vec![fa1.clone(), fa3.clone()]),
		(b.uuid, vec![], vec![fb1.clone(), fb2.clone()]),
	];
	state
		.apply_listed(per_root, &[], Vec::new(), 500, false)
		.unwrap();

	// A converged.
	assert!(item_exists(&state, fa1.uuid));
	assert!(
		!item_exists(&state, fa2.uuid),
		"vanished file under A is deleted"
	);
	assert!(item_exists(&state, fa3.uuid), "new file under A is created");
	// B converged.
	assert!(item_exists(&state, fb1.uuid));
	assert!(item_exists(&state, fb2.uuid), "new file under B is created");
	// S is OUTSIDE both sync roots — its subtree is untouched (no root's deletes pass scopes it).
	assert!(
		item_exists(&state, s.uuid),
		"out-of-root sibling dir untouched"
	);
	assert!(
		item_exists(&state, fs1.uuid),
		"file under the out-of-root sibling untouched"
	);
	// One watermark advance across both roots.
	assert_eq!(state.watermark().unwrap(), Some(500));
}

/// Two sibling sync roots A and B, with a dir X cached under A holding a file and a subdir with a
/// file of its own.
struct CrossRootMove {
	state: CacheState,
	a: CacheableDir<'static>,
	b: CacheableDir<'static>,
	x: CacheableDir<'static>,
	sub: CacheableDir<'static>,
	file: CacheableFile<'static>,
	sub_file: CacheableFile<'static>,
}

impl CrossRootMove {
	fn new() -> Self {
		let mut state = CacheState::new_in_memory();
		let a = cache_dir(1, state.root_uuid);
		let b = cache_dir(2, state.root_uuid);
		let x = cache_dir(3, a.uuid);
		let sub = cache_dir(4, x.uuid);
		let file = cache_file(10, x.uuid, 100);
		let sub_file = cache_file(11, sub.uuid, 100);
		state.upsert_dirs([&a, &b, &x, &sub].into_iter()).unwrap();
		state.upsert_files([&file, &sub_file].into_iter()).unwrap();
		let mut sync_roots: HashMap<Uuid, SyncRootCallback> = HashMap::new();
		sync_roots.insert(a.uuid, Box::new(|_| {}));
		sync_roots.insert(b.uuid, Box::new(|_| {}));
		state.set_test_sync_roots(sync_roots);
		Self {
			state,
			a,
			b,
			x,
			sub,
			file,
			sub_file,
		}
	}

	/// X and everything under it, as a listing that has X directly under `parent`.
	fn x_under(&self, parent: Uuid) -> (Vec<CacheableDir<'static>>, Vec<CacheableFile<'static>>) {
		let mut x = self.x.clone();
		x.parent = parent;
		(
			vec![x, self.sub.clone()],
			vec![self.file.clone(), self.sub_file.clone()],
		)
	}

	/// X, its subdir and both files are cached, with X directly under `parent`.
	fn assert_x_whole_under(&self, parent: Uuid) {
		for uuid in [
			self.x.uuid,
			self.sub.uuid,
			self.file.uuid,
			self.sub_file.uuid,
		] {
			assert!(item_exists(&self.state, uuid), "{uuid} is still cached");
		}
		assert_eq!(item_parent(&self.state, self.x.uuid), Some(parent));
		assert_eq!(item_parent(&self.state, self.sub.uuid), Some(self.x.uuid));
		assert_eq!(item_parent(&self.state, self.file.uuid), Some(self.x.uuid));
		assert_eq!(
			item_parent(&self.state, self.sub_file.uuid),
			Some(self.sub.uuid)
		);
	}
}

/// A dir moved from one sync root into another between two resyncs keeps its subtree when the
/// root it left is applied first: that root's listing lacks it, but the other root's has it.
#[test]
fn a_dir_moved_into_another_root_keeps_its_subtree_when_the_root_it_left_applies_first() {
	let mut moved = CrossRootMove::new();
	let (dirs, files) = moved.x_under(moved.b.uuid);
	let per_root = vec![(moved.a.uuid, vec![], vec![]), (moved.b.uuid, dirs, files)];
	moved
		.state
		.apply_listed(per_root, &[], Vec::new(), 500, false)
		.unwrap();

	moved.assert_x_whole_under(moved.b.uuid);
}

/// The same move, with the root it entered applied first.
#[test]
fn a_dir_moved_into_another_root_stays_cached_when_the_root_it_entered_applies_first() {
	let mut moved = CrossRootMove::new();
	let (dirs, files) = moved.x_under(moved.b.uuid);
	let per_root = vec![(moved.b.uuid, dirs, files), (moved.a.uuid, vec![], vec![])];
	moved
		.state
		.apply_listed(per_root, &[], Vec::new(), 500, false)
		.unwrap();

	moved.assert_x_whole_under(moved.b.uuid);
}

/// A dir moved into another sync root out of a dir deleted in the same resync keeps its subtree:
/// every root's moves land before any root's deletes cascade.
#[test]
fn a_dir_moved_into_another_root_out_of_a_deleted_dir_keeps_its_subtree() {
	let mut moved = CrossRootMove::new();
	// X is deleted remotely; its subdir was moved into B first.
	let mut sub = moved.sub.clone();
	sub.parent = moved.b.uuid;
	let per_root = vec![
		(moved.a.uuid, vec![], vec![]),
		(moved.b.uuid, vec![sub], vec![moved.sub_file.clone()]),
	];
	moved
		.state
		.apply_listed(per_root, &[], Vec::new(), 500, false)
		.unwrap();

	assert!(!item_exists(&moved.state, moved.x.uuid), "X is deleted");
	assert!(
		!item_exists(&moved.state, moved.file.uuid),
		"X's file is deleted with it"
	);
	assert!(
		item_exists(&moved.state, moved.sub.uuid),
		"the moved subdir is cached"
	);
	assert!(
		item_exists(&moved.state, moved.sub_file.uuid),
		"the moved subdir's file is cached"
	);
	assert_eq!(
		item_parent(&moved.state, moved.sub.uuid),
		Some(moved.b.uuid)
	);
	assert_eq!(
		item_parent(&moved.state, moved.sub_file.uuid),
		Some(moved.sub.uuid),
		"the moved subdir keeps its file"
	);
}

/// The empty-listing warning counts what the diff removes: a root listed empty with nothing
/// cached under it (a new pair's empty remote) counts nothing, however much else the cache holds,
/// and only items under the listed root count once it has some.
#[test]
fn an_empty_listing_counts_only_the_items_it_removes() {
	let mut state = CacheState::new_in_memory();
	let account_root = state.root_uuid;
	let root = cache_dir(1, account_root);
	let other = cache_dir(2, account_root);
	let elsewhere = cache_file(20, other.uuid, 100);
	state.upsert_dirs([&root, &other].into_iter()).unwrap();
	state.upsert_files([&elsewhere].into_iter()).unwrap();

	fn empty(state: &mut CacheState, root: Uuid) -> usize {
		state.reset_resync_stage().unwrap();
		stage_cacheables(state, root, &[], &[]);
		state.plan_resync(root).unwrap()
	}
	assert_eq!(empty(&mut state, root.uuid), 0);

	let under = cache_file(10, root.uuid, 100);
	state.upsert_files([&under].into_iter()).unwrap();
	assert_eq!(empty(&mut state, root.uuid), 1);
}

/// An all-skipped resync (every root failed to list → empty `per_root`) still advances
/// the watermark and clears `needs_resync` — so a permanently-unreachable root cannot stall the
/// worker into a per-event resync loop — and it deletes nothing (the cached subtrees of unlisted
/// roots are left intact, not converged to empty).
#[test]
fn apply_resync_with_no_listings_advances_and_clears_without_deleting() {
	let mut state = CacheState::new_in_memory();
	let root = state.root_uuid;
	let a = cache_dir(1, root);
	let f = cache_file(2, a.uuid, 100);
	state.upsert_dirs(once(&a)).unwrap();
	state.upsert_files(once(&f)).unwrap();
	state.mark_needs_resync().unwrap();

	// Every configured root was skipped (e.g. all unreachable) → nothing listed.
	state
		.apply_listed(vec![], &[], Vec::new(), 777, false)
		.unwrap();

	assert!(
		item_exists(&state, a.uuid),
		"cached items are NOT deleted when nothing listed"
	);
	assert!(item_exists(&state, f.uuid));
	assert_eq!(
		state.watermark().unwrap(),
		Some(777),
		"watermark still advances so the gap-check is satisfied"
	);
	assert!(
		!state.needs_resync().unwrap(),
		"needs_resync is cleared → no per-event resync loop"
	);
}

/// evicting a sync root deletes its subtree but PROTECTS a still-active nested root — both
/// the nested root's subtree AND the intermediate path to it (else the cascade trigger would wipe
/// the nested root via a deleted intermediate dir).
#[test]
fn remove_sync_root_eviction_protects_nested_root() {
	let mut state = CacheState::new_in_memory();
	let account_root = state.root_uuid;

	// Tree: account_root → A → I → B(nested root). A-only + I-only files; B has a child.
	let a = cache_dir(1, account_root);
	let i = cache_dir(2, a.uuid);
	let b = cache_dir(3, i.uuid);
	let a_only = cache_file(10, a.uuid, 100);
	let i_only = cache_file(11, i.uuid, 100);
	let b_child = cache_file(20, b.uuid, 100);
	state.upsert_dirs([&a, &i, &b].into_iter()).unwrap();
	state
		.upsert_files([&a_only, &i_only, &b_child].into_iter())
		.unwrap();

	let mut sync_roots: HashMap<Uuid, SyncRootCallback> = HashMap::new();
	sync_roots.insert(a.uuid, Box::new(|_| {}));
	sync_roots.insert(b.uuid, Box::new(|_| {}));
	state.set_test_sync_roots(sync_roots);

	drive(state.handle_remove_registration(RootKey::Dir(a.uuid), 0, true, None));

	assert!(
		!state.sync_roots.contains_key(&a.uuid),
		"A removed from the map"
	);
	assert!(state.sync_roots.contains_key(&b.uuid), "B still active");

	// A's own content is evicted; the protected nested root B, its child, and the intermediate path
	// dir I all survive. A's own node is kept.
	assert!(!item_exists(&state, a_only.uuid), "A-only file evicted");
	assert!(!item_exists(&state, i_only.uuid), "I-only file evicted");
	assert!(
		item_exists(&state, i.uuid),
		"intermediate dir on the path to B is protected"
	);
	assert!(item_exists(&state, b.uuid), "nested root B survives");
	assert!(item_exists(&state, b_child.uuid), "B's child survives");
	assert!(
		item_exists(&state, a.uuid),
		"the evicted root's own node is kept"
	);
}

/// A sibling eviction wipes the evicted root's subtree and leaves an unrelated sibling root alone.
#[test]
fn remove_sync_root_eviction_leaves_siblings_alone() {
	let mut state = CacheState::new_in_memory();
	let account_root = state.root_uuid;
	let a = cache_dir(1, account_root);
	let b = cache_dir(2, account_root);
	let fa = cache_file(10, a.uuid, 100);
	let fb = cache_file(20, b.uuid, 100);
	state.upsert_dirs([&a, &b].into_iter()).unwrap();
	state.upsert_files([&fa, &fb].into_iter()).unwrap();
	let mut sync_roots: HashMap<Uuid, SyncRootCallback> = HashMap::new();
	sync_roots.insert(a.uuid, Box::new(|_| {}));
	sync_roots.insert(b.uuid, Box::new(|_| {}));
	state.set_test_sync_roots(sync_roots);

	drive(state.handle_remove_registration(RootKey::Dir(a.uuid), 0, true, None));

	assert!(!item_exists(&state, fa.uuid), "A's file evicted");
	assert!(
		item_exists(&state, b.uuid) && item_exists(&state, fb.uuid),
		"sibling B untouched"
	);
}

/// `RemoveSyncRoot` without eviction just stops syncing — the cached items remain (stale, no longer
/// updated by the membership gate).
#[test]
fn remove_sync_root_without_evict_keeps_items() {
	let mut state = CacheState::new_in_memory();
	let account_root = state.root_uuid;
	let a = cache_dir(1, account_root);
	let fa = cache_file(10, a.uuid, 100);
	state.upsert_dirs(once(&a)).unwrap();
	state.upsert_files(once(&fa)).unwrap();
	let mut sync_roots: HashMap<Uuid, SyncRootCallback> = HashMap::new();
	sync_roots.insert(a.uuid, Box::new(|_| {}));
	state.set_test_sync_roots(sync_roots);

	drive(state.handle_remove_registration(RootKey::Dir(a.uuid), 0, false, None));

	assert!(!state.sync_roots.contains_key(&a.uuid));
	assert!(item_exists(&state, fa.uuid), "no eviction → items remain");
}

/// a `DirEvent::Removed` of a sync-root node drops that root from the active set and emits a
/// `SyncRootsDeleted` notification (the app must re-add to resume).
#[test]
fn dir_removed_of_sync_root_drops_it_and_notifies() {
	let mut state = CacheState::new_in_memory();
	let account_root = state.root_uuid;
	let (msg_tx, mut msg_rx) = tokio::sync::mpsc::channel(8);
	state.msg_sender = msg_tx;

	// One subdir sync root B (under the account root) with a child file.
	let b = cache_dir(1, account_root);
	let child = cache_file(2, b.uuid, 100);
	state.upsert_dirs(once(&b)).unwrap();
	state.upsert_files(once(&child)).unwrap();
	let mut sync_roots: HashMap<Uuid, SyncRootCallback> = HashMap::new();
	sync_roots.insert(b.uuid, Box::new(|_| {}));
	state.set_test_sync_roots(sync_roots);

	// B is deleted server-side.
	state
		.apply_event(
			CacheEventType::Dir(DirEvent::Removed(b.uuid)),
			EventTrust::Checked,
		)
		.unwrap();

	assert!(!item_exists(&state, b.uuid), "B's node is deleted");
	assert!(
		!item_exists(&state, child.uuid),
		"B's child is cascade-deleted"
	);
	assert!(
		!state.sync_roots.contains_key(&b.uuid),
		"B is dropped from the active set"
	);

	let msg = msg_rx
		.try_recv()
		.expect("a SyncRootsDeleted status message");
	assert!(
		matches!(&msg[..], [CacheMessage::SyncRootsDeleted(roots)] if *roots == [b.uuid]),
		"the notification names the deleted root, got {msg:?}"
	);
}

/// deleting an ancestor that is itself a sync root cascade-wipes a NESTED sync root; both are
/// dropped from the active set and reported in one notification.
#[test]
fn cascade_delete_drops_nested_sync_root() {
	let mut state = CacheState::new_in_memory();
	let account_root = state.root_uuid;
	let (msg_tx, mut msg_rx) = tokio::sync::mpsc::channel(8);
	state.msg_sender = msg_tx;

	// account_root → A(root) → I → B(nested root).
	let a = cache_dir(1, account_root);
	let i = cache_dir(2, a.uuid);
	let b = cache_dir(3, i.uuid);
	state.upsert_dirs([&a, &i, &b].into_iter()).unwrap();
	let mut sync_roots: HashMap<Uuid, SyncRootCallback> = HashMap::new();
	sync_roots.insert(a.uuid, Box::new(|_| {}));
	sync_roots.insert(b.uuid, Box::new(|_| {}));
	state.set_test_sync_roots(sync_roots);

	// A is deleted server-side; the cascade wipes I and the nested root B.
	state
		.apply_event(
			CacheEventType::Dir(DirEvent::Removed(a.uuid)),
			EventTrust::Checked,
		)
		.unwrap();

	assert!(!item_exists(&state, a.uuid));
	assert!(
		!item_exists(&state, b.uuid),
		"nested root B cascade-deleted"
	);
	assert!(!state.sync_roots.contains_key(&a.uuid), "A dropped");
	assert!(
		!state.sync_roots.contains_key(&b.uuid),
		"nested root B dropped"
	);

	let msg = msg_rx
		.try_recv()
		.expect("a SyncRootsDeleted status message");
	let [CacheMessage::SyncRootsDeleted(roots)] = &msg[..] else {
		panic!("expected a single SyncRootsDeleted, got {msg:?}");
	};
	assert!(
		roots.contains(&a.uuid) && roots.contains(&b.uuid),
		"both roots reported, got {roots:?}"
	);
}

/// A dir (not itself a root) that MOVES out of every sync root is deleted, and the cascade wipes any
/// NESTED sync root under it — which must then be dropped from the active set + reported, exactly as
/// a `Removed` would (the move-out delete path must not leave the nested root a zombie).
#[test]
fn dir_move_out_of_root_drops_nested_sync_root() {
	let mut state = CacheState::new_in_memory();
	let account_root = state.root_uuid;
	let (msg_tx, mut msg_rx) = tokio::sync::mpsc::channel(8);
	state.msg_sender = msg_tx;

	// account_root → A(root) → C(plain dir) → B(nested root) → child.
	let a = cache_dir(1, account_root);
	let c = cache_dir(2, a.uuid);
	let b = cache_dir(3, c.uuid);
	let child = cache_file(4, b.uuid, 100);
	state.upsert_dirs([&a, &c, &b].into_iter()).unwrap();
	state.upsert_files(once(&child)).unwrap();
	let mut sync_roots: HashMap<Uuid, SyncRootCallback> = HashMap::new();
	sync_roots.insert(a.uuid, Box::new(|_| {}));
	sync_roots.insert(b.uuid, Box::new(|_| {}));
	state.set_test_sync_roots(sync_roots);

	// Move C out from under A to directly under the account root (not a sync root) → C's subtree,
	// including the nested root B, is cascade-deleted.
	let moved_c = cache_dir(2, account_root);
	state
		.apply_event(
			CacheEventType::Dir(DirEvent::Move(moved_c)),
			EventTrust::Checked,
		)
		.unwrap();

	assert!(
		!item_exists(&state, b.uuid),
		"nested root B cascade-deleted"
	);
	assert!(
		!state.sync_roots.contains_key(&b.uuid),
		"nested root B dropped from the active set"
	);
	assert!(state.sync_roots.contains_key(&a.uuid), "A still active");

	let msg = msg_rx
		.try_recv()
		.expect("a SyncRootsDeleted notification for the cascade-wiped nested root");
	assert!(
		matches!(&msg[..], [CacheMessage::SyncRootsDeleted(roots)] if roots.contains(&b.uuid)),
		"B reported deleted, got {msg:?}"
	);
}

/// `finalize_resync` drops a sync root the server reported GONE (a `get_dir` not-found during the
/// locked listing): its cached subtree is deleted, it is removed from the active set, the app is
/// notified, and — since a not-found is definite progress, not a transient failure — the watermark
/// still advances and the resync flag clears.
#[test]
fn finalize_resync_drops_a_server_deleted_root() {
	let mut state = CacheState::new_in_memory();
	let account_root = state.root_uuid;
	let (msg_tx, mut msg_rx) = tokio::sync::mpsc::channel(8);
	state.msg_sender = msg_tx;

	// Selective config: subdir root B (+ a child) under the account root.
	let b = cache_dir(1, account_root);
	let child = cache_file(2, b.uuid, 100);
	state.upsert_dirs(once(&b)).unwrap();
	state.upsert_files(once(&child)).unwrap();
	let mut sync_roots: HashMap<Uuid, SyncRootCallback> = HashMap::new();
	sync_roots.insert(b.uuid, Box::new(|_| {}));
	state.set_test_sync_roots(sync_roots);
	state.mark_needs_resync().unwrap();

	// The locked listing reported B not-found (deleted server-side); nothing else to list or skip.
	state
		.finalize_resync_now(ResyncListing {
			per_root_raw: Vec::new(),
			file_root_heads: Vec::new(),
			deleted_file_roots: Vec::new(),
			file_transient: Vec::new(),
			deleted_roots: vec![b.uuid],
			any_transient: false,
			memory_refused: Vec::new(),
			remote_under_lock: 100,
		})
		.unwrap();

	assert!(!item_exists(&state, b.uuid), "B's node is deleted");
	assert!(
		!item_exists(&state, child.uuid),
		"B's subtree is cascade-deleted"
	);
	assert!(!state.sync_roots.contains_key(&b.uuid), "B is dropped");
	let msg = msg_rx.try_recv().expect("a SyncRootsDeleted message");
	assert!(
		matches!(&msg[..], [CacheMessage::SyncRootsDeleted(roots)] if *roots == [b.uuid]),
		"the notification names B, got {msg:?}"
	);
	assert_eq!(
		state.watermark().unwrap(),
		Some(100),
		"a definitive deletion is progress: the watermark advances"
	);
	assert!(!state.needs_resync().unwrap(), "the resync flag clears");
}

/// A registered root the server reported trashed, with another registered root inside it whose own
/// reads still came back live (the server answers for a dir under a just-trashed one as live for a
/// moment): `finalize_resync` drops and reports both, and stores nothing of the inner one's listing.
#[test]
fn finalize_resync_drops_a_root_listed_inside_a_dropped_root() {
	let mut state = CacheState::new_in_memory();
	let (msg_tx, mut msg_rx) = tokio::sync::mpsc::channel(8);
	state.msg_sender = msg_tx;
	let trashed = cache_dir(1, state.root_uuid);
	let nested = cache_dir(2, trashed.uuid);
	let inner = Uuid::from_u128(3);
	state.upsert_dirs([&trashed, &nested].into_iter()).unwrap();
	let mut sync_roots: HashMap<Uuid, SyncRootCallback> = HashMap::new();
	sync_roots.insert(trashed.uuid, Box::new(|_| {}));
	sync_roots.insert(nested.uuid, Box::new(|_| {}));
	state.set_test_sync_roots(sync_roots);

	state
		.finalize_resync_now(ResyncListing {
			per_root_raw: staged(
				&state,
				vec![(
					nested.uuid,
					Some(listed_dir(2, trashed.uuid)),
					vec![listed_dir(3, nested.uuid)],
					Vec::new(),
				)],
			),
			file_root_heads: Vec::new(),
			deleted_file_roots: Vec::new(),
			file_transient: Vec::new(),
			deleted_roots: vec![trashed.uuid],
			any_transient: false,
			memory_refused: Vec::new(),
			remote_under_lock: 100,
		})
		.unwrap();

	for uuid in [trashed.uuid, nested.uuid, inner] {
		assert!(!item_exists(&state, uuid), "{uuid} is not cached");
	}
	assert!(state.sync_roots.is_empty(), "both roots are dropped");
	let msg = msg_rx.try_recv().expect("a SyncRootsDeleted message");
	assert!(
		matches!(&msg[..], [CacheMessage::SyncRootsDeleted(roots)] if *roots == [trashed.uuid, nested.uuid]),
		"the notification names both roots, got {msg:?}"
	);
	assert!(!state.needs_resync().unwrap(), "the resync converged");
}

/// A registered root cached inside a root the server reported trashed, but listed under another
/// parent: it was moved out before the trash, so `finalize_resync` keeps it and stores its listing.
#[test]
fn finalize_resync_keeps_a_root_listed_outside_the_dropped_root_it_was_cached_in() {
	let mut state = CacheState::new_in_memory();
	let (msg_tx, mut msg_rx) = tokio::sync::mpsc::channel(8);
	state.msg_sender = msg_tx;
	let trashed = cache_dir(1, state.root_uuid);
	let moved = cache_dir(2, trashed.uuid);
	let inner = Uuid::from_u128(3);
	state.upsert_dirs([&trashed, &moved].into_iter()).unwrap();
	let mut sync_roots: HashMap<Uuid, SyncRootCallback> = HashMap::new();
	sync_roots.insert(trashed.uuid, Box::new(|_| {}));
	sync_roots.insert(moved.uuid, Box::new(|_| {}));
	state.set_test_sync_roots(sync_roots);

	state
		.finalize_resync_now(ResyncListing {
			per_root_raw: staged(
				&state,
				vec![(
					moved.uuid,
					Some(listed_dir(2, state.root_uuid)),
					vec![listed_dir(3, moved.uuid)],
					Vec::new(),
				)],
			),
			file_root_heads: Vec::new(),
			deleted_file_roots: Vec::new(),
			file_transient: Vec::new(),
			deleted_roots: vec![trashed.uuid],
			any_transient: false,
			memory_refused: Vec::new(),
			remote_under_lock: 100,
		})
		.unwrap();

	assert!(
		!item_exists(&state, trashed.uuid),
		"the trashed root is gone"
	);
	assert!(item_exists(&state, moved.uuid), "the moved root is stored");
	assert!(item_exists(&state, inner), "its listing is stored");
	assert_eq!(
		state.sync_roots.keys().copied().collect::<Vec<_>>(),
		[moved.uuid],
		"only the trashed root is dropped"
	);
	let msg = msg_rx.try_recv().expect("a SyncRootsDeleted message");
	assert!(
		matches!(&msg[..], [CacheMessage::SyncRootsDeleted(roots)] if *roots == [trashed.uuid]),
		"the notification names the trashed root alone, got {msg:?}"
	);
}

/// A registered root cached two levels inside a root the server reported trashed, listed as live
/// under the dir between them. That dir may still be inside the trashed root (the server answering
/// as live for a moment) or may have been moved out unheard, so `finalize_resync` neither drops the
/// root nor stores its listing, and leaves the resync to retry it.
#[test]
fn finalize_resync_retries_a_root_listed_under_a_dir_cached_inside_the_dropped_root() {
	let mut state = CacheState::new_in_memory();
	let (msg_tx, mut msg_rx) = tokio::sync::mpsc::channel(8);
	state.msg_sender = msg_tx;
	let trashed = cache_dir(1, state.root_uuid);
	let mid = cache_dir(2, trashed.uuid);
	let nested = cache_dir(3, mid.uuid);
	let inner = Uuid::from_u128(4);
	state
		.upsert_dirs([&trashed, &mid, &nested].into_iter())
		.unwrap();
	let mut sync_roots: HashMap<Uuid, SyncRootCallback> = HashMap::new();
	sync_roots.insert(trashed.uuid, Box::new(|_| {}));
	sync_roots.insert(nested.uuid, Box::new(|_| {}));
	state.set_test_sync_roots(sync_roots);

	state
		.finalize_resync_now(ResyncListing {
			per_root_raw: staged(
				&state,
				vec![(
					nested.uuid,
					Some(listed_dir(3, mid.uuid)),
					vec![listed_dir(4, nested.uuid)],
					Vec::new(),
				)],
			),
			file_root_heads: Vec::new(),
			deleted_file_roots: Vec::new(),
			file_transient: Vec::new(),
			deleted_roots: vec![trashed.uuid],
			any_transient: false,
			memory_refused: Vec::new(),
			remote_under_lock: 100,
		})
		.unwrap();

	assert_eq!(
		state.sync_roots.keys().copied().collect::<Vec<_>>(),
		[nested.uuid],
		"only the trashed root is dropped"
	);
	let msg = msg_rx.try_recv().expect("a SyncRootsDeleted message");
	assert!(
		matches!(&msg[..], [CacheMessage::SyncRootsDeleted(roots)] if *roots == [trashed.uuid]),
		"the notification names the trashed root alone, got {msg:?}"
	);
	assert!(!item_exists(&state, inner), "the listing is not stored");
	assert!(state.needs_resync().unwrap(), "the resync retries");
}

/// `finalize_resync` must NOT advance the watermark or clear `needs_resync` when EVERY root failed to
/// list with a transient (non-not-found) error: committing an empty convergence would jump the
/// watermark past — and clear the flag for — a gap that was never reconciled (silent data loss). A
/// later cycle must retry instead.
#[test]
fn finalize_resync_all_transient_failure_preserves_watermark_and_flag() {
	let mut state = CacheState::new_in_memory();
	let account_root = state.root_uuid;
	let b = cache_dir(1, account_root);
	state.upsert_dirs(once(&b)).unwrap();
	let mut sync_roots: HashMap<Uuid, SyncRootCallback> = HashMap::new();
	sync_roots.insert(b.uuid, Box::new(|_| {}));
	state.set_test_sync_roots(sync_roots);

	// A real prior watermark + a pending hole that this resync is meant to heal.
	state.set_watermark(50).unwrap();
	state.mark_needs_resync().unwrap();

	// The locked block got the lock + snapshot id (remote_under_lock = 100) but every root then failed
	// transiently: nothing listed, nothing deleted, `any_transient` set.
	state
		.finalize_resync_now(ResyncListing {
			per_root_raw: Vec::new(),
			file_root_heads: Vec::new(),
			deleted_file_roots: Vec::new(),
			file_transient: Vec::new(),
			deleted_roots: Vec::new(),
			any_transient: true,
			memory_refused: Vec::new(),
			remote_under_lock: 100,
		})
		.unwrap();

	assert_eq!(
		state.watermark().unwrap(),
		Some(50),
		"the watermark must NOT jump to the snapshot id when nothing was reconciled"
	);
	assert!(
		state.needs_resync().unwrap(),
		"needs_resync must stay set so a later cycle retries"
	);
}

/// Two sync roots for the resync-retry tests: A listed with one child dir, B registered beside it.
/// `needs_resync` starts clear, as when the gap-check starts the resync, so each test sees the flag
/// the resync itself leaves.
fn two_roots_one_listed() -> (CacheState, Uuid, Uuid) {
	let mut state = CacheState::new_in_memory();
	let a = cache_dir(1, state.root_uuid);
	let b = cache_dir(2, state.root_uuid);
	state.upsert_dirs([&a, &b].into_iter()).unwrap();
	let mut sync_roots: HashMap<Uuid, SyncRootCallback> = HashMap::new();
	sync_roots.insert(a.uuid, Box::new(|_| {}));
	sync_roots.insert(b.uuid, Box::new(|_| {}));
	state.set_test_sync_roots(sync_roots);
	(state, a.uuid, b.uuid)
}

/// The `converged` answer of every `Finished` report sent so far.
fn finished_reports(msg_rx: &mut tokio::sync::mpsc::Receiver<Vec<CacheMessage>>) -> Vec<bool> {
	let mut finished = Vec::new();
	while let Ok(messages) = msg_rx.try_recv() {
		for message in messages {
			if let CacheMessage::ResyncProgress(ResyncProgress::Finished { converged }) = message {
				finished.push(converged);
			}
		}
	}
	finished
}

/// A's listing, with one child dir (uuid 3).
fn root_a_listing(state: &CacheState, a: Uuid) -> RawListing {
	(
		a,
		Some(listed_dir(1, state.root_uuid)),
		vec![listed_dir(3, a)],
		Vec::new(),
	)
}

fn memory_refusal() -> crate::Error {
	crate::Error::custom(
		ErrorKind::InsufficientMemory,
		"failed to allocate memory for the response body",
	)
}

/// A resync whose only unlisted root was refused for memory arms no retry timer: listing it again
/// would fail the same way. It still leaves `needs_resync` set for the next trigger, applies the
/// root that listed, and reports the refused root.
#[test]
fn a_root_refused_for_memory_arms_no_retry_while_the_other_root_applies() {
	let (mut state, a, b) = two_roots_one_listed();
	let (msg_tx, mut msg_rx) = tokio::sync::mpsc::channel(8);
	state.msg_sender = msg_tx;
	let listing = ResyncListing {
		per_root_raw: staged(&state, vec![root_a_listing(&state, a)]),
		file_root_heads: Vec::new(),
		deleted_file_roots: Vec::new(),
		file_transient: Vec::new(),
		deleted_roots: Vec::new(),
		any_transient: false,
		memory_refused: vec![(b, memory_refusal())],
		remote_under_lock: 100,
	};

	let finalized = state.finalize_resync_now(listing);
	assert_eq!(finalized.as_ref().ok(), Some(&ResyncRetry::NextTrigger));
	let since = state.reach.mark();
	state.settle_resync(finalized, None, since).unwrap();

	assert_eq!(state.resync_retry, None, "no retry timer is armed");
	assert!(state.needs_resync().unwrap(), "needs_resync stays set");
	assert!(
		item_exists(&state, Uuid::from_u128(3)),
		"the root that listed is applied"
	);
	let mut refused = Vec::new();
	let mut finished = Vec::new();
	while let Ok(messages) = msg_rx.try_recv() {
		for message in messages {
			match message {
				CacheMessage::Error(errors) => {
					for error in errors {
						if let CacheError::SyncRootListingRefused { uuid, error } = error {
							refused.push((uuid, error.kind()));
						}
					}
				}
				CacheMessage::ResyncProgress(ResyncProgress::Finished { converged }) => {
					finished.push(converged);
				}
				CacheMessage::ResyncProgress(_) | CacheMessage::SyncRootsDeleted(_) => {}
			}
		}
	}
	assert_eq!(refused, [(b, ErrorKind::InsufficientMemory)]);
	assert_eq!(finished, [false], "the resync reports itself unconverged");
}

/// A root whose sync-root node fails to materialize keeps the retry timer even when the only other
/// unlisted root was refused for memory: only refusals for memory wait for the next trigger.
#[test]
fn a_root_that_fails_to_materialize_beside_a_refused_root_keeps_the_retry_timer() {
	let (mut state, a, b) = two_roots_one_listed();
	let listing = ResyncListing {
		per_root_raw: staged(
			&state,
			vec![(
				a,
				Some(undecodable_dir(1, state.root_uuid)),
				vec![listed_dir(3, a)],
				Vec::new(),
			)],
		),
		file_root_heads: Vec::new(),
		deleted_file_roots: Vec::new(),
		file_transient: Vec::new(),
		deleted_roots: Vec::new(),
		any_transient: false,
		memory_refused: vec![(b, memory_refusal())],
		remote_under_lock: 100,
	};

	let finalized = state.finalize_resync_now(listing);
	assert_eq!(finalized.as_ref().ok(), Some(&ResyncRetry::Timer));
	let since = state.reach.mark();
	state.settle_resync(finalized, None, since).unwrap();

	assert!(state.resync_retry.is_some(), "the retry timer is armed");
	assert!(state.needs_resync().unwrap(), "needs_resync stays set");
	assert!(
		!item_exists(&state, Uuid::from_u128(3)),
		"the root that failed to materialize is not applied"
	);
}

/// A resync every root of which was refused for memory keeps the watermark, sets the flag for the
/// next trigger, reports itself unconverged, and arms no retry timer.
#[test]
fn a_resync_with_every_root_refused_for_memory_keeps_the_watermark_and_arms_no_retry() {
	let (mut state, a, b) = two_roots_one_listed();
	let (msg_tx, mut msg_rx) = tokio::sync::mpsc::channel(8);
	state.msg_sender = msg_tx;
	state.set_watermark(50).unwrap();
	let listing = ResyncListing {
		per_root_raw: Vec::new(),
		file_root_heads: Vec::new(),
		deleted_file_roots: Vec::new(),
		file_transient: Vec::new(),
		deleted_roots: Vec::new(),
		any_transient: false,
		memory_refused: vec![(a, memory_refusal()), (b, memory_refusal())],
		remote_under_lock: 100,
	};

	let finalized = state.finalize_resync_now(listing);
	assert_eq!(finalized.as_ref().ok(), Some(&ResyncRetry::NextTrigger));
	let since = state.reach.mark();
	state.settle_resync(finalized, None, since).unwrap();

	assert_eq!(state.resync_retry, None, "no retry timer is armed");
	assert_eq!(state.watermark().unwrap(), Some(50));
	assert!(state.needs_resync().unwrap(), "needs_resync is set");
	assert_eq!(
		finished_reports(&mut msg_rx),
		[false],
		"the resync reports itself unconverged"
	);
}

/// A transient listing failure (a request that did not reach the server) still arms the retry timer.
#[test]
fn a_transient_listing_failure_still_arms_the_retry_timer() {
	let (mut state, a, b) = two_roots_one_listed();
	let mut skips = RootSkips::default();
	skips.note(
		b,
		crate::Error::custom(ErrorKind::Reqwest, "error sending request"),
	);
	let RootSkips {
		any_transient,
		transport,
		memory_refused,
	} = skips;
	let listing = ResyncListing {
		per_root_raw: staged(&state, vec![root_a_listing(&state, a)]),
		file_root_heads: Vec::new(),
		deleted_file_roots: Vec::new(),
		file_transient: Vec::new(),
		deleted_roots: Vec::new(),
		any_transient,
		memory_refused,
		remote_under_lock: 100,
	};

	let finalized = state.finalize_resync_now(listing);
	assert_eq!(finalized.as_ref().ok(), Some(&ResyncRetry::Timer));
	let since = state.reach.mark();
	state.settle_resync(finalized, transport, since).unwrap();

	assert!(state.resync_retry.is_some(), "the retry timer is armed");
	assert!(state.needs_resync().unwrap(), "needs_resync stays set");
}

/// A root refused for memory beside a root that failed transiently: the transient one still needs the
/// timer.
#[test]
fn a_memory_refusal_beside_a_transient_failure_still_arms_the_retry_timer() {
	let (mut state, _, b) = two_roots_one_listed();
	let listing = ResyncListing {
		per_root_raw: Vec::new(),
		file_root_heads: Vec::new(),
		deleted_file_roots: Vec::new(),
		file_transient: Vec::new(),
		deleted_roots: Vec::new(),
		any_transient: true,
		memory_refused: vec![(b, memory_refusal())],
		remote_under_lock: 100,
	};

	let finalized = state.finalize_resync_now(listing);
	assert_eq!(finalized.as_ref().ok(), Some(&ResyncRetry::Timer));
	let since = state.reach.mark();
	state.settle_resync(finalized, None, since).unwrap();

	assert!(state.resync_retry.is_some(), "the retry timer is armed");
	assert!(state.needs_resync().unwrap(), "needs_resync is set");
}

/// A resync started without the flag, as the gap-check starts one, whose every root failed
/// transiently sets the flag and reports itself unconverged, so the retry has work to find.
#[test]
fn a_resync_with_every_root_failed_transiently_is_not_reported_converged() {
	let (mut state, _, _) = two_roots_one_listed();
	let (msg_tx, mut msg_rx) = tokio::sync::mpsc::channel(8);
	state.msg_sender = msg_tx;
	state.set_watermark(50).unwrap();
	let listing = ResyncListing {
		per_root_raw: Vec::new(),
		file_root_heads: Vec::new(),
		deleted_file_roots: Vec::new(),
		file_transient: Vec::new(),
		deleted_roots: Vec::new(),
		any_transient: true,
		memory_refused: Vec::new(),
		remote_under_lock: 100,
	};

	let finalized = state.finalize_resync_now(listing);
	assert_eq!(finalized.as_ref().ok(), Some(&ResyncRetry::Timer));
	let since = state.reach.mark();
	state.settle_resync(finalized, None, since).unwrap();

	assert!(state.resync_retry.is_some(), "the retry timer is armed");
	assert_eq!(state.watermark().unwrap(), Some(50));
	assert!(state.needs_resync().unwrap(), "needs_resync is set");
	assert_eq!(
		finished_reports(&mut msg_rx),
		[false],
		"the resync reports itself unconverged"
	);
}

/// A root skipped for memory is kept apart from the transient skips, and is not a transport failure.
#[test]
fn a_root_skipped_for_memory_is_kept_apart_from_the_transient_skips() {
	let root = Uuid::from_u128(9);
	let mut skips = RootSkips::default();
	skips.note(root, memory_refusal());
	assert!(!skips.any_transient);
	assert!(skips.transport.is_none());
	assert_eq!(
		skips
			.memory_refused
			.iter()
			.map(|(uuid, error)| (*uuid, error.kind()))
			.collect::<Vec<_>>(),
		[(root, ErrorKind::InsufficientMemory)]
	);

	skips.note(
		root,
		crate::Error::custom(ErrorKind::Reqwest, "error sending request"),
	);
	assert!(skips.any_transient);
	assert_eq!(
		skips.transport.as_ref().map(crate::Error::kind),
		Some(ErrorKind::Reqwest)
	);
}

/// In selective-sync mode a `DeleteAll` wipes the subdir-roots' ancestry rows, so the membership gate
/// would then drop every subsequent live event. The handler must mark a resync so the cache re-lists
/// and re-converges, rather than silently going dark for the rest of the session.
#[test]
fn delete_all_marks_needs_resync() {
	let mut state = CacheState::new_in_memory();
	let account_root = state.root_uuid;
	// Selective config: a subdir root A (the account root is NOT itself a sync root).
	let a = cache_dir(1, account_root);
	state.upsert_dirs(once(&a)).unwrap();
	let mut sync_roots: HashMap<Uuid, SyncRootCallback> = HashMap::new();
	sync_roots.insert(a.uuid, Box::new(|_| {}));
	state.set_test_sync_roots(sync_roots);

	assert!(!state.needs_resync().unwrap(), "starts clear");
	state
		.apply_event(
			CacheEventType::Global(GlobalEvent::DeleteAll),
			EventTrust::Checked,
		)
		.unwrap();

	assert!(
		state.needs_resync().unwrap(),
		"DeleteAll wiped the root ancestry, so a resync must be scheduled to re-converge"
	);
}

/// `apply_resync` dispatches its synthetics to the owning registrations: creates ride the
/// per-anchor fast path (owners resolved once per root), while delete-shaped synthetics keep
/// the exact per-event resolution — both must reach the anchor's callback.
#[test]
fn apply_resync_dispatches_synthetics_through_both_owner_paths() {
	let mut state = CacheState::new_in_memory();
	let root = state.root_uuid;
	let received: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
	let received_cb = received.clone();
	let mut sync_roots: HashMap<Uuid, SyncRootCallback> = HashMap::new();
	sync_roots.insert(
		root,
		Box::new(move |events: &mut dyn Iterator<Item = &CacheEvent<'_>>| {
			received_cb
				.lock()
				.unwrap()
				.extend(events.map(|event| format!("{:?}", event.event)));
		}),
	);
	state.set_test_sync_roots(sync_roots);

	// A pre-cached file the listing will NOT contain (→ a Removed synthetic, exact path) and
	// a listed new dir (→ a New synthetic, fast per-anchor path).
	let stale = cache_file(7, root, 10);
	state.upsert_files(once(&stale)).unwrap();
	let new_dir = cache_dir(2, root);
	state
		.apply_listed(
			vec![(root, vec![new_dir.clone()], vec![])],
			&[],
			Vec::new(),
			50,
			false,
		)
		.unwrap();

	let got = received.lock().unwrap();
	assert!(
		got.iter()
			.any(|event| event.contains("New") && event.contains(&new_dir.uuid.to_string())),
		"the created dir dispatches via the per-anchor owners: {got:?}"
	);
	assert!(
		got.iter()
			.any(|event| event.contains("Removed") && event.contains(&stale.uuid.to_string())),
		"the removed file dispatches via the exact per-event owners: {got:?}"
	);
}

/// A `Removed` of an ordinary (non-root) dir under a sync root leaves the active set unchanged and
/// emits no `SyncRootsDeleted`.
#[test]
fn dir_removed_of_non_root_does_not_touch_the_set() {
	let mut state = CacheState::new_in_memory();
	let account_root = state.root_uuid;
	let (msg_tx, mut msg_rx) = tokio::sync::mpsc::channel(8);
	state.msg_sender = msg_tx;

	let a = cache_dir(1, account_root); // sync root
	let sub = cache_dir(2, a.uuid); // ordinary dir under A
	state.upsert_dirs([&a, &sub].into_iter()).unwrap();
	let mut sync_roots: HashMap<Uuid, SyncRootCallback> = HashMap::new();
	sync_roots.insert(a.uuid, Box::new(|_| {}));
	state.set_test_sync_roots(sync_roots);

	state
		.apply_event(
			CacheEventType::Dir(DirEvent::Removed(sub.uuid)),
			EventTrust::Checked,
		)
		.unwrap();

	assert!(state.sync_roots.contains_key(&a.uuid), "A still active");
	assert!(
		msg_rx.try_recv().is_err(),
		"no SyncRootsDeleted for an ordinary dir removal"
	);
}

/// Dispatch: after the drain applies a batch, a sync root's callback receives the events
/// that touched ITS subtree — and not events outside it.
#[test]
fn dispatch_notifies_only_the_owning_sync_root() {
	use std::sync::{Arc, Mutex};

	let mut state = CacheState::new_in_memory();
	let account_root = state.root_uuid;
	let a = cache_dir(1, account_root);
	state.upsert_dirs(once(&a)).unwrap();

	let received: Arc<Mutex<Vec<Uuid>>> = Arc::new(Mutex::new(Vec::new()));
	let received_cb = received.clone();
	let mut sync_roots: HashMap<Uuid, SyncRootCallback> = HashMap::new();
	sync_roots.insert(
		a.uuid,
		Box::new(move |events: &mut dyn Iterator<Item = &CacheEvent<'_>>| {
			let mut got = received_cb.lock().unwrap();
			for event in events {
				let uuid = match &event.event {
					CacheEventType::File(FileEvent::New(f)) => f.uuid,
					CacheEventType::Dir(DirEvent::New(d)) => d.uuid,
					_ => continue,
				};
				got.push(uuid);
			}
		}),
	);
	state.set_test_sync_roots(sync_roots);

	// A New under A (in-root) and a New under the account root (out-of-root, not a sync root).
	let in_root = cache_file(2, a.uuid, 100);
	let out_of_root = cache_dir(3, account_root);
	state
		.insert_event(&CacheEvent {
			id: Some(1),
			event: CacheEventType::File(FileEvent::New(in_root.clone())),
		})
		.unwrap();
	state
		.insert_event(&CacheEvent {
			id: Some(2),
			event: CacheEventType::Dir(DirEvent::New(out_of_root.clone())),
		})
		.unwrap();

	state.drain_persisted().unwrap();

	let got = received.lock().unwrap();
	assert!(
		got.contains(&in_root.uuid),
		"A's callback received the in-root file"
	);
	assert!(
		!got.contains(&out_of_root.uuid),
		"A's callback did NOT receive the out-of-root dir"
	);
}

/// a move from sync root A to sync root B notifies BOTH — A (the item left, resolved from the
/// pre-move parent snapshot) and B (the item arrived, resolved post-apply).
#[test]
fn dispatch_move_between_sync_roots_notifies_both() {
	use std::sync::{Arc, Mutex};

	let mut state = CacheState::new_in_memory();
	let account_root = state.root_uuid;
	let a = cache_dir(1, account_root);
	let b = cache_dir(2, account_root);
	let file = cache_file(3, a.uuid, 100); // initially under A
	state.upsert_dirs([&a, &b].into_iter()).unwrap();
	state.upsert_files(once(&file)).unwrap();

	let a_got = Arc::new(Mutex::new(false));
	let b_got = Arc::new(Mutex::new(false));
	let (a_cb, b_cb) = (a_got.clone(), b_got.clone());
	let mut sync_roots: HashMap<Uuid, SyncRootCallback> = HashMap::new();
	sync_roots.insert(
		a.uuid,
		Box::new(move |events: &mut dyn Iterator<Item = &CacheEvent<'_>>| {
			if events.next().is_some() {
				*a_cb.lock().unwrap() = true;
			}
		}),
	);
	sync_roots.insert(
		b.uuid,
		Box::new(move |events: &mut dyn Iterator<Item = &CacheEvent<'_>>| {
			if events.next().is_some() {
				*b_cb.lock().unwrap() = true;
			}
		}),
	);
	state.set_test_sync_roots(sync_roots);

	let moved = cache_file(3, b.uuid, 100); // same uuid, now under B
	state
		.insert_event(&CacheEvent {
			id: Some(1),
			event: CacheEventType::File(FileEvent::Move(moved)),
		})
		.unwrap();
	state.drain_persisted().unwrap();

	assert!(
		*a_got.lock().unwrap(),
		"A (old parent) notified of the move-out"
	);
	assert!(
		*b_got.lock().unwrap(),
		"B (new parent) notified of the move-in"
	);
}

/// Dispatch isolates a panicking callback: a panic in one root's callback is caught (surfaced as a
/// status error) and does NOT suppress another root's callback or stall the drain.
#[test]
fn dispatch_isolates_a_panicking_callback() {
	use std::sync::{Arc, Mutex};

	let mut state = CacheState::new_in_memory();
	let account_root = state.root_uuid;
	let (msg_tx, mut msg_rx) = tokio::sync::mpsc::channel(8);
	state.msg_sender = msg_tx;

	let a = cache_dir(1, account_root);
	let b = cache_dir(2, account_root);
	state.upsert_dirs([&a, &b].into_iter()).unwrap();

	let b_called = Arc::new(Mutex::new(false));
	let b_cb = b_called.clone();
	let mut sync_roots: HashMap<Uuid, SyncRootCallback> = HashMap::new();
	sync_roots.insert(
		a.uuid,
		Box::new(|_: &mut dyn Iterator<Item = &CacheEvent<'_>>| {
			panic!("boom from root A's callback");
		}),
	);
	sync_roots.insert(
		b.uuid,
		Box::new(move |events: &mut dyn Iterator<Item = &CacheEvent<'_>>| {
			if events.next().is_some() {
				*b_cb.lock().unwrap() = true;
			}
		}),
	);
	state.set_test_sync_roots(sync_roots);

	// One New under A (fires A's panicking callback) and one under B.
	state
		.insert_event(&CacheEvent {
			id: Some(1),
			event: CacheEventType::File(FileEvent::New(cache_file(10, a.uuid, 100))),
		})
		.unwrap();
	state
		.insert_event(&CacheEvent {
			id: Some(2),
			event: CacheEventType::File(FileEvent::New(cache_file(11, b.uuid, 100))),
		})
		.unwrap();

	// The drain must complete despite A's callback panicking.
	state.drain_persisted().unwrap();

	assert!(
		*b_called.lock().unwrap(),
		"B's callback still fired despite A's panic"
	);
	let msg = msg_rx
		.try_recv()
		.expect("a status message for the caught panic");
	assert!(
		msg.iter().any(|m| matches!(
			m,
			CacheMessage::Error(errs)
				if errs.iter().any(|e| matches!(e, CacheError::SyncRootCallbackPanic(_)))
		)),
		"the panic surfaced as SyncRootCallbackPanic, got {msg:?}"
	);
}

/// A `DeleteAll` driven through the drain wipes every non-root item, schedules a resync, AND
/// notifies EVERY configured sync root's callback (it is account-global).
#[test]
fn delete_all_through_drain_wipes_resyncs_and_notifies_all_roots() {
	use std::sync::{Arc, Mutex};

	let mut state = CacheState::new_in_memory();
	let account_root = state.root_uuid;
	let a = cache_dir(1, account_root);
	let b = cache_dir(2, account_root);
	let fa = cache_file(10, a.uuid, 100);
	state.upsert_dirs([&a, &b].into_iter()).unwrap();
	state.upsert_files(once(&fa)).unwrap();

	let a_got = Arc::new(Mutex::new(false));
	let b_got = Arc::new(Mutex::new(false));
	let (a_cb, b_cb) = (a_got.clone(), b_got.clone());
	let mut sync_roots: HashMap<Uuid, SyncRootCallback> = HashMap::new();
	sync_roots.insert(
		a.uuid,
		Box::new(move |events: &mut dyn Iterator<Item = &CacheEvent<'_>>| {
			if events.next().is_some() {
				*a_cb.lock().unwrap() = true;
			}
		}),
	);
	sync_roots.insert(
		b.uuid,
		Box::new(move |events: &mut dyn Iterator<Item = &CacheEvent<'_>>| {
			if events.next().is_some() {
				*b_cb.lock().unwrap() = true;
			}
		}),
	);
	state.set_test_sync_roots(sync_roots);

	state
		.insert_event(&CacheEvent {
			id: Some(1),
			event: CacheEventType::Global(GlobalEvent::DeleteAll),
		})
		.unwrap();
	state.drain_persisted().unwrap();

	assert_eq!(item_count(&state), 1, "only the account-root item remains");
	assert!(
		state.needs_resync().unwrap(),
		"DeleteAll schedules a resync"
	);
	assert!(
		*a_got.lock().unwrap(),
		"root A notified of the account-global DeleteAll"
	);
	assert!(
		*b_got.lock().unwrap(),
		"root B notified of the account-global DeleteAll"
	);
}

/// App close/resume at the storage layer: opening the SAME DB file again preserves items, the
/// watermark, and the `needs_resync` flag (`init_db` only wipes on a version mismatch).
#[test]
fn state_persists_across_reopen_on_same_db_file() {
	let path = std::env::temp_dir().join(format!("filen-cache-reopen-{}.db", Uuid::new_v4()));
	let root = Uuid::new_v4();
	{
		let mut state = CacheState::new_on_path(&path, root);
		state.upsert_dirs(once(&cache_dir(1, root))).unwrap();
		state.set_watermark(4242).unwrap();
		state.mark_needs_resync().unwrap();
	} // drop → SQLite connection closed → WAL checkpointed/flushed

	{
		let state = CacheState::new_on_path(&path, root);
		assert_eq!(
			state.watermark().unwrap(),
			Some(4242),
			"watermark survives reopen"
		);
		assert!(
			item_exists(&state, Uuid::from_u128(1)),
			"items survive reopen"
		);
		assert!(
			state.needs_resync().unwrap(),
			"needs_resync flag survives reopen"
		);
	}

	let _ = std::fs::remove_file(&path);
	let _ = std::fs::remove_file(path.with_extension("db-wal"));
	let _ = std::fs::remove_file(path.with_extension("db-shm"));
}

/// On a REOPENED DB connection, deleting a dir must still recursively cascade-delete its whole
/// subtree (grandchildren included). This needs `recursive_triggers` + `foreign_keys` set on EVERY
/// connection — they are per-connection pragmas that revert to OFF on a fresh open, so applying them
/// only inside the schema-creating `INIT` (skipped on a version-matching reopen) leaves the cascade
/// non-recursive after a restart.
#[test]
fn cascade_delete_recurses_on_a_reopened_db() {
	let path =
		std::env::temp_dir().join(format!("filen-cache-reopen-cascade-{}.db", Uuid::new_v4()));
	let root = Uuid::new_v4();
	{
		// First open creates the schema (version mismatch → INIT runs).
		let mut state = CacheState::new_on_path(&path, root);
		let a = cache_dir(1, root);
		let b = cache_dir(2, a.uuid);
		let file = cache_file(3, b.uuid, 100);
		state.upsert_dirs([&a, &b].into_iter()).unwrap();
		state.upsert_files(once(&file)).unwrap();
	} // connection closed

	// Reopen the SAME db: version matches now, so init_db early-returns BEFORE re-running INIT.
	let mut state = CacheState::new_on_path(&path, root);
	let (a, b, file) = (Uuid::from_u128(1), Uuid::from_u128(2), Uuid::from_u128(3));
	assert!(
		item_exists(&state, b) && item_exists(&state, file),
		"subtree present after reopen"
	);

	// Delete A: the cascade trigger must recurse through B down to the grandchild file.
	state.delete_items(once(a)).unwrap();

	assert!(!item_exists(&state, a), "A deleted");
	assert!(!item_exists(&state, b), "B (child) cascade-deleted");
	assert!(
		!item_exists(&state, file),
		"grandchild file recursively cascade-deleted (recursive_triggers must be set on reopen)"
	);

	let _ = std::fs::remove_file(&path);
	let _ = std::fs::remove_file(path.with_extension("db-wal"));
	let _ = std::fs::remove_file(path.with_extension("db-shm"));
}

/// With `W=None`, the contiguous frontier must seed off the first applied id — NOT 1 — so a
/// real account (which starts at a high counter) advances its watermark instead of freezing.
#[test]
fn drain_advances_watermark_from_high_first_id() {
	let mut state = CacheState::new_in_memory();
	let root = state.root_uuid;
	state
		.insert_event(&dir_new_event(Some(5000), Uuid::from_u128(1), root))
		.unwrap();
	state
		.insert_event(&dir_new_event(Some(5001), Uuid::from_u128(2), root))
		.unwrap();

	let resync = state.drain_persisted().unwrap();

	assert!(!resync, "a contiguous run needs no resync");
	assert_eq!(state.watermark().unwrap(), Some(5001));
	assert_eq!(item_count(&state), 3, "root + 2 applied dirs");
	assert!(state.load_event_batch(10).unwrap().0.is_empty());
}

/// A hole (id 2 missing) is still applied to `items`, but the watermark holds at the
/// contiguous frontier (1) and a resync is requested. The durable `needs_resync` flag is set
/// by the drain ITSELF (atomically, in `commit_drain_batch`) — no separate best-effort write.
#[test]
fn drain_holds_watermark_at_hole_and_requests_resync() {
	let mut state = CacheState::new_in_memory();
	let root = state.root_uuid;
	state
		.insert_event(&dir_new_event(Some(1), Uuid::from_u128(1), root))
		.unwrap();
	state
		.insert_event(&dir_new_event(Some(3), Uuid::from_u128(3), root))
		.unwrap();

	assert!(!state.needs_resync().unwrap(), "flag starts clear");
	let resync = state.drain_persisted().unwrap();

	assert!(resync, "a hole requests a resync");
	assert!(
		state.needs_resync().unwrap(),
		"the drain durably recorded needs_resync atomically with the batch commit"
	);
	assert_eq!(
		state.watermark().unwrap(),
		Some(1),
		"watermark holds at the gap-free frontier, NOT past the hole"
	);
	assert_eq!(item_count(&state), 3, "both events still applied to items");
	assert!(state.load_event_batch(10).unwrap().0.is_empty());
}

/// Events at or below the watermark are deduped (simulates a crash after `set_watermark` but
/// before the rows were deleted): they are NOT re-applied, but ARE consumed.
#[test]
fn drain_dedups_events_at_or_below_watermark() {
	let mut state = CacheState::new_in_memory();
	let root = state.root_uuid;
	state.set_watermark(2).unwrap();
	state
		.insert_event(&dir_new_event(Some(1), Uuid::from_u128(1), root))
		.unwrap();
	state
		.insert_event(&dir_new_event(Some(2), Uuid::from_u128(2), root))
		.unwrap();

	let resync = state.drain_persisted().unwrap();

	assert!(!resync);
	assert_eq!(
		item_count(&state),
		1,
		"deduped events do not re-apply (root only)"
	);
	assert_eq!(state.watermark().unwrap(), Some(2), "watermark unchanged");
	assert!(state.load_event_batch(10).unwrap().0.is_empty());
}

/// Re-draining the same events (a crash where rows were applied but not deleted) is idempotent.
#[test]
fn drain_is_idempotent_across_a_replay() {
	let mut state = CacheState::new_in_memory();
	let root = state.root_uuid;
	let one = dir_new_event(Some(1), Uuid::from_u128(1), root);
	let three = dir_new_event(Some(3), Uuid::from_u128(3), root);
	state.insert_event(&one).unwrap();
	state.insert_event(&three).unwrap();
	state.drain_persisted().unwrap();

	// Re-insert the very same events (crash replay) and drain again.
	state.insert_event(&one).unwrap();
	state.insert_event(&three).unwrap();
	state.drain_persisted().unwrap();

	assert_eq!(item_count(&state), 3, "replay produced no duplicate rows");
	assert_eq!(state.watermark().unwrap(), Some(1));
	assert!(state.load_event_batch(10).unwrap().0.is_empty());
}

/// A corrupt row is quarantined (deleted) during the drain, the good event still applies, and
/// a resync is requested to recover the lost one.
#[test]
fn drain_quarantines_corrupt_row_and_requests_resync() {
	let mut state = CacheState::new_in_memory();
	let root = state.root_uuid;
	state
		.insert_event(&dir_new_event(Some(1), Uuid::from_u128(1), root))
		.unwrap();
	state
		.db
		.execute(
			"INSERT INTO events (drive_message_id, synthetic, payload) VALUES (2, FALSE, ?1)",
			[b"garbage".as_slice()],
		)
		.unwrap();

	let resync = state.drain_persisted().unwrap();

	assert!(resync, "a corrupt row forces a resync");
	assert_eq!(
		item_count(&state),
		2,
		"the good event applied (root + 1 dir)"
	);
	assert!(
		state.load_event_batch(10).unwrap().0.is_empty(),
		"the corrupt row was quarantined (deleted)"
	);
}

/// A lost low id (here a corrupt row at id=1) must NOT let a later good id (id=2) free-seed the
/// frontier — the watermark must stay below the lost id, with a resync requested. A `None`
/// frontier must not accept a later id as "contiguous" and silently claim coverage of the lost id.
#[test]
fn drain_does_not_advance_watermark_past_a_lost_low_id() {
	let mut state = CacheState::new_in_memory();
	let root = state.root_uuid;
	// Corrupt (lost) row at id=1, good event at id=2 — watermark starts None.
	state
		.db
		.execute(
			"INSERT INTO events (drive_message_id, synthetic, payload) VALUES (1, FALSE, ?1)",
			[b"garbage".as_slice()],
		)
		.unwrap();
	state
		.insert_event(&dir_new_event(Some(2), Uuid::from_u128(2), root))
		.unwrap();

	let resync = state.drain_persisted().unwrap();

	assert!(resync, "a lost low id forces a resync");
	assert_eq!(
		state.watermark().unwrap(),
		None,
		"watermark must NOT jump past the lost id=1"
	);
	assert_eq!(item_count(&state), 2, "the good event (id=2) still applied");
	assert!(state.load_event_batch(10).unwrap().0.is_empty());
}

/// The contiguous-prefix frontier carries ACROSS `BATCH_SIZE` load boundaries: a contiguous run
/// longer than one batch advances the watermark all the way to the last id (the frontier is not
/// reset or re-seeded between batches).
#[test]
fn drain_advances_watermark_across_batch_boundaries() {
	let mut state = CacheState::new_in_memory();
	let root = state.root_uuid;
	let total = (BATCH_SIZE + 50) as u64; // spans two load batches
	for id in 1..=total {
		state
			.insert_event(&dir_new_event(Some(id), Uuid::from_u128(id as u128), root))
			.unwrap();
	}

	let resync = state.drain_persisted().unwrap();

	assert!(!resync, "a fully contiguous run needs no resync");
	assert_eq!(
		state.watermark().unwrap(),
		Some(total),
		"watermark advances through BOTH batches to the last id"
	);
	assert_eq!(
		item_count(&state),
		1 + total as i64,
		"root + every applied dir"
	);
	assert!(
		state.load_event_batch(10).unwrap().0.is_empty(),
		"store fully drained"
	);
}

/// A hole detected in an EARLIER batch keeps the watermark held even as LATER batches apply: the
/// `frontier_broken` barrier carries across the batch boundary, so a high id in a later batch can
/// never free the watermark past the lost low id.
#[test]
fn drain_holds_watermark_at_a_hole_across_batch_boundaries() {
	let mut state = CacheState::new_in_memory();
	let root = state.root_uuid;
	// id 1 applies; id 2 is the hole; ids 3..=total are contiguous from 3 and span a second batch.
	let total = (BATCH_SIZE + 50) as u64;
	state
		.insert_event(&dir_new_event(Some(1), Uuid::from_u128(1), root))
		.unwrap();
	for id in 3..=total {
		state
			.insert_event(&dir_new_event(Some(id), Uuid::from_u128(id as u128), root))
			.unwrap();
	}

	let resync = state.drain_persisted().unwrap();

	assert!(resync, "the hole forces a resync");
	assert!(
		state.needs_resync().unwrap(),
		"needs_resync recorded durably"
	);
	assert_eq!(
		state.watermark().unwrap(),
		Some(1),
		"watermark held at the contiguous frontier (1), not freed by a later batch's high id"
	);
	assert!(
		usize::try_from(item_count(&state)).unwrap() > BATCH_SIZE + 1,
		"every event still applied across both batches (the hole holds the watermark, not the apply)"
	);
}

/// A `NoOp` frontier marker advances the watermark (it carries a real id) but mutates nothing.
#[test]
fn drain_noop_event_advances_watermark_without_mutating() {
	let mut state = CacheState::new_in_memory();
	let root = state.root_uuid;
	state
		.insert_event(&CacheEvent {
			id: Some(1),
			event: CacheEventType::NoOp,
		})
		.unwrap();
	state
		.insert_event(&dir_new_event(Some(2), Uuid::from_u128(2), root))
		.unwrap();

	let resync = state.drain_persisted().unwrap();

	assert!(!resync, "noop(1) + dir(2) is a contiguous run");
	assert_eq!(
		item_count(&state),
		2,
		"only the dir mutated items (root + dir)"
	);
	assert_eq!(
		state.watermark().unwrap(),
		Some(2),
		"the NoOp marker advances the frontier through id=1"
	);
}

/// The callback's router must NEVER drop an event while under the cap: every routed event lands in
/// the single unbounded channel and nothing is shed.
#[test]
fn route_thread_event_buffers_without_dropping_under_cap() {
	let (events_tx, events_rx) = tokio::sync::mpsc::channel(EVENT_SHED_CAP);
	let shed = AtomicBool::new(false);

	let total = 100;
	for id in 0..total as u64 {
		route_thread_event(
			CacheThreadEvent::Socket(CacheEventMaybeDecrypted::FrontierAdvance { id }),
			&events_tx,
			&shed,
		);
	}

	assert_eq!(
		events_rx.len(),
		total,
		"every routed event is buffered (zero loss)"
	);
	assert!(
		!shed.load(Ordering::Acquire),
		"well under the cap, so nothing is shed"
	);
}

/// once the channel is full (its capacity IS the shed cap), the router SHEDS further events
/// (bounded memory) and latches `shed` instead of growing without bound.
#[test]
fn route_thread_event_sheds_at_cap() {
	let cap = 4;
	let (events_tx, events_rx) = tokio::sync::mpsc::channel(cap);
	let shed = AtomicBool::new(false);

	// Fill exactly to the cap, then route a handful more.
	for id in 0..(cap as u64 + 5) {
		route_thread_event(
			CacheThreadEvent::Socket(CacheEventMaybeDecrypted::FrontierAdvance { id }),
			&events_tx,
			&shed,
		);
	}

	assert_eq!(
		events_rx.len(),
		cap,
		"the channel is capped at the shed cap; excess events are shed, not buffered"
	);
	assert!(
		shed.load(Ordering::Acquire),
		"the shed latch is set so the worker can record a recovery resync"
	);
}

/// the per-connection PRAGMAs apply on every open — including a REOPEN, where the version check
/// skips INIT — since none of them persist in the DB file.
#[test]
fn init_db_applies_per_connection_pragmas_on_reopen() {
	let dir = std::env::temp_dir().join(format!("filen-cache-pragma-{}", Uuid::new_v4()));
	std::fs::create_dir_all(&dir).unwrap();
	let path = dir.join("cache.db");
	let root = Uuid::new_v4();
	drop(CacheState::new_on_path(&path, root)); // first open: full INIT
	let state = CacheState::new_on_path(&path, root); // reopen: INIT skipped

	let pragma = |name: &str| -> i64 {
		state
			.db
			.query_row(&format!("PRAGMA {name}"), [], |row| row.get(name))
			.unwrap()
	};
	assert_eq!(
		pragma(PRAGMA_SYNCHRONOUS),
		1,
		"synchronous = NORMAL on every open"
	);
	// The memory bounds: a 4 MiB page cache (a negative `cache_size` is KiB), no memory map, and
	// TEMP storage in a file (1 = FILE).
	assert_eq!(
		pragma(PRAGMA_CACHE_SIZE),
		-4096,
		"page-cache budget on every open"
	);
	assert_eq!(pragma(PRAGMA_MMAP_SIZE), 0, "no memory map on any open");
	assert_eq!(
		pragma(PRAGMA_TEMP_STORE),
		1,
		"TEMP storage in a file on every open"
	);

	drop(state);
	let _ = std::fs::remove_dir_all(&dir);
}

/// A resync walks the whole listing through the worker's connection and leaves its page cache
/// full; once the resync is over the worker gives that cache back, so the next read of a page
/// goes to the file again.
#[test]
fn a_finished_resync_gives_back_the_workers_page_cache() {
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("cache.db");
	let mut state = CacheState::new_on_path(&path, Uuid::new_v4());
	state
		.db
		.execute_batch(
			"CREATE TABLE probe (v TEXT); INSERT INTO probe VALUES ('kept-page'); \
			 PRAGMA wal_checkpoint(TRUNCATE);",
		)
		.unwrap();
	let read = |state: &CacheState| -> String {
		state
			.db
			.query_row("SELECT v FROM probe", [], |row| row.get(0))
			.unwrap()
	};
	assert_eq!(read(&state), "kept-page");
	rewrite_behind_sqlite(&path, b"kept-page", b"gone-page");

	drive(state.run_resync_surfacing_errors());

	assert_eq!(
		read(&state),
		"gone-page",
		"the page cache was given back, so the read went to the file"
	);
}

/// a failing apply aborts the batched fast path WITHOUT surfacing errors, and the per-event
/// fallback re-runs the same rows with the pre-batching semantics: the poison event is
/// quarantined (consumed, no torn item/file row pair), the good event still applies, a resync
/// is durably recorded, and no transaction leaks open.
#[test]
fn drain_falls_back_to_per_event_when_a_bulk_apply_fails() {
	let (mut state, producer) = CacheState::new_in_memory_with_producer();
	let root = state.root_uuid;

	let good_dir = cache_dir(2, root);
	let poison_file = cache_file(3, root, 100);
	producer
		.events
		.try_send(CacheThreadEvent::Socket(
			CacheEventMaybeDecrypted::Decrypted(CacheEvent {
				id: Some(1),
				event: CacheEventType::Dir(DirEvent::New(good_dir.clone())),
			}),
		))
		.unwrap();
	producer
		.events
		.try_send(CacheThreadEvent::Socket(
			CacheEventMaybeDecrypted::Decrypted(CacheEvent {
				id: Some(2),
				event: CacheEventType::File(FileEvent::New(poison_file.clone())),
			}),
		))
		.unwrap();
	// Make every file apply fail mid-event (after its items row is written): the bulk pass must roll the
	// whole batch back and the fallback must quarantine ONLY the file event. (A trigger, not a
	// DROP TABLE: items' own triggers reference `files`, so dropping it would poison dir
	// applies too.)
	state
		.db
		.execute_batch(
			"CREATE TRIGGER poison_file_insert BEFORE INSERT ON files BEGIN \
			 SELECT RAISE(ABORT, 'poisoned'); END;",
		)
		.unwrap();

	state.drain_pending(None);

	assert!(
		state.db.is_autocommit(),
		"no transaction may leak open after the fallback"
	);
	assert!(
		state.needs_resync().unwrap(),
		"a quarantined event durably records a resync"
	);
	assert!(
		state.load_event_batch(10).unwrap().0.is_empty(),
		"both events are consumed (the poison one by quarantine)"
	);
	let dir_applied: i64 = state
		.db
		.query_row(
			"SELECT count(*) AS count FROM items WHERE uuid = ?1",
			[good_dir.uuid],
			|row| row.get(COUNT),
		)
		.unwrap();
	assert_eq!(
		dir_applied, 1,
		"the good event still applies via the fallback"
	);
	let torn_file_row: i64 = state
		.db
		.query_row(
			"SELECT count(*) AS count FROM items WHERE uuid = ?1",
			[poison_file.uuid],
			|row| row.get(COUNT),
		)
		.unwrap();
	assert_eq!(
		torn_file_row, 0,
		"the poison event's partial apply is rolled back (no orphan items row)"
	);
	assert_eq!(
		state.watermark().unwrap(),
		Some(1),
		"the watermark holds at the last good id, never crossing the quarantined one"
	);
}

/// when the producer shed events, the worker's drain observes the latch, durably records a
/// resync (so the dropped events are recovered), and clears the latch.
#[test]
fn drain_pending_records_resync_when_events_were_shed() {
	let (mut state, producer) = CacheState::new_in_memory_with_producer();
	producer.shed.store(true, Ordering::Release); // simulate a shed under load

	assert!(!state.needs_resync().unwrap(), "flag starts clear");
	state.drain_pending(None);

	assert!(
		state.needs_resync().unwrap(),
		"a shed forces a durable resync to recover the dropped events"
	);
	assert!(
		!producer.shed.load(Ordering::Acquire),
		"the shed latch is consumed (cleared) by the drain"
	);
}

/// The headline end-to-end guarantee: flooding a large burst through the single unbounded channel
/// (zero loss), the worker persists everything to `events`, the ordered drain applies it all, and
/// the watermark reaches the last id.
#[test]
fn flood_persists_applies_with_zero_loss() {
	let (mut state, producer) = CacheState::new_in_memory_with_producer();
	let root = state.root_uuid;

	let total = 200u64;
	for id in 1..=total {
		let event = CacheThreadEvent::Socket(CacheEventMaybeDecrypted::Decrypted(dir_new_event(
			Some(id),
			Uuid::from_u128(id as u128),
			root,
		)));
		route_thread_event(event, &producer.events, &producer.shed);
	}
	assert!(
		!producer.shed.load(Ordering::Acquire),
		"the flood stays under the shed cap, so nothing is shed"
	);

	state.drain_pending(None);

	assert_eq!(
		item_count(&state),
		1 + total as i64,
		"every flooded event was applied (root + all dirs, zero loss)"
	);
	assert_eq!(
		state.watermark().unwrap(),
		Some(total),
		"watermark advanced to the last contiguous id"
	);
	assert!(
		state.load_event_batch(10).unwrap().0.is_empty(),
		"the events store is fully drained"
	);
}

/// a hole holds the watermark AND durably records that a resync is needed, so the recovery
/// signal is not silently lost (a resync consumes it).
#[test]
fn drain_pending_records_needs_resync_on_a_hole() {
	let (mut state, producer) = CacheState::new_in_memory_with_producer();
	let root = state.root_uuid;
	assert!(!state.needs_resync().unwrap(), "starts clean");

	for id in [1u64, 3] {
		// id 2 is missing → a hole
		producer
			.events
			.try_send(CacheThreadEvent::Socket(
				CacheEventMaybeDecrypted::Decrypted(dir_new_event(
					Some(id),
					Uuid::from_u128(id as u128),
					root,
				)),
			))
			.unwrap();
	}

	state.drain_pending(None);

	assert!(
		state.needs_resync().unwrap(),
		"the hole durably records needs_resync"
	);
	assert_eq!(
		state.watermark().unwrap(),
		Some(1),
		"watermark held at the gap-free frontier"
	);
}

/// a Manual (`list_dir`) event flows through the drain — deferred to apply AFTER the
/// ordered socket events — without breaking the socket drain.
#[test]
fn drain_pending_applies_socket_then_deferred_manual() {
	let (mut state, producer) = CacheState::new_in_memory_with_producer();
	let root = state.root_uuid;

	producer
		.events
		.try_send(CacheThreadEvent::Socket(
			CacheEventMaybeDecrypted::Decrypted(dir_new_event(Some(1), Uuid::from_u128(1), root)),
		))
		.unwrap();
	producer
		.events
		.try_send(CacheThreadEvent::Manual(ManualEvent::ListDirRecursive(
			vec![],
			vec![],
		)))
		.unwrap();

	state.drain_pending(None);

	assert_eq!(
		item_count(&state),
		2,
		"the socket dir applied; the empty manual list added nothing"
	);
	assert_eq!(state.watermark().unwrap(), Some(1));
}

/// registering an additional callback on an ALREADY-ACTIVE root appends it (both
/// registrations live), acks `Ok`, and requests NO convergence resync — the subtree is already
/// converged and the uuid's existence is established.
#[test]
fn add_registration_to_active_root_appends_without_resync() {
	let mut state = CacheState::new_in_memory();
	let account_root = state.root_uuid;
	let a = cache_dir(1, account_root);
	state.upsert_dirs(once(&a)).unwrap();
	let mut sync_roots: HashMap<Uuid, SyncRootCallback> = HashMap::new();
	sync_roots.insert(a.uuid, Box::new(|_| {}));
	state.set_test_sync_roots(sync_roots);

	let (ack, mut ack_rx) = tokio::sync::oneshot::channel();
	let needs_resync =
		drive(state.handle_add_sync_root(a.uuid, 1, RootListener::Events(Box::new(|_| {})), ack));

	assert!(!needs_resync, "an already-active root needs no resync");
	assert!(matches!(ack_rx.try_recv(), Ok(Ok(()))), "acked Ok");
	assert_eq!(
		state.sync_roots.get(&a.uuid).unwrap().len(),
		2,
		"both registrations live"
	);
}

/// registering a NEW root acks `Ok` once it is in the active set and reports that a
/// convergence resync is needed. (Unit construction has no resync deps, so `get_dir` validation
/// is skipped.)
#[test]
fn add_registration_for_new_root_acks_and_requests_resync() {
	let mut state = CacheState::new_in_memory();
	let account_root = state.root_uuid;
	let b = cache_dir(2, account_root);
	state.upsert_dirs(once(&b)).unwrap();
	state.set_test_sync_roots(HashMap::new());

	let (ack, mut ack_rx) = tokio::sync::oneshot::channel();
	let needs_resync =
		drive(state.handle_add_sync_root(b.uuid, 7, RootListener::Events(Box::new(|_| {})), ack));

	assert!(needs_resync, "a newly-active root must be converged");
	assert!(matches!(ack_rx.try_recv(), Ok(Ok(()))), "acked Ok");
	assert!(state.sync_roots.contains_key(&b.uuid));
}

/// A root whose check could not reach the server is rejected as unavailable and carries the
/// transport's error itself, its source: the registration error handed to the caller then reads
/// as `Reqwest`, the kind every other request that could not reach the server has, not as a
/// refused root.
#[tokio::test(start_paused = true)]
async fn a_root_whose_check_cannot_reach_the_server_is_unavailable_with_the_transport_error() {
	let mut state = CacheState::new_in_memory();
	state.set_test_sync_roots(HashMap::new());
	state.set_test_resync_client(Arc::new(offline_client()));
	let uuid = Uuid::from_u128(5);

	let (ack, mut ack_rx) = tokio::sync::oneshot::channel();
	let needs_resync = state
		.handle_add_sync_root(uuid, 1, RootListener::Events(Box::new(|_| {})), ack)
		.await;

	assert!(!needs_resync, "a rejected root needs no resync");
	assert!(!state.sync_roots.contains_key(&uuid), "never registered");
	let Ok(Err(refused)) = ack_rx.try_recv() else {
		panic!("the add must be rejected");
	};
	let CacheError::SyncRootUnavailable {
		uuid: refused_uuid,
		error,
	} = &*refused
	else {
		panic!("the check could not be made, so the root is unavailable: {refused}");
	};
	assert_eq!(*refused_uuid, uuid);
	assert_eq!(error.kind(), ErrorKind::Reqwest, "{error}");
	assert_eq!(refused.registration_kind(), ErrorKind::Reqwest);
	assert_eq!(
		refused.to_string(),
		format!("sync root {uuid} could not be validated: {error}")
	);
	let source = std::error::Error::source(&*refused)
		.and_then(|source| source.downcast_ref::<crate::Error>())
		.expect("the transport's error is the source");
	assert_eq!(source.kind(), ErrorKind::Reqwest);
}

/// A resync that ends before its commit drops the stage it set up, rather than leaving it to the
/// next resync's reset, which would only empty it.
#[tokio::test(start_paused = true)]
async fn a_resync_that_ends_before_its_commit_drops_its_stage() {
	let (mut state, _producer) = CacheState::new_in_memory_with_producer();
	state.set_test_resync_client(Arc::new(offline_client()));

	state.run_resync().await.unwrap();

	assert!(
		state.needs_resync().unwrap(),
		"the attempt did not converge"
	);
	assert!(
		state.db.prepare("SELECT 1 FROM resync_stage").is_err(),
		"the stage is dropped"
	);
}

/// A resync whose drive lock gets no answer records the lock's own transport failure, which every
/// root it was converging is then held back by: the attempt could not reach the server.
#[tokio::test(start_paused = true)]
async fn a_resync_whose_drive_lock_gets_no_answer_records_the_server_unreachable() {
	let (mut state, _producer) = CacheState::new_in_memory_with_producer();
	state.set_test_resync_client(Arc::new(offline_client()));
	assert!(
		!state.sync_roots.is_empty(),
		"a dir root takes the drive lock"
	);

	state.run_resync().await.unwrap();

	let failure = state
		.reach
		.unreachable()
		.expect("the server was not reached");
	assert_eq!(failure.kind(), ErrorKind::Reqwest, "{failure}");
	assert!(
		crate::auth::unauth::test_support::is_lock_request_failure(&failure),
		"the lock's own failure: {failure}"
	);
}

/// A gap-check whose read of the remote drive id gets no answer records it too.
#[tokio::test(start_paused = true)]
async fn a_gap_check_that_gets_no_answer_records_the_server_unreachable() {
	let (mut state, _producer) = CacheState::new_in_memory_with_producer();
	state.set_test_resync_client(Arc::new(offline_client()));

	let read = state
		.run_gap_check()
		.await
		.expect_err("the remote drive id was not read");

	let failure = state
		.reach
		.unreachable()
		.expect("the server was not reached");
	assert_eq!(failure.kind(), ErrorKind::Reqwest, "{failure}");
	assert!(Arc::ptr_eq(&read, &failure), "the same failure: {read}");
}

/// A socket connection outdates a standing failure, and a request sent before the connection that
/// fails after it is not recorded, the network being back; an answer clears it too.
#[test]
fn a_socket_connection_outdates_the_failure_and_requests_sent_before_it() {
	let connections = Arc::new(std::sync::atomic::AtomicU64::new(0));
	let reach = ResyncReach::new(Arc::clone(&connections));
	let unanswered = || crate::Error::custom(ErrorKind::Reqwest, "error sending request");
	reach.failed(reach.mark(), unanswered());
	assert!(reach.unreachable().is_some());

	let before = reach.mark();
	connections.fetch_add(1, Ordering::SeqCst);
	assert!(reach.unreachable().is_none(), "outdated by the connection");

	reach.failed(before, unanswered());
	assert!(
		reach.unreachable().is_none(),
		"a request sent before the connection does not count"
	);
	reach.failed(reach.mark(), unanswered());
	assert!(reach.unreachable().is_some(), "one sent after it does");
	reach.reached();
	assert!(reach.unreachable().is_none(), "an answer clears it");
}

/// A failure the server answered is not an unreachable server: it records nothing, and clears a
/// transport failure that stood before it.
#[test]
fn a_failure_the_server_answered_is_not_the_server_unreachable() {
	let reach = ResyncReach::default();
	reach.failed(
		reach.mark(),
		crate::Error::custom(ErrorKind::Reqwest, "error sending request"),
	);
	for answered in [
		ErrorKind::RetryFailed,
		ErrorKind::Server,
		ErrorKind::Internal,
	] {
		reach.failed(reach.mark(), crate::Error::custom(answered, "answered"));
		assert!(reach.unreachable().is_none(), "{answered:?}");
	}
}

/// removing ONE of two registrations keeps the root active and SKIPS the requested
/// eviction (deleting the subtree out from under the surviving registration would fight the
/// membership gate); the ack reports `Ok(false)`.
#[test]
fn remove_registration_with_survivors_skips_eviction() {
	let mut state = CacheState::new_in_memory();
	let account_root = state.root_uuid;
	let a = cache_dir(1, account_root);
	let fa = cache_file(10, a.uuid, 100);
	state.upsert_dirs(once(&a)).unwrap();
	state.upsert_files(once(&fa)).unwrap();
	let mut sync_roots: HashMap<Uuid, SyncRootCallback> = HashMap::new();
	sync_roots.insert(a.uuid, Box::new(|_| {}));
	state.set_test_sync_roots(sync_roots);
	let (add_ack, _add_ack_rx) = tokio::sync::oneshot::channel();
	drive(state.handle_add_sync_root(a.uuid, 1, RootListener::Events(Box::new(|_| {})), add_ack));

	let (ack, mut ack_rx) = tokio::sync::oneshot::channel();
	drive(state.handle_remove_registration(RootKey::Dir(a.uuid), 0, true, Some(ack)));

	assert!(
		matches!(ack_rx.try_recv(), Ok(Ok(false))),
		"eviction skipped while a registration survives"
	);
	assert!(state.sync_roots.contains_key(&a.uuid), "root still active");
	assert!(item_exists(&state, fa.uuid), "subtree intact");
}

/// removing the LAST registration with `evict` deletes the root's subtree and acks
/// `Ok(true)`.
#[test]
fn remove_last_registration_evicts_and_acks_true() {
	let mut state = CacheState::new_in_memory();
	let account_root = state.root_uuid;
	let a = cache_dir(1, account_root);
	let fa = cache_file(10, a.uuid, 100);
	state.upsert_dirs(once(&a)).unwrap();
	state.upsert_files(once(&fa)).unwrap();
	let mut sync_roots: HashMap<Uuid, SyncRootCallback> = HashMap::new();
	sync_roots.insert(a.uuid, Box::new(|_| {}));
	state.set_test_sync_roots(sync_roots);

	let (ack, mut ack_rx) = tokio::sync::oneshot::channel();
	drive(state.handle_remove_registration(RootKey::Dir(a.uuid), 0, true, Some(ack)));

	assert!(matches!(ack_rx.try_recv(), Ok(Ok(true))), "subtree evicted");
	assert!(!state.sync_roots.contains_key(&a.uuid), "root inactive");
	assert!(!item_exists(&state, fa.uuid), "A's file evicted");
	assert!(item_exists(&state, a.uuid), "the root's own node is kept");
}

/// a registration removal for a root that was already dropped server-side (a stale
/// handle's drop) is a harmless no-op acked `Ok(false)`.
#[test]
fn remove_registration_after_server_side_deletion_is_noop() {
	let mut state = CacheState::new_in_memory();
	let account_root = state.root_uuid;
	let b = cache_dir(1, account_root);
	state.upsert_dirs(once(&b)).unwrap();
	let mut sync_roots: HashMap<Uuid, SyncRootCallback> = HashMap::new();
	sync_roots.insert(b.uuid, Box::new(|_| {}));
	state.set_test_sync_roots(sync_roots);

	// B is deleted server-side → dropped from the active set (all registrations at once).
	state
		.apply_event(
			CacheEventType::Dir(DirEvent::Removed(b.uuid)),
			EventTrust::Checked,
		)
		.unwrap();
	assert!(!state.sync_roots.contains_key(&b.uuid));

	let (ack, mut ack_rx) = tokio::sync::oneshot::channel();
	drive(state.handle_remove_registration(RootKey::Dir(b.uuid), 0, true, Some(ack)));

	assert!(
		matches!(ack_rx.try_recv(), Ok(Ok(false))),
		"stale removal no-ops"
	);
}

/// dispatch fans a batch out to EVERY registration on the owning root, not just one.
#[test]
fn dispatch_fires_every_registration_on_a_root() {
	use std::sync::{Arc, Mutex};

	let mut state = CacheState::new_in_memory();
	let account_root = state.root_uuid;
	let a = cache_dir(1, account_root);
	state.upsert_dirs(once(&a)).unwrap();

	let first_got = Arc::new(Mutex::new(false));
	let second_got = Arc::new(Mutex::new(false));
	let (first_cb, second_cb) = (first_got.clone(), second_got.clone());
	let mut sync_roots: HashMap<Uuid, SyncRootCallback> = HashMap::new();
	sync_roots.insert(
		a.uuid,
		Box::new(move |events: &mut dyn Iterator<Item = &CacheEvent<'_>>| {
			if events.next().is_some() {
				*first_cb.lock().unwrap() = true;
			}
		}),
	);
	state.set_test_sync_roots(sync_roots);
	let (add_ack, _add_ack_rx) = tokio::sync::oneshot::channel();
	drive(state.handle_add_sync_root(
		a.uuid,
		1,
		RootListener::Events(Box::new(
			move |events: &mut dyn Iterator<Item = &CacheEvent<'_>>| {
				if events.next().is_some() {
					*second_cb.lock().unwrap() = true;
				}
			},
		)),
		add_ack,
	));

	let in_root = cache_file(2, a.uuid, 100);
	state
		.insert_event(&CacheEvent {
			id: Some(1),
			event: CacheEventType::File(FileEvent::New(in_root)),
		})
		.unwrap();
	state.drain_persisted().unwrap();

	assert!(*first_got.lock().unwrap(), "first registration notified");
	assert!(*second_got.lock().unwrap(), "second registration notified");
}

/// a control burst registers everything queued behind the first message before the (single)
/// convergence resync, and a queued `Shutdown` wins immediately.
#[test]
fn control_burst_processes_queued_messages_and_shutdown_wins() {
	let (mut state, producer) = CacheState::new_in_memory_with_producer();
	let account_root = state.root_uuid;
	let a = cache_dir(1, account_root);
	let b = cache_dir(2, account_root);
	state.upsert_dirs([&a, &b].into_iter()).unwrap();
	state.set_test_sync_roots(HashMap::new());

	// Queue a second add behind the first; the burst must pick it up via try_recv.
	let (b_ack, mut b_ack_rx) = tokio::sync::oneshot::channel();
	producer
		.control
		.send(CacheControlMessage::AddSyncRoot {
			key: RootKey::Dir(b.uuid),
			registration_id: 1,
			listener: RootListener::Events(Box::new(|_| {})),
			ack: b_ack,
		})
		.unwrap();
	let (a_ack, mut a_ack_rx) = tokio::sync::oneshot::channel();
	let end = drive(
		state.process_control_burst(CacheControlMessage::AddSyncRoot {
			key: RootKey::Dir(a.uuid),
			registration_id: 0,
			listener: RootListener::Events(Box::new(|_| {})),
			ack: a_ack,
		}),
	);

	assert!(matches!(end, BurstEnd::Continue));
	assert!(matches!(a_ack_rx.try_recv(), Ok(Ok(()))));
	assert!(matches!(b_ack_rx.try_recv(), Ok(Ok(()))));
	assert!(state.sync_roots.contains_key(&a.uuid) && state.sync_roots.contains_key(&b.uuid));
	assert!(
		state.needs_resync().unwrap(),
		"the new roots' convergence is durably scheduled (the unit-ctx resync is a no-op, so the \
		 flag survives for a later drain to retry)"
	);

	// A Shutdown anywhere in the burst stops processing immediately.
	assert!(matches!(
		drive(state.process_control_burst(CacheControlMessage::Shutdown)),
		BurstEnd::Shutdown
	));
}

/// evicting the account root while a subdir root survives wipes everything flat, then
/// durably schedules the survivors' re-convergence — so a transiently failing inline resync (a
/// no-op in unit construction) is retried by a later drain instead of stranding them empty.
#[test]
fn account_root_evict_with_survivors_marks_needs_resync() {
	let mut state = CacheState::new_in_memory();
	let account_root = state.root_uuid;
	let a = cache_dir(1, account_root);
	let fa = cache_file(10, a.uuid, 100);
	state.upsert_dirs(once(&a)).unwrap();
	state.upsert_files(once(&fa)).unwrap();
	let mut sync_roots: HashMap<Uuid, SyncRootCallback> = HashMap::new();
	sync_roots.insert(account_root, Box::new(|_| {}));
	sync_roots.insert(a.uuid, Box::new(|_| {}));
	state.set_test_sync_roots(sync_roots);

	let (ack, mut ack_rx) = tokio::sync::oneshot::channel();
	drive(state.handle_remove_registration(RootKey::Dir(account_root), 0, true, Some(ack)));

	assert!(
		matches!(ack_rx.try_recv(), Ok(Ok(true))),
		"account root evicted"
	);
	assert!(
		!item_exists(&state, fa.uuid),
		"the flat wipe removed the survivor's file"
	);
	assert!(
		state.sync_roots.contains_key(&a.uuid),
		"survivor still registered"
	);
	assert!(
		state.needs_resync().unwrap(),
		"survivor re-convergence durably scheduled"
	);
}

/// A root added and evicted again in one control burst, as a cache owner tab evicts a
/// registration only an earlier owner held, is evicted and not listed.
#[test]
fn a_root_added_and_evicted_in_one_burst_is_evicted_without_a_listing() {
	let (mut state, producer) = CacheState::new_in_memory_with_producer();
	let a = cache_dir(1, state.root_uuid);
	let fa = cache_file(10, a.uuid, 100);
	state.upsert_dirs(once(&a)).unwrap();
	state.upsert_files(once(&fa)).unwrap();
	state.set_test_sync_roots(HashMap::new());
	assert!(!state.needs_resync().unwrap());

	let (evict_ack, mut evict_rx) = tokio::sync::oneshot::channel();
	producer
		.control
		.send(CacheControlMessage::RemoveRegistration {
			key: RootKey::Dir(a.uuid),
			registration_id: 0,
			evict: true,
			ack: Some(evict_ack),
		})
		.unwrap();
	let (ack, mut ack_rx) = tokio::sync::oneshot::channel();
	drive(
		state.process_control_burst(CacheControlMessage::AddSyncRoot {
			key: RootKey::Dir(a.uuid),
			registration_id: 0,
			listener: RootListener::Events(Box::new(|_| {})),
			ack,
		}),
	);

	assert!(matches!(ack_rx.try_recv(), Ok(Ok(()))));
	assert!(matches!(evict_rx.try_recv(), Ok(Ok(true))));
	assert!(!item_exists(&state, fa.uuid), "the subtree is evicted");
	assert!(!state.sync_roots.contains_key(&a.uuid));
	assert!(
		!state.needs_resync().unwrap(),
		"no convergence is scheduled for the removed root"
	);
}

/// adding a sync root that is COVERED by an active root (cached, ancestry reaches the
/// active key) takes the fast path: registered immediately, no convergence resync requested.
#[test]
fn covered_add_registers_without_resync() {
	let mut state = CacheState::new_in_memory();
	let account_root = state.root_uuid;
	let a = cache_dir(1, account_root);
	let nested = cache_dir(2, a.uuid);
	state.upsert_dirs([&a, &nested].into_iter()).unwrap();
	let mut sync_roots: HashMap<Uuid, SyncRootCallback> = HashMap::new();
	sync_roots.insert(account_root, Box::new(|_| {}));
	state.set_test_sync_roots(sync_roots);

	let (ack, mut ack_rx) = tokio::sync::oneshot::channel();
	let needs_resync = drive(state.handle_add_sync_root(
		nested.uuid,
		1,
		RootListener::Events(Box::new(|_| {})),
		ack,
	));

	assert!(!needs_resync, "covered add must not request a resync");
	assert!(matches!(ack_rx.try_recv(), Ok(Ok(()))), "acked Ok");
	assert!(state.sync_roots.contains_key(&nested.uuid));
	assert!(
		!state.needs_resync().unwrap(),
		"no durable resync scheduled for a covered add"
	);
}

/// an UNCOVERED uuid (cached rows but no active root above it) still takes the slow path
/// and requests a convergence resync.
#[test]
fn uncovered_add_still_requests_resync() {
	let mut state = CacheState::new_in_memory();
	let account_root = state.root_uuid;
	let a = cache_dir(1, account_root);
	state.upsert_dirs(once(&a)).unwrap();
	// No active roots at all: A's rows exist but nothing covers them.
	state.set_test_sync_roots(HashMap::new());

	let (ack, mut ack_rx) = tokio::sync::oneshot::channel();
	let needs_resync =
		drive(state.handle_add_sync_root(a.uuid, 1, RootListener::Events(Box::new(|_| {})), ack));

	assert!(needs_resync, "uncovered add must be converged");
	assert!(matches!(ack_rx.try_recv(), Ok(Ok(()))));
	assert!(state.sync_roots.contains_key(&a.uuid));
}

/// a covered add while a gap is already durably flagged keeps the flag set (the scheduled
/// resync lists all roots, including the newly covered one) — the fast path masks nothing.
#[test]
fn covered_add_keeps_pending_resync_flag() {
	let mut state = CacheState::new_in_memory();
	let account_root = state.root_uuid;
	let a = cache_dir(1, account_root);
	state.upsert_dirs(once(&a)).unwrap();
	let mut sync_roots: HashMap<Uuid, SyncRootCallback> = HashMap::new();
	sync_roots.insert(account_root, Box::new(|_| {}));
	state.set_test_sync_roots(sync_roots);
	state.mark_needs_resync().unwrap();

	let (ack, _ack_rx) = tokio::sync::oneshot::channel();
	let needs_resync =
		drive(state.handle_add_sync_root(a.uuid, 1, RootListener::Events(Box::new(|_| {})), ack));

	assert!(!needs_resync, "fast path requests no immediate resync");
	assert!(
		state.needs_resync().unwrap(),
		"the pre-existing durable flag stays set for the scheduled resync"
	);
}

/// `apply_synthetics_direct` multi-row-batches simple `New`/`Changed` upserts (the resync-populate
/// hot path) and must land every item with the correct type/parent, FK-link the type-specific row
/// to its `items` row, round-trip metadata through the multi-row bind, and keep the `items` rowid
/// STABLE across a re-upsert (else the `files`/`dirs` foreign keys would dangle).
#[test]
fn apply_synthetics_batches_creates_with_stable_fk() {
	let mut state = CacheState::new_in_memory();
	let root = state.root_uuid;

	// dirs A,B under root; files under A and B — interleaved as the diff emits them, so both the
	// dir batch and the file batch are exercised in one chunk.
	let a = cache_dir(1, root);
	let b = cache_dir(2, root);
	let f1 = cache_file(11, a.uuid, 100);
	let f2 = cache_file(12, a.uuid, 200);
	let f3 = cache_file(13, b.uuid, 300);

	let synthetics = vec![
		CacheEvent {
			id: None,
			event: CacheEventType::Dir(DirEvent::New(a.clone())),
		},
		CacheEvent {
			id: None,
			event: CacheEventType::Dir(DirEvent::New(b.clone())),
		},
		CacheEvent {
			id: None,
			event: CacheEventType::File(FileEvent::New(f1.clone())),
		},
		CacheEvent {
			id: None,
			event: CacheEventType::File(FileEvent::New(f2.clone())),
		},
		CacheEvent {
			id: None,
			event: CacheEventType::File(FileEvent::New(f3.clone())),
		},
	];

	state
		.apply_synthetics_direct(root, synthetics, true)
		.unwrap();

	for dir in [&a, &b] {
		let linked: i64 = state
			.db
			.query_row(
				"SELECT COUNT(*) AS count FROM dirs d JOIN items i ON i.id = d.id WHERE i.uuid = ?",
				[dir.uuid],
				|r| r.get(COUNT),
			)
			.unwrap();
		assert_eq!(linked, 1, "dir {} FK-linked to its items row", dir.uuid);
	}
	for file in [&f1, &f2, &f3] {
		let linked: i64 = state
			.db
			.query_row(
				"SELECT COUNT(*) AS count FROM files fi JOIN items i ON i.id = fi.id \
				 WHERE i.uuid = ?",
				[file.uuid],
				|r| r.get(COUNT),
			)
			.unwrap();
		assert_eq!(linked, 1, "file {} FK-linked to its items row", file.uuid);
	}
	let f1_size: i64 = state
		.db
		.query_row(
			"SELECT size FROM files fi JOIN items i ON i.id = fi.id WHERE i.uuid = ?",
			[f1.uuid],
			|r| r.get(FILES_SIZE),
		)
		.unwrap();
	assert_eq!(
		f1_size, 100,
		"size round-tripped through the multi-row bind"
	);

	// FK stability: a Changed must reuse the existing rowid (upsert, not insert-or-replace).
	let id_before: i64 = state
		.db
		.query_row("SELECT id FROM items WHERE uuid = ?", [f1.uuid], |r| {
			r.get(ITEMS_ID)
		})
		.unwrap();
	let mut changed = f1.clone();
	changed.size = 999;
	state
		.apply_synthetics_direct(
			root,
			vec![CacheEvent {
				id: None,
				event: CacheEventType::File(FileEvent::Changed(changed)),
			}],
			true,
		)
		.unwrap();
	let id_after: i64 = state
		.db
		.query_row("SELECT id FROM items WHERE uuid = ?", [f1.uuid], |r| {
			r.get(ITEMS_ID)
		})
		.unwrap();
	assert_eq!(
		id_before, id_after,
		"re-upsert keeps the items rowid stable"
	);
	let f1_size_after: i64 = state
		.db
		.query_row(
			"SELECT size FROM files fi JOIN items i ON i.id = fi.id WHERE i.uuid = ?",
			[f1.uuid],
			|r| r.get(FILES_SIZE),
		)
		.unwrap();
	assert_eq!(
		f1_size_after, 999,
		"the Changed upsert updated the row in place"
	);
}

/// A delete in the SAME chunk as preceding batched creates must see those creates applied: the chunk
/// flushes the pending upsert batch BEFORE applying the delete (preserving the diff's
/// creates/moves → deletes order). A delete-then-flush bug would no-op the delete on an empty cache
/// and then resurrect the very rows the delete was meant to remove.
#[test]
fn apply_synthetics_flushes_pending_creates_before_a_delete() {
	let mut state = CacheState::new_in_memory();
	let root = state.root_uuid;
	let a = cache_dir(1, root);
	let f = cache_file(11, a.uuid, 100);

	let synthetics = vec![
		CacheEvent {
			id: None,
			event: CacheEventType::Dir(DirEvent::New(a.clone())),
		},
		CacheEvent {
			id: None,
			event: CacheEventType::File(FileEvent::New(f.clone())),
		},
		CacheEvent {
			id: None,
			event: CacheEventType::Dir(DirEvent::Removed(a.uuid)),
		},
	];
	state
		.apply_synthetics_direct(root, synthetics, true)
		.unwrap();

	assert!(
		!item_exists(&state, a.uuid),
		"the deleted dir is gone — its create was flushed before the delete"
	);
	assert!(
		!item_exists(&state, f.uuid),
		"its child cascaded away, proving it existed when the delete ran"
	);
}

// -- file sync roots ------------------------------------------------------------------------

/// The successor record a versioning-disabled edit produces: a NEW uuid carrying the SAME
/// whole-life id, with different content so the refreshed row is visible.
fn successor_of(original: &CacheableFile<'static>, uuid: u128) -> CacheableFile<'static> {
	let mut successor = original.clone();
	successor.uuid = Uuid::from_u128(uuid);
	successor.size = original.size + 7;
	successor
}

/// The `fileTrash` the server sends for `file`. With a successor — a versioning-DISABLED edit —
/// it carries the RETIRED row's freshly minted stable id, never the lineage's: the lineage lives
/// on under `new_uuid` and the paired `fileNew` re-announces it, so an event naming it here would
/// let a stable-keyed consumer tombstone the live file. A genuine trash keeps the lineage's id.
fn trashed(file: &CacheableFile<'_>, new_uuid: Option<Uuid>) -> CacheEventType<'static> {
	let stable_uuid = match new_uuid {
		Some(_) => StableUuid::new_for_test(Uuid::from_u128(0xdead)),
		None => file.stable_uuid,
	};
	CacheEventType::File(FileEvent::Trashed {
		uuid: file.uuid,
		stable_uuid,
		new_uuid,
	})
}

fn archived(file: &CacheableFile<'_>, new_uuid: Option<Uuid>) -> CacheEventType<'static> {
	CacheEventType::File(FileEvent::Archived {
		uuid: file.uuid,
		stable_uuid: file.stable_uuid,
		new_uuid,
	})
}

/// Push one socket event through the durable store + drain, exactly as the worker does — so the
/// dispatch these tests assert on is the real post-commit one.
fn drain_socket_event(state: &mut CacheState, id: u64, event: CacheEventType<'static>) {
	state.drain_pending(Some(CacheThreadEvent::Socket(
		CacheEventMaybeDecrypted::Decrypted(CacheEvent {
			id: Some(id),
			event,
		}),
	)));
}

/// A callback recording the `Debug` form of every event it is handed.
fn recording_callback() -> (Arc<std::sync::Mutex<Vec<String>>>, SyncRootCallback) {
	let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
	let seen_cb = seen.clone();
	let callback: SyncRootCallback = Box::new(move |events| {
		seen_cb
			.lock()
			.unwrap()
			.extend(events.map(|event| format!("{:?}", event.event)));
	});
	(seen, callback)
}

fn file_size(state: &CacheState, uuid: Uuid) -> i64 {
	state
		.db
		.query_row(
			"SELECT size FROM files AS fi JOIN items AS i ON i.id = fi.id WHERE i.uuid = ?",
			[uuid],
			|row| row.get(FILES_SIZE),
		)
		.unwrap()
}

/// A file root that is registered twice stays tracked until the LAST registration goes; only that
/// removal evicts the cached row.
#[test]
fn file_root_registrations_stack_and_only_the_last_removal_evicts() {
	let mut state = CacheState::new_in_memory();
	// No dir roots: the file root must stand on its own (and eviction must not be skipped as
	// "still covered by a dir root").
	state.set_test_sync_roots(HashMap::new());
	let file = cache_file(10, state.root_uuid, 100);
	state.upsert_files(once(&file)).unwrap();

	let (ack, mut ack_rx) = tokio::sync::oneshot::channel();
	assert!(
		state.handle_add_file_sync_root(
			file.stable_uuid,
			1,
			RootListener::Events(Box::new(|_| {})),
			ack
		),
		"a newly tracked lineage must request the convergence resync"
	);
	assert!(matches!(ack_rx.try_recv(), Ok(Ok(()))), "acked Ok");

	let (ack, mut ack_rx) = tokio::sync::oneshot::channel();
	assert!(
		!state.handle_add_file_sync_root(
			file.stable_uuid,
			2,
			RootListener::Events(Box::new(|_| {})),
			ack
		),
		"a second registration on an already-tracked lineage needs no resync"
	);
	assert!(matches!(ack_rx.try_recv(), Ok(Ok(()))));
	assert_eq!(state.file_roots.get(&file.stable_uuid).unwrap().len(), 2);

	assert!(
		!state
			.remove_file_registration(file.stable_uuid, 1, true)
			.unwrap(),
		"eviction is skipped while a registration survives"
	);
	assert!(state.file_roots.contains_key(&file.stable_uuid));
	assert!(item_exists(&state, file.uuid));

	assert!(
		state
			.remove_file_registration(file.stable_uuid, 2, true)
			.unwrap(),
		"the last removal evicts the cached row"
	);
	assert!(!state.file_roots.contains_key(&file.stable_uuid));
	assert!(!item_exists(&state, file.uuid));

	assert!(
		!state
			.remove_file_registration(file.stable_uuid, 99, true)
			.unwrap(),
		"removing an unknown registration is a harmless no-op"
	);
}

/// Evicting a file root must NOT punch a hole in a dir root that still covers the file — that
/// root's membership gate expects its cached subtree to be complete.
#[test]
fn file_root_eviction_skips_a_file_a_dir_root_still_covers() {
	let mut state = CacheState::new_in_memory();
	let a = cache_dir(1, state.root_uuid);
	let file = cache_file(10, a.uuid, 100);
	state.upsert_dirs(once(&a)).unwrap();
	state.upsert_files(once(&file)).unwrap();
	let mut sync_roots: HashMap<Uuid, SyncRootCallback> = HashMap::new();
	sync_roots.insert(a.uuid, Box::new(|_| {}));
	state.set_test_sync_roots(sync_roots);
	let (ack, _ack_rx) = tokio::sync::oneshot::channel();
	state.handle_add_file_sync_root(
		file.stable_uuid,
		1,
		RootListener::Events(Box::new(|_| {})),
		ack,
	);

	assert!(
		!state
			.remove_file_registration(file.stable_uuid, 1, true)
			.unwrap(),
		"nothing was evicted"
	);
	assert!(
		item_exists(&state, file.uuid),
		"the dir root still needs the row"
	);
}

/// A `fileTrash` carrying a successor uuid for a TRACKED lineage is an identity update: the row is
/// re-filed under the new uuid in place, and the root is notified once — never with a removal.
#[test]
fn tracked_file_trash_with_successor_updates_the_identity_in_place() {
	let mut state = CacheState::new_in_memory();
	state.set_test_sync_roots(HashMap::new());
	let file = cache_file(10, state.root_uuid, 100);
	state.upsert_files(once(&file)).unwrap();
	let (seen, callback) = recording_callback();
	state.set_test_file_roots(HashMap::from([(file.stable_uuid, callback)]));

	let successor = successor_of(&file, 11);
	drain_socket_event(&mut state, 1, trashed(&file, Some(successor.uuid)));

	assert!(!item_exists(&state, file.uuid), "the old uuid is retired");
	assert!(
		item_exists(&state, successor.uuid),
		"the tracked row was re-filed under the successor, not deleted"
	);
	assert_eq!(
		state.stable_of_uuid(successor.uuid).unwrap(),
		Some(file.stable_uuid),
		"the lineage id is unchanged"
	);
	let seen = seen.lock().unwrap();
	assert_eq!(seen.len(), 1, "exactly one notification: {seen:?}");
	assert!(
		seen[0].contains("Trashed") && !seen[0].contains("Removed"),
		"the tracked root sees an identity update, never a removal: {seen:?}"
	);
}

/// The server sends `fileTrash` and the successor's `fileNew` as an UNORDERED pair. Either order
/// must converge on exactly one cached row — the successor — with no observable delete + create of
/// the tracked identity.
#[test]
fn file_trash_pair_converges_in_either_order() {
	for new_first in [false, true] {
		let mut state = CacheState::new_in_memory();
		state.set_test_sync_roots(HashMap::new());
		let file = cache_file(10, state.root_uuid, 100);
		state.upsert_files(once(&file)).unwrap();
		let (seen, callback) = recording_callback();
		state.set_test_file_roots(HashMap::from([(file.stable_uuid, callback)]));

		let successor = successor_of(&file, 11);
		let trash = trashed(&file, Some(successor.uuid));
		let created = CacheEventType::File(FileEvent::New(successor.clone()));
		if new_first {
			drain_socket_event(&mut state, 1, created);
			drain_socket_event(&mut state, 2, trash);
		} else {
			drain_socket_event(&mut state, 1, trash);
			drain_socket_event(&mut state, 2, created);
		}

		assert_eq!(
			state.uuids_of_stable(file.stable_uuid).unwrap(),
			vec![successor.uuid],
			"exactly one row survives, under the successor uuid (new_first={new_first})"
		);
		assert_eq!(
			file_size(&state, successor.uuid),
			successor.size as i64,
			"the surviving row carries the edit's content (new_first={new_first})"
		);
		let seen = seen.lock().unwrap();
		assert!(
			seen.iter().all(|event| !event.contains("Removed")),
			"no removal is ever dispatched for the tracked lineage: {seen:?}"
		);
		assert_eq!(seen.len(), 2, "both events reach the root: {seen:?}");
	}
}

/// A `fileTrash` WITHOUT a successor is a genuine trash: the row goes. The registration stays —
/// a trashed file can be restored, and its owner learns of the trash through the dispatch.
#[test]
fn tracked_file_trash_without_successor_removes_the_row() {
	let mut state = CacheState::new_in_memory();
	state.set_test_sync_roots(HashMap::new());
	let file = cache_file(10, state.root_uuid, 100);
	state.upsert_files(once(&file)).unwrap();
	let (seen, callback) = recording_callback();
	state.set_test_file_roots(HashMap::from([(file.stable_uuid, callback)]));

	drain_socket_event(&mut state, 1, trashed(&file, None));

	assert!(
		!item_exists(&state, file.uuid),
		"a genuine trash removes it"
	);
	assert!(
		state.file_roots.contains_key(&file.stable_uuid),
		"the registration survives — a restore can bring the lineage back"
	);
	let seen = seen.lock().unwrap();
	assert_eq!(seen.len(), 1, "the trash is dispatched once: {seen:?}");
}

/// An UNTRACKED file keeps the historical behaviour exactly: a `fileTrash` deletes its row,
/// successor or not, and no file root is involved.
#[test]
fn untracked_file_trash_still_deletes_the_row() {
	let mut state = CacheState::new_in_memory();
	let a = cache_dir(1, state.root_uuid);
	let file = cache_file(10, a.uuid, 100);
	state.upsert_dirs(once(&a)).unwrap();
	state.upsert_files(once(&file)).unwrap();
	let mut sync_roots: HashMap<Uuid, SyncRootCallback> = HashMap::new();
	sync_roots.insert(a.uuid, Box::new(|_| {}));
	state.set_test_sync_roots(sync_roots);

	drain_socket_event(&mut state, 1, trashed(&file, Some(Uuid::from_u128(11))));

	assert!(
		!item_exists(&state, file.uuid),
		"an untracked trash deletes, exactly as before"
	);
	assert!(
		!item_exists(&state, Uuid::from_u128(11)),
		"and nothing is created for the successor it never tracked"
	);
}

/// A tracked lineage whose row is NOT cached yet (registering never waits for the head fetch)
/// still hears a versioning-ENABLED edit's `fileArchived`: that event names the lineage, so with
/// no row to read it from, the event's own stable id resolves the owner.
#[test]
fn tracked_file_archive_reaches_the_root_without_a_cached_row() {
	let mut state = CacheState::new_in_memory();
	state.set_test_sync_roots(HashMap::new());
	let file = cache_file(10, state.root_uuid, 100);
	let (seen, callback) = recording_callback();
	state.set_test_file_roots(HashMap::from([(file.stable_uuid, callback)]));

	drain_socket_event(&mut state, 1, archived(&file, Some(Uuid::from_u128(11))));

	let seen = seen.lock().unwrap();
	assert_eq!(
		seen.len(),
		1,
		"the archive reaches the tracked root: {seen:?}"
	);
	assert!(seen[0].contains("Archived"), "{seen:?}");
}

/// The versioning-DISABLED twin names the RETIRED row, never the lineage, so with no cached row
/// there is nothing to resolve an owner from — and nothing to tell it yet: the successor's
/// `fileNew`, which carries the lineage, is what reaches the root.
#[test]
fn superseding_file_trash_without_a_cached_row_reaches_no_root() {
	let mut state = CacheState::new_in_memory();
	state.set_test_sync_roots(HashMap::new());
	let file = cache_file(10, state.root_uuid, 100);
	let (seen, callback) = recording_callback();
	state.set_test_file_roots(HashMap::from([(file.stable_uuid, callback)]));

	drain_socket_event(&mut state, 1, trashed(&file, Some(Uuid::from_u128(11))));
	let after_trash = seen.lock().unwrap().clone();
	assert!(
		after_trash.is_empty(),
		"nothing names the lineage yet: {after_trash:?}"
	);

	let successor = successor_of(&file, 11);
	drain_socket_event(
		&mut state,
		2,
		CacheEventType::File(FileEvent::New(successor)),
	);
	let seen = seen.lock().unwrap();
	assert_eq!(
		seen.len(),
		1,
		"the successor's fileNew is what reaches the root: {seen:?}"
	);
	assert!(seen[0].contains("New"), "{seen:?}");
}

/// A `fileArchived` carrying a successor is the versioning-ENABLED account's edit, and must be
/// handled exactly like the trash: an identity update in place, never a removal.
#[test]
fn tracked_file_archive_with_successor_updates_the_identity_in_place() {
	let mut state = CacheState::new_in_memory();
	state.set_test_sync_roots(HashMap::new());
	let file = cache_file(10, state.root_uuid, 100);
	state.upsert_files(once(&file)).unwrap();
	let (seen, callback) = recording_callback();
	state.set_test_file_roots(HashMap::from([(file.stable_uuid, callback)]));

	let successor = successor_of(&file, 11);
	drain_socket_event(&mut state, 1, archived(&file, Some(successor.uuid)));

	assert!(!item_exists(&state, file.uuid), "the old uuid is retired");
	assert!(
		item_exists(&state, successor.uuid),
		"the tracked row was re-filed under the successor, not deleted"
	);
	assert_eq!(
		state.stable_of_uuid(successor.uuid).unwrap(),
		Some(file.stable_uuid),
		"the lineage id is unchanged"
	);
	let seen = seen.lock().unwrap();
	assert_eq!(seen.len(), 1, "exactly one notification: {seen:?}");
	assert!(
		seen[0].contains("Archived") && !seen[0].contains("Removed"),
		"the tracked root sees an identity update, never a removal: {seen:?}"
	);
}

/// The `fileArchived`/`fileNew` pair is as unordered as the trash one, and converges the same way.
#[test]
fn file_archive_pair_converges_in_either_order() {
	for new_first in [false, true] {
		let mut state = CacheState::new_in_memory();
		state.set_test_sync_roots(HashMap::new());
		let file = cache_file(10, state.root_uuid, 100);
		state.upsert_files(once(&file)).unwrap();
		let (seen, callback) = recording_callback();
		state.set_test_file_roots(HashMap::from([(file.stable_uuid, callback)]));

		let successor = successor_of(&file, 11);
		let archive = archived(&file, Some(successor.uuid));
		let created = CacheEventType::File(FileEvent::New(successor.clone()));
		if new_first {
			drain_socket_event(&mut state, 1, created);
			drain_socket_event(&mut state, 2, archive);
		} else {
			drain_socket_event(&mut state, 1, archive);
			drain_socket_event(&mut state, 2, created);
		}

		assert_eq!(
			state.uuids_of_stable(file.stable_uuid).unwrap(),
			vec![successor.uuid],
			"exactly one row survives, under the successor uuid (new_first={new_first})"
		);
		assert_eq!(
			file_size(&state, successor.uuid),
			successor.size as i64,
			"the surviving row carries the edit's content (new_first={new_first})"
		);
		let seen = seen.lock().unwrap();
		assert!(
			seen.iter().all(|event| !event.contains("Removed")),
			"no removal is ever dispatched for the tracked lineage: {seen:?}"
		);
		assert_eq!(seen.len(), 2, "both events reach the root: {seen:?}");
	}
}

/// A `fileArchived` WITHOUT a successor is move-with-replace: `stable_uuid` is the REPLACED
/// lineage's retired id, so that lineage is gone for good and the row goes with it.
#[test]
fn tracked_file_archive_without_successor_removes_the_row() {
	let mut state = CacheState::new_in_memory();
	state.set_test_sync_roots(HashMap::new());
	let file = cache_file(10, state.root_uuid, 100);
	state.upsert_files(once(&file)).unwrap();
	let (seen, callback) = recording_callback();
	state.set_test_file_roots(HashMap::from([(file.stable_uuid, callback)]));

	drain_socket_event(&mut state, 1, archived(&file, None));

	assert!(
		!item_exists(&state, file.uuid),
		"a replaced lineage is not coming back"
	);
	let seen = seen.lock().unwrap();
	assert_eq!(seen.len(), 1, "the archive is dispatched once: {seen:?}");
}

/// A lineage the server reports GONE at resync is reaped: the row is deleted and the root is told
/// with a removal (which is what makes the bridge retire its own row and fire the tombstone). The
/// REGISTRATION stays — its owner retires it once the removal lands.
#[test]
fn a_deleted_file_root_is_reaped_with_a_removal() {
	let mut state = CacheState::new_in_memory();
	state.set_test_sync_roots(HashMap::new());
	let file = cache_file(10, state.root_uuid, 100);
	state.upsert_files(once(&file)).unwrap();
	let (seen, callback) = recording_callback();
	state.set_test_file_roots(HashMap::from([(file.stable_uuid, callback)]));

	state.reap_deleted_file_roots(vec![file.stable_uuid]);

	assert!(!item_exists(&state, file.uuid), "the cached row is gone");
	assert!(
		state.file_roots.contains_key(&file.stable_uuid),
		"the registration is the handle owner's to retire"
	);
	{
		let seen = seen.lock().unwrap();
		assert_eq!(seen.len(), 1, "one removal: {seen:?}");
		assert!(seen[0].contains("Removed"), "and it IS a removal: {seen:?}");
	}

	// Re-reaping the same lineage (the next resync fetches it again) has nothing left to do.
	state.reap_deleted_file_roots(vec![file.stable_uuid]);
	assert_eq!(seen.lock().unwrap().len(), 1, "no second removal");
}

/// The file root's callback runs POST-COMMIT: a SECOND connection already sees the applied row
/// while the callback is executing.
#[test]
fn file_root_callback_fires_after_the_commit() {
	let path = std::env::temp_dir().join(format!("filen-cache-file-root-{}.db", Uuid::new_v4()));
	let root = Uuid::new_v4();
	let mut state = CacheState::new_on_path(&path, root);
	state.set_test_sync_roots(HashMap::new());
	let file = cache_file(10, root, 100);
	state.upsert_files(once(&file)).unwrap();

	let successor = successor_of(&file, 11);
	let successor_uuid = successor.uuid;
	let reader = open_sqlite(&path).unwrap();
	let observed: Arc<std::sync::Mutex<Option<i64>>> = Arc::new(std::sync::Mutex::new(None));
	let observed_cb = observed.clone();
	let callback: SyncRootCallback = Box::new(move |_events| {
		let visible: i64 = reader
			.query_row(
				"SELECT COUNT(*) AS count FROM items WHERE uuid = ?1",
				rusqlite::params![successor_uuid],
				|row| row.get(COUNT),
			)
			.unwrap();
		*observed_cb.lock().unwrap() = Some(visible);
	});
	state.set_test_file_roots(HashMap::from([(file.stable_uuid, callback)]));

	drain_socket_event(&mut state, 1, trashed(&file, Some(successor_uuid)));

	assert_eq!(
		*observed.lock().unwrap(),
		Some(1),
		"the identity update was already committed when the callback ran"
	);
}

/// A resync synthetic for a tracked file reaches its FILE root as well as the dir anchor — the
/// per-anchor fast path resolves the file owner from the payload's stable id (no ancestry walk,
/// so registering file roots does not cost a CTE per created item).
#[test]
fn resync_synthetics_dispatch_to_the_owning_file_root() {
	let mut state = CacheState::new_in_memory();
	let root = state.root_uuid;
	let file = cache_file(10, root, 100);
	let (seen, callback) = recording_callback();
	state.set_test_file_roots(HashMap::from([(file.stable_uuid, callback)]));

	state
		.apply_synthetics_direct(
			root,
			vec![CacheEvent {
				id: None,
				event: CacheEventType::File(FileEvent::New(file.clone())),
			}],
			true,
		)
		.unwrap();

	let seen = seen.lock().unwrap();
	assert_eq!(
		seen.len(),
		1,
		"the file root is notified of its own refreshed record: {seen:?}"
	);
	assert!(item_exists(&state, file.uuid));
}

/// The head `get_file_by_stable_uuid` returns for `file`, filed under `parent`. A TRASHED lineage's
/// head carries `ParentUuid::Trash` — that is how `decrypt_file_response` renders the response's
/// `trash` flag.
fn head_of(file: &CacheableFile<'_>, parent: ParentUuid) -> RemoteFile {
	use std::borrow::Cow;

	use crate::fs::file::meta::{DecryptedFileMeta, FileMeta};

	RemoteFile {
		uuid: file.uuid,
		stable_uuid: file.stable_uuid,
		parent,
		size: file.size,
		favorited: file.favorited,
		region: file.region.to_string(),
		bucket: file.bucket.to_string(),
		timestamp: file.timestamp,
		chunks: file.chunks,
		meta: FileMeta::Decoded(DecryptedFileMeta {
			name: Cow::Owned(file.name.to_string()),
			size: file.size,
			mime: Cow::Owned(file.mime.to_string()),
			key: file.key,
			last_modified: file.last_modified,
			created: file.created,
			hash: file.hash,
		}),
	}
}

/// A file trashed while the engine was down comes back from the resync's head fetch with its parent
/// set to the TRASH — which is not a cacheable parent. It must be applied as the removal it is
/// (exactly what the socket path's `fileTrash` does), not dropped as a conversion error: dropping it
/// leaves the pre-trash row live, so search keeps handing out a file that is in the trash.
#[test]
fn a_trashed_file_root_head_removes_the_lineage() {
	let mut state = CacheState::new_in_memory();
	state.set_test_sync_roots(HashMap::new());
	let file = cache_file(10, state.root_uuid, 100);
	state.upsert_files(once(&file)).unwrap();
	let (seen, callback) = recording_callback();
	state.set_test_file_roots(HashMap::from([(file.stable_uuid, callback)]));

	state
		.apply_file_root_heads(vec![head_of(&file, ParentUuid::Trash(state.root_uuid))])
		.unwrap();

	assert!(
		!item_exists(&state, file.uuid),
		"the trashed lineage's row is gone, so search cannot return it"
	);
	assert!(
		state.file_roots.contains_key(&file.stable_uuid),
		"a trash is restorable — the registration is the handle owner's to retire"
	);
	let seen = seen.lock().unwrap();
	assert_eq!(seen.len(), 1, "the root is told exactly once: {seen:?}");
	assert!(
		seen[0].contains("Trashed"),
		"and it is the socket path's own trash event: {seen:?}"
	);
}

/// Regression for the above: a LIVE head still applies as a `Changed`, refreshing the cached row.
/// And a head that comes back live AFTER a trash restores the lineage, through that same arm.
#[test]
fn a_live_file_root_head_still_applies_as_a_change() {
	let mut state = CacheState::new_in_memory();
	state.set_test_sync_roots(HashMap::new());
	let file = cache_file(10, state.root_uuid, 100);
	state.upsert_files(once(&file)).unwrap();
	let (seen, callback) = recording_callback();
	state.set_test_file_roots(HashMap::from([(file.stable_uuid, callback)]));

	// Trash it, then hand back the same head live again — a restore.
	state
		.apply_file_root_heads(vec![head_of(&file, ParentUuid::Trash(state.root_uuid))])
		.unwrap();
	assert!(!item_exists(&state, file.uuid));

	let mut edited = file.clone();
	edited.size += 7;
	state
		.apply_file_root_heads(vec![head_of(&edited, ParentUuid::Uuid(state.root_uuid))])
		.unwrap();

	assert!(
		item_exists(&state, file.uuid),
		"the restored lineage is cached again"
	);
	assert_eq!(
		file_size(&state, file.uuid),
		edited.size as i64,
		"with the head's content"
	);
	let seen = seen.lock().unwrap();
	assert_eq!(seen.len(), 2, "one event per head: {seen:?}");
	assert!(
		seen[1].contains("Changed"),
		"the live head is a change, not a trash: {seen:?}"
	);
}

/// A lineage whose uuid was re-minted while the engine was not listening (an offline edit on a
/// versioning-disabled account) sits cached under its PREDECESSOR uuid. A live head applied keyed
/// only on its own (new) uuid would insert a second row next to the stale one — a duplicate the
/// resync itself created, with the stale row still served by search. The predecessor must be
/// superseded, exactly as the socket path's `Trashed { new_uuid: Some }` arm does.
#[test]
fn a_live_head_supersedes_the_lineages_cached_predecessor_row() {
	let mut state = CacheState::new_in_memory();
	state.set_test_sync_roots(HashMap::new());
	let file = cache_file(10, state.root_uuid, 100);
	state.upsert_files(once(&file)).unwrap();
	let (_seen, callback) = recording_callback();
	state.set_test_file_roots(HashMap::from([(file.stable_uuid, callback)]));

	// The same lineage, re-minted under a new uuid with new content.
	let mut edited = cache_file(11, state.root_uuid, 107);
	edited.stable_uuid = file.stable_uuid;
	state
		.apply_file_root_heads(vec![head_of(&edited, ParentUuid::Uuid(state.root_uuid))])
		.unwrap();

	assert!(
		!item_exists(&state, file.uuid),
		"the predecessor row is superseded, not left behind as a stale duplicate"
	);
	assert!(item_exists(&state, edited.uuid), "the head's row is cached");
	assert_eq!(
		state.uuids_of_stable(file.stable_uuid).unwrap(),
		vec![edited.uuid],
		"one row per lineage"
	);
}

/// The trashed variant of the same offline re-mint: the head names the re-minted uuid, the cache
/// still holds the predecessor. A delete keyed only on the head's uuid no-ops past the cached row
/// and the trashed lineage keeps being served as live.
#[test]
fn a_trashed_head_removes_the_lineages_predecessor_rows_too() {
	let mut state = CacheState::new_in_memory();
	state.set_test_sync_roots(HashMap::new());
	let file = cache_file(10, state.root_uuid, 100);
	state.upsert_files(once(&file)).unwrap();
	let (_seen, callback) = recording_callback();
	state.set_test_file_roots(HashMap::from([(file.stable_uuid, callback)]));

	let mut trashed = cache_file(11, state.root_uuid, 100);
	trashed.stable_uuid = file.stable_uuid;
	state
		.apply_file_root_heads(vec![head_of(&trashed, ParentUuid::Trash(state.root_uuid))])
		.unwrap();

	assert!(
		!item_exists(&state, file.uuid),
		"the predecessor row is gone — a trashed lineage must not be served live"
	);
	assert_eq!(
		state.uuids_of_stable(file.stable_uuid).unwrap(),
		Vec::<Uuid>::new(),
		"no row of the lineage survives its trash"
	);
}

/// Pins what a trashed head does for a lineage that is NOT a tracked file root — which the head
/// fetch never produces (it only fetches registered lineages), but the apply must still be sane
/// about: the stale row is deleted and the DIR root that held the file hears about it, resolved from
/// the pre-apply parent snapshot. No file-root registration is invented.
#[test]
fn a_trashed_head_for_an_untracked_lineage_still_removes_the_stale_row() {
	let mut state = CacheState::new_in_memory();
	let dir = cache_dir(1, state.root_uuid);
	let file = cache_file(10, dir.uuid, 100);
	state.upsert_dirs(once(&dir)).unwrap();
	state.upsert_files(once(&file)).unwrap();
	let (seen, callback) = recording_callback();
	state.set_test_sync_roots(HashMap::from([(dir.uuid, callback)]));
	state.set_test_file_roots(HashMap::new());

	state
		.apply_file_root_heads(vec![head_of(&file, ParentUuid::Trash(dir.uuid))])
		.unwrap();

	assert!(!item_exists(&state, file.uuid), "the stale row is gone");
	assert!(
		state.file_roots.is_empty(),
		"no registration is invented for an untracked lineage"
	);
	let seen = seen.lock().unwrap();
	assert_eq!(
		seen.len(),
		1,
		"the dir root that held the file is told once: {seen:?}"
	);
	assert!(seen[0].contains("Trashed"), "{seen:?}");
}

/// A listed record whose metadata did not decode is still an existing item: the listing conversion
/// keeps it on record (dir or file, with the file's whole-life id) besides reporting the error. A
/// record that fails for another reason — a parent that is not a directory — is only reported.
#[test]
fn convert_listing_keeps_the_undecodable_records_on_file() {
	let parent = Uuid::new_v4();
	let garbled = || EncryptedString(Cow::Borrowed("not metadata"));
	let dir = RemoteDirectory::from_meta(
		Uuid::new_v4(),
		ParentUuid::Uuid(parent),
		Default::default(),
		false,
		chrono::Utc::now(),
		DirectoryMeta::Encrypted(garbled()),
	);
	let lineage = StableUuid::new_for_test(Uuid::new_v4());
	let file = RemoteFile::from_meta(
		Uuid::new_v4(),
		lineage,
		ParentUuid::Uuid(parent),
		0,
		1,
		"region",
		"bucket",
		chrono::Utc::now(),
		false,
		FileMeta::Encrypted(garbled()),
	);
	let trashed = RemoteFile::from_meta(
		Uuid::new_v4(),
		lineage,
		ParentUuid::Trash(parent),
		0,
		1,
		"region",
		"bucket",
		chrono::Utc::now(),
		false,
		FileMeta::Encrypted(garbled()),
	);

	let mut errors = Vec::new();
	let mut undecodable = Vec::new();
	let (dirs, files) = convert_listing(
		vec![dir.clone()],
		vec![file.clone(), trashed],
		&mut errors,
		&mut undecodable,
	);
	assert!(dirs.is_empty() && files.is_empty());
	assert_eq!(errors.len(), 3, "every failed record is still reported");
	assert_eq!(
		undecodable,
		vec![
			UndecodableItem {
				uuid: dir.uuid,
				parent,
				stable_uuid: None,
			},
			UndecodableItem {
				uuid: file.uuid,
				parent,
				stable_uuid: Some(lineage),
			},
		]
	);
}

/// Add `root` the way the worker does — through a control burst — and report whether the burst
/// relisted. Unit construction has no client, so the relist itself is a no-op: what it leaves behind
/// is the durable flag the burst marks before it, which is why the flag must start clear.
fn add_root_relists(state: &mut CacheState, root: Uuid) -> bool {
	assert!(
		!state.needs_resync().unwrap(),
		"the flag is what shows a relist, so it must start clear"
	);
	let (ack, mut ack_rx) = tokio::sync::oneshot::channel();
	let end = drive(
		state.process_control_burst(CacheControlMessage::AddSyncRoot {
			key: RootKey::Dir(root),
			registration_id: 0,
			listener: RootListener::Events(Box::new(|_| {})),
			ack,
		}),
	);
	assert!(matches!(end, BurstEnd::Continue));
	assert!(matches!(ack_rx.try_recv(), Ok(Ok(()))), "the add is acked");
	assert!(
		state.sync_roots.contains_key(&root),
		"the root is registered"
	);
	state.needs_resync().unwrap()
}

/// List `root` whole at drive id `at`, the way a converged resync leaves it: its node materialized,
/// then its listing applied and committed.
fn list_root(
	state: &mut CacheState,
	root: &CacheableDir<'static>,
	files: Vec<CacheableFile<'static>>,
	at: u64,
) {
	state.upsert_dirs(once(root)).unwrap();
	state
		.apply_listed(
			vec![(root.uuid, Vec::new(), files)],
			&[],
			Vec::new(),
			at,
			false,
		)
		.unwrap();
	assert!(!state.needs_resync().unwrap(), "the listing converged");
}

fn only_root(root: Uuid) -> HashMap<Uuid, SyncRootCallback> {
	let mut roots: HashMap<Uuid, SyncRootCallback> = HashMap::new();
	roots.insert(root, Box::new(|_| {}));
	roots
}

/// A cache reopened on a DB that already holds a root's whole subtree at its watermark registers
/// that root without relisting it, and still announces it converged so a caller waiting on the
/// progress pair is not left waiting.
#[test]
fn a_reopened_cache_adds_a_root_it_listed_whole_without_relisting_it() {
	let path = std::env::temp_dir().join(format!("filen-cache-listed-{}.db", Uuid::new_v4()));
	let account = Uuid::new_v4();
	let root = cache_dir(1, account);
	let child = cache_file(2, root.uuid, 100);
	{
		let mut state = CacheState::new_on_path(&path, account);
		state.set_test_sync_roots(only_root(root.uuid));
		list_root(&mut state, &root, vec![child.clone()], 100);
	}

	{
		let mut state = CacheState::new_on_path(&path, account);
		let (msg_tx, mut msg_rx) = tokio::sync::mpsc::channel(8);
		state.msg_sender = msg_tx;
		state.set_test_sync_roots(HashMap::new());

		assert!(
			!add_root_relists(&mut state, root.uuid),
			"a root this DB already holds whole at its watermark is not relisted"
		);
		assert!(
			item_exists(&state, child.uuid),
			"the listed subtree is kept"
		);
		let started = msg_rx.try_recv().expect("a Started message");
		assert!(
			matches!(
				&started[..],
				[CacheMessage::ResyncProgress(ResyncProgress::Started { roots })] if *roots == [root.uuid]
			),
			"the add announces the root it converges, got {started:?}"
		);
		let finished = msg_rx.try_recv().expect("a Finished message");
		assert!(
			matches!(
				&finished[..],
				[CacheMessage::ResyncProgress(ResyncProgress::Finished {
					converged: true
				})]
			),
			"and that it converged, got {finished:?}"
		);
	}

	let _ = std::fs::remove_file(&path);
	let _ = std::fs::remove_file(path.with_extension("db-wal"));
	let _ = std::fs::remove_file(path.with_extension("db-shm"));
}

/// A root the cache has not listed yet is not converged, and one whose listing committed is: a sync
/// pass reads the first as a partial view and plans nothing against it.
#[test]
fn a_root_is_converged_once_its_listing_commits_and_not_before() {
	let mut state = CacheState::new_in_memory();
	let root = cache_dir(1, state.root_uuid);
	state.set_test_sync_roots(only_root(root.uuid));
	assert_eq!(state.converged_generation(root.uuid), None);

	list_root(&mut state, &root, vec![cache_file(2, root.uuid, 100)], 100);

	assert_eq!(state.converged_generation(root.uuid), Some(1));
}

/// A listing that held a record the cache could not decode keeps its root out of the listed-roots
/// record, so its next add relists; it still converges, as a snapshot carries that record.
#[test]
fn a_root_whose_listing_held_an_undecodable_record_converges_all_the_same() {
	let mut state = CacheState::new_in_memory();
	let root = cache_dir(1, state.root_uuid);
	state.set_test_sync_roots(only_root(root.uuid));
	state.upsert_dirs(once(&root)).unwrap();

	state
		.apply_listed(
			vec![(root.uuid, Vec::new(), vec![cache_file(2, root.uuid, 100)])],
			&[root.uuid],
			Vec::new(),
			100,
			false,
		)
		.unwrap();

	assert_eq!(state.roots_held_whole().unwrap(), Vec::<Uuid>::new());
	assert_eq!(state.converged_generation(root.uuid), Some(1));
}

/// A cache opened on a DB a previous worker left converged nothing yet, whatever that worker did:
/// the drive may have moved on meanwhile. Adding the root converges it again, here without a
/// relist, as the DB still holds its listing.
#[test]
fn a_reopened_cache_converges_a_root_only_once_it_is_added_again() {
	let path = std::env::temp_dir().join(format!("filen-cache-converged-{}.db", Uuid::new_v4()));
	let account = Uuid::new_v4();
	let root = cache_dir(1, account);
	{
		let mut state = CacheState::new_on_path(&path, account);
		state.set_test_sync_roots(only_root(root.uuid));
		list_root(&mut state, &root, Vec::new(), 100);
		assert_eq!(state.converged_generation(root.uuid), Some(1));
	}

	{
		let mut state = CacheState::new_on_path(&path, account);
		state.set_test_sync_roots(HashMap::new());
		assert_eq!(state.converged_generation(root.uuid), None);

		assert!(!add_root_relists(&mut state, root.uuid));
		assert_eq!(
			state.converged_generation(root.uuid),
			Some(2),
			"converged under the generation the reopen moved to"
		);
	}

	let _ = std::fs::remove_file(&path);
	let _ = std::fs::remove_file(path.with_extension("db-wal"));
	let _ = std::fs::remove_file(path.with_extension("db-shm"));
}

/// A root registered under a converged root is not listed on its own: the root covering it kept
/// its rows current, so it is converged with it, and stays so once that root's registration goes.
#[test]
fn a_root_registered_under_a_converged_root_converges_with_it() {
	let mut state = CacheState::new_in_memory();
	let outer = cache_dir(1, state.root_uuid);
	let inner = cache_dir(2, outer.uuid);
	state.set_test_sync_roots(only_root(outer.uuid));
	state.upsert_dirs(once(&outer)).unwrap();
	state
		.apply_listed(
			vec![(outer.uuid, vec![inner.clone()], Vec::new())],
			&[],
			Vec::new(),
			100,
			false,
		)
		.unwrap();
	assert_eq!(state.converged_generation(inner.uuid), None);

	assert!(!add_root_relists(&mut state, inner.uuid));
	assert_eq!(state.converged_generation(inner.uuid), Some(1));

	assert!(!drive(state.remove_registration(outer.uuid, 0, false)).unwrap());
	assert_eq!(state.converged_generation(outer.uuid), None);
	assert_eq!(state.converged_generation(inner.uuid), Some(1));
}

/// A root whose last registration goes is kept current by nothing, so it leaves the converged
/// roots; the other root stays, at the same generation.
#[test]
fn removing_a_roots_last_registration_takes_it_out_of_the_converged_roots() {
	let mut state = CacheState::new_in_memory();
	let kept = cache_dir(1, state.root_uuid);
	let removed = cache_dir(2, state.root_uuid);
	let mut roots = only_root(kept.uuid);
	roots.insert(removed.uuid, Box::new(|_| {}));
	state.set_test_sync_roots(roots);
	state.upsert_dirs([&kept, &removed].into_iter()).unwrap();
	state
		.apply_listed(
			vec![
				(kept.uuid, Vec::new(), Vec::new()),
				(removed.uuid, Vec::new(), Vec::new()),
			],
			&[],
			Vec::new(),
			100,
			false,
		)
		.unwrap();
	assert_eq!(state.converged_generation(removed.uuid), Some(1));

	assert!(!drive(state.remove_registration(removed.uuid, 0, false)).unwrap());

	assert_eq!(state.converged_generation(removed.uuid), None);
	assert_eq!(state.converged_generation(kept.uuid), Some(1));
}

/// A wipe of every cached row leaves no root converged, under a new generation.
#[test]
fn a_wipe_takes_every_root_out_of_the_converged_roots() {
	let mut state = CacheState::new_in_memory();
	let root = cache_dir(1, state.root_uuid);
	state.set_test_sync_roots(only_root(root.uuid));
	list_root(&mut state, &root, Vec::new(), 100);
	state.add_converged_roots(&[root.uuid]).unwrap();

	state.delete_all_non_root().unwrap();

	assert_eq!(state.converged_generation(root.uuid), None);
	state.add_converged_roots(&[root.uuid]).unwrap();
	assert_eq!(state.converged_generation(root.uuid), Some(2));
}

/// The roots a socket write left short, waiting for their relist.
fn short_roots(state: &CacheState) -> Vec<Uuid> {
	state
		.short_roots
		.as_ref()
		.map(|short| short.roots.clone())
		.unwrap_or_default()
}

/// A dir the cache never held, moved into a converged root, lands as its own row and its contents
/// never arrive: the root leaves the converged roots, and its relist is scheduled.
#[test]
fn a_dir_moved_into_a_converged_root_from_outside_unconverges_it_until_a_relist() {
	let mut state = CacheState::new_in_memory();
	let account = state.root_uuid;
	let root = cache_dir(1, account);
	let elsewhere = cache_dir(2, account);
	let moved = cache_dir(3, elsewhere.uuid);
	state.upsert_dirs([&elsewhere, &moved].into_iter()).unwrap();
	state.set_test_sync_roots(only_root(root.uuid));
	list_root(&mut state, &root, Vec::new(), 100);
	assert_eq!(state.converged_generation(root.uuid), Some(1));

	let mut moved_in = moved.clone();
	moved_in.parent = root.uuid;
	drain_socket_event(
		&mut state,
		101,
		CacheEventType::Dir(DirEvent::Move(moved_in)),
	);

	assert_eq!(item_parent(&state, moved.uuid), Some(root.uuid));
	assert_eq!(state.converged_generation(root.uuid), None);
	assert_eq!(short_roots(&state), vec![root.uuid]);
	assert!(
		!state.needs_resync().unwrap(),
		"the relist waits for the settle delay"
	);
}

/// A dir moved between two places inside a converged root takes its contents along: the root stays
/// converged, and nothing is relisted.
#[test]
fn a_dir_moved_within_a_converged_root_keeps_it_converged() {
	let mut state = CacheState::new_in_memory();
	let root = cache_dir(1, state.root_uuid);
	let from = cache_dir(2, root.uuid);
	let to = cache_dir(3, root.uuid);
	let moved = cache_dir(4, from.uuid);
	state.set_test_sync_roots(only_root(root.uuid));
	state.upsert_dirs(once(&root)).unwrap();
	state
		.apply_listed(
			vec![(root.uuid, vec![from, to.clone(), moved.clone()], Vec::new())],
			&[],
			Vec::new(),
			100,
			false,
		)
		.unwrap();

	let mut moved_on = moved.clone();
	moved_on.parent = to.uuid;
	drain_socket_event(
		&mut state,
		101,
		CacheEventType::Dir(DirEvent::Move(moved_on)),
	);

	assert_eq!(item_parent(&state, moved.uuid), Some(to.uuid));
	assert_eq!(state.converged_generation(root.uuid), Some(1));
	assert_eq!(short_roots(&state), Vec::<Uuid>::new());
}

/// A dir created in a converged root has no contents yet: the root stays converged.
#[test]
fn a_dir_created_in_a_converged_root_keeps_it_converged() {
	let mut state = CacheState::new_in_memory();
	let root = cache_dir(1, state.root_uuid);
	state.set_test_sync_roots(only_root(root.uuid));
	list_root(&mut state, &root, Vec::new(), 100);

	drain_socket_event(
		&mut state,
		101,
		CacheEventType::Dir(DirEvent::New(cache_dir(2, root.uuid))),
	);

	assert_eq!(state.converged_generation(root.uuid), Some(1));
	assert_eq!(short_roots(&state), Vec::<Uuid>::new());
}

/// A dir restored from the trash into a converged root comes back without its contents, which the
/// trash took out of the cache and the restore does not send again: the root leaves the converged
/// roots until its relist.
#[test]
fn a_dir_restored_into_a_converged_root_unconverges_it_until_a_relist() {
	let mut state = CacheState::new_in_memory();
	let root = cache_dir(1, state.root_uuid);
	state.set_test_sync_roots(only_root(root.uuid));
	list_root(&mut state, &root, Vec::new(), 100);

	drain_socket_event(
		&mut state,
		101,
		CacheEventType::Dir(DirEvent::Restored(cache_dir(2, root.uuid))),
	);

	assert_eq!(state.converged_generation(root.uuid), None);
	assert_eq!(short_roots(&state), vec![root.uuid]);
}

/// A file restored over a version the cache still holds can leave that version cached beside it:
/// the root leaves the converged roots until its relist.
#[test]
fn a_file_restored_in_a_converged_root_unconverges_it_until_a_relist() {
	let mut state = CacheState::new_in_memory();
	let root = cache_dir(1, state.root_uuid);
	let current = cache_file(2, root.uuid, 100);
	state.set_test_sync_roots(only_root(root.uuid));
	list_root(&mut state, &root, vec![current.clone()], 100);

	let mut restored = cache_file(3, root.uuid, 50);
	restored.stable_uuid = current.stable_uuid;
	drain_socket_event(
		&mut state,
		101,
		CacheEventType::File(FileEvent::Changed(restored)),
	);

	assert_eq!(state.converged_generation(root.uuid), None);
	assert_eq!(short_roots(&state), vec![root.uuid]);
}

/// A drive event the cache could not apply names no root, so every registered root leaves the
/// converged roots until its relist.
#[test]
fn an_event_the_cache_could_not_apply_unconverges_every_root_until_a_relist() {
	let mut state = CacheState::new_in_memory();
	let root = cache_dir(1, state.root_uuid);
	state.set_test_sync_roots(only_root(root.uuid));
	list_root(&mut state, &root, Vec::new(), 100);

	state.drain_pending(Some(CacheThreadEvent::Socket(
		CacheEventMaybeDecrypted::FrontierAdvance { id: 101 },
	)));

	assert_eq!(state.watermark().unwrap(), Some(101));
	assert_eq!(state.converged_generation(root.uuid), None);
	assert_eq!(short_roots(&state), vec![root.uuid]);
}

/// A manual listing is not ordered against the watermark and can put back an item an event
/// deleted: no root stays converged after it, and no relist is scheduled for it.
#[test]
fn a_manual_listing_unconverges_every_root_without_a_relist() {
	let mut state = CacheState::new_in_memory();
	let root = cache_dir(1, state.root_uuid);
	state.set_test_sync_roots(only_root(root.uuid));
	list_root(&mut state, &root, Vec::new(), 100);

	state
		.handle_manual_event(ManualEvent::ListDirRecursive(Vec::new(), Vec::new()))
		.unwrap();

	assert_eq!(state.converged_generation(root.uuid), None);
	assert_eq!(short_roots(&state), Vec::<Uuid>::new());
	assert!(!state.needs_resync().unwrap());
}

/// A resync that commits before a short root's relist is due may have listed it before the server
/// caught up with the write: it leaves the root out of the converged and the listed roots, and the
/// relist stays scheduled.
#[test]
fn a_resync_before_the_relist_is_due_leaves_a_short_root_unconverged() {
	let mut state = CacheState::new_in_memory();
	let root = cache_dir(1, state.root_uuid);
	let other = cache_dir(2, state.root_uuid);
	let mut roots = only_root(root.uuid);
	roots.insert(other.uuid, Box::new(|_| {}));
	state.set_test_sync_roots(roots);
	state.upsert_dirs([&root, &other].into_iter()).unwrap();
	let listing = || {
		vec![
			(root.uuid, Vec::new(), Vec::new()),
			(other.uuid, Vec::new(), Vec::new()),
		]
	};
	state
		.apply_listed(listing(), &[], Vec::new(), 100, false)
		.unwrap();
	drain_socket_event(
		&mut state,
		101,
		CacheEventType::Dir(DirEvent::Restored(cache_dir(3, root.uuid))),
	);

	state
		.apply_listed(listing(), &[], Vec::new(), 101, false)
		.unwrap();

	assert_eq!(state.converged_generation(root.uuid), None);
	assert!(state.converged_generation(other.uuid).is_some());
	assert_eq!(short_roots(&state), vec![root.uuid]);
	state.set_test_sync_roots(HashMap::new());
	assert!(add_root_relists(&mut state, root.uuid));
}

/// Each write that leaves a root short pushes its relist back to a full settle delay from that
/// write, so the relist lists the drive once the server has caught up with the last of them.
#[tokio::test(start_paused = true)]
async fn a_later_short_write_pushes_the_relist_back() {
	let mut state = CacheState::new_in_memory();
	let root = cache_dir(1, state.root_uuid);
	state.set_test_sync_roots(only_root(root.uuid));
	list_root(&mut state, &root, Vec::new(), 100);
	drain_socket_event(
		&mut state,
		101,
		CacheEventType::Dir(DirEvent::Restored(cache_dir(2, root.uuid))),
	);
	tokio::time::advance(Duration::from_secs(3)).await;

	drain_socket_event(
		&mut state,
		102,
		CacheEventType::Dir(DirEvent::Restored(cache_dir(3, root.uuid))),
	);

	let due = state.short_roots.as_ref().map(|short| short.due);
	assert_eq!(due, Some(TimerInstant::now() + SHORT_ROOTS_SETTLE));
}

/// The due relist records the resync that lists every root and clears the schedule, so the
/// listing it runs converges the short root again.
#[tokio::test]
async fn the_due_relist_records_a_resync_that_converges_the_short_root() {
	let mut state = CacheState::new_in_memory();
	let root = cache_dir(1, state.root_uuid);
	state.set_test_sync_roots(only_root(root.uuid));
	list_root(&mut state, &root, Vec::new(), 100);
	drain_socket_event(
		&mut state,
		101,
		CacheEventType::Dir(DirEvent::Restored(cache_dir(2, root.uuid))),
	);

	state.relist_short_roots().await;

	assert!(state.needs_resync().unwrap());
	assert_eq!(short_roots(&state), Vec::<Uuid>::new());
	list_root(&mut state, &root, Vec::new(), 101);
	assert!(state.converged_generation(root.uuid).is_some());
}

/// A root whose rows are cached only because an enclosing root was listed was never listed itself,
/// so adding it relists.
#[test]
fn adding_a_root_the_cache_never_listed_relists_it() {
	let mut state = CacheState::new_in_memory();
	let account = state.root_uuid;
	let root = cache_dir(1, account);
	let child = cache_file(2, root.uuid, 100);
	state.set_test_sync_roots(only_root(account));
	state
		.apply_listed(
			vec![(account, vec![root.clone()], vec![child])],
			&[],
			Vec::new(),
			100,
			false,
		)
		.unwrap();
	state.set_test_sync_roots(HashMap::new());

	assert!(add_root_relists(&mut state, root.uuid));
}

/// A root listed whole by one resync, whose next resync then failed to list it, relists on its next
/// add: the failed attempt may have left anything between the two listings.
#[test]
fn adding_a_root_whose_last_resync_failed_relists_it() {
	let mut state = CacheState::new_in_memory();
	let root = cache_dir(1, state.root_uuid);
	state.set_test_sync_roots(only_root(root.uuid));
	list_root(&mut state, &root, Vec::new(), 100);
	state
		.finalize_resync_now(ResyncListing {
			per_root_raw: Vec::new(),
			file_root_heads: Vec::new(),
			deleted_file_roots: Vec::new(),
			file_transient: Vec::new(),
			deleted_roots: Vec::new(),
			any_transient: true,
			memory_refused: Vec::new(),
			remote_under_lock: 200,
		})
		.unwrap();
	// The failed resync sets the flag for its retry. Clear it, so that what the add marks is the
	// relist the forgotten listing asks for.
	state.clear_needs_resync().unwrap();
	state.set_test_sync_roots(HashMap::new());

	assert!(add_root_relists(&mut state, root.uuid));
}

/// Events drained while a listed root was not registered were gated out of its subtree, so its
/// listing no longer holds at the watermark they advanced, and its next add relists.
#[test]
fn a_drain_while_a_listed_root_was_unregistered_makes_its_next_add_relist() {
	let mut state = CacheState::new_in_memory();
	let account = state.root_uuid;
	let root = cache_dir(1, account);
	state.set_test_sync_roots(only_root(root.uuid));
	list_root(&mut state, &root, Vec::new(), 100);
	state.set_test_sync_roots(HashMap::new());

	let missed = cache_file(2, root.uuid, 100);
	drain_socket_event(
		&mut state,
		101,
		CacheEventType::File(FileEvent::New(missed.clone())),
	);
	assert_eq!(state.watermark().unwrap(), Some(101));
	assert!(
		!item_exists(&state, missed.uuid),
		"gated out of the unregistered root"
	);

	assert!(add_root_relists(&mut state, root.uuid));
}

/// Events drained while a listed root WAS registered landed in its subtree, so its listing still
/// holds at the watermark they advanced, and a later re-add does not relist.
#[test]
fn a_drain_while_a_listed_root_was_registered_keeps_its_listing() {
	let mut state = CacheState::new_in_memory();
	let root = cache_dir(1, state.root_uuid);
	state.set_test_sync_roots(only_root(root.uuid));
	list_root(&mut state, &root, Vec::new(), 100);

	let arrived = cache_file(2, root.uuid, 100);
	drain_socket_event(
		&mut state,
		101,
		CacheEventType::File(FileEvent::New(arrived.clone())),
	);
	assert_eq!(state.watermark().unwrap(), Some(101));
	assert!(
		item_exists(&state, arrived.uuid),
		"applied under the registered root"
	);
	state.set_test_sync_roots(HashMap::new());

	assert!(!add_root_relists(&mut state, root.uuid));
}

/// Evicting a listed root deletes its subtree without moving the watermark, so its next add
/// relists.
#[test]
fn evicting_a_listed_root_makes_its_next_add_relist() {
	let mut state = CacheState::new_in_memory();
	let root = cache_dir(1, state.root_uuid);
	let child = cache_file(2, root.uuid, 100);
	state.set_test_sync_roots(only_root(root.uuid));
	list_root(&mut state, &root, vec![child.clone()], 100);
	drive(state.handle_remove_registration(RootKey::Dir(root.uuid), 0, true, None));
	assert!(!item_exists(&state, child.uuid), "evicted");

	assert!(add_root_relists(&mut state, root.uuid));
}

/// A root held whole at the watermark is only current while the remote drive id has not moved past
/// it: a change made while no cache ran moves the id, and the add must relist to catch it.
#[test]
fn a_listed_root_relists_once_the_drive_moved_past_the_watermark() {
	let mut state = CacheState::new_in_memory();
	let root = cache_dir(1, state.root_uuid);
	state.set_test_sync_roots(only_root(root.uuid));
	list_root(&mut state, &root, Vec::new(), 100);

	assert!(
		state.listings_current(&[root.uuid], Some(100)).unwrap(),
		"the remote drive id still at the watermark: held whole"
	);
	assert!(
		!state.listings_current(&[root.uuid], Some(101)).unwrap(),
		"the remote drive id past the watermark: relist"
	);
	assert!(
		!state
			.listings_current(&[root.uuid, Uuid::from_u128(99)], Some(100))
			.unwrap(),
		"a burst with one unlisted root relists them all"
	);
}

/// A dir trashed and restored under a listed root comes back as a `Restored` of the dir alone: the
/// trash cascaded its contents out, and no later event carries them. The listing no longer holds, so
/// the root's next add relists.
#[test]
fn a_dir_restored_under_a_listed_root_makes_its_next_add_relist() {
	let mut state = CacheState::new_in_memory();
	let root = cache_dir(1, state.root_uuid);
	let sub = cache_dir(2, root.uuid);
	let child = cache_file(3, sub.uuid, 100);
	state.set_test_sync_roots(only_root(root.uuid));
	state.upsert_dirs(once(&root)).unwrap();
	state
		.apply_listed(
			vec![(root.uuid, vec![sub.clone()], vec![child.clone()])],
			&[],
			Vec::new(),
			100,
			false,
		)
		.unwrap();

	drain_socket_event(
		&mut state,
		101,
		CacheEventType::Dir(DirEvent::Removed(sub.uuid)),
	);
	drain_socket_event(
		&mut state,
		102,
		CacheEventType::Dir(DirEvent::Restored(sub.clone())),
	);
	assert!(item_exists(&state, sub.uuid), "the restored dir is back");
	assert!(!item_exists(&state, child.uuid), "its contents are not");
	state.set_test_sync_roots(HashMap::new());

	assert!(add_root_relists(&mut state, root.uuid));
}

/// A dir created under a listed root has no contents yet: what goes into it arrives as events of
/// its own, which the root applies. The listing still holds, so the root's next add does not
/// relist.
#[test]
fn a_dir_created_under_a_listed_root_keeps_its_listing() {
	let mut state = CacheState::new_in_memory();
	let root = cache_dir(1, state.root_uuid);
	let sub = cache_dir(2, root.uuid);
	state.set_test_sync_roots(only_root(root.uuid));
	state.upsert_dirs(once(&root)).unwrap();
	state
		.apply_listed(
			vec![(root.uuid, vec![sub.clone()], Vec::new())],
			&[],
			Vec::new(),
			100,
			false,
		)
		.unwrap();

	let created = cache_dir(3, sub.uuid);
	let child = cache_file(4, created.uuid, 100);
	drain_socket_event(
		&mut state,
		101,
		CacheEventType::Dir(DirEvent::New(created.clone())),
	);
	drain_socket_event(
		&mut state,
		102,
		CacheEventType::File(FileEvent::New(child.clone())),
	);
	assert!(
		item_exists(&state, child.uuid),
		"what goes into the new dir arrives on its own"
	);
	state.set_test_sync_roots(HashMap::new());

	assert!(!add_root_relists(&mut state, root.uuid));
}

/// A dir created where no registered root held whole holds its parent: here the listed root is not
/// registered, and the dir is admitted by the registered account root around it. What goes into the
/// dir is admitted the same way, but nothing kept the listed root current, so the dir takes it out
/// of the record.
#[test]
fn a_dir_created_under_a_parent_no_registered_listed_root_holds_takes_its_roots_out() {
	let mut state = CacheState::new_in_memory();
	let account = state.root_uuid;
	let root = cache_dir(1, account);
	state.set_test_sync_roots(only_root(root.uuid));
	list_root(&mut state, &root, Vec::new(), 100);
	state.set_test_sync_roots(only_root(account));
	assert_eq!(state.roots_held_whole().unwrap(), vec![root.uuid]);

	let created = cache_dir(2, root.uuid);
	state
		.apply_event(
			CacheEventType::Dir(DirEvent::New(created.clone())),
			EventTrust::Checked,
		)
		.unwrap();
	assert!(
		item_exists(&state, created.uuid),
		"admitted by the account root"
	);

	assert_eq!(state.roots_held_whole().unwrap(), Vec::<Uuid>::new());
}

/// A dir restored under one of two listed roots takes only that root out of the record: the other
/// one's listing still holds, and only the root the dir came back to relists on its next add.
#[test]
fn a_dir_restored_under_one_listed_root_keeps_the_other_ones_listing() {
	let mut state = CacheState::new_in_memory();
	let account = state.root_uuid;
	let restored_in = cache_dir(1, account);
	let untouched = cache_dir(2, account);
	let sub = cache_dir(3, restored_in.uuid);
	finalize_listings(
		&mut state,
		vec![
			(
				&restored_in,
				vec![listed_dir(3, restored_in.uuid)],
				Vec::new(),
			),
			(&untouched, Vec::new(), Vec::new()),
		],
	);

	drain_socket_event(
		&mut state,
		101,
		CacheEventType::Dir(DirEvent::Removed(sub.uuid)),
	);
	drain_socket_event(
		&mut state,
		102,
		CacheEventType::Dir(DirEvent::Restored(sub.clone())),
	);
	assert!(item_exists(&state, sub.uuid), "the restored dir is back");
	state.set_test_sync_roots(HashMap::new());

	assert!(!add_root_relists(&mut state, untouched.uuid));
	assert!(add_root_relists(&mut state, restored_in.uuid));
}

/// A dir restored two levels under a listed root, inside one of its subdirs, takes that root out of
/// the record too: the roots it lands in are found through the parent's ancestry, not just the
/// parent.
#[test]
fn a_dir_restored_inside_a_subdir_of_a_listed_root_takes_that_root_out() {
	let mut state = CacheState::new_in_memory();
	let account = state.root_uuid;
	let restored_in = cache_dir(1, account);
	let untouched = cache_dir(2, account);
	let sub = cache_dir(3, restored_in.uuid);
	let deeper = cache_dir(4, sub.uuid);
	finalize_listings(
		&mut state,
		vec![
			(
				&restored_in,
				vec![listed_dir(3, restored_in.uuid), listed_dir(4, sub.uuid)],
				Vec::new(),
			),
			(&untouched, Vec::new(), Vec::new()),
		],
	);

	drain_socket_event(
		&mut state,
		101,
		CacheEventType::Dir(DirEvent::Removed(deeper.uuid)),
	);
	drain_socket_event(
		&mut state,
		102,
		CacheEventType::Dir(DirEvent::Restored(deeper.clone())),
	);
	assert!(item_exists(&state, deeper.uuid), "the restored dir is back");
	state.set_test_sync_roots(HashMap::new());

	assert!(!add_root_relists(&mut state, untouched.uuid));
	assert!(add_root_relists(&mut state, restored_in.uuid));
}

/// The file twin: a file restored under one of two listed roots takes only that root out of the
/// record.
#[test]
fn a_file_restored_under_one_listed_root_keeps_the_other_ones_listing() {
	let mut state = CacheState::new_in_memory();
	let account = state.root_uuid;
	let restored_in = cache_dir(1, account);
	let untouched = cache_dir(2, account);
	finalize_listings(
		&mut state,
		vec![
			(&restored_in, Vec::new(), Vec::new()),
			(&untouched, Vec::new(), Vec::new()),
		],
	);

	let restored = cache_file(3, restored_in.uuid, 50);
	drain_socket_event(
		&mut state,
		101,
		CacheEventType::File(FileEvent::Changed(restored.clone())),
	);
	assert!(
		item_exists(&state, restored.uuid),
		"the restored file is cached"
	);
	state.set_test_sync_roots(HashMap::new());

	assert!(!add_root_relists(&mut state, untouched.uuid));
	assert!(add_root_relists(&mut state, restored_in.uuid));
}

/// A dir the cache never held, moved into a listed root, lands as its own row: its contents were
/// never listed, and no later event carries them. The root's next add relists.
#[test]
fn a_dir_moved_into_a_listed_root_from_outside_makes_its_next_add_relist() {
	let mut state = CacheState::new_in_memory();
	let root = cache_dir(1, state.root_uuid);
	state.set_test_sync_roots(only_root(root.uuid));
	list_root(&mut state, &root, Vec::new(), 100);

	let moved = cache_dir(2, root.uuid);
	drain_socket_event(
		&mut state,
		101,
		CacheEventType::Dir(DirEvent::Move(moved.clone())),
	);
	assert!(item_exists(&state, moved.uuid), "the moved dir is cached");
	state.set_test_sync_roots(HashMap::new());

	assert!(add_root_relists(&mut state, root.uuid));
}

/// A dir the cache holds only under a root that is not registered was kept current by nothing, so
/// moving it into a listed root brings in a subtree that may be stale. The root's next add relists.
#[test]
fn a_dir_moved_in_from_an_unregistered_root_makes_the_next_add_relist() {
	let mut state = CacheState::new_in_memory();
	let account = state.root_uuid;
	let root = cache_dir(1, account);
	let elsewhere = cache_dir(2, account);
	let moved = cache_dir(3, elsewhere.uuid);
	state.upsert_dirs([&elsewhere, &moved].into_iter()).unwrap();
	state.set_test_sync_roots(only_root(root.uuid));
	list_root(&mut state, &root, Vec::new(), 100);

	let mut moved_in = moved.clone();
	moved_in.parent = root.uuid;
	drain_socket_event(
		&mut state,
		101,
		CacheEventType::Dir(DirEvent::Move(moved_in)),
	);
	assert_eq!(item_parent(&state, moved.uuid), Some(root.uuid));
	state.set_test_sync_roots(HashMap::new());

	assert!(add_root_relists(&mut state, root.uuid));
}

/// A dir moved between two places inside a listed root takes its contents along, so the listing
/// still holds and the root's next add does not relist.
#[test]
fn a_dir_moved_within_a_listed_root_keeps_its_listing() {
	let mut state = CacheState::new_in_memory();
	let root = cache_dir(1, state.root_uuid);
	let from = cache_dir(2, root.uuid);
	let to = cache_dir(3, root.uuid);
	let moved = cache_dir(4, from.uuid);
	state.set_test_sync_roots(only_root(root.uuid));
	state.upsert_dirs(once(&root)).unwrap();
	state
		.apply_listed(
			vec![(root.uuid, vec![from, to.clone(), moved.clone()], Vec::new())],
			&[],
			Vec::new(),
			100,
			false,
		)
		.unwrap();

	let mut moved_on = moved.clone();
	moved_on.parent = to.uuid;
	drain_socket_event(
		&mut state,
		101,
		CacheEventType::Dir(DirEvent::Move(moved_on)),
	);
	assert_eq!(item_parent(&state, moved.uuid), Some(to.uuid));
	state.set_test_sync_roots(HashMap::new());

	assert!(!add_root_relists(&mut state, root.uuid));
}

/// A `Changed` of a file the cache did not hold restores it, from the trash or as an older version.
/// A version restore can leave the version it replaced cached beside it, so the root's next add
/// relists.
#[test]
fn a_file_restored_under_a_listed_root_makes_its_next_add_relist() {
	let mut state = CacheState::new_in_memory();
	let root = cache_dir(1, state.root_uuid);
	let current = cache_file(2, root.uuid, 100);
	state.set_test_sync_roots(only_root(root.uuid));
	list_root(&mut state, &root, vec![current.clone()], 100);

	let mut restored = cache_file(3, root.uuid, 50);
	restored.stable_uuid = current.stable_uuid;
	drain_socket_event(
		&mut state,
		101,
		CacheEventType::File(FileEvent::Changed(restored.clone())),
	);
	assert!(
		item_exists(&state, restored.uuid),
		"the restored version is cached"
	);
	state.set_test_sync_roots(HashMap::new());

	assert!(add_root_relists(&mut state, root.uuid));
}

/// A version restored under one listed root while the version it replaced is cached under another
/// leaves that row behind wherever it is, so the restore takes both roots out of the record.
#[test]
fn a_version_restored_takes_out_the_root_holding_the_version_it_replaced() {
	let mut state = CacheState::new_in_memory();
	let account = state.root_uuid;
	let restored_in = cache_dir(1, account);
	let replaced_in = cache_dir(2, account);
	let untouched = cache_dir(3, account);
	let current = cache_file(4, replaced_in.uuid, 100);
	finalize_listings(
		&mut state,
		vec![
			(&restored_in, Vec::new(), Vec::new()),
			(
				&replaced_in,
				Vec::new(),
				vec![head_of(&current, ParentUuid::Uuid(replaced_in.uuid))],
			),
			(&untouched, Vec::new(), Vec::new()),
		],
	);

	let mut restored = cache_file(5, restored_in.uuid, 50);
	restored.stable_uuid = current.stable_uuid;
	drain_socket_event(
		&mut state,
		101,
		CacheEventType::File(FileEvent::Changed(restored.clone())),
	);
	assert!(
		item_exists(&state, current.uuid),
		"the version it replaced is still cached"
	);
	state.set_test_sync_roots(HashMap::new());

	assert!(!add_root_relists(&mut state, untouched.uuid));
	assert!(add_root_relists(&mut state, replaced_in.uuid));
}

/// A drive event the cache could not apply (a `FrontierAdvance`, drained as a `NoOp` marker) may have
/// changed a listed root's subtree, so the root's next add relists.
#[test]
fn a_drive_event_the_cache_could_not_apply_makes_the_next_add_relist() {
	let mut state = CacheState::new_in_memory();
	let root = cache_dir(1, state.root_uuid);
	state.set_test_sync_roots(only_root(root.uuid));
	list_root(&mut state, &root, Vec::new(), 100);

	state.drain_pending(Some(CacheThreadEvent::Socket(
		CacheEventMaybeDecrypted::FrontierAdvance { id: 101 },
	)));
	assert_eq!(state.watermark().unwrap(), Some(101));
	state.set_test_sync_roots(HashMap::new());

	assert!(add_root_relists(&mut state, root.uuid));
}

/// Evicting a file root deletes its row when no REGISTERED dir root covers it, which includes a row
/// under a listed root that is not registered now. That root's next add relists.
#[test]
fn evicting_a_file_root_under_a_listed_unregistered_root_makes_its_next_add_relist() {
	let mut state = CacheState::new_in_memory();
	let root = cache_dir(1, state.root_uuid);
	let file = cache_file(2, root.uuid, 100);
	state.set_test_sync_roots(only_root(root.uuid));
	list_root(&mut state, &root, vec![file.clone()], 100);
	state.set_test_sync_roots(HashMap::new());

	let (ack, _ack_rx) = tokio::sync::oneshot::channel();
	assert!(state.handle_add_file_sync_root(
		file.stable_uuid,
		7,
		RootListener::Events(Box::new(|_| {})),
		ack
	));
	drive(state.handle_remove_registration(RootKey::File(file.stable_uuid), 7, true, None));
	assert!(!item_exists(&state, file.uuid), "the file row was evicted");

	assert!(add_root_relists(&mut state, root.uuid));
}

/// A manual listing upserts what it is given with no watermark to order it against, so it can put
/// back an item a listed root no longer has. The root's next add relists.
#[test]
fn a_manual_listing_makes_the_next_add_of_a_listed_root_relist() {
	let mut state = CacheState::new_in_memory();
	let root = cache_dir(1, state.root_uuid);
	let gone = cache_file(2, root.uuid, 100);
	state.set_test_sync_roots(only_root(root.uuid));
	list_root(&mut state, &root, Vec::new(), 100);

	state
		.handle_manual_event(ManualEvent::ListDirRecursive(
			Vec::new(),
			vec![head_of(&gone, ParentUuid::Uuid(root.uuid))],
		))
		.unwrap();
	assert!(
		item_exists(&state, gone.uuid),
		"the manual listing put it back"
	);
	state.set_test_sync_roots(HashMap::new());

	assert!(add_root_relists(&mut state, root.uuid));
}

/// A listed dir whose metadata does not decode.
fn undecodable_dir(uuid: u128, parent: Uuid) -> RemoteDirectory {
	RemoteDirectory::from_meta(
		Uuid::from_u128(uuid),
		ParentUuid::Uuid(parent),
		Default::default(),
		false,
		DateTime::UNIX_EPOCH,
		DirectoryMeta::Encrypted(EncryptedString(Cow::Borrowed("not metadata"))),
	)
}

/// A listed dir whose metadata decodes.
fn listed_dir(uuid: u128, parent: Uuid) -> RemoteDirectory {
	RemoteDirectory::from_meta(
		Uuid::from_u128(uuid),
		ParentUuid::Uuid(parent),
		Default::default(),
		false,
		DateTime::UNIX_EPOCH,
		DirectoryMeta::Decoded(DecryptedDirectoryMeta {
			name: Cow::Owned(format!("dir-{uuid}")),
			created: None,
		}),
	)
}

/// A listed file whose metadata does not decode.
fn undecodable_file(uuid: u128, parent: Uuid) -> RemoteFile {
	RemoteFile::from_meta(
		Uuid::from_u128(uuid),
		StableUuid::new_for_test(Uuid::from_u128(uuid)),
		ParentUuid::Uuid(parent),
		0,
		1,
		"region",
		"bucket",
		DateTime::UNIX_EPOCH,
		false,
		FileMeta::Encrypted(EncryptedString(Cow::Borrowed("not metadata"))),
	)
}

/// Resync the registered `roots` at drive id 100 through `finalize_resync`, each with its listing.
fn finalize_listings(
	state: &mut CacheState,
	roots: Vec<(
		&CacheableDir<'static>,
		Vec<RemoteDirectory>,
		Vec<RemoteFile>,
	)>,
) {
	let mut registered: HashMap<Uuid, SyncRootCallback> = HashMap::new();
	let mut per_root_raw = Vec::new();
	for (root, dirs, files) in roots {
		state.upsert_dirs(once(root)).unwrap();
		registered.insert(root.uuid, Box::new(|_| {}));
		per_root_raw.push((root.uuid, None, dirs, files));
	}
	state.set_test_sync_roots(registered);
	state
		.finalize_resync_now(ResyncListing {
			per_root_raw: staged(state, per_root_raw),
			file_root_heads: Vec::new(),
			deleted_file_roots: Vec::new(),
			file_transient: Vec::new(),
			deleted_roots: Vec::new(),
			any_transient: false,
			memory_refused: Vec::new(),
			remote_under_lock: 100,
		})
		.unwrap();
	assert_eq!(
		state.watermark().unwrap(),
		Some(100),
		"the listing committed"
	);
	assert!(!state.needs_resync().unwrap(), "the listing converged");
}

/// A dir whose metadata did not decode has no row, only a record. A rename that makes it readable
/// patches no row, so the dir and its contents stay out of the cache until a relist brings them in:
/// the root's next add relists.
#[test]
fn an_undecodable_dir_renamed_readable_makes_its_roots_next_add_relist() {
	let mut state = CacheState::new_in_memory();
	let root = cache_dir(1, state.root_uuid);
	let undecodable = undecodable_dir(2, root.uuid);
	let child = cache_file(3, undecodable.uuid, 100);
	finalize_listings(
		&mut state,
		vec![(
			&root,
			vec![undecodable.clone()],
			vec![head_of(&child, ParentUuid::Uuid(undecodable.uuid))],
		)],
	);
	assert!(
		item_exists(&state, child.uuid),
		"the readable child is cached"
	);

	drain_socket_event(
		&mut state,
		101,
		CacheEventType::Dir(DirEvent::MetadataChanged {
			uuid: undecodable.uuid,
			meta: DecryptedDirectoryMeta {
				name: Cow::Borrowed("readable"),
				created: None,
			},
		}),
	);
	assert_eq!(state.watermark().unwrap(), Some(101));
	assert!(
		!item_exists(&state, undecodable.uuid),
		"the rename patched no row"
	);
	state.set_test_sync_roots(HashMap::new());

	assert!(add_root_relists(&mut state, root.uuid));
}

/// The file twin: a rename that makes an undecodable file readable patches no row either, so the
/// root's next add relists.
#[test]
fn an_undecodable_file_renamed_readable_makes_its_roots_next_add_relist() {
	let mut state = CacheState::new_in_memory();
	let root = cache_dir(1, state.root_uuid);
	let undecodable = undecodable_file(2, root.uuid);
	finalize_listings(
		&mut state,
		vec![(&root, Vec::new(), vec![undecodable.clone()])],
	);

	let readable = cache_file(2, root.uuid, 100);
	drain_socket_event(
		&mut state,
		101,
		CacheEventType::File(FileEvent::MetadataChanged {
			uuid: undecodable.uuid,
			meta: DecryptedFileMeta {
				name: Cow::Borrowed("readable.txt"),
				size: readable.size,
				mime: Cow::Borrowed("text/plain"),
				key: readable.key,
				last_modified: readable.last_modified,
				created: None,
				hash: None,
			},
		}),
	);
	assert_eq!(state.watermark().unwrap(), Some(101));
	assert!(
		!item_exists(&state, undecodable.uuid),
		"the rename patched no row"
	);
	state.set_test_sync_roots(HashMap::new());

	assert!(add_root_relists(&mut state, root.uuid));
}

/// A file created under a dir whose metadata did not decode is gated out: the dir has no row, so
/// the membership walk never reaches the root. The root's next add relists.
#[test]
fn a_file_created_under_an_undecodable_dir_makes_its_roots_next_add_relist() {
	let mut state = CacheState::new_in_memory();
	let root = cache_dir(1, state.root_uuid);
	let undecodable = undecodable_dir(2, root.uuid);
	finalize_listings(
		&mut state,
		vec![(&root, vec![undecodable.clone()], Vec::new())],
	);

	let created = cache_file(3, undecodable.uuid, 100);
	drain_socket_event(
		&mut state,
		101,
		CacheEventType::File(FileEvent::New(created.clone())),
	);
	assert_eq!(state.watermark().unwrap(), Some(101));
	assert!(!item_exists(&state, created.uuid), "gated out");
	state.set_test_sync_roots(HashMap::new());

	assert!(add_root_relists(&mut state, root.uuid));
}

/// Only the root whose listing held an item the cache could not store loses its claim: a root
/// listed cleanly in the same resync is still held whole and its next add does not relist.
#[test]
fn a_root_listed_cleanly_beside_one_holding_an_undecodable_item_keeps_its_listing() {
	let mut state = CacheState::new_in_memory();
	let clean = cache_dir(1, state.root_uuid);
	let child = cache_file(2, clean.uuid, 100);
	let holding = cache_dir(3, state.root_uuid);
	finalize_listings(
		&mut state,
		vec![
			(
				&clean,
				Vec::new(),
				vec![head_of(&child, ParentUuid::Uuid(clean.uuid))],
			),
			(&holding, vec![undecodable_dir(4, holding.uuid)], Vec::new()),
		],
	);
	state.set_test_sync_roots(HashMap::new());

	assert!(!add_root_relists(&mut state, clean.uuid));
	assert!(add_root_relists(&mut state, holding.uuid));
}

/// A root whose listing held an item the cache could not store keeps nothing whole, so a dir moved
/// out of it brings that gap along: `outer` holds `moved`, under which sits a dir whose metadata
/// does not decode. Once `moved` is in `inner`, events under the undecodable dir are gated out of
/// `inner` too, and `inner`'s next add relists.
#[test]
fn a_dir_moved_in_from_a_root_holding_an_undecodable_item_makes_the_next_add_relist() {
	let mut state = CacheState::new_in_memory();
	let account = state.root_uuid;
	let outer = cache_dir(1, account);
	let inner = cache_dir(2, account);
	let moved = cache_dir(3, outer.uuid);
	let hidden = undecodable_dir(4, moved.uuid);
	finalize_listings(
		&mut state,
		vec![
			(
				&outer,
				vec![listed_dir(3, outer.uuid), hidden.clone()],
				Vec::new(),
			),
			(&inner, Vec::new(), Vec::new()),
		],
	);
	assert!(item_exists(&state, moved.uuid));
	assert!(!item_exists(&state, hidden.uuid), "undecodable: no row");

	let mut moved_in = moved.clone();
	moved_in.parent = inner.uuid;
	drain_socket_event(
		&mut state,
		101,
		CacheEventType::Dir(DirEvent::Move(moved_in)),
	);
	assert_eq!(item_parent(&state, moved.uuid), Some(inner.uuid));
	let created = cache_file(5, hidden.uuid, 100);
	drain_socket_event(
		&mut state,
		102,
		CacheEventType::File(FileEvent::New(created.clone())),
	);
	assert_eq!(state.watermark().unwrap(), Some(102));
	assert!(!item_exists(&state, created.uuid), "gated out");
	state.set_test_sync_roots(HashMap::new());

	assert!(add_root_relists(&mut state, inner.uuid));
}

/// The whole-drive twin: the account root's listing held an undecodable dir, a root nested in it
/// was listed whole in the same resync, and the dir holding the undecodable one moves from
/// elsewhere in the drive into the nested root. The nested root's next add relists.
#[test]
fn a_dir_moved_from_a_partly_stored_whole_drive_root_into_a_nested_root_makes_it_relist() {
	let mut state = CacheState::new_in_memory();
	let account = state.root_uuid;
	let sub = cache_dir(1, account);
	let moved = cache_dir(2, account);
	let mut registered: HashMap<Uuid, SyncRootCallback> = HashMap::new();
	registered.insert(account, Box::new(|_| {}));
	registered.insert(sub.uuid, Box::new(|_| {}));
	state.upsert_dirs(once(&sub)).unwrap();
	state.set_test_sync_roots(registered);
	state
		.finalize_resync_now(ResyncListing {
			per_root_raw: staged(
				&state,
				vec![
					(
						account,
						None,
						vec![
							listed_dir(1, account),
							listed_dir(2, account),
							undecodable_dir(3, moved.uuid),
						],
						Vec::new(),
					),
					(sub.uuid, None, Vec::new(), Vec::new()),
				],
			),
			file_root_heads: Vec::new(),
			deleted_file_roots: Vec::new(),
			file_transient: Vec::new(),
			deleted_roots: Vec::new(),
			any_transient: false,
			memory_refused: Vec::new(),
			remote_under_lock: 100,
		})
		.unwrap();
	assert!(!state.needs_resync().unwrap(), "the listing converged");

	let mut moved_in = moved.clone();
	moved_in.parent = sub.uuid;
	drain_socket_event(
		&mut state,
		101,
		CacheEventType::Dir(DirEvent::Move(moved_in)),
	);
	assert_eq!(item_parent(&state, moved.uuid), Some(sub.uuid));
	state.set_test_sync_roots(HashMap::new());

	assert!(add_root_relists(&mut state, sub.uuid));
}

/// What the moved-in gap costs: once the dir holding the undecodable one has moved from the root
/// that listed it into a root listed whole, a rename that makes the undecodable dir readable
/// patches no row, so it stays missing from the root it moved into until that root relists.
#[test]
fn an_undecodable_dir_moved_in_and_renamed_readable_makes_the_next_add_relist() {
	let mut state = CacheState::new_in_memory();
	let account = state.root_uuid;
	let outer = cache_dir(1, account);
	let inner = cache_dir(2, account);
	let moved = cache_dir(3, outer.uuid);
	let hidden = undecodable_dir(4, moved.uuid);
	finalize_listings(
		&mut state,
		vec![
			(
				&outer,
				vec![listed_dir(3, outer.uuid), hidden.clone()],
				Vec::new(),
			),
			(&inner, Vec::new(), Vec::new()),
		],
	);

	let mut moved_in = moved.clone();
	moved_in.parent = inner.uuid;
	drain_socket_event(
		&mut state,
		101,
		CacheEventType::Dir(DirEvent::Move(moved_in)),
	);
	drain_socket_event(
		&mut state,
		102,
		CacheEventType::Dir(DirEvent::MetadataChanged {
			uuid: hidden.uuid,
			meta: DecryptedDirectoryMeta {
				name: Cow::Borrowed("readable"),
				created: None,
			},
		}),
	);
	assert_eq!(state.watermark().unwrap(), Some(102));
	assert!(
		!item_exists(&state, hidden.uuid),
		"the rename patched no row"
	);
	state.set_test_sync_roots(HashMap::new());

	assert!(add_root_relists(&mut state, inner.uuid));
}

#[test]
fn the_applying_flag_is_set_while_the_guard_lives() {
	let flag = tokio::sync::watch::Sender::new(false);
	let applying = flag.subscribe();
	let guard = ApplyingFlag::raise(&flag);
	assert!(*applying.borrow());
	drop(guard);
	assert!(!*applying.borrow());
}

#[test]
fn a_panic_out_of_the_apply_clears_the_applying_flag() {
	let flag = tokio::sync::watch::Sender::new(false);
	let applying = flag.subscribe();
	let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
		let _applying = ApplyingFlag::raise(&flag);
		panic!("the apply panicked");
	}));
	assert!(unwound.is_err());
	assert!(!*applying.borrow());
}

/// The resync's apply runs with the flag raised: every `cache_meta` write it makes, the watermark
/// commit among them, sees it set, and it is clear again once the apply returns.
#[test]
fn a_resync_applies_its_listing_with_the_applying_flag_raised() {
	let mut state = CacheState::new_in_memory();
	let applying = state.resync_applying.subscribe();
	let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
	let recorder = Arc::clone(&seen);
	state
		.db
		.create_scalar_function("applying_now", 0, FunctionFlags::SQLITE_UTF8, move |_| {
			recorder.lock().unwrap().push(*applying.borrow());
			Ok(true)
		})
		.unwrap();
	state
		.db
		.execute_batch(
			"CREATE TEMP TRIGGER applying_on_insert AFTER INSERT ON cache_meta \
			BEGIN SELECT applying_now(); END; \
			CREATE TEMP TRIGGER applying_on_update AFTER UPDATE ON cache_meta \
			BEGIN SELECT applying_now(); END;",
		)
		.unwrap();

	block_on(state.apply_resync_listing(ResyncListing {
		per_root_raw: Vec::new(),
		file_root_heads: Vec::new(),
		deleted_file_roots: Vec::new(),
		file_transient: Vec::new(),
		deleted_roots: Vec::new(),
		any_transient: false,
		memory_refused: Vec::new(),
		remote_under_lock: 100,
	}))
	.unwrap();

	assert_eq!(
		state.watermark().unwrap(),
		Some(100),
		"the listing committed"
	);
	let seen = seen.lock().unwrap();
	assert!(!seen.is_empty(), "the apply wrote no cache_meta row");
	assert!(
		seen.iter().all(|applying| *applying),
		"a write saw the flag clear: {seen:?}"
	);
	assert!(!*state.resync_applying.subscribe().borrow());
}

/// A ping registration on `uuid`, as `create_search` registers one.
fn add_ping_root(
	state: &mut CacheState,
	uuid: Uuid,
	registration_id: u64,
) -> UnboundedReceiver<()> {
	let (ping_sender, ping_receiver) = tokio::sync::mpsc::unbounded_channel();
	state
		.sync_roots
		.entry(uuid)
		.or_default()
		.push((registration_id, RootListener::Ping(ping_sender)));
	ping_receiver
}

fn dispatched(event: CacheEventType<'static>, owners: Vec<RootKey>) -> DispatchEntry {
	(Arc::new(CacheEvent { id: None, event }), owners)
}

/// A ping listener gets one ping per batch however many of the batch's events touch its root,
/// and none for a batch whose events belong to another root only.
#[test]
fn ping_listener_gets_one_ping_per_batch_for_its_own_root_only() {
	let mut state = CacheState::new_in_memory();
	let a = Uuid::from_u128(1);
	let b = Uuid::from_u128(2);
	let mut a_pings = add_ping_root(&mut state, a, 1);
	let mut b_pings = add_ping_root(&mut state, b, 2);

	state.dispatch_batch(vec![
		dispatched(
			CacheEventType::Dir(DirEvent::Removed(Uuid::from_u128(10))),
			vec![RootKey::Dir(a)],
		),
		dispatched(
			CacheEventType::File(FileEvent::Removed(Uuid::from_u128(11))),
			vec![RootKey::Dir(a)],
		),
	]);

	assert_eq!(a_pings.try_recv(), Ok(()));
	assert_eq!(a_pings.try_recv(), Err(TryRecvError::Empty));
	assert_eq!(b_pings.try_recv(), Err(TryRecvError::Empty));
}

/// A batch of only `NoOp` and the globals that never touch item rows pings nobody.
#[test]
fn ping_listener_skips_a_batch_that_touches_no_items() {
	let mut state = CacheState::new_in_memory();
	let a = Uuid::from_u128(1);
	let mut pings = add_ping_root(&mut state, a, 1);

	state.dispatch_batch(vec![
		dispatched(CacheEventType::NoOp, vec![RootKey::Dir(a)]),
		dispatched(
			CacheEventType::Global(GlobalEvent::TrashEmpty),
			vec![RootKey::Dir(a)],
		),
		dispatched(
			CacheEventType::Global(GlobalEvent::DeleteVersioned),
			vec![RootKey::Dir(a)],
		),
	]);

	assert_eq!(pings.try_recv(), Err(TryRecvError::Empty));
}

/// Removing a ping registration drops its sender, which closes the listener's receiver.
#[test]
fn removing_a_ping_registration_closes_its_receiver() {
	let mut state = CacheState::new_in_memory();
	let a = cache_dir(1, state.root_uuid);
	state.upsert_dirs(once(&a)).unwrap();
	let mut pings = add_ping_root(&mut state, a.uuid, 7);

	drive(state.handle_remove_registration(RootKey::Dir(a.uuid), 7, false, None));

	assert_eq!(pings.try_recv(), Err(TryRecvError::Disconnected));
}

/// A ping root deleted server-side drops its registration, which closes the listener's receiver.
#[test]
fn a_ping_root_deleted_server_side_closes_its_receiver() {
	let mut state = CacheState::new_in_memory();
	let a = cache_dir(1, state.root_uuid);
	state.upsert_dirs(once(&a)).unwrap();
	let mut pings = add_ping_root(&mut state, a.uuid, 7);

	state
		.apply_event(
			CacheEventType::Dir(DirEvent::Removed(a.uuid)),
			EventTrust::Checked,
		)
		.unwrap();

	assert_eq!(pings.try_recv(), Err(TryRecvError::Disconnected));
}

/// The stage's row count for `root`, with what is listed so far keyed.
fn staged_count(state: &CacheState, root: Uuid) -> i64 {
	state.key_resync_stage().unwrap();
	state
		.db
		.query_row(
			"SELECT COUNT(*) AS count FROM resync_stage WHERE anchor = ?1",
			[root],
			|row| row.get(COUNT),
		)
		.unwrap()
}

/// The uuids staged for `root`, in uuid order, with what is listed so far keyed.
fn staged_uuids(state: &CacheState, root: Uuid) -> Vec<Uuid> {
	state.key_resync_stage().unwrap();
	let mut stmt = state
		.db
		.prepare("SELECT uuid FROM resync_stage WHERE anchor = ?1 ORDER BY uuid")
		.unwrap();
	stmt.query_map([root], |row| row.get(ITEMS_UUID))
		.unwrap()
		.collect::<Result<_, _>>()
		.unwrap()
}

/// A resync's error messages, as the status channel carries them.
fn surfaced(msg_rx: &mut tokio::sync::mpsc::Receiver<Vec<CacheMessage>>) -> Vec<CacheError> {
	let mut errors = Vec::new();
	while let Ok(messages) = msg_rx.try_recv() {
		for message in messages {
			if let CacheMessage::Error(batch) = message {
				errors.extend(batch);
			}
		}
	}
	errors
}

/// Two roots whose listings overlap converge together: the account root's deletes, planned before
/// either applies, do not remove what the nested root's apply or its own creates put in, and the
/// stage is gone once the resync committed.
#[test]
fn overlapping_roots_apply_their_creates_before_any_delete_removes_them() {
	let mut state = CacheState::new_in_memory();
	let account = state.root_uuid;
	let sub = cache_dir(1, account);
	let gone = cache_file(2, account, 100);
	let created = cache_file(3, sub.uuid, 100);
	state.upsert_dirs(once(&sub)).unwrap();
	state.upsert_files(once(&gone)).unwrap();
	let mut registered: HashMap<Uuid, SyncRootCallback> = HashMap::new();
	registered.insert(account, Box::new(|_| {}));
	registered.insert(sub.uuid, Box::new(|_| {}));
	state.set_test_sync_roots(registered);

	let applied = state
		.apply_listed(
			vec![
				(account, vec![sub.clone()], vec![created.clone()]),
				(sub.uuid, Vec::new(), vec![created.clone()]),
			],
			&[],
			Vec::new(),
			100,
			false,
		)
		.unwrap();

	assert_eq!(applied, ResyncApplied::Whole);
	assert!(item_exists(&state, created.uuid), "the created file stays");
	assert!(item_exists(&state, sub.uuid));
	assert!(
		!item_exists(&state, gone.uuid),
		"the vanished file is removed"
	);
	assert!(!state.needs_resync().unwrap());
	assert!(
		state.db.prepare("SELECT 1 FROM resync_stage").is_err(),
		"the stage is dropped once the resync committed"
	);
}

/// A root whose plan needs a record its listing was staged without (the cache changed under the
/// item between staging and the diff) is not applied: its error is surfaced, `needs_resync` stays
/// set, and the other root still converges.
#[test]
fn a_root_whose_cache_changed_under_its_staged_listing_is_left_to_the_next_resync() {
	let mut state = CacheState::new_in_memory();
	let (msg_tx, mut msg_rx) = tokio::sync::mpsc::channel(8);
	state.msg_sender = msg_tx;
	let account = state.root_uuid;
	let a = cache_dir(1, account);
	let b = cache_dir(2, account);
	let under_a = cache_file(3, a.uuid, 100);
	let new_under_b = cache_file(4, b.uuid, 100);
	state.upsert_dirs([&a, &b].into_iter()).unwrap();
	state.upsert_files(once(&under_a)).unwrap();
	let mut registered: HashMap<Uuid, SyncRootCallback> = HashMap::new();
	registered.insert(a.uuid, Box::new(|_| {}));
	registered.insert(b.uuid, Box::new(|_| {}));
	state.set_test_sync_roots(registered);
	state.reset_resync_stage().unwrap();
	stage_cacheables(&state, a.uuid, &[], std::slice::from_ref(&under_a));
	stage_cacheables(&state, b.uuid, &[], std::slice::from_ref(&new_under_b));
	// Staged without its record, as it matched the cache; then the cache loses it.
	state.delete_items(once(under_a.uuid)).unwrap();

	let applied = block_on(state.apply_resync(
		&[(a.uuid, true), (b.uuid, true)],
		&[],
		Vec::new(),
		100,
		false,
		&mut ApplyBeat::new(),
	))
	.unwrap();

	assert_eq!(applied, ResyncApplied::SkippedRoots);
	assert!(!item_exists(&state, under_a.uuid), "A is not applied");
	assert!(item_exists(&state, new_under_b.uuid), "B converges");
	assert_eq!(state.watermark().unwrap(), Some(100));
	assert!(
		state.needs_resync().unwrap(),
		"A is left to the next resync"
	);
	let errors = surfaced(&mut msg_rx);
	assert!(
		matches!(&errors[..], [CacheError::DB(_)]),
		"the skip is surfaced, got {errors:?}"
	);
}

/// A nested root the server reported gone is deleted with its subtree between staging and the diff.
/// The account root listed what was under it unchanged, so it staged those items without their
/// records: its diff now plans them as creates, so it is left to the next resync with the retry
/// timer, instead of creating them without records or skipping them silently. The gone root's own
/// node kept its record, as every sync root does.
#[test]
fn finalize_resync_leaves_a_root_whose_listing_lost_records_to_a_dropped_root() {
	let mut state = CacheState::new_in_memory();
	let account = state.root_uuid;
	let gone_root = cache_dir(1, account);
	let inner = cache_dir(2, gone_root.uuid);
	state.upsert_dirs([&gone_root, &inner].into_iter()).unwrap();
	let mut registered: HashMap<Uuid, SyncRootCallback> = HashMap::new();
	registered.insert(account, Box::new(|_| {}));
	registered.insert(gone_root.uuid, Box::new(|_| {}));
	state.set_test_sync_roots(registered);

	let finalized = state.finalize_resync_now(ResyncListing {
		per_root_raw: staged(
			&state,
			vec![(
				account,
				None,
				vec![listed_dir(1, account), listed_dir(2, gone_root.uuid)],
				Vec::new(),
			)],
		),
		file_root_heads: Vec::new(),
		deleted_file_roots: Vec::new(),
		file_transient: Vec::new(),
		deleted_roots: vec![gone_root.uuid],
		any_transient: false,
		memory_refused: Vec::new(),
		remote_under_lock: 100,
	});

	assert_eq!(finalized.as_ref().ok(), Some(&ResyncRetry::Timer));
	assert!(state.needs_resync().unwrap());
	assert!(
		!item_exists(&state, inner.uuid),
		"nothing is created without its record"
	);
}

/// What a fixture listing's decrypter turns a dir number into: a dir under `parent` that decodes,
/// unless its number is at least [`UNDECODABLE`].
struct FixtureDecrypter {
	parent: Uuid,
}

const UNDECODABLE: u128 = 1000;

impl ListingDecrypter for FixtureDecrypter {
	type Dir = u128;
	type File = u128;
	type DecryptedDir = RemoteDirectory;
	type DecryptedFile = RemoteFile;

	fn decrypt_dirs(&self, dirs: Vec<u128>) -> Vec<RemoteDirectory> {
		dirs.into_iter()
			.map(|n| {
				if n >= UNDECODABLE {
					undecodable_dir(n, self.parent)
				} else {
					listed_dir(n, self.parent)
				}
			})
			.collect()
	}

	fn decrypt_files(&self, files: Vec<u128>) -> Vec<RemoteFile> {
		files
			.into_iter()
			.map(|n| undecodable_file(n, self.parent))
			.collect()
	}
}

/// Run `fut` while serving its sink's stage writes on `state`'s connection, as the resync's select
/// loop does.
async fn serving_stage<F: Future>(
	state: &CacheState,
	requests: &mut tokio::sync::mpsc::Receiver<StageWrite>,
	fut: F,
) -> F::Output {
	let mut fut = std::pin::pin!(fut);
	loop {
		tokio::select! {
			biased;
			out = &mut fut => return out,
			Some(write) = requests.recv() => serve_stage_write(write, &state.db, &[]),
		}
	}
}

fn fixture_sink(
	root: Uuid,
	writes: &tokio::sync::mpsc::Sender<StageWrite>,
) -> StageSink<'_, FixtureDecrypter> {
	StageSink::new(root, FixtureDecrypter { parent: root }, writes)
}

/// A listing reset and retried stages what one clean pass does, and a retry that lists nothing on
/// its last attempt leaves nothing staged.
#[tokio::test]
async fn a_retried_listing_stages_what_one_clean_pass_does() {
	let state = CacheState::new_in_memory();
	state.reset_resync_stage().unwrap();
	let (writes, mut requests) = tokio::sync::mpsc::channel(1);
	let retried = Uuid::from_u128(0xA);
	let clean = Uuid::from_u128(0xB);
	let emptied = Uuid::from_u128(0xC);
	serving_stage(&state, &mut requests, async {
		let sink = fixture_sink(retried, &writes);
		sink.reset();
		sink.on_batch(ListingBatch::Dirs(vec![1, 2])).await.unwrap();
		sink.reset();
		sink.on_batch(ListingBatch::Dirs(vec![2])).await.unwrap();
		sink.on_batch(ListingBatch::Dirs(vec![3])).await.unwrap();
		sink.finish(Ok(())).await.ok().unwrap();

		let sink = fixture_sink(clean, &writes);
		sink.reset();
		sink.on_batch(ListingBatch::Dirs(vec![2, 3])).await.unwrap();
		sink.finish(Ok(())).await.ok().unwrap();

		let sink = fixture_sink(emptied, &writes);
		sink.reset();
		sink.on_batch(ListingBatch::Dirs(vec![4])).await.unwrap();
		sink.reset();
		let staged = sink.finish(Ok(())).await.ok().unwrap();
		assert!(!staged.listed_any);
	})
	.await;

	assert_eq!(
		staged_uuids(&state, retried),
		[Uuid::from_u128(2), Uuid::from_u128(3)]
	);
	assert_eq!(staged_uuids(&state, retried), staged_uuids(&state, clean));
	assert_eq!(staged_count(&state, emptied), 0);
}

/// A record that does not decode in the third batch is recorded with the listing, and the rest of
/// the listing is staged.
#[tokio::test]
async fn an_undecodable_item_in_the_third_batch_is_recorded() {
	let state = CacheState::new_in_memory();
	state.reset_resync_stage().unwrap();
	let (writes, mut requests) = tokio::sync::mpsc::channel(1);
	let root = Uuid::from_u128(0xA);
	let staged = serving_stage(&state, &mut requests, async {
		let sink = fixture_sink(root, &writes);
		sink.reset();
		sink.on_batch(ListingBatch::Dirs(vec![1])).await.unwrap();
		sink.on_batch(ListingBatch::Dirs(vec![2])).await.unwrap();
		sink.on_batch(ListingBatch::Dirs(vec![UNDECODABLE + 3]))
			.await
			.unwrap();
		sink.finish(Ok(())).await.ok().unwrap()
	})
	.await;

	assert!(staged.listed_any);
	assert!(
		matches!(&staged.errors[..], [CacheError::DirCacheableConversion(_)]),
		"{:?}",
		staged.errors
	);
	assert_eq!(
		staged.undecodable,
		[UndecodableItem {
			uuid: Uuid::from_u128(UNDECODABLE + 3),
			parent: root,
			stable_uuid: None,
		}]
	);
	assert_eq!(staged_count(&state, root), 2);
}

/// A root whose listing fails partway leaves no rows behind, and another root stages its own.
#[tokio::test]
async fn a_root_that_fails_mid_listing_leaves_no_rows_beside_one_that_lists() {
	let state = CacheState::new_in_memory();
	state.reset_resync_stage().unwrap();
	let (writes, mut requests) = tokio::sync::mpsc::channel(1);
	let failed = Uuid::from_u128(0xA);
	let listed = Uuid::from_u128(0xB);
	serving_stage(&state, &mut requests, async {
		let sink = fixture_sink(failed, &writes);
		sink.reset();
		sink.on_batch(ListingBatch::Dirs(vec![1, 2])).await.unwrap();
		let failure = sink
			.finish(Err(crate::Error::custom(ErrorKind::Response, "cut")))
			.await;
		assert!(
			matches!(failure, Err(ListingFailed::Request(e)) if e.kind() == ErrorKind::Response)
		);

		let sink = fixture_sink(listed, &writes);
		sink.reset();
		sink.on_batch(ListingBatch::Dirs(vec![3])).await.unwrap();
		sink.finish(Ok(())).await.ok().unwrap();
	})
	.await;

	assert_eq!(staged_count(&state, failed), 0);
	assert_eq!(staged_uuids(&state, listed), [Uuid::from_u128(3)]);
}

/// Between two batches the worker's connection holds no open transaction: a read task served there
/// sees what the cache held before the resync, and the first batch already committed.
#[tokio::test]
async fn a_read_between_batches_sees_the_cache_outside_any_transaction() {
	let state = CacheState::new_in_memory();
	state.reset_resync_stage().unwrap();
	let items_before = item_count(&state);
	let (writes, mut requests) = tokio::sync::mpsc::channel(1);
	let root = Uuid::from_u128(0xA);
	let sink = fixture_sink(root, &writes);
	sink.reset();
	serving_stage(&state, &mut requests, async {
		sink.on_batch(ListingBatch::Dirs(vec![1, 2])).await.unwrap();
	})
	.await;
	assert!(state.db.is_autocommit(), "no transaction is open");
	assert_eq!(item_count(&state), items_before);
	assert_eq!(staged_count(&state, root), 2);
	serving_stage(&state, &mut requests, async {
		sink.on_batch(ListingBatch::Dirs(vec![3])).await.unwrap();
		sink.finish(Ok(())).await.ok().unwrap();
	})
	.await;
	assert_eq!(staged_count(&state, root), 3);
}

/// A batch the worker fails to stage stops the listing (a request the sink stops is not retried),
/// and the listing fails with the stage's error, not the request's.
#[tokio::test]
async fn a_failed_stage_write_stops_the_listing_with_its_error() {
	let state = CacheState::new_in_memory();
	// No stage to write to.
	state.drop_resync_stage().unwrap();
	let (writes, mut requests) = tokio::sync::mpsc::channel(1);
	let root = Uuid::from_u128(0xA);
	let failure = serving_stage(&state, &mut requests, async {
		let sink = fixture_sink(root, &writes);
		sink.reset();
		assert!(sink.on_batch(ListingBatch::Dirs(vec![1])).await.is_err());
		sink.finish(Err(crate::Error::custom(
			ErrorKind::Internal,
			"the listing's sink stopped it",
		)))
		.await
	})
	.await;
	assert!(matches!(failure, Err(ListingFailed::Stage(e)) if matches!(*e, CacheError::DB(_))));
}

/// Cap `state`'s database at the pages it holds now, so that a write needing one more page fails
/// the way a full disk fails it: with `SQLITE_FULL`.
fn fill_storage(state: &CacheState) {
	state
		.db
		.execute_batch("PRAGMA max_page_count = 1;")
		.unwrap();
}

/// Stage a listing of `root` large enough to need new pages, and return how it failed.
async fn stage_a_listing_that_needs_room(state: &CacheState, root: Uuid) -> Box<CacheError> {
	let (writes, mut requests) = tokio::sync::mpsc::channel(1);
	let failure = serving_stage(state, &mut requests, async {
		let sink = fixture_sink(root, &writes);
		sink.reset();
		assert!(
			sink.on_batch(ListingBatch::Dirs((1..=200).collect()))
				.await
				.is_err()
		);
		sink.finish(Err(crate::Error::custom(
			ErrorKind::Internal,
			"the listing's sink stopped it",
		)))
		.await
	})
	.await;
	match failure {
		Err(ListingFailed::Stage(e)) => e,
		Err(ListingFailed::Request(e)) => panic!("expected a stage failure, got {e}"),
		Ok(_) => panic!("expected a stage failure, the listing was staged"),
	}
}

/// A batch the worker cannot stage because the database's storage is full fails the listing with
/// the storage-full error, and leaves none of its rows behind.
#[tokio::test]
async fn a_stage_write_into_full_storage_fails_with_the_storage_full_error() {
	let state = CacheState::new_in_memory();
	state.reset_resync_stage().unwrap();
	fill_storage(&state);
	let root = Uuid::from_u128(0xA);

	let failure = stage_a_listing_that_needs_room(&state, root).await;

	let CacheError::ResyncStorageFull(db) = *failure else {
		panic!("expected ResyncStorageFull, got {failure:?}");
	};
	assert_eq!(
		db.error.sqlite_error_code(),
		Some(rusqlite::ErrorCode::DiskFull)
	);
	assert_eq!(
		db.context,
		format!("staging the listing of sync root {root}")
	);
	assert_eq!(staged_count(&state, root), 0);
}

/// A resync whose stage write found the storage full reports the storage-full error, arms no retry
/// timer and drops one that was armed, and leaves `needs_resync` set, which the next resync
/// trigger (an event drain among them) acts on. Its stage is dropped, so the next attempt starts
/// from a clean one.
#[tokio::test]
async fn a_resync_that_finds_the_storage_full_arms_no_retry_and_waits_for_the_next_trigger() {
	let (mut state, a, _) = two_roots_one_listed();
	let (msg_tx, mut msg_rx) = tokio::sync::mpsc::channel(8);
	state.msg_sender = msg_tx;
	state.arm_resync_retry();
	state.reset_resync_stage().unwrap();
	fill_storage(&state);
	let failure = stage_a_listing_that_needs_room(&state, a).await;

	let reported = state.abort_resync_stage_failed(failure);

	let Err(reported) = reported else {
		panic!("expected the stage failure to be reported");
	};
	assert!(
		matches!(*reported, CacheError::ResyncStorageFull(_)),
		"{reported:?}"
	);
	assert_eq!(state.resync_retry, None, "no retry timer is armed");
	assert!(state.needs_resync().unwrap(), "needs_resync stays set");
	assert_eq!(
		finished_reports(&mut msg_rx),
		[false],
		"the resync reports itself unconverged"
	);
	let stage_exists: bool = state
		.db
		.query_row(
			"SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE name = 'resync_stage') AS item_exists",
			[],
			|row| row.get(ITEM_EXISTS),
		)
		.unwrap();
	assert!(!stage_exists, "the stage is dropped");
}

/// Keying a listing into full storage fails as a stage write does: with the storage-full error, so
/// the resync arms no retry timer and waits for the next trigger instead of listing again.
#[tokio::test]
async fn a_resync_that_finds_the_storage_full_while_keying_arms_no_retry() {
	let (mut state, a, _) = two_roots_one_listed();
	state.arm_resync_retry();
	state.reset_resync_stage().unwrap();
	let sync_roots: Vec<Uuid> = state.sync_roots.keys().copied().collect();
	let items: Vec<StagedItem> = (0x100..0x300)
		.map(|uuid| StagedItem::dir(&cache_dir(uuid, a)).unwrap())
		.collect();
	write_stage(&state.db, a, true, &items, &sync_roots).unwrap();
	fill_storage(&state);

	let failure = state.key_resync_listing().unwrap_err();

	let CacheError::ResyncStorageFull(db) = &*failure else {
		panic!("expected ResyncStorageFull, got {failure:?}");
	};
	assert_eq!(
		db.error.sqlite_error_code(),
		Some(rusqlite::ErrorCode::DiskFull)
	);
	assert_eq!(db.context, "keying the resync stage");
	assert!(state.abort_resync_stage_failed(failure).is_err());
	assert_eq!(state.resync_retry, None, "no retry timer is armed");
	assert!(state.needs_resync().unwrap(), "needs_resync stays set");
}

/// A stage write that fails any other way than for room keeps the retry timer.
#[tokio::test]
async fn a_resync_whose_stage_write_fails_otherwise_arms_the_retry_timer() {
	let (mut state, a, _) = two_roots_one_listed();
	// No stage to write to.
	state.drop_resync_stage().unwrap();
	let failure = stage_a_listing_that_needs_room(&state, a).await;
	assert!(matches!(*failure, CacheError::DB(_)), "{failure:?}");

	let reported = state.abort_resync_stage_failed(failure);

	assert!(
		matches!(reported, Err(e) if matches!(*e, CacheError::DB(_))),
		"the stage failure is reported"
	);
	assert!(state.resync_retry.is_some(), "the retry timer is armed");
	assert!(state.needs_resync().unwrap(), "needs_resync stays set");
}

/// A resync that finds the storage full while it stages, and that therefore could not flag
/// `needs_resync` either, keeps the retry timer: with the flag clear, as when the gap-check started
/// the resync, the next trigger would not run it again.
#[tokio::test]
async fn a_resync_that_finds_the_storage_full_and_cannot_flag_itself_arms_the_retry_timer() {
	let (mut state, a, _) = two_roots_one_listed();
	state.reset_resync_stage().unwrap();
	state
		.db
		.execute_batch(
			"CREATE TRIGGER no_meta_insert BEFORE INSERT ON cache_meta BEGIN SELECT RAISE(FAIL, 'full'); END;
			 CREATE TRIGGER no_meta_update BEFORE UPDATE ON cache_meta BEGIN SELECT RAISE(FAIL, 'full'); END;",
		)
		.unwrap();
	fill_storage(&state);
	let failure = stage_a_listing_that_needs_room(&state, a).await;
	assert!(
		matches!(*failure, CacheError::ResyncStorageFull(_)),
		"{failure:?}"
	);

	let reported = state.abort_resync_stage_failed(failure);

	assert!(
		matches!(reported, Err(e) if matches!(*e, CacheError::ResyncStorageFull(_))),
		"the stage failure is reported"
	);
	assert!(!state.needs_resync().unwrap(), "the flag could not be set");
	assert!(state.resync_retry.is_some(), "the retry timer is armed");
}

/// How many resync attempts started, by the `Started` reports sent so far.
fn started_reports(msg_rx: &mut tokio::sync::mpsc::Receiver<Vec<CacheMessage>>) -> usize {
	let mut started = 0;
	while let Ok(messages) = msg_rx.try_recv() {
		started += messages
			.iter()
			.filter(|message| {
				matches!(
					message,
					CacheMessage::ResyncProgress(ResyncProgress::Started { .. })
				)
			})
			.count();
	}
	started
}

/// A resync stopped by full storage is run again by the next trigger, and only then: the resync
/// arms no timer, and the next drain's check of `needs_resync` starts the next attempt, which,
/// once there is room, gets past the stage to the drive lock.
#[tokio::test(start_paused = true)]
async fn a_resync_stopped_by_full_storage_runs_again_at_the_next_trigger() {
	let (mut state, _producer) = CacheState::new_in_memory_with_producer();
	state.set_test_resync_client(Arc::new(offline_client()));
	let (msg_tx, mut msg_rx) = tokio::sync::mpsc::channel(8);
	state.msg_sender = msg_tx;
	assert!(
		!state.sync_roots.is_empty(),
		"a dir root stages its listing"
	);
	fill_storage(&state);

	let failure = state.run_resync().await;

	assert!(
		matches!(&failure, Err(e) if matches!(**e, CacheError::ResyncStorageFull(_))),
		"{failure:?}"
	);
	assert_eq!(state.resync_retry, None, "no retry timer is armed");
	assert!(state.needs_resync().unwrap(), "needs_resync is set");
	assert_eq!(started_reports(&mut msg_rx), 1);

	state.maybe_run_resync().await;

	assert_eq!(started_reports(&mut msg_rx), 1, "the next trigger retried");
	assert_eq!(state.resync_retry, None, "still full: no retry timer");

	state
		.db
		.execute_batch("PRAGMA max_page_count = 1073741823;")
		.unwrap();
	state.maybe_run_resync().await;

	assert_eq!(started_reports(&mut msg_rx), 1, "the next trigger retried");
	let failure = state
		.reach
		.unreachable()
		.expect("the attempt went on to the drive lock");
	assert!(
		crate::auth::unauth::test_support::is_lock_request_failure(&failure),
		"the lock's own failure: {failure}"
	);
	assert!(
		state.resync_retry.is_some(),
		"the lock failure arms the timer"
	);
}

/// A `Yield` ends the run loop like a shutdown, but hands every registration back with its
/// listener still live, so a search the worker served keeps its ping channel through the handover.
#[tokio::test]
async fn a_yield_hands_back_every_registration_with_its_listener_live() {
	let (mut state, producer) = CacheState::new_in_memory_with_producer();
	let account_root = state.root_uuid;
	let root = Uuid::from_u128(0x51);
	let (ping, mut pinged) = tokio::sync::mpsc::unbounded_channel();
	state
		.sync_roots
		.insert(root, vec![(7, RootListener::Ping(ping))]);
	let worker = tokio::spawn(state.run());
	producer.control.send(CacheControlMessage::Yield).unwrap();

	let RunExit::Yielded(yielded) = worker.await.unwrap() else {
		panic!("a yield ended the run as a shutdown");
	};
	let mut handed: Vec<(RootKey, u64)> = yielded
		.registrations
		.iter()
		.map(|reg| (reg.key, reg.registration_id))
		.collect();
	handed.sort();
	let mut expected = vec![(RootKey::Dir(account_root), 0), (RootKey::Dir(root), 7)];
	expected.sort();
	assert_eq!(handed, expected);
	let RootListener::Ping(ping) = yielded
		.registrations
		.into_iter()
		.find(|reg| reg.registration_id == 7)
		.unwrap()
		.listener
	else {
		panic!("the ping listener came back as another kind");
	};
	ping.send(()).unwrap();
	assert_eq!(pinged.try_recv(), Ok(()));
}

/// Apply a resync of two roots, one new file staged under each, with `beat`, and return the
/// progress it reported.
fn apply_two_roots_reporting(beat: &mut ApplyBeat) -> Vec<ResyncProgress> {
	let mut state = CacheState::new_in_memory();
	let (msg_tx, mut msg_rx) = tokio::sync::mpsc::channel(8);
	state.msg_sender = msg_tx;
	let account = state.root_uuid;
	let a = cache_dir(1, account);
	let b = cache_dir(2, account);
	state.upsert_dirs([&a, &b].into_iter()).unwrap();
	let mut registered: HashMap<Uuid, SyncRootCallback> = HashMap::new();
	registered.insert(a.uuid, Box::new(|_| {}));
	registered.insert(b.uuid, Box::new(|_| {}));
	state.set_test_sync_roots(registered);
	state.reset_resync_stage().unwrap();
	stage_cacheables(&state, a.uuid, &[], &[cache_file(3, a.uuid, 100)]);
	stage_cacheables(&state, b.uuid, &[], &[cache_file(4, b.uuid, 100)]);

	let applied = block_on(state.apply_resync(
		&[(a.uuid, true), (b.uuid, true)],
		&[],
		Vec::new(),
		100,
		false,
		beat,
	))
	.unwrap();

	assert_eq!(applied, ResyncApplied::Whole);
	let mut reports = Vec::new();
	while let Ok(messages) = msg_rx.try_recv() {
		reports.extend(messages.into_iter().filter_map(|message| match message {
			CacheMessage::ResyncProgress(progress) => Some(progress),
			_ => None,
		}));
	}
	reports
}

/// The apply reports that it applies after each root's diff and before it commits, however few
/// events it applies: each of those phases is as long as a chunk on a large drive, and on the web
/// the owner tab relays each report to the other tabs, as a sign that its worker still makes
/// progress.
#[test]
fn a_resync_s_apply_reports_it_applies_after_each_root_s_diff_and_before_its_commit() {
	assert_eq!(
		apply_two_roots_reporting(&mut ApplyBeat::new()),
		vec![ResyncProgress::Applying; 3],
		"two diffs and the commit; two events report nothing more"
	);
}

/// The apply also reports that it applies each time its beat has counted as many events, across
/// its roots.
#[test]
fn a_resync_s_apply_reports_it_applies_each_time_its_beat_has_counted_enough_events() {
	assert_eq!(
		apply_two_roots_reporting(&mut ApplyBeat::every(2)),
		vec![ResyncProgress::Applying; 4],
		"one event under each root, two in all: one report beside the phases' three"
	);
}

/// The free pages in `state`'s DB.
fn free_pages(state: &CacheState) -> i64 {
	state
		.db
		.query_row("PRAGMA freelist_count", [], |row| {
			row.get(PRAGMA_FREELIST_COUNT)
		})
		.unwrap()
}

/// Enough new files under `parent` for their stage to take a few dozen pages.
fn many_files(parent: Uuid) -> Vec<CacheableFile<'static>> {
	(0x1000..0x1400)
		.map(|uuid| cache_file(uuid, parent, 100))
		.collect()
}

/// Stage `files` as the account root's listing, plan it, and apply its creates, as a resync's apply
/// does before its commit.
fn apply_creates_uncommitted(state: &mut CacheState, files: &[CacheableFile<'static>]) {
	let account = state.root_uuid;
	state.reset_resync_stage().unwrap();
	stage_cacheables(state, account, &[], files);
	state.plan_resync(account).unwrap();
	block_on(state.apply_planned(
		account,
		PlanPass::CreatesAndMoves,
		true,
		&mut ApplyBeat::new(),
	))
	.unwrap();
}

/// On an incremental DB the apply leaves the staged rows it consumed in place: deleting them one
/// by one is what the vacuum after the resync replaces.
#[test]
fn an_apply_on_an_incremental_db_leaves_its_stage_whole() {
	let mut state = CacheState::new_in_memory();
	assert_eq!(state.stage_release, StageRelease::Vacuum);
	let files = many_files(state.root_uuid);

	apply_creates_uncommitted(&mut state, &files);

	assert!(files.iter().all(|file| item_exists(&state, file.uuid)));
	assert_eq!(staged_count(&state, state.root_uuid), 1024);
}

/// On a DB that is not incremental each chunk of the apply deletes the staged rows it consumed, so
/// the items it writes reuse their pages.
#[test]
fn an_apply_on_a_db_that_is_not_incremental_deletes_each_staged_row_it_applied() {
	let mut state = CacheState::new_in_memory();
	state
		.db
		.execute_batch("PRAGMA auto_vacuum = NONE; VACUUM;")
		.unwrap();
	state.init_db().unwrap();
	assert_eq!(state.stage_release, StageRelease::PerRow);
	let files = many_files(state.root_uuid);

	apply_creates_uncommitted(&mut state, &files);

	assert!(files.iter().all(|file| item_exists(&state, file.uuid)));
	assert_eq!(staged_count(&state, state.root_uuid), 0);
}

/// Once a resync on an incremental DB committed, its stage is gone and so are the free pages it
/// left: the file holds no page that is not in use.
#[test]
fn a_resync_on_an_incremental_db_ends_with_no_stage_and_no_free_page() {
	let mut state = CacheState::new_in_memory();
	let account = state.root_uuid;
	let files = many_files(account);

	let applied = state
		.apply_listed(
			vec![(account, Vec::new(), files.clone())],
			&[],
			Vec::new(),
			100,
			false,
		)
		.unwrap();

	assert_eq!(applied, ResyncApplied::Whole);
	assert!(files.iter().all(|file| item_exists(&state, file.uuid)));
	assert!(!state.needs_resync().unwrap());
	assert!(
		state.db.prepare("SELECT 1 FROM resync_stage").is_err(),
		"the stage is dropped once the resync committed"
	);
	assert_eq!(free_pages(&state), 0);
}

/// An apply interrupted before its commit (a crash, a stop) leaves its stage whole on an
/// incremental DB. The next open drops it, and the next resync starts from an empty stage,
/// converges, and returns every page the interrupted one left free.
#[test]
fn a_resync_after_an_interrupted_apply_starts_from_an_empty_stage() {
	let path = std::env::temp_dir().join(format!("filen-cache-incvac-{}.db", Uuid::new_v4()));
	let account = Uuid::from_u128(0xACC);
	let files = many_files(account);
	{
		let mut state = CacheState::new_on_path(&path, account);
		apply_creates_uncommitted(&mut state, &files);
		assert_eq!(staged_count(&state, account), 1024);
	}

	let mut state = CacheState::new_on_path(&path, account);
	assert!(
		state.db.prepare("SELECT 1 FROM resync_stage").is_err(),
		"the open dropped the interrupted resync's stage"
	);
	assert!(free_pages(&state) > 0, "its pages are free, not returned");
	let applied = state
		.apply_listed(
			vec![(account, Vec::new(), files.clone())],
			&[],
			Vec::new(),
			100,
			false,
		)
		.unwrap();

	assert_eq!(applied, ResyncApplied::Whole);
	assert!(files.iter().all(|file| item_exists(&state, file.uuid)));
	assert!(!state.needs_resync().unwrap());
	assert_eq!(free_pages(&state), 0);
	drop(state);
	let _ = std::fs::remove_file(&path);
	let _ = std::fs::remove_file(path.with_extension("db-wal"));
	let _ = std::fs::remove_file(path.with_extension("db-shm"));
}

/// Returning the free pages after a resync is best-effort: one that fails (here a DB that takes no
/// write, as a full disk takes none) keeps them free, leaves `needs_resync` clear and arms no retry.
#[test]
fn a_failed_return_of_the_free_pages_leaves_the_resync_settled() {
	let mut state = CacheState::new_in_memory();
	let account = state.root_uuid;
	let files = many_files(account);
	state
		.apply_listed(
			vec![(account, Vec::new(), files.clone())],
			&[],
			Vec::new(),
			100,
			false,
		)
		.unwrap();
	state
		.delete_items(files.iter().map(|file| file.uuid))
		.unwrap();
	let free = free_pages(&state);
	assert!(free > 0, "the deleted files left their pages free");
	state.db.execute_batch("PRAGMA query_only = 1;").unwrap();

	block_on(state.reclaim_free_pages());

	assert_eq!(free_pages(&state), free);
	assert!(!state.needs_resync().unwrap());
	assert!(state.resync_retry.is_none());
}

/// `PRAGMA temp_store`'s value for MEMORY.
const TEMP_STORE_MEMORY: i64 = 2;

/// How many of the secondary indexes of `items` and `files` the DB holds.
fn secondary_indexes(state: &CacheState) -> i64 {
	state
		.db
		.query_one(
			crate::cache::sql::statements::SECONDARY_INDEXES_COUNT,
			(),
			|row| row.get(COUNT),
		)
		.unwrap()
}

fn temp_store(state: &CacheState) -> i64 {
	state
		.db
		.query_one("PRAGMA temp_store", (), |row| row.get(PRAGMA_TEMP_STORE))
		.unwrap()
}

/// Record, as each row goes into `items`, how many secondary indexes the DB holds then.
fn watch_secondary_indexes(state: &CacheState) {
	state
		.db
		.execute_batch(
			"CREATE TABLE seen_indexes (present INTEGER NOT NULL); \
			 CREATE TRIGGER watch_secondary_indexes AFTER INSERT ON items BEGIN \
			 INSERT INTO seen_indexes SELECT count(*) FROM sqlite_schema WHERE type = 'index' \
			 AND name IN ('idx_items_parent', 'idx_files_stable_uuid'); END;",
		)
		.unwrap();
}

/// The fewest and the most secondary indexes a row going into `items` saw.
fn seen_secondary_indexes(state: &CacheState) -> (i64, i64) {
	state
		.db
		.query_one(
			"SELECT min(present), max(present) FROM seen_indexes",
			(),
			|row| Ok((row.get(0)?, row.get(1)?)),
		)
		.unwrap()
}

/// A dir and two files under it, under `parent`, numbered from `first`.
fn small_listing(
	first: u128,
	parent: Uuid,
) -> (Vec<CacheableDir<'static>>, Vec<CacheableFile<'static>>) {
	let dir = cache_dir(first, parent);
	let files = vec![
		cache_file(first + 1, dir.uuid, 100),
		cache_file(first + 2, dir.uuid, 100),
	];
	(vec![dir], files)
}

fn remove_db_files(path: &Path) {
	let _ = std::fs::remove_file(path);
	let _ = std::fs::remove_file(path.with_extension("db-wal"));
	let _ = std::fs::remove_file(path.with_extension("db-shm"));
}

/// The first resync of an empty cache writes its creates without the secondary indexes and builds
/// them before it is done, with TEMP set back to what it was.
#[test]
fn a_first_resync_of_an_empty_cache_builds_the_secondary_indexes_after_its_creates() {
	let mut state = CacheState::new_in_memory();
	let root = state.root_uuid;
	state
		.db
		.execute_batch("PRAGMA temp_store = MEMORY;")
		.unwrap();
	watch_secondary_indexes(&state);
	let (dirs, files) = small_listing(1, root);

	state
		.apply_listed(vec![(root, dirs, files)], &[], Vec::new(), 100, false)
		.unwrap();

	assert_eq!(seen_secondary_indexes(&state), (0, 0));
	assert_eq!(secondary_indexes(&state), 2);
	assert_eq!(temp_store(&state), TEMP_STORE_MEMORY);
	assert_eq!(item_count(&state), 4);
	assert_eq!(
		item_parent(&state, Uuid::from_u128(2)),
		Some(Uuid::from_u128(1))
	);
}

/// A resync of a cache that holds items keeps the secondary indexes for every row it writes.
#[test]
fn a_resync_of_a_cache_that_holds_items_keeps_the_secondary_indexes() {
	let mut state = CacheState::new_in_memory();
	let root = state.root_uuid;
	let (cached_dirs, cached_files) = small_listing(1, root);
	state.upsert_dirs(cached_dirs.iter()).unwrap();
	state.upsert_files(cached_files.iter()).unwrap();
	watch_secondary_indexes(&state);
	let (dirs, files) = small_listing(10, root);

	state
		.apply_listed(
			vec![(
				root,
				[cached_dirs, dirs].concat(),
				[cached_files, files].concat(),
			)],
			&[],
			Vec::new(),
			100,
			false,
		)
		.unwrap();

	assert_eq!(seen_secondary_indexes(&state), (2, 2));
	assert_eq!(secondary_indexes(&state), 2);
	assert_eq!(item_count(&state), 7);
}

/// A first resync whose apply fails partway still builds the secondary indexes it dropped, and a
/// reopened DB has them.
#[test]
fn a_first_resync_that_fails_mid_apply_leaves_the_secondary_indexes_in_place() {
	let path = std::env::temp_dir().join(format!("filen-cache-deferidx-{}.db", Uuid::new_v4()));
	let root = Uuid::new_v4();
	{
		let mut state = CacheState::new_on_path(&path, root);
		// The second file of the listing fails to insert, after the dir and the first file.
		state
			.db
			.execute_batch(&format!(
				"CREATE TRIGGER fail_one BEFORE INSERT ON items WHEN new.uuid = X'{}' BEGIN \
				 SELECT RAISE(ABORT, 'refused'); END;",
				Uuid::from_u128(3).simple()
			))
			.unwrap();
		let (dirs, files) = small_listing(1, root);

		assert!(
			state
				.apply_listed(vec![(root, dirs, files)], &[], Vec::new(), 100, false)
				.is_err()
		);
		assert_eq!(secondary_indexes(&state), 2);
		assert!(state.needs_resync().unwrap());
	}
	let state = CacheState::new_on_path(&path, root);
	assert_eq!(secondary_indexes(&state), 2);
	drop(state);
	remove_db_files(&path);
}

/// A first resync that stopped between dropping the secondary indexes and building them (a crash,
/// a closed tab) leaves them missing, and the next open builds them.
#[test]
fn opening_the_cache_builds_secondary_indexes_a_first_resync_left_dropped() {
	let path = std::env::temp_dir().join(format!("filen-cache-deferidx-{}.db", Uuid::new_v4()));
	let root = Uuid::new_v4();
	{
		let mut state = CacheState::new_on_path(&path, root);
		let (dirs, files) = small_listing(1, root);
		state.upsert_dirs(dirs.iter()).unwrap();
		state.upsert_files(files.iter()).unwrap();
		state.drop_secondary_indexes().unwrap();
		assert_eq!(secondary_indexes(&state), 0);
	}
	let state = CacheState::new_on_path(&path, root);
	assert_eq!(secondary_indexes(&state), 2);
	assert_eq!(
		temp_store(&state),
		1,
		"TEMP back in a file, as `bound_memory` sets it"
	);
	drop(state);
	remove_db_files(&path);
}

#[test]
fn ensuring_the_secondary_indexes_builds_them_with_temp_in_a_file_and_sets_temp_back() {
	let state = CacheState::new_in_memory();
	state
		.db
		.execute_batch("PRAGMA temp_store = MEMORY;")
		.unwrap();
	state.drop_secondary_indexes().unwrap();

	state.ensure_secondary_indexes().unwrap();

	assert_eq!(secondary_indexes(&state), 2);
	assert_eq!(temp_store(&state), TEMP_STORE_MEMORY);
}
