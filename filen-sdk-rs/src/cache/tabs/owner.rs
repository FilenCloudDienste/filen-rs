//! The owner: the worker that holds the cache DB serves its own tab, as a single tab would, and
//! every follower tab, by registering their roots and running their reads on the same channels
//! its own tab's handles use.
//!
//! [`OwnerSplice`] puts the owner between the handle side's channel ends and the cache state's.
//! Its own tab's messages pass through unchanged, while a follower's arrive as frames and go in
//! beside them: a registration gets a local id of its own and a ping listener whose pings, and
//! whose end, go back to the follower; a read joins the same read channel, so it is served by the
//! same select arms, a resync's included.
//!
//! The owner keeps the cache state alive for its followers after its own tab is done with it
//! (the tab's last handle dropped): it tells the tab's slot it is done then, so a local respawn
//! need not wait, and lets the state shut down once no follower holds a registration. An explicit
//! [`Client::flush_cache`](crate::auth::Client::flush_cache) ends it at once; the followers then
//! promote through the lock it releases.
//!
//! An owner whose page goes into the back/forward cache, or stays hidden while a follower needs
//! the cache and a visible tab waits for it, hands it over (see [`Handover::due`]): a hidden or
//! frozen tab's worker is throttled or suspended, which would stall every other tab. A hidden
//! owner keeps the cache while every other tab is hidden too, as the next owner would be just as
//! throttled, and while its state resyncs: a hand-over ends the resync, which the next owner
//! starts again from its listing, and the browser grants the lock in request order, so the next
//! owner may well be a hidden tab. Only the back/forward cache hands over mid-resync, as a frozen
//! owner resyncs nothing. It stops the state, which gives back its registrations and channel ends
//! (`CacheControlMessage::Yield`), and its tab goes on as a follower with its own searches'
//! registrations and the reads they still wait on. Its followers' registrations are dropped
//! quietly: they register them again with the next owner.
//!
//! While the state resyncs, the owner holds the busy lock (`Scope::busy_lock`): each chunk of the
//! resync's apply blocks its worker, which then answers no follower, and a follower that hears
//! nothing reads the lock before it calls the owner unresponsive or absent. Between chunks the
//! state reports that it applies, and lets the owner run: it relays the report, which tells the
//! followers the owner still makes progress, and answers what they asked meanwhile. A worker
//! granted the owner lock holds the busy lock as it opens the cache too (see [`opening_lock`]):
//! installing the pool and migrating the DB announce nothing, and may take longer than a
//! follower waits on no owner at all.
//!
//! A purge, from its own tab or a follower, stops the state the same way: once the state has
//! closed the DB, the owner deletes the pool's files, answers every purge waiting, and hands over
//! as above, so the tabs still using the cache go on with an empty one, which the next owner
//! resyncs. With nothing of its own tab's left to follow with, it is done instead.

use std::{
	collections::{HashMap, HashSet},
	mem,
	pin::pin,
};

use futures::{
	FutureExt, StreamExt,
	future::{LocalBoxFuture, OptionFuture},
	stream::{FuturesUnordered, LocalBoxStream, SelectAll},
};
use tokio::sync::{
	mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
	oneshot::{self, error::RecvError},
	watch,
};

use super::{
	HIDDEN_YIELD_AFTER, Instant, OWNER_HOLD, PING_COALESCE, PeerId, REMOTE_REGISTRATION_BASE,
	Scope,
	bus::{Bus, Port},
	follower::{CarriedEvict, CarriedReg, Carry},
	lifecycle::PageState,
	lock::{Locks, Wanted},
	wire::{AddErrorWire, ErrorWire, Frame, Msg, ProgressWire, StatusWire, decode, post},
};
use crate::{
	Error, ErrorKind,
	cache::{
		CacheControlMessage, CacheError, RootKey,
		handle::CacheMessage,
		search::{ReadReply, ReadTask},
		state::{
			PurgeAck, RemoveRegistrationAck, RootListener, RunExit, WorkerChannels, Yielded,
			YieldedChannels, YieldedRegistration,
		},
	},
	clock::LoopTimer,
};

/// The capacity of the status channel between the cache state and the owner, the same as the
/// spawner's channel behind it.
const STATUS_CAPACITY: usize = 100;

/// Who the owner is and what it talks over.
pub(super) struct OwnerIo<'a, B: Bus, L: Locks> {
	pub(super) scope: &'a Scope,
	pub(super) peer: PeerId,
	pub(super) epoch: u64,
	/// The DB schema version, which a follower must share.
	pub(super) user_version: i64,
	pub(super) bus: &'a B,
	pub(super) locks: &'a L,
	/// Every tab's channel.
	pub(super) hello: B::Port,
	/// This owner's inbox.
	pub(super) inbox: B::Port,
	/// The page's lifecycle, which decides when the owner hands over.
	pub(super) page: watch::Receiver<PageState>,
	/// The busy lock taken while the owner opened the cache (see [`opening_lock`]), let go once it
	/// has announced itself.
	pub(super) opening: Option<L::Guard>,
}

/// The busy lock (`Scope::busy_lock`) for a worker granted the owner lock to hold while it opens
/// the cache, before it can announce itself: a follower that heard no owner for its whole limit
/// then waits for it, as for an owner that resyncs unannounced, until the busy ceiling passes with
/// no progress. `None` if another context holds it, which tells the followers as much, or if the
/// locks fail, which costs the followers only that wait.
pub(super) async fn opening_lock<L: Locks>(locks: &L, scope: &Scope) -> Option<L::Guard> {
	match locks.try_acquire(&scope.busy_lock()).await {
		Ok(guard) => guard,
		Err(e) => {
			tracing::warn!("cannot tell the other tabs the cache is opening: {e}");
			None
		}
	}
}

/// How an owner ended.
pub(super) enum OwnerExit {
	/// The cache state shut down, or the owner handed over with its tab done with the cache.
	Done,
	/// It handed over: its tab goes on as a follower on `channels`, with what it carried.
	Yielded {
		channels: YieldedChannels,
		carry: Carry,
	},
}

/// The owner's ends between the handle side and the cache state (see the module docs).
pub(super) struct OwnerSplice {
	local_control: UnboundedReceiver<CacheControlMessage>,
	local_reads: UnboundedReceiver<ReadTask>,
	local_stop: watch::Receiver<bool>,
	status_in: tokio::sync::mpsc::Receiver<Vec<CacheMessage>>,
	status_out: tokio::sync::mpsc::Sender<Vec<CacheMessage>>,
	control: UnboundedSender<CacheControlMessage>,
	reads: UnboundedSender<ReadTask>,
	stop: watch::Sender<bool>,
}

impl OwnerSplice {
	/// Take the handle side's ends out of `channels`, leaving the cache state the owner's.
	pub(super) fn splice(channels: &mut WorkerChannels) -> Self {
		let (control, control_in) = unbounded_channel();
		let (reads, reads_in) = unbounded_channel();
		let (stop, stop_in) = watch::channel(false);
		let (status_tee, status_in) = tokio::sync::mpsc::channel(STATUS_CAPACITY);
		Self {
			local_control: mem::replace(&mut channels.control, control_in),
			local_reads: mem::replace(&mut channels.read_tasks, reads_in),
			local_stop: mem::replace(&mut channels.stop, stop_in),
			status_out: mem::replace(&mut channels.status, status_tee),
			status_in,
			control,
			reads,
			stop,
		}
	}

	/// Queue what a promoted follower carried ahead of anything its tab sends from here on: its
	/// registrations, under their own ids and with their own ping senders, and its unanswered
	/// reads. An eviction it was waiting on evicts the key (see [`evict_unknown`]): this DB's
	/// previous owner is the only one that knew the registration.
	pub(super) fn carry_in(&self, carry: Carry) {
		let Carry {
			regs,
			reads,
			evicts,
			purges,
		} = carry;
		// The caller deletes the cache for these before it opens the DB (see `role`).
		for ack in purges {
			let _ = ack.send(Err(Error::custom(
				ErrorKind::Internal,
				"a purge reached the cache owner after it opened the database",
			)));
		}
		for reg in regs {
			let _ = self.control.send(CacheControlMessage::AddSyncRoot {
				key: reg.key,
				registration_id: reg.id,
				listener: RootListener::Ping(reg.ping),
				// A registration acknowledged by the previous owner already: nobody waits.
				ack: reg.ack.unwrap_or_else(|| oneshot::channel().0),
			});
		}
		for read in reads {
			let _ = self.reads.send(read);
		}
		for CarriedEvict { id, key, ack } in evicts {
			evict_unknown(&self.control, key, id, ack);
		}
	}
}

/// Evict `key` for a registration `registration_id` the cache state never held, as one a follower
/// registered with an earlier owner: register it under that id for the eviction alone, so the
/// state evicts the subtree unless another registration keeps the root, as the earlier owner's
/// would have.
fn evict_unknown(
	control: &UnboundedSender<CacheControlMessage>,
	key: RootKey,
	registration_id: u64,
	ack: RemoveRegistrationAck,
) {
	let _ = control.send(CacheControlMessage::AddSyncRoot {
		key,
		registration_id,
		// Pings nobody: the registration ends with the next message.
		listener: RootListener::Ping(unbounded_channel().0),
		// A refused add leaves nothing to evict, which the removal then reports.
		ack: oneshot::channel().0,
	});
	let _ = control.send(CacheControlMessage::RemoveRegistration {
		key,
		registration_id,
		evict: true,
		ack: Some(ack),
	});
}

/// A registration the owner holds for a follower.
struct Remote {
	peer: PeerId,
	/// The follower's id for it.
	reg: u64,
	key: RootKey,
	/// Its add was acknowledged to the follower.
	acked: bool,
	/// Its listener was dropped before that: the end is sent after the ack.
	ended: bool,
}

struct Peer<P> {
	/// The follower's ids, to the owner's.
	regs: HashMap<u64, u64>,
	/// Removed before their add was seen: a late add is ignored.
	tombstones: HashSet<u64>,
	port: P,
	seq: u64,
}

/// Who waits on a purge.
enum PurgeWaiter {
	Local(PurgeAck),
	Remote { peer: PeerId, req: u64 },
}

/// A registration's ping listener's next note: a ping, or its end.
type Pings = SelectAll<LocalBoxStream<'static, (u64, bool)>>;

/// An answer the cache state gave for a follower, to relay.
enum Relay {
	Add {
		local: u64,
		result: Result<Result<(), Box<CacheError>>, RecvError>,
	},
	Evict {
		peer: PeerId,
		reg: u64,
		result: Result<Result<bool, Box<CacheError>>, RecvError>,
	},
	Read {
		peer: PeerId,
		req: u64,
		result: Result<Result<ReadReply, String>, RecvError>,
	},
}

/// The owner's bookkeeping of its followers.
struct Served<P> {
	epoch: u64,
	peer: PeerId,
	user_version: i64,
	peers: HashMap<PeerId, Peer<P>>,
	/// Followers known to be gone, whose late frames are ignored: one entry for each tab worker
	/// that left while this owner served, which bounds it.
	gone: HashSet<PeerId>,
	remotes: HashMap<u64, Remote>,
	next_local: u64,
	/// When each registration was last pinged, and when a held-back ping is due.
	last_ping: HashMap<u64, Instant>,
	due: HashMap<u64, Instant>,
	hello_seq: u64,
	/// The latest resync progress, replayed to a follower that asks who owns.
	last_progress: Option<StatusWire>,
	/// The channels into the cache state, while it serves anyone: dropped once neither this tab
	/// nor a follower needs it, which shuts it down.
	control: Option<UnboundedSender<CacheControlMessage>>,
	reads: Option<UnboundedSender<ReadTask>>,
	stop: Option<watch::Sender<bool>>,
	/// The purges asked for, answered once the state has stopped and the cache is deleted.
	purges: Vec<PurgeWaiter>,
}

impl<P: Port> Served<P> {
	/// Tell the state to stop its listing and yield.
	fn start_yield(&self) {
		if let Some(stop) = &self.stop {
			stop.send_replace(true);
		}
		if let Some(control) = &self.control {
			let _ = control.send(CacheControlMessage::Yield);
		}
	}

	fn frame(&self, seq: u64, body: Msg) -> Frame {
		Frame {
			from: self.peer.0,
			epoch: self.epoch,
			seq,
			body,
		}
	}

	fn announce(&mut self, hello: &P, body: Msg) {
		let frame = self.frame(self.hello_seq, body);
		self.hello_seq += 1;
		post(hello, &frame);
	}

	/// `OwnerReady`, then the latest progress for a follower that has none yet.
	fn ready(&mut self, hello: &P) {
		self.announce(
			hello,
			Msg::OwnerReady {
				user_version: self.user_version,
			},
		);
		if let Some(progress) = self.last_progress.clone() {
			self.announce(
				hello,
				Msg::Status {
					messages: vec![progress],
				},
			);
		}
	}

	fn send(&mut self, peer: PeerId, body: Msg) {
		let Some(state) = self.peers.get_mut(&peer) else {
			return;
		};
		let frame = Frame {
			from: self.peer.0,
			epoch: self.epoch,
			seq: state.seq,
			body,
		};
		state.seq += 1;
		post(&state.port, &frame);
	}

	/// Forget a registration of a follower, without telling the cache state.
	fn forget(&mut self, local: u64) -> Option<Remote> {
		let remote = self.remotes.remove(&local)?;
		if let Some(peer) = self.peers.get_mut(&remote.peer) {
			peer.regs.remove(&remote.reg);
		}
		self.last_ping.remove(&local);
		self.due.remove(&local);
		Some(remote)
	}

	/// Remove a registration of a follower from the cache state, keeping its subtree.
	fn remove(&mut self, local: u64) {
		if let Some(remote) = self.forget(local)
			&& let Some(control) = &self.control
		{
			let _ = control.send(CacheControlMessage::RemoveRegistration {
				key: remote.key,
				registration_id: local,
				evict: false,
				ack: None,
			});
		}
	}

	/// Serve a new follower, answering on `port`, starting with the frames it sent while its peer
	/// lock was checked.
	fn admit(
		&mut self,
		peer: PeerId,
		port: P,
		queued: Vec<Msg>,
		pings: &mut Pings,
		relays: &mut Relays<'_>,
	) {
		self.peers.insert(
			peer,
			Peer {
				regs: HashMap::new(),
				tombstones: HashSet::new(),
				port,
				seq: 0,
			},
		);
		for body in queued {
			self.handle(peer, body, pings, relays);
		}
	}

	/// A follower is gone: drop its registrations and ignore it from here on.
	fn drop_peer(&mut self, peer: PeerId) {
		self.gone.insert(peer);
		let Some(state) = self.peers.remove(&peer) else {
			return;
		};
		for local in state.regs.into_values() {
			// Its entry still points at the peer removed above, which `forget` tolerates.
			self.remove(local);
		}
	}

	fn handle(&mut self, peer: PeerId, body: Msg, pings: &mut Pings, relays: &mut Relays<'_>) {
		match body {
			// The state is shutting down. Left unanswered, the follower sends them again to the
			// next owner, once this one has said it is leaving.
			Msg::Add { .. } | Msg::Evict { .. } | Msg::Read { .. } if self.control.is_none() => {}
			Msg::Add { reg, key } => self.add(peer, reg, key.into(), pings, relays),
			Msg::Remove { reg } => {
				let Some(state) = self.peers.get_mut(&peer) else {
					return;
				};
				match state.regs.get(&reg).copied() {
					Some(local) => self.remove(local),
					None => {
						state.tombstones.insert(reg);
					}
				}
			}
			Msg::Evict { reg, key } => {
				let local = self
					.peers
					.get(&peer)
					.and_then(|state| state.regs.get(&reg).copied());
				let (ack, answer) = oneshot::channel();
				match local.and_then(|local| Some((local, self.forget(local)?))) {
					Some((local, remote)) => {
						if let Some(control) = &self.control {
							let _ = control.send(CacheControlMessage::RemoveRegistration {
								key: remote.key,
								registration_id: local,
								evict: true,
								ack: Some(ack),
							});
						}
					}
					// Registered with an earlier owner, or its add is still on its way.
					None => {
						if let Some(state) = self.peers.get_mut(&peer) {
							state.tombstones.insert(reg);
						}
						let local = self.next_local;
						self.next_local += 1;
						if let Some(control) = &self.control {
							evict_unknown(control, key.into(), local, ack);
						}
					}
				}
				relays.push(
					answer
						.map(move |result| Relay::Evict { peer, reg, result })
						.boxed_local(),
				);
			}
			Msg::Read { req, request } => {
				let (reply, answer) = oneshot::channel();
				if let Some(reads) = &self.reads {
					let _ = reads.send(ReadTask::new(request, reply));
				}
				relays.push(
					answer
						.map(move |result| Relay::Read { peer, req, result })
						.boxed_local(),
				);
			}
			// Taken even while the state shuts down: it is deleted once the state is gone.
			Msg::Purge { req } => self.purges.push(PurgeWaiter::Remote { peer, req }),
			Msg::Bye => self.drop_peer(peer),
			// Not addressed to an owner's inbox.
			Msg::WhoOwns
			| Msg::AddAck { .. }
			| Msg::EvictAck { .. }
			| Msg::ReadReply { .. }
			| Msg::PurgeAck { .. }
			| Msg::Ping { .. }
			| Msg::RegistrationEnded { .. }
			| Msg::OwnerReady { .. }
			| Msg::OwnerLeaving
			| Msg::Status { .. } => {}
		}
	}

	fn add(
		&mut self,
		peer: PeerId,
		reg: u64,
		key: RootKey,
		pings: &mut Pings,
		relays: &mut Relays<'_>,
	) {
		let Some(state) = self.peers.get_mut(&peer) else {
			return;
		};
		// The add a tombstone waits for comes once per owner, so it is spent.
		if state.tombstones.remove(&reg) {
			return;
		}
		if let Some(local) = state.regs.get(&reg) {
			// A repeat: answer it again once it is answered at all.
			if self.remotes.get(local).is_some_and(|remote| remote.acked) {
				self.send(
					peer,
					Msg::AddAck {
						reg,
						result: Ok(()),
					},
				);
			}
			return;
		}
		// Not while the state shuts down (see `handle`).
		let Some(control) = &self.control else {
			return;
		};
		let local = self.next_local;
		self.next_local += 1;
		let (ping, pinged) = unbounded_channel();
		let (ack, answer) = oneshot::channel();
		if control
			.send(CacheControlMessage::AddSyncRoot {
				key,
				registration_id: local,
				listener: RootListener::Ping(ping),
				ack,
			})
			.is_err()
		{
			// The cache state is gone, and the owner with it.
			return;
		}
		self.remotes.insert(
			local,
			Remote {
				peer,
				reg,
				key,
				acked: false,
				ended: false,
			},
		);
		if let Some(state) = self.peers.get_mut(&peer) {
			state.regs.insert(reg, local);
		}
		pings.push(ping_stream(local, pinged));
		relays.push(
			answer
				.map(move |result| Relay::Add { local, result })
				.boxed_local(),
		);
	}

	fn relay(&mut self, relay: Relay) {
		match relay {
			Relay::Add { local, result } => {
				// The cache state is gone otherwise, and the follower re-adds with the next owner.
				let Ok(result) = result else {
					return;
				};
				let Some(remote) = self.remotes.get_mut(&local) else {
					return;
				};
				let (peer, reg) = (remote.peer, remote.reg);
				match result {
					Ok(()) => {
						remote.acked = true;
						let ended = remote.ended;
						self.send(
							peer,
							Msg::AddAck {
								reg,
								result: Ok(()),
							},
						);
						if ended {
							self.forget(local);
							self.send(peer, Msg::RegistrationEnded { reg });
						}
					}
					Err(error) => {
						self.forget(local);
						self.send(
							peer,
							Msg::AddAck {
								reg,
								result: Err(AddErrorWire::from_cache_error(&error)),
							},
						);
					}
				}
			}
			Relay::Evict { peer, reg, result } => {
				if let Ok(result) = result {
					self.send(
						peer,
						Msg::EvictAck {
							reg,
							result: result.map_err(|e| e.to_string()),
						},
					);
				}
			}
			Relay::Read { peer, req, result } => {
				if let Ok(result) = result {
					self.send(peer, Msg::ReadReply { req, result });
				}
			}
		}
	}

	fn pinged(&mut self, local: u64, now: Instant) {
		let Some(remote) = self.remotes.get(&local) else {
			return;
		};
		let (peer, reg) = (remote.peer, remote.reg);
		match self.last_ping.get(&local) {
			Some(last) if now < *last + PING_COALESCE => {
				self.due.insert(local, *last + PING_COALESCE);
			}
			_ => {
				self.last_ping.insert(local, now);
				self.send(peer, Msg::Ping { reg });
			}
		}
	}

	fn ended(&mut self, local: u64) {
		let Some(remote) = self.remotes.get_mut(&local) else {
			return;
		};
		if !remote.acked {
			remote.ended = true;
			return;
		}
		let (peer, reg) = (remote.peer, remote.reg);
		self.forget(local);
		self.send(peer, Msg::RegistrationEnded { reg });
	}

	/// Answer every purge waiting with `result`, a follower's on the hello channel (see
	/// [`Msg::PurgeAck`]).
	fn answer_purges(&mut self, hello: &P, result: &Result<(), ErrorWire>) {
		for waiter in mem::take(&mut self.purges) {
			match waiter {
				PurgeWaiter::Local(ack) => {
					let _ = ack.send(result.clone().map_err(ErrorWire::into_error));
				}
				PurgeWaiter::Remote { peer, req } => self.announce(
					hello,
					Msg::PurgeAck {
						peer: peer.0,
						req,
						result: result.clone(),
					},
				),
			}
		}
	}

	fn flush_due(&mut self, now: Instant) {
		let due: Vec<u64> = self
			.due
			.iter()
			.filter(|(_, at)| **at <= now)
			.map(|(local, _)| *local)
			.collect();
		for local in due {
			self.due.remove(&local);
			if let Some(remote) = self.remotes.get(&local) {
				let (peer, reg) = (remote.peer, remote.reg);
				self.last_ping.insert(local, now);
				self.send(peer, Msg::Ping { reg });
			}
		}
	}
}

type Relays<'a> = FuturesUnordered<LocalBoxFuture<'a, Relay>>;

/// The checks of new followers' peer locks: free means the follower is gone.
type PeerChecks<'a, L> =
	FuturesUnordered<LocalBoxFuture<'a, (PeerId, Result<Option<<L as Locks>::Guard>, Error>)>>;

/// Resolve once the follower `from` is gone, which its peer lock `name` being granted says.
fn watch_peer<L: Locks>(locks: &L, name: String, from: PeerId) -> LocalBoxFuture<'_, PeerId> {
	async move {
		match locks.acquire(&name).await {
			// Released in the same breath: the grant only says it died.
			Ok(_released) => {}
			Err(e) => {
				tracing::warn!("cannot watch cache follower {from:?}: {e}");
				std::future::pending::<()>().await;
			}
		}
		from
	}
	.boxed_local()
}

/// When the owner hands the cache over (see the module docs).
struct Handover {
	page: PageState,
	/// Since when the page is in its current state.
	since: Instant,
	/// Since when this worker owns the cache: it holds on to it for [`OWNER_HOLD`] at least, so
	/// tabs that take turns in the foreground do not pass it back and forth, restarting a resync
	/// each time.
	owned_since: Instant,
	/// This tab's registrations with a callback, which another tab cannot serve: while there is
	/// one, the owner never hands over. One the state ended on its own (a root deleted
	/// server-side) is still counted, which only keeps the cache here.
	callbacks: HashSet<u64>,
	/// Not before then from a hidden page: no visible tab waited for the cache when it was last
	/// due. Handed to a hidden tab, the cache would be just as throttled there, and handed to
	/// nobody (a follower whose page is in the back/forward cache withdraws its request), the lock
	/// would come straight back to this worker as a new owner.
	deferred: Option<Instant>,
}

impl Handover {
	fn new(page: PageState, now: Instant) -> Self {
		Self {
			page,
			since: now,
			owned_since: now,
			callbacks: HashSet::new(),
			deferred: None,
		}
	}

	fn page(&mut self, page: PageState, now: Instant) {
		if page != self.page {
			self.page = page;
			self.since = now;
			self.deferred = None;
		}
	}

	/// Whether the hand-over that is due waits on a visible tab waiting for the cache (a follower
	/// holding its [visible lock](Scope::visible_lock)): from a hidden page it does, from the
	/// back/forward cache it does not, as a frozen owner would stall a tab that queues later.
	fn needs_a_taker(&self) -> bool {
		self.page == PageState::Hidden
	}

	/// No visible tab waited for the cache when the hand-over was due: look again in
	/// [`HIDDEN_YIELD_AFTER`].
	fn defer(&mut self, now: Instant) {
		self.deferred = Some(now + HIDDEN_YIELD_AFTER);
	}

	/// Note a message of this tab's on its way to the state.
	fn local(&mut self, message: &CacheControlMessage) {
		match message {
			CacheControlMessage::AddSyncRoot {
				registration_id,
				listener: RootListener::Events(_),
				..
			} => {
				self.callbacks.insert(*registration_id);
			}
			CacheControlMessage::RemoveRegistration {
				registration_id, ..
			} => {
				self.callbacks.remove(registration_id);
			}
			CacheControlMessage::AddSyncRoot {
				listener: RootListener::Ping(_),
				..
			}
			| CacheControlMessage::Shutdown
			| CacheControlMessage::Yield
			| CacheControlMessage::Purge { .. } => {}
		}
	}

	/// When to hand over, if nothing changes: at once from the back/forward cache, where the page
	/// is frozen; and from a hidden page once it has been hidden for [`HIDDEN_YIELD_AFTER`], and
	/// the cache owned for [`OWNER_HOLD`], while a follower uses the cache and the state is not
	/// `resyncing`, if a visible tab waits for it then (see [`Self::needs_a_taker`]). A visible
	/// page keeps it.
	fn due(&self, followers: bool, resyncing: bool) -> Option<Instant> {
		if !self.callbacks.is_empty() {
			return None;
		}
		match self.page {
			PageState::Cached => Some(self.since),
			PageState::Hidden if followers && !resyncing => {
				let due = (self.since + HIDDEN_YIELD_AFTER).max(self.owned_since + OWNER_HOLD);
				Some(self.deferred.map_or(due, |deferred| due.max(deferred)))
			}
			PageState::Hidden | PageState::Visible => None,
		}
	}
}

/// What a state that yielded hands this tab as a follower: the handle side's ends back in its
/// channels, and its own registrations and unanswered reads to carry. A follower's registrations
/// are dropped (their peers register them with the next owner), and so are the reads whose asker
/// is gone, a follower's among them, as the owner that would relay their replies has stopped.
fn hand_back(
	yielded: Yielded,
	local_control: UnboundedReceiver<CacheControlMessage>,
	local_reads: UnboundedReceiver<ReadTask>,
	local_stop: watch::Receiver<bool>,
	status_out: tokio::sync::mpsc::Sender<Vec<CacheMessage>>,
) -> OwnerExit {
	let Yielded {
		mut channels,
		registrations,
	} = yielded;
	channels.control = local_control;
	channels.stop = local_stop;
	channels.status = status_out;
	let mut unserved = mem::replace(&mut channels.read_tasks, local_reads);
	let mut carry = Carry::default();
	for YieldedRegistration {
		key,
		registration_id,
		listener,
	} in registrations
	{
		if registration_id >= REMOTE_REGISTRATION_BASE {
			continue;
		}
		match listener {
			RootListener::Ping(ping) => carry.regs.push(CarriedReg {
				id: registration_id,
				key,
				ping,
				// Acknowledged: the state answers each add before it reads the next message.
				ack: None,
			}),
			// Never handed over with one (see `Handover::callbacks`).
			RootListener::Events(_) => tracing::warn!(
				"dropping sync root callback {registration_id} as the cache moves to another tab"
			),
		}
	}
	while let Ok(task) = unserved.try_recv() {
		let (request, reply) = task.into_parts();
		if !reply.is_closed() {
			carry.reads.push(ReadTask::new(request, reply));
		}
	}
	OwnerExit::Yielded { channels, carry }
}

fn ping_stream(
	local: u64,
	mut pinged: UnboundedReceiver<()>,
) -> LocalBoxStream<'static, (u64, bool)> {
	futures::stream::poll_fn(move |cx| pinged.poll_recv(cx))
		.map(move |()| (local, true))
		.chain(futures::stream::once(async move { (local, false) }))
		.boxed_local()
}

/// Serve this tab and the followers until the cache state behind `splice` ends (`cache_run`,
/// which runs it), then announce the owner is leaving. `on_local_done` runs once this tab's
/// handles are all gone while followers still hold registrations, when the state outlives them.
/// The owner hands over as its page says, or after a purge, which `purge` carries out once the
/// state has closed the DB (see the module docs), and returns what its tab then follows with.
pub(super) async fn run_owner<B: Bus, L: Locks>(
	io: OwnerIo<'_, B, L>,
	splice: OwnerSplice,
	cache_run: impl Future<Output = RunExit>,
	on_local_done: impl FnOnce(),
	purge: impl FnOnce() -> Result<(), Error>,
) -> OwnerExit {
	let OwnerIo {
		scope,
		peer,
		epoch,
		user_version,
		bus,
		locks,
		mut hello,
		mut inbox,
		mut page,
		opening,
	} = io;
	let OwnerSplice {
		mut local_control,
		mut local_reads,
		mut local_stop,
		mut status_in,
		status_out,
		control,
		reads,
		stop,
	} = splice;
	let mut served = Served::<B::Port> {
		epoch,
		peer,
		user_version,
		peers: HashMap::new(),
		gone: HashSet::new(),
		remotes: HashMap::new(),
		next_local: REMOTE_REGISTRATION_BASE,
		last_ping: HashMap::new(),
		due: HashMap::new(),
		hello_seq: 0,
		last_progress: None,
		control: Some(control),
		reads: Some(reads),
		stop: Some(stop),
		purges: Vec::new(),
	};
	let mut on_local_done = Some(on_local_done);
	let mut pings = Pings::new();
	let mut relays = Relays::new();
	let mut watches: FuturesUnordered<LocalBoxFuture<'_, PeerId>> = FuturesUnordered::new();
	// Followers whose first frames arrived while their peer lock is checked, with those frames.
	let mut admitting: HashMap<PeerId, Vec<Msg>> = HashMap::new();
	let mut checks: PeerChecks<'_, L> = FuturesUnordered::new();
	let (mut local_open, mut reads_open, mut stop_open, mut status_open) = (true, true, true, true);
	// A listening port's inbox stays open while the port lives; these only guard against a spin.
	let (mut inbox_open, mut hello_open) = (true, true);
	let mut page_open = true;
	let mut handover = Handover::new(*page.borrow_and_update(), Instant::now());
	// Whether a visible tab waits for the cache, asked once a hand-over from a hidden page is due.
	let mut taker: Option<LocalBoxFuture<'_, Result<bool, Error>>> = None;
	// Set once the state is told to yield: from then on this tab's messages wait for the follower
	// it becomes, and the followers' for the next owner.
	let mut yielding = false;
	// The busy lock, held from a resync's start to its end, for a follower to read while the apply
	// blocks this worker. Taken during the listing, which leaves the worker time to be granted it.
	let busy_lock = scope.busy_lock();
	// Whether the state resyncs, by its latest progress report: the busy lock is wanted then, and
	// a hidden page keeps the cache.
	let mut resyncing = false;
	let take_busy = || {
		async {
			locks
				.acquire(&busy_lock)
				.await
				.inspect_err(|e| tracing::warn!("cannot tell the other tabs a resync runs: {e}"))
				.ok()
		}
		.boxed_local()
	};
	let mut busy = Wanted::Not;
	let mut cache_run = pin!(cache_run);

	served.ready(&hello);
	// Announced: the followers wait on the owner from here on, and the state's resync takes the
	// busy lock itself.
	drop(opening);
	let mut due_timer = LoopTimer::default();
	let mut yield_timer = LoopTimer::default();
	let exit = loop {
		let next_due = served.due.values().min().copied();
		let yield_due = (!yielding && taker.is_none() && served.control.is_some())
			.then(|| handover.due(!served.peers.is_empty(), resyncing))
			.flatten();
		tokio::select! {
			biased;
			exit = &mut cache_run => break exit,
			message = local_control.recv(), if local_open && !yielding => match message {
				Some(CacheControlMessage::Purge { ack }) => served.purges.push(PurgeWaiter::Local(ack)),
				Some(message) => {
					handover.local(&message);
					if let Some(control) = &served.control {
						let _ = control.send(message);
					}
				}
				None => local_open = false,
			},
			task = local_reads.recv(), if reads_open && !yielding => match task {
				Some(task) => {
					if let Some(reads) = &served.reads {
						let _ = reads.send(task);
					}
				}
				None => reads_open = false,
			},
			changed = local_stop.changed(), if stop_open && !yielding => match changed {
				// An explicit stop (a flush) ends the state's listing now, followers or not.
				Ok(()) => {
					if *local_stop.borrow_and_update()
						&& let Some(stop) = &served.stop
					{
						stop.send_replace(true);
					}
				}
				// The tab's handles are gone; the control channel says so too.
				Err(_) => stop_open = false,
			},
			batch = status_in.recv(), if status_open => match batch {
				Some(batch) => {
					let messages: Vec<StatusWire> = batch.iter().map(StatusWire::from).collect();
					if let Some(progress) = messages
						.iter()
						.rev()
						.find(|message| matches!(message, StatusWire::Progress(_)))
					{
						served.last_progress = Some(progress.clone());
						if let StatusWire::Progress(progress) = progress {
							resyncing = match progress {
								ProgressWire::Started { .. }
								| ProgressWire::Listing { .. }
								| ProgressWire::Applying => true,
								ProgressWire::Finished { .. } => false,
							};
							busy.set(resyncing, take_busy);
						}
					}
					if !messages.is_empty() {
						served.announce(&hello, Msg::Status { messages });
					}
					// Lossy, like the state's own sends to it.
					let _ = status_out.try_send(batch);
				}
				None => status_open = false,
			},
			// Left unread while yielding: a follower sends it all again to the next owner.
			bytes = inbox.inbox().recv(), if inbox_open && !yielding => {
				let Some(bytes) = bytes else {
					inbox_open = false;
					continue;
				};
				let Ok(frame) = decode(&bytes) else {
					tracing::debug!("ignoring an undecodable frame on the cache owner's inbox");
					continue;
				};
				if frame.epoch != epoch {
					continue;
				}
				let from = PeerId(frame.from);
				if served.gone.contains(&from) {
					continue;
				}
				if let Some(queued) = admitting.get_mut(&from) {
					queued.push(frame.body);
				} else if served.peers.contains_key(&from) {
					served.handle(from, frame.body, &mut pings, &mut relays);
				} else {
					// A follower holds its peer lock from before its first frame, so a free one
					// means it is gone already. Checked beside the other arms, as on the web it is
					// a round trip through the browser, and the follower's frames wait for it.
					admitting.insert(from, vec![frame.body]);
					let name = scope.peer_lock(from);
					checks.push(async move { (from, locks.try_acquire(&name).await) }.boxed_local());
				}
			},
			bytes = hello.inbox().recv(), if hello_open && !yielding => match bytes.map(|bytes| decode(&bytes)) {
				Some(Ok(Frame { body: Msg::WhoOwns, .. })) => served.ready(&hello),
				Some(_) => {}
				None => hello_open = false,
			},
			Some((local, live)) = pings.next(), if !pings.is_empty() => {
				if live {
					served.pinged(local, Instant::now());
				} else {
					served.ended(local);
				}
			},
			Some(relay) = relays.next(), if !relays.is_empty() => served.relay(relay),
			Some(gone) = watches.next(), if !watches.is_empty() => served.drop_peer(gone),
			// Like the inbox, left alone while yielding.
			Some((from, checked)) = checks.next(), if !checks.is_empty() && !yielding => {
				let queued = admitting.remove(&from).unwrap_or_default();
				let live = match checked {
					Ok(Some(_released)) => false,
					Ok(None) => {
						watches.push(watch_peer(locks, scope.peer_lock(from), from));
						true
					}
					Err(e) => {
						tracing::warn!("cannot watch cache follower {from:?}: {e}");
						true
					}
				};
				if !live {
					served.gone.insert(from);
				} else {
					match bus.open(&scope.peer_inbox(from), false) {
						Ok(port) => served.admit(from, port, queued, &mut pings, &mut relays),
						Err(e) => tracing::warn!("cannot answer cache follower {from:?}: {e}"),
					}
				}
			},
			() = due_timer.until(next_due) => served.flush_due(Instant::now()),
			Some(guard) = OptionFuture::from(busy.taking()), if busy.is_taking() => busy.granted(guard),
			changed = page.changed(), if page_open => match changed {
				Ok(()) => {
					handover.page(*page.borrow_and_update(), Instant::now());
					// Asked for the page it was in.
					taker = None;
				}
				Err(_) => page_open = false,
			},
			() = yield_timer.until(yield_due) => {
				if handover.needs_a_taker() {
					let visible = scope.visible_prefix();
					taker = Some(async move { locks.is_held_under(&visible).await }.boxed_local());
				} else {
					yielding = true;
					served.start_yield();
				}
			},
			Some(visible) = OptionFuture::from(taker.as_mut()), if taker.is_some() => {
				taker = None;
				let visible = visible.unwrap_or_else(|e| {
					tracing::warn!("cannot tell whether a visible tab waits for the cache: {e}");
					true
				});
				// A resync that started while the locks were asked keeps the cache here: the
				// hand-over is due again once it is done.
				if !visible {
					handover.defer(Instant::now());
				} else if !yielding && served.control.is_some() && !resyncing {
					yielding = true;
					served.start_yield();
				}
			},
		}
		// The state closes the DB as it yields; one shutting down already closes it all the same.
		if !served.purges.is_empty() && !yielding {
			yielding = true;
			served.start_yield();
		}
		if !local_open && !yielding && served.control.is_some() {
			if served.remotes.is_empty() {
				// Nobody needs the state any more: let it shut down.
				served.control = None;
				served.reads = None;
				served.stop = None;
			} else if let Some(done) = on_local_done.take() {
				done();
			}
		}
	};
	// The state is gone, and the DB closed with it: delete it before a follower can promote.
	let purged = !served.purges.is_empty();
	if purged {
		let result = purge().map_err(|e| {
			tracing::error!("{e}");
			ErrorWire::from(&e)
		});
		served.answer_purges(&hello, &result);
	}
	served.announce(&hello, Msg::OwnerLeaving);
	// Before the yielded reads are sorted: a follower's read is one whose asker went with these.
	drop(relays);
	match exit {
		RunExit::Done => OwnerExit::Done,
		// This tab's handles went while the owner served its followers: nobody is left to follow.
		RunExit::Yielded(_) if !local_open => OwnerExit::Done,
		RunExit::Yielded(yielded) => {
			match hand_back(yielded, local_control, local_reads, local_stop, status_out) {
				// A tab that purged and uses the cache no more would follow only to open a new DB
				// as the next owner, for nobody.
				OwnerExit::Yielded { channels, carry }
					if purged
						&& carry.is_empty()
						&& channels.control.is_empty()
						&& channels.read_tasks.is_empty() =>
				{
					OwnerExit::Done
				}
				exit => exit,
			}
		}
	}
}
