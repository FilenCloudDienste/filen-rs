//! The tab cores over the in-memory bus and locks, with a fake cache state behind the owner.

use std::{cell::Cell, cell::RefCell, collections::HashMap, rc::Rc, sync::Arc, time::Duration};

use tokio::{
	sync::{
		mpsc::{self, UnboundedReceiver, UnboundedSender, unbounded_channel},
		oneshot, watch,
	},
	task::{JoinHandle, LocalSet, spawn_local},
};
use uuid::Uuid;

use super::{
	PeerId, REMOTE_REGISTRATION_BASE, Scope, StatusWire, WorkerNotice,
	bus::{Bus, Port, fake::FakeBus},
	follower::{Carry, FollowerExit, FollowerIo, run_follower},
	lifecycle::PageState,
	lock::{
		Locks,
		fake::{FakeGuard, FakeLocks},
	},
	owner::{OwnerExit, OwnerIo, OwnerSplice, opening_lock, run_owner},
	wire::{
		AddErrorWire, DecodeError, ErrorWire, Frame, KindWire, Msg, ProgressWire, Sender, decode,
		encode, post,
	},
};
use crate::{
	Error, ErrorKind,
	cache::{
		CacheControlMessage, CacheError, CacheState, ResyncProgress, RootKey,
		handle::CacheMessage,
		search::{
			CompiledFilter, ReadReply, ReadRequest, ReadTask, Scope as SearchScope, SearchConfig,
		},
		state::{
			RootListener, RunExit, WorkerChannels, WorkerSenders, Yielded, YieldedChannels,
			YieldedRegistration,
		},
	},
};

const ACCOUNT: Uuid = Uuid::from_u128(1);
const ROOT: Uuid = Uuid::from_u128(2);
/// A root the fake state refuses, as gone from the drive.
const MISSING: Uuid = Uuid::from_u128(3);
/// A root the fake state acknowledges and drops at once, as deleted server-side right after.
const ENDED: Uuid = Uuid::from_u128(4);
/// A root the fake state registers and never acknowledges, as one waiting out a long resync.
const SLOW: Uuid = Uuid::from_u128(5);
const USER_VERSION: i64 = 7;

/// The registrations the fake cache state holds: id to key and ping sender.
type Registered = Rc<RefCell<HashMap<u64, (RootKey, UnboundedSender<()>)>>>;

/// A cache state that registers every ping listener but [`MISSING`]'s and [`ENDED`]'s, reporting a
/// resync that converged for each, and answers every read with a count of 42, until it is shut down or its control channel closes, or it yields, handing back
/// what it registered.
async fn fake_state(mut channels: WorkerChannels, registered: Registered) -> RunExit {
	// The acknowledgements of [`SLOW`]'s registrations, held unanswered.
	let mut held = Vec::new();
	loop {
		tokio::select! {
			message = channels.control.recv() => match message {
				Some(CacheControlMessage::AddSyncRoot { key, registration_id, listener, ack }) => {
					if key == RootKey::Dir(MISSING) {
						let _ = ack.send(Err(Box::new(CacheError::InvalidSyncRoot {
							uuid: MISSING,
							message: "gone".to_owned(),
						})));
					} else if key == RootKey::Dir(ENDED) {
						let _ = ack.send(Ok(()));
					} else if key == RootKey::Dir(SLOW) {
						if let RootListener::Ping(ping) = listener {
							registered.borrow_mut().insert(registration_id, (key, ping));
						}
						held.push(ack);
					} else if let RootListener::Ping(ping) = listener {
						registered.borrow_mut().insert(registration_id, (key, ping));
						let _ = channels.status.try_send(vec![finished()]);
						let _ = ack.send(Ok(()));
					}
				}
				Some(CacheControlMessage::RemoveRegistration { registration_id, ack, .. }) => {
					let had = registered.borrow_mut().remove(&registration_id).is_some();
					if let Some(ack) = ack {
						let _ = ack.send(Ok(had));
					}
				}
				Some(CacheControlMessage::Shutdown) => return RunExit::Done,
				Some(CacheControlMessage::Purge { .. }) => panic!("the owner answers a purge"),
				// The real state applies what it buffered first.
				None => {
					tokio::time::sleep(Duration::from_millis(5)).await;
					return RunExit::Done;
				}
				Some(CacheControlMessage::Yield) => {
					let registrations = registered
						.borrow_mut()
						.drain()
						.map(|(registration_id, (key, ping))| YieldedRegistration {
							key,
							registration_id,
							listener: RootListener::Ping(ping),
						})
						.collect();
					return RunExit::Yielded(Yielded {
						channels: channels.into_yielded(),
						registrations,
					});
				}
			},
			Some(task) = channels.read_tasks.recv() => {
				let (_, reply) = task.into_parts();
				let _ = reply.send(Ok(ReadReply::Count(42)));
			},
		}
	}
}

fn progress() -> CacheMessage {
	CacheMessage::ResyncProgress(ResyncProgress::Listing {
		root: ROOT,
		root_index: 1,
		root_count: 1,
		bytes_downloaded: 0,
		total_bytes: None,
	})
}

fn finished() -> CacheMessage {
	CacheMessage::ResyncProgress(ResyncProgress::Finished { converged: true })
}

/// One tab: its handle side's senders and its worker's channels.
struct Tab {
	channels: WorkerChannels,
	senders: WorkerSenders,
	status: mpsc::Receiver<Vec<CacheMessage>>,
	_stop: watch::Sender<bool>,
}

fn tab() -> Tab {
	let (status, status_receiver) = mpsc::channel(100);
	let (stop, stop_receiver) = watch::channel(false);
	let (channels, senders) = WorkerChannels::new(
		status,
		stop_receiver,
		watch::channel(false).0,
		Arc::default(),
	);
	Tab {
		channels,
		senders,
		status: status_receiver,
		_stop: stop,
	}
}

#[derive(Clone, Default)]
struct Net {
	bus: FakeBus,
	locks: FakeLocks,
}

fn scope() -> Scope {
	Scope::new(ACCOUNT)
}

struct OwnerRun {
	registered: Registered,
	local_done: Rc<Cell<bool>>,
	/// How many times the owner deleted the cache, and whether that fails.
	purged: Rc<Cell<u32>>,
	fail_purge: Rc<Cell<bool>>,
	/// The fake state's status channel, to report a resync's progress on.
	status: mpsc::Sender<Vec<CacheMessage>>,
	task: JoinHandle<OwnerExit>,
}

/// A page that stays visible.
fn visible() -> watch::Receiver<PageState> {
	watch::channel(PageState::Visible).1
}

fn start_owner(net: &Net, channels: WorkerChannels, epoch: u64, carry: Option<Carry>) -> OwnerRun {
	start_owner_on(net, channels, epoch, carry, visible())
}

fn start_owner_on(
	net: &Net,
	channels: WorkerChannels,
	epoch: u64,
	carry: Option<Carry>,
	page: watch::Receiver<PageState>,
) -> OwnerRun {
	start_owner_opened(net, channels, epoch, carry, page, None)
}

/// Start an owner that held `opening` while it opened the cache.
fn start_owner_opened(
	net: &Net,
	mut channels: WorkerChannels,
	epoch: u64,
	carry: Option<Carry>,
	page: watch::Receiver<PageState>,
	opening: Option<FakeGuard>,
) -> OwnerRun {
	let splice = OwnerSplice::splice(&mut channels);
	if let Some(carry) = carry {
		splice.carry_in(carry);
	}
	let registered = Registered::default();
	let status = channels.status.clone();
	let cache_run = fake_state(channels, Rc::clone(&registered));
	let local_done = Rc::new(Cell::new(false));
	let done = Rc::clone(&local_done);
	let purged = Rc::new(Cell::new(0));
	let fail_purge = Rc::new(Cell::new(false));
	let (purges, fails) = (Rc::clone(&purged), Rc::clone(&fail_purge));
	let purge = move || {
		purges.set(purges.get() + 1);
		if fails.get() {
			Err(Error::custom(ErrorKind::InvalidState, "the pool is held"))
		} else {
			Ok(())
		}
	};
	let Net { bus, locks } = net.clone();
	let task = spawn_local(async move {
		let scope = scope();
		let io = OwnerIo {
			hello: bus.open(&scope.hello_channel(), true).unwrap(),
			inbox: bus.open(&scope.owner_inbox(epoch), true).unwrap(),
			scope: &scope,
			peer: PeerId(1000 + epoch),
			epoch,
			user_version: USER_VERSION,
			bus: &bus,
			locks: &locks,
			page,
			opening,
		};
		run_owner(io, splice, cache_run, move || done.set(true), purge).await
	});
	OwnerRun {
		registered,
		local_done,
		purged,
		fail_purge,
		status,
		task,
	}
}

type FollowerRun = JoinHandle<(FollowerExit<FakeGuard>, WorkerChannels)>;

fn start_follower(
	net: &Net,
	channels: WorkerChannels,
	peer: u64,
	user_version: i64,
) -> (FollowerRun, UnboundedReceiver<WorkerNotice>) {
	start_follower_with(net, channels, peer, user_version, Joining::default())
}

/// How a follower starts: on what page, carrying what, after owning under which epoch, and whether
/// its worker was spawned to purge.
struct Joining {
	page: watch::Receiver<PageState>,
	carry: Carry,
	left_epoch: Option<u64>,
	spawned_to_purge: bool,
}

impl Default for Joining {
	fn default() -> Self {
		Self {
			page: visible(),
			carry: Carry::default(),
			left_epoch: None,
			spawned_to_purge: false,
		}
	}
}

fn start_follower_with(
	net: &Net,
	mut channels: WorkerChannels,
	peer: u64,
	user_version: i64,
	joining: Joining,
) -> (FollowerRun, UnboundedReceiver<WorkerNotice>) {
	let Joining {
		page,
		carry,
		left_epoch,
		spawned_to_purge,
	} = joining;
	let (notices, notice_receiver) = unbounded_channel();
	let Net { bus, locks } = net.clone();
	let task = spawn_local(async move {
		let scope = scope();
		let peer = PeerId(peer);
		let _peer_lock = locks.try_acquire(&scope.peer_lock(peer)).await.unwrap();
		let io = FollowerIo {
			hello: bus.open(&scope.hello_channel(), true).unwrap(),
			inbox: bus.open(&scope.peer_inbox(peer), true).unwrap(),
			scope: &scope,
			peer,
			user_version,
			bus: &bus,
			locks: &locks,
			notices: &notices,
			page,
			left_epoch,
			spawned_to_purge,
		};
		let exit = run_follower(io, &mut channels, carry).await;
		(exit, channels)
	});
	(task, notice_receiver)
}

/// Register a search on `uuid` under `id` through `senders`.
async fn add(
	senders: &WorkerSenders,
	id: u64,
	uuid: Uuid,
) -> (Result<(), Box<CacheError>>, UnboundedReceiver<()>) {
	let (ping, pinged) = unbounded_channel();
	let (ack, answer) = oneshot::channel();
	senders
		.control
		.send(CacheControlMessage::AddSyncRoot {
			key: RootKey::Dir(uuid),
			registration_id: id,
			listener: RootListener::Ping(ping),
			ack,
		})
		.unwrap();
	(answer.await.unwrap(), pinged)
}

fn remove(senders: &WorkerSenders, id: u64) {
	senders
		.control
		.send(CacheControlMessage::RemoveRegistration {
			key: RootKey::Dir(ROOT),
			registration_id: id,
			evict: false,
			ack: None,
		})
		.unwrap();
}

/// Evict the registration `id` on [`ROOT`] through `senders`, answered on the receiver.
fn evict(senders: &WorkerSenders, id: u64) -> oneshot::Receiver<Result<bool, Box<CacheError>>> {
	let (ack, answer) = oneshot::channel();
	senders
		.control
		.send(CacheControlMessage::RemoveRegistration {
			key: RootKey::Dir(ROOT),
			registration_id: id,
			evict: true,
			ack: Some(ack),
		})
		.unwrap();
	answer
}

/// Ask for a purge through `senders`, answered on the receiver.
fn purge(senders: &WorkerSenders) -> oneshot::Receiver<Result<(), Error>> {
	let (ack, answer) = oneshot::channel();
	senders
		.control
		.send(CacheControlMessage::Purge { ack })
		.unwrap();
	answer
}

async fn count(senders: &WorkerSenders) -> Result<ReadReply, String> {
	count_later(senders).await.unwrap()
}

/// Send a count read through `senders`, answered on the receiver.
fn count_later(senders: &WorkerSenders) -> oneshot::Receiver<Result<ReadReply, String>> {
	let (reply, answer) = oneshot::channel();
	let request = ReadRequest::Count {
		scope: SearchScope::Account(ACCOUNT),
		filter: CompiledFilter::compile(&SearchConfig::new()),
	};
	senders
		.read_tasks
		.send(ReadTask::new(request, reply))
		.unwrap();
	answer
}

/// Let every task run what it can, a millisecond of the paused clock at a time.
async fn settle() {
	for _ in 0..20 {
		tokio::time::sleep(Duration::from_millis(1)).await;
	}
}

fn pings(pinged: &mut UnboundedReceiver<()>) -> usize {
	std::iter::from_fn(|| pinged.try_recv().ok()).count()
}

fn message(error: Box<CacheError>) -> String {
	let error = Error::custom_with_source(error.registration_kind(), *error, None::<&str>);
	format!("{:?} {error}", error.kind())
}

async fn in_local(test: impl Future<Output = ()>) {
	LocalSet::new().run_until(test).await;
}

#[test]
fn every_message_survives_the_wire_and_others_are_told_apart() {
	let request = ReadRequest::Count {
		scope: SearchScope::Subtree(ROOT),
		filter: CompiledFilter::compile(&SearchConfig::new().with_name("a")),
	};
	let bodies = vec![
		Msg::Add {
			reg: 1,
			key: RootKey::Dir(ROOT).into(),
		},
		Msg::Remove { reg: 2 },
		Msg::Evict {
			reg: 3,
			key: RootKey::Dir(ROOT).into(),
		},
		Msg::Read { req: 4, request },
		Msg::Purge { req: 10 },
		Msg::Bye,
		Msg::WhoOwns,
		Msg::AddAck {
			reg: 5,
			result: Err(AddErrorWire::Unavailable {
				uuid: ROOT,
				kind: KindWire::Reqwest,
				message: "offline".to_owned(),
			}),
		},
		Msg::EvictAck {
			reg: 6,
			result: Ok(true),
		},
		Msg::ReadReply {
			req: 7,
			result: Ok(ReadReply::Count(u64::MAX)),
		},
		Msg::PurgeAck {
			peer: 12,
			req: 11,
			result: Err(ErrorWire::from(&Error::custom(
				ErrorKind::InvalidState,
				"held",
			))),
		},
		Msg::Ping { reg: 8 },
		Msg::RegistrationEnded { reg: 9 },
		Msg::OwnerReady {
			user_version: USER_VERSION,
		},
		Msg::OwnerLeaving,
		Msg::Status {
			messages: vec![StatusWire::Errors(vec!["e".to_owned()])],
		},
	];
	for (seq, body) in (0..).zip(bodies) {
		let frame = Frame {
			from: 1,
			epoch: 2,
			seq,
			body,
		};
		let bytes = encode(&frame).unwrap();
		// From an odd offset, as a copy out of a message would be aligned at random.
		let mut unaligned = vec![0u8];
		unaligned.extend_from_slice(&bytes);
		assert_eq!(decode(&unaligned[1..]).unwrap(), frame);
	}

	let mut bytes = encode(&Frame {
		from: 1,
		epoch: 2,
		seq: 0,
		body: Msg::Bye,
	})
	.unwrap();
	let mut foreign = bytes.clone();
	foreign[0] = b'X';
	assert!(matches!(decode(&foreign), Err(DecodeError::Foreign)));
	let mut other_version = bytes.clone();
	other_version[4] = 99;
	assert!(matches!(
		decode(&other_version),
		Err(DecodeError::Skew {
			from: Sender::Follower
		})
	));
	let owners = skewed(&owner_ready(1));
	assert!(matches!(
		decode(&owners),
		Err(DecodeError::Skew {
			from: Sender::Owner
		})
	));
	let last = bytes.len() - 1;
	bytes.truncate(last);
	assert!(matches!(
		decode(&bytes),
		Err(DecodeError::Skew {
			from: Sender::Follower
		})
	));
	assert!(matches!(
		decode(&bytes[..7]),
		Err(DecodeError::Skew {
			from: Sender::Follower
		})
	));
}

/// `frame` as a tab of another protocol version would send it.
fn skewed(frame: &Frame) -> Vec<u8> {
	let mut bytes = encode(frame).unwrap();
	bytes[4] = 99;
	bytes
}

#[test]
fn a_refused_registration_keeps_its_variant_and_kind_across_tabs() {
	let unavailable = CacheError::SyncRootUnavailable {
		uuid: ROOT,
		error: Error::custom(ErrorKind::Reqwest, "offline"),
	};
	let crossed = AddErrorWire::from_cache_error(&unavailable).into_cache_error(RootKey::Dir(ROOT));
	assert!(matches!(
		crossed,
		CacheError::SyncRootUnavailable { uuid: ROOT, .. }
	));
	assert_eq!(crossed.registration_kind(), ErrorKind::Reqwest);

	let invalid = CacheError::InvalidSyncRoot {
		uuid: ROOT,
		message: "trashed".to_owned(),
	};
	let crossed = AddErrorWire::from_cache_error(&invalid).into_cache_error(RootKey::Dir(ROOT));
	assert!(
		matches!(&crossed, CacheError::InvalidSyncRoot { message, .. } if message == "trashed")
	);
}

#[test]
fn a_mirrored_status_reaches_a_rust_callback_as_far_as_it_can() {
	let progress = CacheMessage::ResyncProgress(ResyncProgress::Listing {
		root: ROOT,
		root_index: 1,
		root_count: 2,
		bytes_downloaded: 3,
		total_bytes: None,
	});
	let mirrored = StatusWire::from(&progress).into_core().unwrap();
	assert_eq!(format!("{mirrored:?}"), format!("{progress:?}"));
	let errors = CacheMessage::Error(vec![CacheError::Serialization("bad".to_owned())]);
	assert_eq!(StatusWire::from(&errors).into_core().unwrap_err().len(), 1);
}

#[test]
fn an_owner_claims_an_epoch_above_the_last_and_not_below_the_clock() {
	let state = CacheState::new_in_memory();
	assert_eq!(state.claim_owner_epoch(1000).unwrap(), 1000);
	assert_eq!(state.claim_owner_epoch(5).unwrap(), 1001);
	assert_eq!(state.claim_owner_epoch(5000).unwrap(), 5000);
}

#[test]
fn every_name_derives_from_the_account_alone() {
	let scope = scope();
	let prefix = format!("filen-sdk-cache:{ACCOUNT}");
	assert_eq!(scope.lock_name(), prefix);
	assert_eq!(scope.hello_channel(), format!("{prefix}:hello"));
	assert_eq!(scope.owner_inbox(3), format!("{prefix}:o:3"));
	assert_eq!(scope.peer_inbox(PeerId(4)), format!("{prefix}:p:4"));
	assert_eq!(scope.peer_lock(PeerId(4)), format!("{prefix}:peer:4"));
	assert_ne!(Scope::new(Uuid::from_u128(9)), scope);
}

#[tokio::test(start_paused = true)]
async fn a_follower_registers_reads_and_is_pinged_through_the_owner() {
	in_local(async {
		let net = Net::default();
		let _lock = net.locks.try_acquire(scope().lock_name()).await.unwrap();
		// Its own tab keeps it running.
		let owner_tab = tab();
		let owner = start_owner(&net, owner_tab.channels, 1, None);
		let follower = tab();
		let (_run, _notices) = start_follower(&net, follower.channels, 1, USER_VERSION);

		let (added, mut pinged) = add(&follower.senders, 0, ROOT).await;
		added.unwrap();
		assert_eq!(count(&follower.senders).await, Ok(ReadReply::Count(42)));
		let (refused, _) = add(&follower.senders, 1, MISSING).await;
		assert!(matches!(
			*refused.unwrap_err(),
			CacheError::InvalidSyncRoot { uuid: MISSING, .. }
		));

		settle().await;
		pings(&mut pinged);
		let (_, ping) = owner.registered.borrow().values().next().cloned().unwrap();
		ping.send(()).unwrap();
		ping.send(()).unwrap();
		settle().await;
		assert_eq!(
			pings(&mut pinged),
			1,
			"two pings within 100 ms reach the follower as one, then"
		);
		tokio::time::sleep(Duration::from_millis(200)).await;
		assert_eq!(pings(&mut pinged), 1, "the held-back one");
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn a_new_owner_gets_every_registration_but_the_removed_ones_and_each_re_reads() {
	in_local(async {
		let net = Net::default();
		let lock = net.locks.try_acquire(scope().lock_name()).await.unwrap();
		// Its own tab keeps it running.
		let first_tab = tab();
		let first = start_owner(&net, first_tab.channels, 1, None);
		let follower = tab();
		let (_run, _notices) = start_follower(&net, follower.channels, 1, USER_VERSION);
		let (kept, mut kept_pings) = add(&follower.senders, 0, ROOT).await;
		kept.unwrap();
		let (removed, _) = add(&follower.senders, 1, ROOT).await;
		removed.unwrap();
		remove(&follower.senders, 1);
		settle().await;
		assert_eq!(first.registered.borrow().len(), 1);
		pings(&mut kept_pings);

		// The first owner dies without a word.
		first.task.abort();
		drop(lock);
		let _lock = net.locks.try_acquire(scope().lock_name()).await.unwrap();
		// Its own tab keeps it running.
		let second_tab = tab();
		let second = start_owner(&net, second_tab.channels, 2, None);
		settle().await;
		let keys: Vec<RootKey> = second
			.registered
			.borrow()
			.values()
			.map(|(key, _)| *key)
			.collect();
		assert_eq!(keys, vec![RootKey::Dir(ROOT)]);
		assert_eq!(
			pings(&mut kept_pings),
			1,
			"one synthetic ping on the owner change"
		);
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn an_owner_ignores_an_add_after_its_remove_and_frames_of_another_epoch() {
	in_local(async {
		let net = Net::default();
		// Its own tab keeps it running.
		let owner_tab = tab();
		let owner = start_owner(&net, owner_tab.channels, 1, None);
		let scope = scope();
		let _peer = net
			.locks
			.try_acquire(&scope.peer_lock(PeerId(5)))
			.await
			.unwrap();
		let port = net.bus.open(&scope.owner_inbox(1), false).unwrap();
		let frame = |epoch, seq, body| Frame {
			from: 5,
			epoch,
			seq,
			body,
		};
		post(&port, &frame(1, 0, Msg::Remove { reg: 3 }));
		post(
			&port,
			&frame(
				1,
				1,
				Msg::Add {
					reg: 3,
					key: RootKey::Dir(ROOT).into(),
				},
			),
		);
		post(
			&port,
			&frame(
				0,
				2,
				Msg::Add {
					reg: 4,
					key: RootKey::Dir(ROOT).into(),
				},
			),
		);
		settle().await;
		assert!(owner.registered.borrow().is_empty());
		post(
			&port,
			&frame(
				1,
				3,
				Msg::Add {
					reg: 4,
					key: RootKey::Dir(ROOT).into(),
				},
			),
		);
		settle().await;
		assert_eq!(owner.registered.borrow().len(), 1);
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn a_lost_frame_from_the_owner_makes_every_search_re_read() {
	in_local(async {
		let net = Net::default();
		let _lock = net.locks.try_acquire(scope().lock_name()).await.unwrap();
		// Its own tab keeps it running.
		let owner_tab = tab();
		let owner = start_owner(&net, owner_tab.channels, 1, None);
		let follower = tab();
		let (_run, _notices) = start_follower(&net, follower.channels, 1, USER_VERSION);
		let (added, mut pinged) = add(&follower.senders, 0, ROOT).await;
		added.unwrap();
		settle().await;
		pings(&mut pinged);
		let (_, ping) = owner.registered.borrow().values().next().cloned().unwrap();

		net.bus.lose_on(&scope().peer_inbox(PeerId(1)));
		ping.send(()).unwrap();
		settle().await;
		net.bus.deliver_all();
		tokio::time::sleep(Duration::from_millis(200)).await;
		assert_eq!(pings(&mut pinged), 0, "the lost ping");
		assert_eq!(count(&follower.senders).await, Ok(ReadReply::Count(42)));
		assert_eq!(pings(&mut pinged), 1, "the gap before the read's reply");
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn a_registration_the_owner_ends_ends_the_search_but_an_owner_death_does_not() {
	in_local(async {
		let net = Net::default();
		let lock = net.locks.try_acquire(scope().lock_name()).await.unwrap();
		// Its own tab keeps it running.
		let owner_tab = tab();
		let owner = start_owner(&net, owner_tab.channels, 1, None);
		let follower = tab();
		let (_run, _notices) = start_follower(&net, follower.channels, 1, USER_VERSION);
		let (ended, mut ended_pings) = add(&follower.senders, 0, ROOT).await;
		ended.unwrap();
		let (kept, mut kept_pings) = add(&follower.senders, 1, ROOT).await;
		kept.unwrap();
		settle().await;

		// The root is deleted server-side: the state drops the first registration's listener.
		let first = *owner.registered.borrow().keys().min().unwrap();
		owner.registered.borrow_mut().remove(&first);
		settle().await;
		while ended_pings.try_recv().is_ok() {}
		assert!(ended_pings.recv().await.is_none(), "terminal");

		owner.task.abort();
		drop(lock);
		settle().await;
		while kept_pings.try_recv().is_ok() {}
		assert!(
			kept_pings
				.try_recv()
				.is_err_and(|e| e == mpsc::error::TryRecvError::Empty)
		);
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn an_owner_outlives_its_tab_for_its_followers_but_not_a_flush() {
	in_local(async {
		let net = Net::default();
		let _lock = net.locks.try_acquire(scope().lock_name()).await.unwrap();
		let local = tab();
		let owner = start_owner(&net, local.channels, 1, None);
		let follower = tab();
		let (_run, _notices) = start_follower(&net, follower.channels, 1, USER_VERSION);
		let (added, _pinged) = add(&follower.senders, 0, ROOT).await;
		added.unwrap();

		drop(local.senders);
		settle().await;
		assert!(owner.local_done.get(), "the tab's slot is told at once");
		assert!(
			!owner.task.is_finished(),
			"while the follower holds a registration"
		);
		remove(&follower.senders, 0);
		settle().await;
		assert!(owner.task.is_finished(), "and no longer");

		let local = tab();
		let owner = start_owner(&net, local.channels, 2, None);
		let follower = tab();
		let (_run, _notices) = start_follower(&net, follower.channels, 2, USER_VERSION);
		let (added, _pinged) = add(&follower.senders, 0, ROOT).await;
		added.unwrap();
		local
			.senders
			.control
			.send(CacheControlMessage::Shutdown)
			.unwrap();
		settle().await;
		assert!(
			owner.task.is_finished(),
			"a flush ends it with a follower registered"
		);
		assert!(!owner.local_done.get());
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn a_follower_gone_without_a_word_loses_its_registrations() {
	in_local(async {
		let net = Net::default();
		let _lock = net.locks.try_acquire(scope().lock_name()).await.unwrap();
		// Its own tab keeps it running.
		let owner_tab = tab();
		let owner = start_owner(&net, owner_tab.channels, 1, None);
		let follower = tab();
		let (run, _notices) = start_follower(&net, follower.channels, 1, USER_VERSION);
		let (added, _pinged) = add(&follower.senders, 0, ROOT).await;
		added.unwrap();
		settle().await;
		assert_eq!(owner.registered.borrow().len(), 1);
		// The task's peer lock drops with it, as the browser releases a dead tab's.
		run.abort();
		settle().await;
		assert!(!net.locks.is_held(&scope().peer_lock(PeerId(1))));
		assert!(owner.registered.borrow().is_empty());
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn an_owner_mirrors_its_status_to_its_tab_and_followers_and_replays_the_last_progress() {
	in_local(async {
		let net = Net::default();
		let _lock = net.locks.try_acquire(scope().lock_name()).await.unwrap();
		let mut owner_tab = tab();
		let _owner = start_owner(&net, owner_tab.channels, 1, None);
		let first = tab();
		let (_first_run, mut first_notices) = start_follower(&net, first.channels, 1, USER_VERSION);
		let (added, _pinged) = add(&first.senders, 0, ROOT).await;
		added.unwrap();
		settle().await;
		let mirrored = |notice| {
			matches!(
				notice,
				Ok(WorkerNotice::Mirror(messages))
					if matches!(&messages[..], [StatusWire::Progress(_)])
			)
		};
		assert!(
			matches!(owner_tab.status.try_recv(), Ok(batch) if matches!(&batch[..], [CacheMessage::ResyncProgress(_)])),
			"the owner's own tab gets the batch"
		);
		assert!(mirrored(first_notices.try_recv()), "a follower gets its mirror");

		let second = tab();
		let (_second_run, mut second_notices) =
			start_follower(&net, second.channels, 2, USER_VERSION);
		settle().await;
		assert!(
			mirrored(second_notices.try_recv()),
			"a follower that asks who owns gets the last progress"
		);
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn a_follower_evicts_through_the_owner() {
	in_local(async {
		let net = Net::default();
		let _lock = net.locks.try_acquire(scope().lock_name()).await.unwrap();
		// Its own tab keeps it running.
		let owner_tab = tab();
		let owner = start_owner(&net, owner_tab.channels, 1, None);
		let follower = tab();
		let (_run, _notices) = start_follower(&net, follower.channels, 1, USER_VERSION);
		let (added, _pinged) = add(&follower.senders, 0, ROOT).await;
		added.unwrap();

		assert!(matches!(evict(&follower.senders, 0).await, Ok(Ok(true))));
		assert!(owner.registered.borrow().is_empty());
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn an_eviction_waiting_on_a_dead_owner_is_carried_out_by_the_next() {
	in_local(async {
		let net = Net::default();
		let lock = net.locks.try_acquire(scope().lock_name()).await.unwrap();
		// Its own tab keeps it running.
		let first_tab = tab();
		let first = start_owner(&net, first_tab.channels, 1, None);
		let follower = tab();
		let (_run, _notices) = start_follower(&net, follower.channels, 1, USER_VERSION);
		let (added, _pinged) = add(&follower.senders, 0, ROOT).await;
		added.unwrap();

		first.task.abort();
		drop(lock);
		let _lock = net.locks.try_acquire(scope().lock_name()).await.unwrap();
		let evicted = evict(&follower.senders, 0);
		settle().await;
		// Its own tab keeps it running.
		let second_tab = tab();
		let second = start_owner(&net, second_tab.channels, 2, None);
		assert!(
			matches!(evicted.await, Ok(Ok(true))),
			"evicted, though the second owner never held the registration"
		);
		assert!(second.registered.borrow().is_empty());
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn a_promoted_follower_carries_out_the_eviction_it_waited_on() {
	in_local(async {
		let net = Net::default();
		let lock = net.locks.try_acquire(scope().lock_name()).await.unwrap();
		// Its own tab keeps it running.
		let first_tab = tab();
		let first = start_owner(&net, first_tab.channels, 1, None);
		let follower = tab();
		let (run, _notices) = start_follower(&net, follower.channels, 1, USER_VERSION);
		let (added, _pinged) = add(&follower.senders, 4, ROOT).await;
		added.unwrap();
		first.task.abort();
		let evicted = evict(&follower.senders, 4);
		settle().await;
		drop(lock);

		let (exit, channels) = run.await.unwrap();
		let FollowerExit::Promoted {
			guard: _guard,
			carry,
		} = exit
		else {
			panic!("the follower was granted the lock");
		};
		assert_eq!(carry.evicts.len(), 1);
		let promoted = start_owner(&net, channels, 2, Some(carry));
		assert!(matches!(evicted.await, Ok(Ok(true))));
		assert!(promoted.registered.borrow().is_empty());
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn a_registration_ended_before_its_add_was_acknowledged_is_acknowledged_then_ended() {
	in_local(async {
		let net = Net::default();
		let _lock = net.locks.try_acquire(scope().lock_name()).await.unwrap();
		// Its own tab keeps it running.
		let owner_tab = tab();
		let _owner = start_owner(&net, owner_tab.channels, 1, None);
		let follower = tab();
		let (_run, _notices) = start_follower(&net, follower.channels, 1, USER_VERSION);

		let (added, mut pinged) = add(&follower.senders, 0, ENDED).await;
		added.unwrap();
		while pinged.try_recv().is_ok() {}
		assert!(pinged.recv().await.is_none(), "terminal");
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn a_read_waiting_on_a_dead_owner_is_answered_by_the_next() {
	in_local(async {
		let net = Net::default();
		let lock = net.locks.try_acquire(scope().lock_name()).await.unwrap();
		// Its own tab keeps it running.
		let first_tab = tab();
		let first = start_owner(&net, first_tab.channels, 1, None);
		let follower = tab();
		let (_run, _notices) = start_follower(&net, follower.channels, 1, USER_VERSION);
		settle().await;

		first.task.abort();
		drop(lock);
		let _lock = net.locks.try_acquire(scope().lock_name()).await.unwrap();
		let read = count_later(&follower.senders);
		settle().await;
		// Its own tab keeps it running.
		let second_tab = tab();
		let _second = start_owner(&net, second_tab.channels, 2, None);
		assert_eq!(read.await.unwrap(), Ok(ReadReply::Count(42)));
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn a_follower_asking_an_owner_that_shuts_down_is_answered_by_the_next() {
	in_local(async {
		let net = Net::default();
		let _lock = net.locks.try_acquire(scope().lock_name()).await.unwrap();
		let local = tab();
		let first = start_owner(&net, local.channels, 1, None);
		let follower = tab();
		let (_run, _notices) = start_follower(&net, follower.channels, 1, USER_VERSION);
		settle().await;

		// No follower holds a registration, so the state shuts down with the tab's last handle,
		// and the add and the read reach the owner while it does.
		drop(local.senders);
		let (ping, _pinged) = unbounded_channel();
		let (ack, added) = oneshot::channel();
		follower
			.senders
			.control
			.send(CacheControlMessage::AddSyncRoot {
				key: RootKey::Dir(ROOT),
				registration_id: 0,
				listener: RootListener::Ping(ping),
				ack,
			})
			.unwrap();
		let read = count_later(&follower.senders);
		settle().await;
		assert!(first.task.is_finished());

		// Its own tab keeps it running.
		let second_tab = tab();
		let second = start_owner(&net, second_tab.channels, 2, None);
		added.await.unwrap().unwrap();
		assert_eq!(read.await.unwrap(), Ok(ReadReply::Count(42)));
		assert_eq!(second.registered.borrow().len(), 1);
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn a_follower_refuses_callbacks_and_another_versions_owner() {
	in_local(async {
		let net = Net::default();
		let _lock = net.locks.try_acquire(scope().lock_name()).await.unwrap();
		// Its own tab keeps it running.
		let owner_tab = tab();
		let _owner = start_owner(&net, owner_tab.channels, 1, None);
		let follower = tab();
		let (_run, mut notices) = start_follower(&net, follower.channels, 1, USER_VERSION + 1);
		let (ack, answer) = oneshot::channel();
		follower
			.senders
			.control
			.send(CacheControlMessage::AddSyncRoot {
				key: RootKey::Dir(ROOT),
				registration_id: 0,
				listener: RootListener::Events(Box::new(|_| {})),
				ack,
			})
			.unwrap();
		let refused = message(answer.await.unwrap().unwrap_err());
		assert!(
			refused.starts_with("InvalidState") && refused.contains("only in the tab that holds"),
			"{refused}"
		);

		settle().await;
		let (added, _) = add(&follower.senders, 1, ROOT).await;
		let refused = message(added.unwrap_err());
		assert!(refused.contains("different app version"), "{refused}");
		assert!(matches!(
			notices.try_recv(),
			Ok(WorkerNotice::Mirror(messages)) if matches!(&messages[..], [StatusWire::Errors(_)])
		));
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn a_follower_ignores_a_follower_of_another_version_but_not_its_owner() {
	in_local(async {
		let net = Net::default();
		let _lock = net.locks.try_acquire(scope().lock_name()).await.unwrap();
		let scope = scope();
		let hello = net.bus.open(&scope.hello_channel(), false).unwrap();
		let owner_tab = tab();
		let _owner = start_owner(&net, owner_tab.channels, 1, None);
		let follower = tab();
		let (_run, _notices) = start_follower(&net, follower.channels, 1, USER_VERSION);
		settle().await;
		let (added, _) = add(&follower.senders, 0, ROOT).await;
		added.unwrap();

		// A stale tab still open across a deploy asks who owns, among compatible frames.
		hello.post(&skewed(&Frame {
			from: 7,
			epoch: 0,
			seq: 0,
			body: Msg::WhoOwns,
		}));
		post(
			&hello,
			&Frame {
				from: 8,
				epoch: 1,
				seq: 0,
				body: Msg::WhoOwns,
			},
		);
		settle().await;
		let (added, _) = add(&follower.senders, 1, ROOT).await;
		added.unwrap();
		assert_eq!(count(&follower.senders).await, Ok(ReadReply::Count(42)));

		hello.post(&skewed(&owner_frame(2, 0, Msg::OwnerLeaving)));
		settle().await;
		let (added, _) = add(&follower.senders, 2, ROOT).await;
		let refused = message(added.unwrap_err());
		assert!(refused.contains("different app version"), "{refused}");
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn a_follower_out_of_the_back_forward_cache_waits_for_its_own_promotion() {
	in_local(async {
		let net = Net::default();
		// A tab that holds the lock without announcing itself, until the follower is shown.
		let lock = net.locks.try_acquire(scope().lock_name()).await.unwrap();
		let (page, page_watch) = watch::channel(PageState::Cached);
		let follower = tab();
		let (run, _notices) = start_follower_with(
			&net,
			follower.channels,
			1,
			USER_VERSION,
			Joining {
				page: page_watch,
				..Joining::default()
			},
		);
		tokio::time::sleep(Duration::from_secs(20)).await;

		page.send_replace(PageState::Visible);
		settle().await;
		let mut read = count_later(&follower.senders);
		settle().await;
		assert!(
			read.try_recv().is_err(),
			"the time spent in the back/forward cache does not count as time without an owner"
		);

		drop(lock);
		let (exit, _channels) = run.await.unwrap();
		let FollowerExit::Promoted { carry, .. } = exit else {
			panic!("the follower is promoted once the lock is free");
		};
		assert_eq!(carry.reads.len(), 1, "the read goes to its own state");
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn a_follower_fails_what_waits_on_an_unresponsive_or_absent_owner() {
	in_local(async {
		let net = Net::default();
		let _lock = net.locks.try_acquire(scope().lock_name()).await.unwrap();
		let scope = scope();
		// An owner that announced itself and froze.
		let hello = net.bus.open(&scope.hello_channel(), false).unwrap();
		let mut inbox = net.bus.open(&scope.owner_inbox(1), true).unwrap();
		let follower = tab();
		let (_run, mut notices) = start_follower(&net, follower.channels, 1, USER_VERSION);
		settle().await;
		post(
			&hello,
			&Frame {
				from: 9,
				epoch: 1,
				seq: 0,
				body: Msg::OwnerReady {
					user_version: USER_VERSION,
				},
			},
		);
		settle().await;
		let begin = tokio::time::Instant::now();
		let read = count_later(&follower.senders);
		let (added, _) = add(&follower.senders, 0, ROOT).await;
		assert!(message(added.unwrap_err()).contains("not responding"));
		assert_eq!(
			begin.elapsed().as_secs(),
			10,
			"asked after 5 s, given 5 s to answer"
		);
		assert_eq!(
			sent(&mut inbox).last(),
			Some(&Msg::Remove { reg: 0 }),
			"the owner is told to drop the registration it may still make"
		);
		assert_eq!(
			read.await.unwrap(),
			Err("the cache owner tab is not responding".to_owned()),
			"a read fails with it"
		);
		assert!(notices.try_recv().is_ok());

		let follower = tab();
		let (_run, _notices) = start_follower(&net, follower.channels, 2, USER_VERSION);
		let begin = tokio::time::Instant::now();
		let (added, _) = add(&follower.senders, 0, ROOT).await;
		assert!(message(added.unwrap_err()).contains("no tab could open"));
		assert_eq!(begin.elapsed().as_secs(), 15);
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn a_promoted_follower_carries_its_registrations_to_its_own_state() {
	in_local(async {
		let net = Net::default();
		let lock = net.locks.try_acquire(scope().lock_name()).await.unwrap();
		// Its own tab keeps it running.
		let first_tab = tab();
		let first = start_owner(&net, first_tab.channels, 1, None);
		let follower = tab();
		let (run, _notices) = start_follower(&net, follower.channels, 1, USER_VERSION);
		let (added, mut pinged) = add(&follower.senders, 4, ROOT).await;
		added.unwrap();
		first.task.abort();
		drop(lock);

		let (exit, channels) = run.await.unwrap();
		let FollowerExit::Promoted {
			guard: _guard,
			carry,
		} = exit
		else {
			panic!("the follower was granted the lock");
		};
		assert_eq!(carry.regs.len(), 1);
		let promoted = start_owner(&net, channels, 2, Some(carry));
		settle().await;
		let (key, ping) = promoted
			.registered
			.borrow()
			.get(&4)
			.cloned()
			.expect("under the tab's own id");
		assert_eq!(key, RootKey::Dir(ROOT));
		pings(&mut pinged);
		ping.send(()).unwrap();
		assert_eq!(pings(&mut pinged), 1, "with the search's own ping sender");
		assert_eq!(count(&follower.senders).await, Ok(ReadReply::Count(42)));
	})
	.await;
}

/// What an owner's run ended with, once it ended.
async fn handed_over(owner: OwnerRun) -> (YieldedChannels, Carry, Vec<u64>) {
	let OwnerExit::Yielded { channels, carry } = owner.task.await.unwrap() else {
		panic!("the owner ended without handing over");
	};
	let ids = carry.regs.iter().map(|reg| reg.id).collect();
	(channels, carry, ids)
}

#[tokio::test(start_paused = true)]
async fn a_hidden_owner_hands_over_to_a_follower_and_its_search_goes_on_through_it() {
	in_local(async {
		let net = Net::default();
		let lock = net.locks.try_acquire(scope().lock_name()).await.unwrap();
		let (page, page_watch) = watch::channel(PageState::Visible);
		let local = tab();
		let owner = start_owner_on(&net, local.channels, 1, None, page_watch);
		let (own, mut own_pings) = add(&local.senders, 3, ROOT).await;
		own.unwrap();
		let follower = tab();
		let (run, _notices) = start_follower(&net, follower.channels, 1, USER_VERSION);
		let (added, _pinged) = add(&follower.senders, 0, ROOT).await;
		added.unwrap();

		page.send_replace(PageState::Hidden);
		tokio::time::sleep(Duration::from_secs(29)).await;
		assert!(
			!owner.task.is_finished(),
			"kept for 30 s after it took the cache"
		);
		tokio::time::sleep(Duration::from_secs(2)).await;
		assert!(owner.task.is_finished(), "hidden past 5 s, with a follower");
		let (channels, carry, ids) = handed_over(owner).await;
		assert_eq!(ids, vec![3], "its own search's, not the follower's");

		// What `role` does next: the lock goes, the follower promotes, the tab follows it.
		drop(lock);
		let (exit, promoted_channels) = run.await.unwrap();
		let FollowerExit::Promoted {
			guard: _guard,
			carry: promoted_carry,
		} = exit
		else {
			panic!("the follower was granted the lock");
		};
		let promoted = start_owner(&net, promoted_channels, 2, Some(promoted_carry));
		let channels = channels.with_socket_events(local.senders.manual_events.clone());
		let (_demoted, _notices) = start_follower_with(
			&net,
			channels,
			7,
			USER_VERSION,
			Joining {
				page: watch::channel(PageState::Hidden).1,
				carry,
				left_epoch: Some(1),
				..Joining::default()
			},
		);
		settle().await;
		let remote = promoted
			.registered
			.borrow()
			.iter()
			.find(|(id, _)| **id >= REMOTE_REGISTRATION_BASE)
			.map(|(_, (key, ping))| (*key, ping.clone()));
		let (key, ping) = remote.expect("the demoted tab's search, registered again");
		assert_eq!(key, RootKey::Dir(ROOT));
		pings(&mut own_pings);
		ping.send(()).unwrap();
		settle().await;
		assert_eq!(
			pings(&mut own_pings),
			1,
			"with the search's own ping sender"
		);
		assert_eq!(count(&local.senders).await, Ok(ReadReply::Count(42)));
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn a_hidden_owner_keeps_the_cache_while_no_follower_queues_for_it() {
	in_local(async {
		let net = Net::default();
		let _lock = net.locks.try_acquire(scope().lock_name()).await.unwrap();
		let local = tab();
		let owner = start_owner_on(
			&net,
			local.channels,
			1,
			None,
			watch::channel(PageState::Hidden).1,
		);
		let (follower_page, follower_watch) = watch::channel(PageState::Cached);
		let follower = tab();
		let (_run, _notices) = start_follower_with(
			&net,
			follower.channels,
			1,
			USER_VERSION,
			Joining {
				page: follower_watch,
				..Joining::default()
			},
		);
		let (added, _pinged) = add(&follower.senders, 0, ROOT).await;
		added.unwrap();

		tokio::time::sleep(Duration::from_secs(120)).await;
		assert!(
			!owner.task.is_finished(),
			"its follower is in the back/forward cache, with no request for the lock"
		);

		follower_page.send_replace(PageState::Visible);
		tokio::time::sleep(Duration::from_secs(6)).await;
		assert!(owner.task.is_finished(), "the follower queues again");
		handed_over(owner).await;
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn a_hidden_owner_keeps_the_cache_from_a_hidden_follower_until_it_is_shown() {
	in_local(async {
		let net = Net::default();
		let _lock = net.locks.try_acquire(scope().lock_name()).await.unwrap();
		let local = tab();
		let owner = start_owner_on(
			&net,
			local.channels,
			1,
			None,
			watch::channel(PageState::Hidden).1,
		);
		let (follower_page, follower_watch) = watch::channel(PageState::Hidden);
		let follower = tab();
		let (_run, _notices) = start_follower_with(
			&net,
			follower.channels,
			1,
			USER_VERSION,
			Joining {
				page: follower_watch,
				..Joining::default()
			},
		);
		let (added, _pinged) = add(&follower.senders, 0, ROOT).await;
		added.unwrap();

		tokio::time::sleep(Duration::from_secs(120)).await;
		assert!(
			!owner.task.is_finished(),
			"the follower queues for the lock, but its page is hidden too"
		);

		follower_page.send_replace(PageState::Visible);
		tokio::time::sleep(Duration::from_secs(6)).await;
		assert!(
			owner.task.is_finished(),
			"a visible tab waits for the cache"
		);
		handed_over(owner).await;
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn a_follower_holds_its_visible_lock_only_while_its_page_is_visible() {
	in_local(async {
		let net = Net::default();
		let _lock = net.locks.try_acquire(scope().lock_name()).await.unwrap();
		let (page, page_watch) = watch::channel(PageState::Visible);
		let follower = tab();
		let (_run, _notices) = start_follower_with(
			&net,
			follower.channels,
			1,
			USER_VERSION,
			Joining {
				page: page_watch,
				..Joining::default()
			},
		);
		let visible = scope().visible_lock(PeerId(1));
		settle().await;
		assert!(net.locks.is_held(&visible));

		page.send_replace(PageState::Hidden);
		settle().await;
		assert!(!net.locks.is_held(&visible));

		page.send_replace(PageState::Visible);
		settle().await;
		assert!(net.locks.is_held(&visible));

		page.send_replace(PageState::Cached);
		settle().await;
		assert!(!net.locks.is_held(&visible));
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn an_owner_keeps_the_cache_while_hidden_alone_but_not_in_the_back_forward_cache() {
	in_local(async {
		let net = Net::default();
		let (page, page_watch) = watch::channel(PageState::Hidden);
		let local = tab();
		let owner = start_owner_on(&net, local.channels, 1, None, page_watch);
		tokio::time::sleep(Duration::from_secs(120)).await;
		assert!(!owner.task.is_finished(), "no follower needs it");

		page.send_replace(PageState::Cached);
		settle().await;
		assert!(owner.task.is_finished(), "frozen, it hands over at once");
		let (_channels, carry, _) = handed_over(owner).await;
		assert!(carry.regs.is_empty());
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn an_owner_with_a_callback_registration_keeps_the_cache_until_it_is_removed() {
	in_local(async {
		let net = Net::default();
		let (page, page_watch) = watch::channel(PageState::Visible);
		let local = tab();
		let owner = start_owner_on(&net, local.channels, 1, None, page_watch);
		local
			.senders
			.control
			.send(CacheControlMessage::AddSyncRoot {
				key: RootKey::Dir(ROOT),
				registration_id: 2,
				listener: RootListener::Events(Box::new(|_| {})),
				ack: oneshot::channel().0,
			})
			.unwrap();
		settle().await;

		page.send_replace(PageState::Cached);
		settle().await;
		assert!(
			!owner.task.is_finished(),
			"a callback cannot be served from another tab"
		);
		remove(&local.senders, 2);
		settle().await;
		assert!(owner.task.is_finished());
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn a_follower_in_the_back_forward_cache_does_not_queue_for_the_cache() {
	in_local(async {
		let net = Net::default();
		let (page, page_watch) = watch::channel(PageState::Cached);
		let follower = tab();
		let (run, _notices) = start_follower_with(
			&net,
			follower.channels,
			1,
			USER_VERSION,
			Joining {
				page: page_watch,
				..Joining::default()
			},
		);
		settle().await;
		assert!(
			!run.is_finished(),
			"the free lock is not taken while frozen"
		);

		page.send_replace(PageState::Visible);
		let (exit, _channels) = run.await.unwrap();
		assert!(matches!(exit, FollowerExit::Promoted { .. }));
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn a_follower_s_purge_deletes_the_cache_once_closed_and_the_owner_hands_over() {
	in_local(async {
		let net = Net::default();
		let lock = net.locks.try_acquire(scope().lock_name()).await.unwrap();
		let local = tab();
		let owner = start_owner(&net, local.channels, 1, None);
		let (own, _own_pings) = add(&local.senders, 3, ROOT).await;
		own.unwrap();
		let follower = tab();
		let (run, _notices) = start_follower(&net, follower.channels, 1, USER_VERSION);
		let (added, _pinged) = add(&follower.senders, 0, ROOT).await;
		added.unwrap();

		let purged = purge(&follower.senders);
		settle().await;
		assert_eq!(owner.purged.get(), 1);
		purged.await.unwrap().unwrap();
		assert!(
			owner.task.is_finished(),
			"the owner stopped its state for it"
		);
		let purges = Rc::clone(&owner.purged);
		let (_channels, _carry, ids) = handed_over(owner).await;
		assert_eq!(ids, vec![3], "its own tab follows with its search");
		assert_eq!(purges.get(), 1, "deleted once");

		// The follower's search goes on with the next owner, the follower itself here.
		drop(lock);
		let (exit, _channels) = run.await.unwrap();
		let FollowerExit::Promoted {
			guard: _guard,
			carry,
		} = exit
		else {
			panic!("the follower was granted the lock");
		};
		assert_eq!(carry.regs.len(), 1);
		assert!(carry.purges.is_empty(), "answered already");
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn an_owner_that_purged_for_a_tab_using_the_cache_no_more_is_done() {
	in_local(async {
		let net = Net::default();
		let _lock = net.locks.try_acquire(scope().lock_name()).await.unwrap();
		let local = tab();
		let owner = start_owner(&net, local.channels, 1, None);

		purge(&local.senders).await.unwrap().unwrap();
		assert_eq!(owner.purged.get(), 1);
		assert!(matches!(owner.task.await.unwrap(), OwnerExit::Done));
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn a_failed_purge_reaches_the_follower_that_asked_with_its_kind() {
	in_local(async {
		let net = Net::default();
		let _lock = net.locks.try_acquire(scope().lock_name()).await.unwrap();
		let local = tab();
		let owner = start_owner(&net, local.channels, 1, None);
		owner.fail_purge.set(true);
		let follower = tab();
		let (_run, _notices) = start_follower(&net, follower.channels, 1, USER_VERSION);

		let error = purge(&follower.senders).await.unwrap().unwrap_err();
		assert_eq!(error.kind(), ErrorKind::InvalidState);
		assert!(
			error.to_string().contains("the pool is held"),
			"got {error}"
		);
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn a_purge_asked_before_any_owner_is_sent_to_the_first() {
	in_local(async {
		let net = Net::default();
		let _lock = net.locks.try_acquire(scope().lock_name()).await.unwrap();
		let follower = tab();
		let (_run, _notices) = start_follower(&net, follower.channels, 1, USER_VERSION);
		let mut purged = purge(&follower.senders);
		settle().await;
		assert!(purged.try_recv().is_err(), "nobody answered yet");

		let local = tab();
		let owner = start_owner(&net, local.channels, 1, None);
		settle().await;
		purged.await.unwrap().unwrap();
		assert_eq!(owner.purged.get(), 1);
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn a_follower_granted_the_lock_carries_the_purge_it_waits_on() {
	in_local(async {
		let net = Net::default();
		let lock = net.locks.try_acquire(scope().lock_name()).await.unwrap();
		let follower = tab();
		let (run, _notices) = start_follower(&net, follower.channels, 1, USER_VERSION);
		let mut purged = purge(&follower.senders);
		settle().await;

		drop(lock);
		let (exit, _channels) = run.await.unwrap();
		let FollowerExit::Promoted {
			guard: _guard,
			carry,
		} = exit
		else {
			panic!("the follower was granted the lock");
		};
		assert_eq!(
			carry.purges.len(),
			1,
			"for the worker to delete the cache first"
		);
		assert!(purged.try_recv().is_err(), "unanswered until then");
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn a_worker_spawned_to_purge_leaves_once_its_purge_is_answered() {
	in_local(async {
		let net = Net::default();
		let lock = net.locks.try_acquire(scope().lock_name()).await.unwrap();
		let scope = scope();
		let hello = net.bus.open(&scope.hello_channel(), false).unwrap();
		let mut first = net.bus.open(&scope.owner_inbox(1), true).unwrap();
		let (ack, mut purged) = oneshot::channel();
		// Its spawner holds the worker's senders until the purge is answered, and a while after.
		let worker = tab();
		let (run, _notices) = start_follower_with(
			&net,
			worker.channels,
			1,
			USER_VERSION,
			Joining {
				carry: Carry {
					purges: vec![ack],
					..Carry::default()
				},
				spawned_to_purge: true,
				..Joining::default()
			},
		);
		settle().await;
		post(&hello, &owner_ready(1));
		settle().await;
		assert_eq!(purges_sent(&mut first), vec![0]);

		// The owner answers, hands over and lets its lock go.
		post(&hello, &purge_answer(1, 1, 0));
		post(&hello, &owner_frame(1, 2, Msg::OwnerLeaving));
		settle().await;
		drop(lock);
		settle().await;
		assert!(matches!(purged.try_recv(), Ok(Ok(()))));
		let (exit, _channels) = run.await.unwrap();
		assert!(
			matches!(exit, FollowerExit::Left),
			"rather than install the pool for nobody"
		);
		assert!(!net.locks.is_held(scope.lock_name()));
		drop(worker.senders);
	})
	.await;
}

/// A frame of the hand-driven owner of `epoch`.
fn owner_frame(epoch: u64, seq: u64, body: Msg) -> Frame {
	Frame {
		from: 9,
		epoch,
		seq,
		body,
	}
}

fn owner_ready(epoch: u64) -> Frame {
	owner_frame(
		epoch,
		0,
		Msg::OwnerReady {
			user_version: USER_VERSION,
		},
	)
}

/// The requests of the purges a follower sent to an owner's `inbox` so far.
fn purges_sent(inbox: &mut impl Port) -> Vec<u64> {
	std::iter::from_fn(|| inbox.inbox().try_recv().ok())
		.filter_map(|bytes| match decode(&bytes).unwrap().body {
			Msg::Purge { req } => Some(req),
			_ => None,
		})
		.collect()
}

/// An owner's answer to the purge `req` of the follower with peer id 1.
fn purge_answer(epoch: u64, seq: u64, req: u64) -> Frame {
	owner_frame(
		epoch,
		seq,
		Msg::PurgeAck {
			peer: 1,
			req,
			result: Ok(()),
		},
	)
}

#[tokio::test(start_paused = true)]
async fn an_owner_answers_a_follower_s_purge_on_the_hello_channel_before_it_leaves() {
	in_local(async {
		let net = Net::default();
		let _lock = net.locks.try_acquire(scope().lock_name()).await.unwrap();
		let mut listener = net.bus.open(&scope().hello_channel(), true).unwrap();
		let local = tab();
		let owner = start_owner(&net, local.channels, 1, None);
		let follower = tab();
		let (_run, _notices) = start_follower(&net, follower.channels, 1, USER_VERSION);

		purge(&follower.senders).await.unwrap().unwrap();
		settle().await;
		assert_eq!(owner.purged.get(), 1);
		let answered: Vec<Msg> = sent(&mut listener)
			.into_iter()
			.filter(|body| matches!(body, Msg::PurgeAck { .. } | Msg::OwnerLeaving))
			.collect();
		assert_eq!(
			answered,
			vec![
				Msg::PurgeAck {
					peer: 1,
					req: 0,
					result: Ok(()),
				},
				Msg::OwnerLeaving,
			]
		);
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn a_purge_its_owner_answered_as_it_left_is_not_asked_of_the_next() {
	in_local(async {
		let net = Net::default();
		let _lock = net.locks.try_acquire(scope().lock_name()).await.unwrap();
		let scope = scope();
		let hello = net.bus.open(&scope.hello_channel(), false).unwrap();
		let mut first = net.bus.open(&scope.owner_inbox(1), true).unwrap();
		let mut second = net.bus.open(&scope.owner_inbox(2), true).unwrap();
		let follower = tab();
		let (_run, _notices) = start_follower(&net, follower.channels, 1, USER_VERSION);
		settle().await;
		post(&hello, &owner_ready(1));
		settle().await;
		let mut purged = purge(&follower.senders);
		settle().await;
		assert_eq!(purges_sent(&mut first), vec![0]);

		// The owner answers and leaves, and the next announces itself, all on the one channel.
		post(&hello, &purge_answer(1, 1, 0));
		post(&hello, &owner_frame(1, 2, Msg::OwnerLeaving));
		post(&hello, &owner_ready(2));
		settle().await;
		assert_eq!(
			purges_sent(&mut second),
			Vec::<u64>::new(),
			"the next owner's new cache is not deleted again"
		);
		assert!(matches!(purged.try_recv(), Ok(Ok(()))));
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn a_purge_its_owner_left_unanswered_is_asked_of_the_next_under_the_same_request() {
	in_local(async {
		let net = Net::default();
		let _lock = net.locks.try_acquire(scope().lock_name()).await.unwrap();
		let scope = scope();
		let hello = net.bus.open(&scope.hello_channel(), false).unwrap();
		let mut first = net.bus.open(&scope.owner_inbox(1), true).unwrap();
		let mut second = net.bus.open(&scope.owner_inbox(2), true).unwrap();
		let follower = tab();
		let (_run, _notices) = start_follower(&net, follower.channels, 1, USER_VERSION);
		settle().await;
		post(&hello, &owner_ready(1));
		settle().await;
		let mut purged = purge(&follower.senders);
		settle().await;
		assert_eq!(purges_sent(&mut first), vec![0]);

		post(&hello, &owner_frame(1, 1, Msg::OwnerLeaving));
		post(&hello, &owner_ready(2));
		settle().await;
		assert_eq!(purges_sent(&mut second), vec![0]);
		assert!(
			purged.try_recv().is_err(),
			"unanswered until the next owner answers"
		);
		post(&hello, &purge_answer(2, 1, 0));
		settle().await;
		assert!(matches!(purged.try_recv(), Ok(Ok(()))));
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn a_purge_waiting_on_an_unresponsive_owner_waits_for_its_answer_and_the_next_is_refused_at_once()
 {
	in_local(async {
		let net = Net::default();
		let _lock = net.locks.try_acquire(scope().lock_name()).await.unwrap();
		// An owner that announced itself and froze.
		let hello = net.bus.open(&scope().hello_channel(), false).unwrap();
		let follower = tab();
		let (_run, mut notices) = start_follower(&net, follower.channels, 1, USER_VERSION);
		settle().await;
		post(&hello, &owner_ready(1));
		settle().await;

		let mut purged = purge(&follower.senders);
		tokio::time::sleep(Duration::from_secs(10)).await;
		settle().await;
		assert!(
			notices.try_recv().is_ok(),
			"the owner is reported unresponsive after 10 s"
		);
		assert!(
			purged.try_recv().is_err(),
			"but the purge it may still carry out waits for its answer"
		);
		let begin = tokio::time::Instant::now();
		let error = purge(&follower.senders).await.unwrap().unwrap_err();
		assert_eq!(error.kind(), ErrorKind::InvalidState);
		assert!(error.to_string().contains("not responding"), "got {error}");
		assert_eq!(begin.elapsed().as_secs(), 0, "a new one is refused at once");

		post(&hello, &purge_answer(1, 1, 0));
		settle().await;
		assert!(matches!(purged.try_recv(), Ok(Ok(()))));
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn a_purge_on_an_owner_that_holds_its_busy_lock_with_no_progress_fails_after_the_ceiling() {
	in_local(async {
		let net = Net::default();
		let _lock = net.locks.try_acquire(scope().lock_name()).await.unwrap();
		let scope = scope();
		// An owner trapped in its apply: its worker runs no more, and its locks stay held.
		let _busy = net.locks.try_acquire(&scope.busy_lock()).await.unwrap();
		let hello = net.bus.open(&scope.hello_channel(), false).unwrap();
		let follower = tab();
		let (_run, _notices) = start_follower(&net, follower.channels, 1, USER_VERSION);
		settle().await;
		post(&hello, &owner_ready(1));
		post(
			&hello,
			&owner_frame(1, 1, progress_status(ProgressWire::Applying)),
		);
		settle().await;

		let begin = tokio::time::Instant::now();
		let purged = tokio::time::timeout(Duration::from_secs(700), purge(&follower.senders))
			.await
			.expect("the purge is failed, not left waiting");
		let error = purged.unwrap().unwrap_err();
		assert_eq!(error.kind(), ErrorKind::InvalidState);
		assert!(error.to_string().contains("not responding"), "got {error}");
		assert_eq!(
			begin.elapsed().as_secs(),
			600,
			"once ten minutes passed with no report from the owner"
		);
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn a_purge_waits_ten_minutes_from_the_owner_s_last_report_not_from_when_it_was_asked() {
	in_local(async {
		let net = Net::default();
		let _lock = net.locks.try_acquire(scope().lock_name()).await.unwrap();
		let scope = scope();
		let _busy = net.locks.try_acquire(&scope.busy_lock()).await.unwrap();
		let hello = net.bus.open(&scope.hello_channel(), false).unwrap();
		let follower = tab();
		let (_run, _notices) = start_follower(&net, follower.channels, 1, USER_VERSION);
		settle().await;
		post(&hello, &owner_ready(1));
		post(
			&hello,
			&owner_frame(1, 1, progress_status(ProgressWire::Applying)),
		);
		settle().await;

		let begin = tokio::time::Instant::now();
		let mut purged = purge(&follower.senders);
		tokio::time::sleep(Duration::from_secs(300)).await;
		// The apply reports again between two of its chunks.
		post(
			&hello,
			&owner_frame(1, 2, progress_status(ProgressWire::Applying)),
		);
		let error = tokio::time::timeout(Duration::from_secs(1000), &mut purged)
			.await
			.expect("the purge is failed, not left waiting")
			.unwrap()
			.unwrap_err();
		assert_eq!(error.kind(), ErrorKind::InvalidState);
		assert!(error.to_string().contains("not responding"), "got {error}");
		assert_eq!(
			begin.elapsed().as_secs(),
			900,
			"ten minutes after the owner's last report"
		);
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn a_purge_no_owner_takes_on_fails_once_no_tab_opened_the_cache() {
	in_local(async {
		let net = Net::default();
		let _lock = net.locks.try_acquire(scope().lock_name()).await.unwrap();
		let follower = tab();
		let (_run, _notices) = start_follower(&net, follower.channels, 1, USER_VERSION);

		let begin = tokio::time::Instant::now();
		let error = purge(&follower.senders).await.unwrap().unwrap_err();
		assert_eq!(error.kind(), ErrorKind::InvalidState);
		assert!(
			error.to_string().contains("no tab could open"),
			"got {error}"
		);
		assert_eq!(begin.elapsed().as_secs(), 15);
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn a_follower_waits_for_an_owner_that_opens_the_cache_past_the_no_owner_limit() {
	in_local(async {
		let net = Net::default();
		let scope = scope();
		// The worker granted the owner lock opens the cache: a contended pool install and a
		// left-over stage dropped, for 40 s with nothing announced.
		let _lock = net.locks.try_acquire(scope.lock_name()).await.unwrap();
		let opening = opening_lock(&net.locks, &scope).await;
		let follower = tab();
		let (_run, mut notices) = start_follower(&net, follower.channels, 1, USER_VERSION);
		let mut read = count_later(&follower.senders);
		tokio::time::sleep(Duration::from_secs(40)).await;
		assert!(
			read.try_recv().is_err(),
			"past the no-owner limit, the read waits for the owner that opens"
		);

		let local = tab();
		let _owner = start_owner_opened(&net, local.channels, 1, None, visible(), opening);
		settle().await;
		assert_eq!(read.try_recv().unwrap(), Ok(ReadReply::Count(42)));
		assert!(
			!net.locks.is_held(&scope.busy_lock()),
			"let go once the owner announced itself"
		);
		assert!(
			std::iter::from_fn(|| notices.try_recv().ok())
				.all(|notice| !matches!(notice, WorkerNotice::Mirror(messages) if messages.iter().any(|message| matches!(message, StatusWire::Errors(_))))),
			"no error is reported"
		);
	})
	.await;
}

/// The frames a follower sent to an owner's `inbox` so far.
fn sent(inbox: &mut impl Port) -> Vec<Msg> {
	std::iter::from_fn(|| inbox.inbox().try_recv().ok())
		.map(|bytes| decode(&bytes).unwrap().body)
		.collect()
}

fn progress_status(progress: ProgressWire) -> Msg {
	Msg::Status {
		messages: vec![StatusWire::Progress(progress)],
	}
}

#[tokio::test(start_paused = true)]
async fn an_owner_relays_that_it_applies_before_the_apply_blocks_its_worker() {
	in_local(async {
		let net = Net::default();
		let scope = scope();
		let mut listener = net.bus.open(&scope.hello_channel(), true).unwrap();
		let mut owner_tab = tab();
		let splice = OwnerSplice::splice(&mut owner_tab.channels);
		let channels = owner_tab.channels;
		let relayed = Rc::new(RefCell::new(Vec::new()));
		let seen = Rc::clone(&relayed);
		let cache_run = async move {
			CacheState::announce_applying(&channels.status).await;
			// The apply runs from here on without yielding: what the owner relays before it is
			// all the other tabs hear until it is done.
			seen.borrow_mut().extend(
				std::iter::from_fn(|| listener.inbox().try_recv().ok())
					.map(|bytes| decode(&bytes).unwrap().body),
			);
			RunExit::Done
		};
		let Net { bus, locks } = net.clone();
		let io = OwnerIo {
			hello: bus.open(&scope.hello_channel(), true).unwrap(),
			inbox: bus.open(&scope.owner_inbox(1), true).unwrap(),
			scope: &scope,
			peer: PeerId(1001),
			epoch: 1,
			user_version: USER_VERSION,
			bus: &bus,
			locks: &locks,
			page: visible(),
			opening: None,
		};
		let exit = run_owner(io, splice, cache_run, || {}, || Ok(())).await;
		assert!(matches!(exit, OwnerExit::Done));
		assert_eq!(
			*relayed.borrow(),
			vec![
				Msg::OwnerReady {
					user_version: USER_VERSION,
				},
				progress_status(ProgressWire::Applying),
			]
		);
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn a_follower_waits_out_an_owner_applying_a_resync_for_as_long_as_it_reports_progress() {
	in_local(async {
		let net = Net::default();
		let _lock = net.locks.try_acquire(scope().lock_name()).await.unwrap();
		let scope = scope();
		let _busy = net.locks.try_acquire(&scope.busy_lock()).await.unwrap();
		let hello = net.bus.open(&scope.hello_channel(), false).unwrap();
		let _inbox = net.bus.open(&scope.owner_inbox(1), true).unwrap();
		let to_follower = net.bus.open(&scope.peer_inbox(PeerId(1)), false).unwrap();
		let follower = tab();
		let (_run, mut notices) = start_follower(&net, follower.channels, 1, USER_VERSION);
		settle().await;
		post(&hello, &owner_ready(1));
		post(
			&hello,
			&owner_frame(1, 1, progress_status(ProgressWire::Applying)),
		);
		settle().await;
		while notices.try_recv().is_ok() {}

		let mut read = count_later(&follower.senders);
		let (ping, _pinged) = unbounded_channel();
		let (ack, mut added) = oneshot::channel();
		follower
			.senders
			.control
			.send(CacheControlMessage::AddSyncRoot {
				key: RootKey::Dir(ROOT),
				registration_id: 0,
				listener: RootListener::Ping(ping),
				ack,
			})
			.unwrap();
		// Fifteen minutes of apply, past the ceiling, with a report between its chunks each minute.
		for seq in 2..17 {
			tokio::time::sleep(Duration::from_secs(60)).await;
			post(
				&hello,
				&owner_frame(1, seq, progress_status(ProgressWire::Applying)),
			);
		}
		settle().await;
		assert!(read.try_recv().is_err(), "the read still waits");
		assert!(added.try_recv().is_err(), "and so does the registration");
		assert!(
			std::iter::from_fn(|| notices.try_recv().ok()).all(|notice| matches!(
				notice,
				WorkerNotice::Mirror(messages)
					if messages == [StatusWire::Progress(ProgressWire::Applying)]
			)),
			"nothing but the reports is passed on"
		);

		// The apply ends: the owner says so, then answers what queued behind it.
		post(
			&hello,
			&owner_frame(
				1,
				17,
				progress_status(ProgressWire::Finished { converged: true }),
			),
		);
		post(
			&to_follower,
			&owner_frame(
				1,
				0,
				Msg::ReadReply {
					req: 0,
					result: Ok(ReadReply::Count(42)),
				},
			),
		);
		post(
			&to_follower,
			&owner_frame(
				1,
				1,
				Msg::AddAck {
					reg: 0,
					result: Ok(()),
				},
			),
		);
		settle().await;
		assert_eq!(read.try_recv().unwrap(), Ok(ReadReply::Count(42)));
		assert!(matches!(added.try_recv(), Ok(Ok(()))));
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn a_follower_fails_what_waits_on_an_owner_that_holds_its_busy_lock_with_no_progress() {
	in_local(async {
		let net = Net::default();
		let _lock = net.locks.try_acquire(scope().lock_name()).await.unwrap();
		let scope = scope();
		// An owner trapped in its apply: its worker runs no more, and its locks stay held.
		let _busy = net.locks.try_acquire(&scope.busy_lock()).await.unwrap();
		let hello = net.bus.open(&scope.hello_channel(), false).unwrap();
		let mut inbox = net.bus.open(&scope.owner_inbox(1), true).unwrap();
		let follower = tab();
		let (_run, mut notices) = start_follower(&net, follower.channels, 1, USER_VERSION);
		settle().await;
		post(&hello, &owner_ready(1));
		post(
			&hello,
			&owner_frame(1, 1, progress_status(ProgressWire::Applying)),
		);
		settle().await;
		while notices.try_recv().is_ok() {}

		let begin = tokio::time::Instant::now();
		let read = count_later(&follower.senders);
		let (ping, _pinged) = unbounded_channel();
		let (ack, added) = oneshot::channel();
		follower
			.senders
			.control
			.send(CacheControlMessage::AddSyncRoot {
				key: RootKey::Dir(ROOT),
				registration_id: 0,
				listener: RootListener::Ping(ping),
				ack,
			})
			.unwrap();
		let read = tokio::time::timeout(Duration::from_secs(700), read)
			.await
			.expect("the read is failed, not left waiting");
		assert_eq!(
			read.unwrap(),
			Err("the cache owner tab is not responding".to_owned())
		);
		assert_eq!(
			begin.elapsed().as_secs(),
			600,
			"once ten minutes passed with no report from the owner"
		);
		let added = added.await.unwrap().unwrap_err();
		assert!(message(added).contains("not responding"));
		assert!(
			matches!(
				notices.try_recv(),
				Ok(WorkerNotice::Mirror(messages))
					if messages == [StatusWire::Errors(vec!["the cache owner tab is not responding".to_owned()])]
			),
			"the tab is told"
		);
		assert_eq!(
			sent(&mut inbox).last(),
			Some(&Msg::Remove { reg: 0 }),
			"the owner is told to drop the registration it may still make"
		);
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn an_owner_holds_its_busy_lock_from_a_resync_s_start_to_its_end() {
	in_local(async {
		let net = Net::default();
		let scope = scope();
		let mut owner_tab = tab();
		let splice = OwnerSplice::splice(&mut owner_tab.channels);
		let channels = owner_tab.channels;
		let locks = net.locks.clone();
		let busy = scope.busy_lock();
		let cache_run = async move {
			let finished = ResyncProgress::Finished { converged: true };
			settle().await;
			assert!(!locks.is_held(&busy), "free before a resync");
			channels.status.try_send(vec![progress()]).unwrap();
			settle().await;
			assert!(locks.is_held(&busy), "held from the listing on");
			CacheState::announce_applying(&channels.status).await;
			settle().await;
			assert!(locks.is_held(&busy), "and while it applies");
			channels
				.status
				.try_send(vec![CacheMessage::ResyncProgress(finished)])
				.unwrap();
			settle().await;
			assert!(!locks.is_held(&busy), "let go once it finished");
			RunExit::Done
		};
		let Net { bus, locks } = net.clone();
		let io = OwnerIo {
			hello: bus.open(&scope.hello_channel(), true).unwrap(),
			inbox: bus.open(&scope.owner_inbox(1), true).unwrap(),
			scope: &scope,
			peer: PeerId(1001),
			epoch: 1,
			user_version: USER_VERSION,
			bus: &bus,
			locks: &locks,
			page: visible(),
			opening: None,
		};
		let exit = run_owner(io, splice, cache_run, || {}, || Ok(())).await;
		assert!(matches!(exit, OwnerExit::Done));
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn a_follower_that_joins_while_the_owner_applies_waits_for_it() {
	in_local(async {
		let net = Net::default();
		let scope = scope();
		// An owner blocked in an apply since before the follower started: it answers nothing, and
		// its report that it applies went out before the follower listened.
		let _lock = net.locks.try_acquire(scope.lock_name()).await.unwrap();
		let busy = net.locks.try_acquire(&scope.busy_lock()).await.unwrap();
		let hello = net.bus.open(&scope.hello_channel(), false).unwrap();
		let mut inbox = net.bus.open(&scope.owner_inbox(1), true).unwrap();
		let to_follower = net.bus.open(&scope.peer_inbox(PeerId(1)), false).unwrap();
		let follower = tab();
		let (_run, mut notices) = start_follower(&net, follower.channels, 1, USER_VERSION);
		let mut read = count_later(&follower.senders);
		tokio::time::sleep(Duration::from_secs(300)).await;
		assert!(read.try_recv().is_err(), "the read still waits");
		assert!(notices.try_recv().is_err(), "nothing is reported");

		// The apply ends: the owner answers the question it was asked.
		drop(busy);
		post(&hello, &owner_ready(1));
		settle().await;
		assert_eq!(sent(&mut inbox).len(), 1, "the read, sent to the owner");
		post(
			&to_follower,
			&owner_frame(
				1,
				0,
				Msg::ReadReply {
					req: 0,
					result: Ok(ReadReply::Count(42)),
				},
			),
		);
		settle().await;
		assert_eq!(read.try_recv().unwrap(), Ok(ReadReply::Count(42)));
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn a_follower_that_joins_an_owner_trapped_in_its_apply_fails_what_waits_after_the_ceiling() {
	in_local(async {
		let net = Net::default();
		let scope = scope();
		// Trapped before the follower started: it never announces itself to it.
		let _lock = net.locks.try_acquire(scope.lock_name()).await.unwrap();
		let _busy = net.locks.try_acquire(&scope.busy_lock()).await.unwrap();
		let follower = tab();
		let (_run, mut notices) = start_follower(&net, follower.channels, 1, USER_VERSION);
		let begin = tokio::time::Instant::now();
		let read = tokio::time::timeout(Duration::from_secs(700), count_later(&follower.senders))
			.await
			.expect("the read is failed, not left waiting");
		assert_eq!(
			read.unwrap(),
			Err("the cache owner tab is not responding".to_owned())
		);
		assert_eq!(begin.elapsed().as_secs(), 600);
		assert!(notices.try_recv().is_ok(), "the tab is told");
		let begin = tokio::time::Instant::now();
		assert_eq!(
			count(&follower.senders).await,
			Err("the cache owner tab is not responding".to_owned())
		);
		assert_eq!(begin.elapsed().as_secs(), 0, "a new one is refused at once");
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn a_follower_asked_after_the_no_owner_limit_waits_for_an_owner_that_resyncs_unannounced() {
	in_local(async {
		let net = Net::default();
		let scope = scope();
		// An owner far into a long apply when the tab opens: it reads the follower's question only
		// between two chunks.
		let _lock = net.locks.try_acquire(scope.lock_name()).await.unwrap();
		let busy = net.locks.try_acquire(&scope.busy_lock()).await.unwrap();
		let hello = net.bus.open(&scope.hello_channel(), false).unwrap();
		let mut inbox = net.bus.open(&scope.owner_inbox(1), true).unwrap();
		let to_follower = net.bus.open(&scope.peer_inbox(PeerId(1)), false).unwrap();
		let follower = tab();
		let (_run, mut notices) = start_follower(&net, follower.channels, 1, USER_VERSION);
		tokio::time::sleep(Duration::from_secs(20)).await;
		let mut read = count_later(&follower.senders);
		settle().await;
		assert!(
			read.try_recv().is_err(),
			"past the no-owner limit, it asks the busy lock instead of refusing"
		);

		// Between two chunks the owner answers who owns, with its latest progress, and reports
		// again after each chunk, for twelve minutes in all.
		tokio::time::sleep(Duration::from_secs(10)).await;
		post(&hello, &owner_ready(1));
		post(
			&hello,
			&owner_frame(1, 1, progress_status(ProgressWire::Applying)),
		);
		settle().await;
		assert_eq!(sent(&mut inbox).len(), 1, "the read, sent to the owner");
		for seq in 2..14 {
			tokio::time::sleep(Duration::from_secs(60)).await;
			post(
				&hello,
				&owner_frame(1, seq, progress_status(ProgressWire::Applying)),
			);
		}
		settle().await;
		assert!(read.try_recv().is_err(), "the read still waits");

		drop(busy);
		post(
			&hello,
			&owner_frame(
				1,
				14,
				progress_status(ProgressWire::Finished { converged: true }),
			),
		);
		post(
			&to_follower,
			&owner_frame(
				1,
				0,
				Msg::ReadReply {
					req: 0,
					result: Ok(ReadReply::Count(42)),
				},
			),
		);
		settle().await;
		assert_eq!(read.try_recv().unwrap(), Ok(ReadReply::Count(42)));
		assert!(
			std::iter::from_fn(|| notices.try_recv().ok()).all(|notice| matches!(
				notice,
				WorkerNotice::Mirror(messages) if matches!(&messages[..], [StatusWire::Progress(_)])
			)),
			"no error is reported"
		);
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn a_hidden_owner_keeps_the_cache_while_its_state_resyncs_and_hands_it_over_once_done() {
	in_local(async {
		let net = Net::default();
		let _lock = net.locks.try_acquire(scope().lock_name()).await.unwrap();
		let local = tab();
		let owner = start_owner_on(
			&net,
			local.channels,
			1,
			None,
			watch::channel(PageState::Hidden).1,
		);
		let follower = tab();
		let (_run, _notices) = start_follower(&net, follower.channels, 1, USER_VERSION);
		let (added, _pinged) = add(&follower.senders, 0, ROOT).await;
		added.unwrap();
		owner.status.try_send(vec![progress()]).unwrap();

		tokio::time::sleep(Duration::from_secs(120)).await;
		assert!(
			!owner.task.is_finished(),
			"hidden, with a visible tab waiting, it keeps the cache for the resync"
		);

		owner.status.try_send(vec![finished()]).unwrap();
		settle().await;
		assert!(
			owner.task.is_finished(),
			"and hands it over once it is done"
		);
		handed_over(owner).await;
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn an_owner_hands_the_cache_over_from_the_back_forward_cache_even_while_its_state_resyncs() {
	in_local(async {
		let net = Net::default();
		let _lock = net.locks.try_acquire(scope().lock_name()).await.unwrap();
		let (page, page_watch) = watch::channel(PageState::Visible);
		let local = tab();
		let owner = start_owner_on(&net, local.channels, 1, None, page_watch);
		let follower = tab();
		let (_run, _notices) = start_follower(&net, follower.channels, 1, USER_VERSION);
		let (added, _pinged) = add(&follower.senders, 0, ROOT).await;
		added.unwrap();
		owner.status.try_send(vec![progress()]).unwrap();
		settle().await;

		page.send_replace(PageState::Cached);
		settle().await;
		assert!(owner.task.is_finished(), "frozen, it resyncs nothing");
		handed_over(owner).await;
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn a_follower_that_missed_the_owner_s_report_that_it_applies_waits_for_it() {
	in_local(async {
		let net = Net::default();
		let scope = scope();
		let _lock = net.locks.try_acquire(scope.lock_name()).await.unwrap();
		let hello = net.bus.open(&scope.hello_channel(), false).unwrap();
		let _inbox = net.bus.open(&scope.owner_inbox(1), true).unwrap();
		let follower = tab();
		let (_run, mut notices) = start_follower(&net, follower.channels, 1, USER_VERSION);
		settle().await;
		post(&hello, &owner_ready(1));
		settle().await;
		// It resyncs, and its report that it applies was dropped.
		let _busy = net.locks.try_acquire(&scope.busy_lock()).await.unwrap();
		let mut read = count_later(&follower.senders);
		tokio::time::sleep(Duration::from_secs(300)).await;
		assert!(read.try_recv().is_err(), "the read still waits");
		assert!(notices.try_recv().is_err(), "nothing is reported");
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn a_follower_s_registration_that_times_out_is_removed_from_the_owner() {
	in_local(async {
		let net = Net::default();
		let _lock = net.locks.try_acquire(scope().lock_name()).await.unwrap();
		// Its own tab keeps it running.
		let owner_tab = tab();
		let owner = start_owner(&net, owner_tab.channels, 1, None);
		let follower = tab();
		let (_run, _notices) = start_follower(&net, follower.channels, 1, USER_VERSION);
		settle().await;

		let begin = tokio::time::Instant::now();
		let (added, _) = add(&follower.senders, 0, SLOW).await;
		assert!(message(added.unwrap_err()).contains("no cache owner answered"));
		assert_eq!(begin.elapsed().as_secs(), 60);
		settle().await;
		assert!(
			owner.registered.borrow().is_empty(),
			"the owner does not keep it for nobody"
		);
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn a_registration_a_new_owner_refuses_ends_the_search() {
	in_local(async {
		let net = Net::default();
		let _lock = net.locks.try_acquire(scope().lock_name()).await.unwrap();
		let scope = scope();
		let hello = net.bus.open(&scope.hello_channel(), false).unwrap();
		let mut second = net.bus.open(&scope.owner_inbox(2), true).unwrap();
		let to_follower = net.bus.open(&scope.peer_inbox(PeerId(1)), false).unwrap();
		let follower = tab();
		let (_run, _notices) = start_follower(&net, follower.channels, 1, USER_VERSION);
		settle().await;
		post(&hello, &owner_ready(1));
		settle().await;
		let (ping, mut pinged) = unbounded_channel();
		let (ack, mut added) = oneshot::channel();
		follower
			.senders
			.control
			.send(CacheControlMessage::AddSyncRoot {
				key: RootKey::Dir(ROOT),
				registration_id: 0,
				listener: RootListener::Ping(ping),
				ack,
			})
			.unwrap();
		settle().await;
		post(
			&to_follower,
			&owner_frame(
				1,
				0,
				Msg::AddAck {
					reg: 0,
					result: Ok(()),
				},
			),
		);
		settle().await;
		assert!(matches!(added.try_recv(), Ok(Ok(()))));

		// The next owner finds the root gone.
		post(&hello, &owner_frame(1, 1, Msg::OwnerLeaving));
		post(&hello, &owner_ready(2));
		settle().await;
		assert_eq!(
			sent(&mut second),
			vec![Msg::Add {
				reg: 0,
				key: RootKey::Dir(ROOT).into(),
			}]
		);
		post(
			&to_follower,
			&owner_frame(
				2,
				0,
				Msg::AddAck {
					reg: 0,
					result: Err(AddErrorWire::InvalidSyncRoot {
						uuid: ROOT,
						message: "gone".to_owned(),
					}),
				},
			),
		);
		settle().await;
		while pinged.try_recv().is_ok() {}
		assert_eq!(
			pinged.try_recv(),
			Err(mpsc::error::TryRecvError::Disconnected),
			"terminal"
		);
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn a_purge_answer_from_an_owner_gone_already_is_taken() {
	in_local(async {
		let net = Net::default();
		let _lock = net.locks.try_acquire(scope().lock_name()).await.unwrap();
		let scope = scope();
		let hello = net.bus.open(&scope.hello_channel(), false).unwrap();
		let mut first = net.bus.open(&scope.owner_inbox(1), true).unwrap();
		let _second = net.bus.open(&scope.owner_inbox(2), true).unwrap();
		let follower = tab();
		let (_run, _notices) = start_follower(&net, follower.channels, 1, USER_VERSION);
		settle().await;
		post(&hello, &owner_ready(1));
		settle().await;
		let mut purged = purge(&follower.senders);
		settle().await;
		assert_eq!(purges_sent(&mut first), vec![0]);

		// One tab's post may overtake another's: the next owner is read announcing itself before
		// the answer of the one it took over from.
		post(&hello, &owner_ready(2));
		settle().await;
		post(&hello, &purge_answer(1, 1, 0));
		settle().await;
		assert!(matches!(purged.try_recv(), Ok(Ok(()))));
	})
	.await;
}

#[tokio::test(start_paused = true)]
async fn a_purge_answer_of_an_owner_before_the_follower_last_owned_is_not_taken() {
	in_local(async {
		let net = Net::default();
		let _lock = net.locks.try_acquire(scope().lock_name()).await.unwrap();
		let scope = scope();
		let hello = net.bus.open(&scope.hello_channel(), false).unwrap();
		let mut third = net.bus.open(&scope.owner_inbox(3), true).unwrap();
		let follower = tab();
		// This worker owned the cache under epoch 2, and followed under epoch 1 before that.
		let (_run, _notices) = start_follower_with(
			&net,
			follower.channels,
			1,
			USER_VERSION,
			Joining {
				page: visible(),
				left_epoch: Some(2),
				..Joining::default()
			},
		);
		settle().await;
		post(&hello, &owner_ready(3));
		settle().await;
		let mut purged = purge(&follower.senders);
		settle().await;
		assert_eq!(purges_sent(&mut third), vec![0]);

		// A late answer to the purge this worker asked of epoch 1, under the same request id.
		post(&hello, &purge_answer(1, 0, 0));
		settle().await;
		assert!(purged.try_recv().is_err(), "not this purge's answer");
		post(&hello, &purge_answer(3, 1, 0));
		settle().await;
		assert!(matches!(purged.try_recv(), Ok(Ok(()))));
	})
	.await;
}
