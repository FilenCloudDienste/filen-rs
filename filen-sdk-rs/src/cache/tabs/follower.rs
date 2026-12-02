//! The follower: a tab whose worker does not hold the cache DB serves its handles by forwarding to
//! the owner tab.
//!
//! It reads the same channel ends a cache state would. A search's registration (a dir root with a
//! ping listener) is forwarded and its acknowledgement and pings relayed back; a search read is
//! forwarded and its reply relayed, and so is a purge. Everything else a handle can send is
//! answered here, as a tab that does not hold the DB can (see each arm); a catch-up request is
//! left unanswered, as only the native sync engine sends one. Correctness never rests on message
//! order: on every owner change, and on a gap in the owner's frames, the follower re-sends what it
//! still waits on and pings every registration once, which makes its searches re-read.
//!
//! A follower queues for the owner lock for as long as it runs, but while its page is in the
//! back/forward cache: a frozen page could not serve the cache it were granted. Once the page is
//! shown again it queues again, and asks who owns, as it may have missed the owner's frames.
//!
//! While its page is visible, it also holds a lock of its own (`Scope::visible_lock`), which tells
//! a hidden owner that a visible tab waits for the cache: a hidden owner hands the cache over only
//! then, as a hidden tab would be just as throttled. The browser grants the owner lock in request
//! order, so a hidden follower that queued first may still be the one that gets it.
//!
//! An owner that resyncs blocks its worker for each chunk of the apply, so a question about its
//! liveness may go unanswered for that long. While it reports that it applies, or holds its busy
//! lock (`Scope::busy_lock`), the follower waits for it instead of calling it unresponsive or
//! absent, but only until [`BUSY_CEILING`] passes with no sign of progress from it: each report it
//! relays between chunks, and each answer, is one. A purge waits for its answer that long too,
//! counted from when it was asked, even on an owner that answers nothing, for which every other
//! request fails sooner; then it fails as well, and the mark it left carries it out later.

use std::collections::HashMap;

use futures::{
	FutureExt,
	future::{LocalBoxFuture, OptionFuture},
};
use tokio::sync::{mpsc::UnboundedSender, oneshot, watch};

use super::{
	ADD_REMOTE_TIMEOUT, BUSY_CEILING, Instant, LIVENESS_AFTER, LIVENESS_WAIT, NO_OWNER_LIMIT,
	PeerId, Scope, WorkerNotice,
	bus::{Bus, Port},
	lifecycle::PageState,
	lock::{Locks, Wanted},
	wire::{
		DecodeError, ErrorWire, Frame, Msg, ProgressWire, Sender, StatusWire, decode, post, refused,
	},
};
use crate::{
	Error, ErrorKind,
	cache::{
		CacheControlMessage, CacheError, RootKey,
		search::{ReadReply, ReadRequest, ReadTask},
		state::{
			AddSyncRootAck, CacheThreadEvent, PurgeAck, RemoveRegistrationAck, RootListener,
			WorkerChannels,
		},
	},
	clock::LoopTimer,
};

const INCOMPATIBLE: &str = "another tab runs a different app version; reload it";
const UNRESPONSIVE: &str = "the cache owner tab is not responding";
const NO_OWNER: &str = "no tab could open the cache database; reload the page";
const NO_ANSWER: &str = "no cache owner answered";
const NOT_FORWARDABLE: &str =
	"sync root callbacks are available only in the tab that holds the cache database";

/// Who the follower is and what it talks over.
pub(super) struct FollowerIo<'a, B: Bus, L: Locks> {
	pub(super) scope: &'a Scope,
	pub(super) peer: PeerId,
	/// The DB schema version, which the owner must share.
	pub(super) user_version: i64,
	pub(super) bus: &'a B,
	pub(super) locks: &'a L,
	/// Every tab's channel.
	pub(super) hello: B::Port,
	/// This follower's inbox.
	pub(super) inbox: B::Port,
	pub(super) notices: &'a UnboundedSender<WorkerNotice>,
	/// The page's lifecycle, which decides whether the follower queues for the owner lock, and
	/// whether it holds its visible lock.
	pub(super) page: watch::Receiver<PageState>,
	/// The epoch this worker owned the cache under, when it handed it over: frames of that epoch
	/// or an older one are not a new owner's.
	pub(super) left_epoch: Option<u64>,
	/// Whether the worker was spawned to purge, and opens no DB: it leaves once its purge is
	/// answered, rather than queue on for the owner lock with nothing to serve.
	pub(super) spawned_to_purge: bool,
}

pub(super) enum FollowerExit<G> {
	/// The tab is done with the cache, or flushed it.
	Left,
	/// The follower holds the owner lock now: open the DB and serve, starting with what it
	/// carried.
	Promoted { guard: G, carry: Carry },
}

/// What a promoted follower hands its owner, and an owner that handed over its follower:
/// everything its tab still has registered or waits on.
#[derive(Default)]
pub(super) struct Carry {
	pub(super) regs: Vec<CarriedReg>,
	pub(super) reads: Vec<ReadTask>,
	pub(super) evicts: Vec<CarriedEvict>,
	/// Purges no owner answered yet: the worker that takes them on deletes the cache before it
	/// opens it.
	pub(super) purges: Vec<PurgeAck>,
}

impl Carry {
	/// Whether the tab has nothing registered and waits on nothing.
	pub(super) fn is_empty(&self) -> bool {
		self.regs.is_empty()
			&& self.reads.is_empty()
			&& self.evicts.is_empty()
			&& self.purges.is_empty()
	}
}

pub(super) struct CarriedReg {
	pub(super) id: u64,
	pub(super) key: RootKey,
	pub(super) ping: UnboundedSender<()>,
	/// `None` once the previous owner acknowledged it.
	pub(super) ack: Option<AddSyncRootAck>,
}

/// An eviction no owner answered yet: `id` is gone from the registrations, so the owner that
/// takes it may never have held it, and evicts `key` instead.
pub(super) struct CarriedEvict {
	pub(super) id: u64,
	pub(super) key: RootKey,
	pub(super) ack: RemoveRegistrationAck,
}

struct Reg {
	key: RootKey,
	ping: UnboundedSender<()>,
	/// The registration's acknowledgement, and since when it waits.
	ack: Option<(AddSyncRootAck, Instant)>,
}

struct PendingEvict {
	key: RootKey,
	ack: RemoveRegistrationAck,
	since: Instant,
}

struct PendingPurge {
	ack: PurgeAck,
	since: Instant,
}

struct PendingRead {
	request: ReadRequest,
	reply: oneshot::Sender<Result<ReadReply, String>>,
	since: Instant,
}

/// The owner as this follower knows it.
struct Owner<P> {
	epoch: u64,
	/// Its inbox, posted on only.
	port: P,
	seq: u64,
	/// The seq the next frame on this follower's inbox should carry.
	next_seq: u64,
}

struct Follower<'a, P> {
	peer: PeerId,
	user_version: i64,
	notices: &'a UnboundedSender<WorkerNotice>,
	owner: Option<Owner<P>>,
	/// The highest owner epoch seen: an older owner's frames are ignored.
	last_epoch: Option<u64>,
	/// The epoch this worker owned the cache under before it followed again: owners up to it
	/// answered the requests of an earlier follower on this worker, whose ids this one reuses.
	left_epoch: Option<u64>,
	/// Since when there is no owner, and whether what waited on one was failed for it.
	no_owner: (Instant, bool),
	/// When the owner last proved alive, and when a question about it must be answered by.
	alive_at: Instant,
	probe: Option<Instant>,
	unresponsive: bool,
	/// Since when the owner reports it applies a resync, or its busy lock says it resyncs as it
	/// answers no question. Each chunk of the apply blocks its worker, tens of seconds on a large
	/// drive, so it answers nothing meanwhile: an unanswered question about its liveness is asked
	/// again instead of failing what waits, until [`BUSY_CEILING`] has passed since
	/// [`Self::progress_at`], and no registration's wait for its acknowledgement counts that time.
	/// It is busy until it reports any other progress, or answers a question.
	busy_since: Option<Instant>,
	/// When the owner, or the tab's wait for one, last showed progress: a frame of the owner on the
	/// hello channel (a status report, the apply's between its chunks included, or an answer), the
	/// owner leaving, or the follower's start. A busy lock held proves nothing: a trapped worker
	/// keeps its locks.
	progress_at: Instant,
	/// Whether the follower asked the locks if the owner's [busy lock](Scope::busy_lock) is held:
	/// an owner that answers no question, or none announced, is called unresponsive, or absent,
	/// only once it is not. A follower that joined while the owner applies heard no report of it.
	asking_busy: bool,
	incompatible: bool,
	regs: HashMap<u64, Reg>,
	reads: HashMap<u64, PendingRead>,
	evicts: HashMap<u64, PendingEvict>,
	/// Purges, keyed like reads by a request id of their own.
	purges: HashMap<u64, PendingPurge>,
	next_req: u64,
	hello_seq: u64,
}

impl<P: Port> Follower<'_, P> {
	fn send_to_owner(&mut self, body: Msg) {
		let Some(owner) = &mut self.owner else {
			return;
		};
		let frame = Frame {
			from: self.peer.0,
			epoch: owner.epoch,
			seq: owner.seq,
			body,
		};
		owner.seq += 1;
		post(&owner.port, &frame);
	}

	fn send_to_hello(&mut self, hello: &P, body: Msg) {
		let frame = Frame {
			from: self.peer.0,
			epoch: self.last_epoch.unwrap_or(0),
			seq: self.hello_seq,
			body,
		};
		self.hello_seq += 1;
		post(hello, &frame);
	}

	fn status_error(&self, message: &str) {
		let _ = self
			.notices
			.send(WorkerNotice::Mirror(vec![StatusWire::Errors(vec![
				message.to_owned(),
			])]));
	}

	/// Why a new request fails at once, if it does.
	fn refusal(&self) -> Option<&'static str> {
		if self.incompatible {
			Some(INCOMPATIBLE)
		} else if self.unresponsive {
			Some(UNRESPONSIVE)
		} else if self.owner.is_none() && self.no_owner.1 {
			// Past the limit, a request waits while the follower asks whether an owner resyncs
			// unannounced (see `Self::tick`).
			Some(NO_OWNER)
		} else {
			None
		}
	}

	/// The follower queues for the owner lock again, its page out of the back/forward cache. With
	/// no owner it may well be the next, so the time without one counts from now: until then, a
	/// wait that began while it did not queue is no sign that no tab can open the cache.
	fn queued_again(&mut self, now: Instant) {
		if self.owner.is_none() {
			self.no_owner = (now, false);
		}
	}

	/// The owner proved it is alive.
	fn owner_alive(&mut self, now: Instant) {
		self.alive_at = now;
		self.progress_at = now;
		self.probe = None;
		self.unresponsive = false;
	}

	/// Note the owner's latest resync progress among `messages`: applying, it is busy until it
	/// reports anything else.
	fn note_progress(&mut self, messages: &[StatusWire], now: Instant) {
		let latest = messages.iter().rev().find_map(|message| match message {
			StatusWire::Progress(progress) => Some(progress),
			StatusWire::Errors(_) | StatusWire::SyncRootsDeleted(_) => None,
		});
		match latest {
			Some(ProgressWire::Applying) => {
				self.busy_since.get_or_insert(now);
			}
			Some(
				ProgressWire::Started { .. }
				| ProgressWire::Listing { .. }
				| ProgressWire::Finished { .. },
			) => self.owner_idle(now),
			None => {}
		}
	}

	/// The owner is busy no more, or gone: a registration's wait for its acknowledgement goes on
	/// from where it was when the owner got busy.
	fn owner_idle(&mut self, now: Instant) {
		let Some(busy_since) = self.busy_since.take() else {
			return;
		};
		let held = now.saturating_duration_since(busy_since);
		for (_, since) in self.regs.values_mut().filter_map(|reg| reg.ack.as_mut()) {
			*since = if *since < busy_since {
				*since + held
			} else {
				now
			};
		}
		self.alive_at = now;
	}

	/// The locks' answer to whether the owner's busy lock is held. An owner busy by its lock or its
	/// own report is waited for, until [`BUSY_CEILING`] passes with no progress from it, which calls
	/// it unresponsive; otherwise the verdict the question held back is given, if it is still due.
	fn busy_answered(&mut self, held: bool, now: Instant) {
		self.asking_busy = false;
		// With no owner announced, only the lock says one resyncs.
		let busy = held || (self.owner.is_some() && self.busy_since.is_some());
		if busy {
			self.probe = None;
			// With no owner announced, asked again once the limit has passed once more.
			self.no_owner.0 = now;
			if now < self.progress_at + BUSY_CEILING {
				self.busy_since.get_or_insert(now);
				self.alive_at = now;
				return;
			}
			// What still waits is failed, as for an owner that does not answer; a purge goes on
			// waiting, for this owner or the next, until its own deadline (see
			// `Self::purge_deadline`).
			if !self.unresponsive {
				self.unresponsive = true;
				self.status_error(UNRESPONSIVE);
			}
			self.fail_requests(UNRESPONSIVE);
			return;
		}
		if self.owner.is_none() {
			if !self.no_owner.1 && now >= self.no_owner.0 + NO_OWNER_LIMIT {
				self.no_owner.1 = true;
				self.fail_all(NO_OWNER);
			}
		} else if self.probe.is_some_and(|deadline| now >= deadline) {
			self.probe = None;
			self.unresponsive = true;
			self.status_error(UNRESPONSIVE);
			self.fail_requests(UNRESPONSIVE);
		}
	}

	/// Fail every registration waiting on its acknowledgement with `message`.
	fn fail_adds(&mut self, kind: ErrorKind, message: &'static str) {
		let failed: Vec<u64> = self
			.regs
			.iter()
			.filter(|(_, reg)| reg.ack.is_some())
			.map(|(id, _)| *id)
			.collect();
		for id in failed {
			self.give_up_add(id, kind, message);
		}
	}

	/// Fail the registration `id`, waiting on its acknowledgement, with `message`, and tell the
	/// owner to remove it: an owner that registers it later would otherwise hold it, pinging
	/// nobody and keeping its root synced, until this tab goes.
	fn give_up_add(&mut self, id: u64, kind: ErrorKind, message: &'static str) {
		let Some(reg) = self.regs.get_mut(&id) else {
			return;
		};
		let Some((ack, _)) = reg.ack.take() else {
			return;
		};
		let key = reg.key;
		self.regs.remove(&id);
		let _ = ack.send(Err(Box::new(refused(key, kind, message))));
		self.send_to_owner(Msg::Remove { reg: id });
	}

	/// Fail everything waiting with `message`.
	fn fail_all(&mut self, message: &'static str) {
		self.fail_requests(message);
		for (_, purge) in self.purges.drain() {
			let _ = purge
				.ack
				.send(Err(Error::custom(ErrorKind::InvalidState, message)));
		}
	}

	/// Fail everything waiting with `message` but the purges, which an owner that does not answer
	/// may still carry out: each waits for its answer, from that owner or the next, until its
	/// deadline (see [`Self::purge_deadline`]).
	fn fail_requests(&mut self, message: &'static str) {
		self.fail_adds(ErrorKind::InvalidState, message);
		for (_, read) in self.reads.drain() {
			let _ = read.reply.send(Err(message.to_owned()));
		}
		for (_, evict) in self.evicts.drain() {
			let _ = evict
				.ack
				.send(Err(Box::new(forwarded_error(message.to_owned()))));
		}
	}

	fn control(&mut self, message: CacheControlMessage, now: Instant) {
		match message {
			CacheControlMessage::AddSyncRoot {
				key,
				registration_id,
				listener,
				ack,
			} => {
				// A search's registration: a dir root it re-reads on a ping. A callback cannot run in
				// another tab, and nothing on the web registers a file root.
				let ping = match (key, listener) {
					(RootKey::Dir(_), RootListener::Ping(ping)) => ping,
					(
						RootKey::Dir(_) | RootKey::File(_),
						RootListener::Events(_) | RootListener::Ping(_),
					) => {
						let _ = ack.send(Err(Box::new(refused(
							key,
							ErrorKind::InvalidState,
							NOT_FORWARDABLE,
						))));
						return;
					}
				};
				if let Some(refusal) = self.refusal() {
					let _ = ack.send(Err(Box::new(refused(
						key,
						ErrorKind::InvalidState,
						refusal,
					))));
					return;
				}
				self.regs.insert(
					registration_id,
					Reg {
						key,
						ping,
						ack: Some((ack, now)),
					},
				);
				self.send_to_owner(Msg::Add {
					reg: registration_id,
					key: key.into(),
				});
			}
			// Deleted here first, so an owner change never re-adds it; an owner that never heard of
			// it keeps it removed.
			CacheControlMessage::RemoveRegistration {
				key,
				registration_id,
				evict,
				ack,
			} => {
				self.regs.remove(&registration_id);
				match ack.filter(|_| evict) {
					Some(ack) => {
						if let Some(refusal) = self.refusal() {
							let _ = ack.send(Err(Box::new(forwarded_error(refusal.to_owned()))));
							return;
						}
						self.evicts.insert(
							registration_id,
							PendingEvict {
								key,
								ack,
								since: now,
							},
						);
						self.send_to_owner(Msg::Evict {
							reg: registration_id,
							key: key.into(),
						});
					}
					None => self.send_to_owner(Msg::Remove {
						reg: registration_id,
					}),
				}
			}
			// Handled by the caller: the follower leaves.
			CacheControlMessage::Shutdown => {}
			// Sent only by an owner to its own state.
			CacheControlMessage::Yield => {}
			CacheControlMessage::Purge { ack } => self.purge(ack, now),
		}
	}

	/// Forward a purge to the owner, which answers it once the cache is deleted.
	fn purge(&mut self, ack: PurgeAck, now: Instant) {
		if let Some(refusal) = self.refusal() {
			let _ = ack.send(Err(Error::custom(ErrorKind::InvalidState, refusal)));
			return;
		}
		let req = self.next_req;
		self.next_req += 1;
		self.send_to_owner(Msg::Purge { req });
		self.purges.insert(req, PendingPurge { ack, since: now });
	}

	fn read(&mut self, task: ReadTask, now: Instant) {
		let (request, reply) = task.into_parts();
		if let Some(refusal) = self.refusal() {
			let _ = reply.send(Err(refusal.to_owned()));
			return;
		}
		let req = self.next_req;
		self.next_req += 1;
		self.send_to_owner(Msg::Read {
			req,
			request: request.clone(),
		});
		self.reads.insert(
			req,
			PendingRead {
				request,
				reply,
				since: now,
			},
		);
	}

	/// Every registration re-reads, for whatever pings it may have missed.
	fn ping_all(&self) {
		for reg in self.regs.values() {
			let _ = reg.ping.send(());
		}
	}

	fn incompatible(&mut self) {
		if self.incompatible {
			return;
		}
		self.incompatible = true;
		self.fail_all(INCOMPATIBLE);
		self.status_error(INCOMPATIBLE);
	}

	/// Count the frame `seq` of the owner of `epoch` as read, making every registration re-read on
	/// a gap before it: the frames missed may be pings. Whether `epoch` is the current owner's.
	fn count_seq(&mut self, epoch: u64, seq: u64) -> bool {
		let Some(owner) = &mut self.owner else {
			return false;
		};
		if epoch != owner.epoch {
			return false;
		}
		let gap = seq > owner.next_seq;
		owner.next_seq = owner.next_seq.max(seq.saturating_add(1));
		if gap {
			self.ping_all();
		}
		true
	}

	fn on_owner_frame(&mut self, bytes: &[u8]) {
		let frame = match decode(bytes) {
			Ok(frame) => frame,
			// Only owners post on this inbox.
			Err(DecodeError::Skew { .. }) => return self.incompatible(),
			Err(DecodeError::Foreign) => return,
		};
		if !self.count_seq(frame.epoch, frame.seq) {
			return;
		}
		match frame.body {
			Msg::AddAck { reg, result } => {
				let Some(entry) = self.regs.get_mut(&reg) else {
					return;
				};
				match (entry.ack.take(), result) {
					(Some((ack, _)), Ok(())) => {
						let _ = ack.send(Ok(()));
					}
					// A repeat, for a registration sent again to a new owner.
					(None, Ok(())) => {}
					// Refused, by a new owner if it was acknowledged before: it holds nothing for
					// it, so it ends here, which dropping its ping sender tells the search.
					(ack, Err(error)) => {
						let key = entry.key;
						self.regs.remove(&reg);
						let error = error.into_cache_error(key);
						match ack {
							Some((ack, _)) => {
								let _ = ack.send(Err(Box::new(error)));
							}
							None => tracing::warn!(
								"the cache owner tab ended search registration {reg}: {error}"
							),
						}
					}
				}
			}
			Msg::EvictAck { reg, result } => {
				if let Some(evict) = self.evicts.remove(&reg) {
					let _ = evict
						.ack
						.send(result.map_err(|message| Box::new(forwarded_error(message))));
				}
			}
			Msg::ReadReply { req, result } => {
				if let Some(read) = self.reads.remove(&req) {
					let _ = read.reply.send(result);
				}
			}
			Msg::Ping { reg } => {
				if let Some(entry) = self.regs.get(&reg) {
					let _ = entry.ping.send(());
				}
			}
			// The owner removed the registration: dropping its ping sender ends the search.
			Msg::RegistrationEnded { reg } => {
				self.regs.remove(&reg);
			}
			Msg::Add { .. }
			| Msg::Remove { .. }
			| Msg::Evict { .. }
			| Msg::Read { .. }
			| Msg::Purge { .. }
			| Msg::PurgeAck { .. }
			| Msg::Bye
			| Msg::WhoOwns
			| Msg::OwnerReady { .. }
			| Msg::OwnerLeaving
			| Msg::Status { .. } => {}
		}
	}

	fn on_hello_frame<B: Bus<Port = P>>(
		&mut self,
		bytes: &[u8],
		bus: &B,
		scope: &Scope,
		now: Instant,
	) {
		let frame = match decode(bytes) {
			Ok(frame) => frame,
			Err(DecodeError::Skew {
				from: Sender::Owner,
			}) => return self.incompatible(),
			// A follower of another version, which every tab hears here: it shares nothing with
			// this one, and is told of the skew by the owner's frames.
			Err(DecodeError::Skew {
				from: Sender::Follower,
			})
			| Err(DecodeError::Foreign) => return,
		};
		let current = self.owner.as_ref().map(|owner| owner.epoch);
		match frame.body {
			Msg::OwnerReady { user_version } => {
				if self.last_epoch.is_some_and(|last| frame.epoch < last) {
					return;
				}
				if user_version != self.user_version {
					return self.incompatible();
				}
				if current == Some(frame.epoch) {
					// An answer to the follower's question: the owner is alive, and as it answers,
					// busy no more, whether or not its report that the resync finished got through.
					self.owner_idle(now);
					return self.owner_alive(now);
				}
				if self.last_epoch == Some(frame.epoch) {
					// The owner of an epoch that already left.
					return;
				}
				let port = match bus.open(&scope.owner_inbox(frame.epoch), false) {
					Ok(port) => port,
					Err(e) => {
						tracing::warn!("cannot reach the cache owner tab: {e}");
						return;
					}
				};
				self.last_epoch = Some(frame.epoch);
				self.owner = Some(Owner {
					epoch: frame.epoch,
					port,
					seq: 0,
					next_seq: 0,
				});
				self.owner_idle(now);
				self.owner_alive(now);
				self.no_owner.1 = false;
				// Re-send everything the follower still waits on or holds, then re-read.
				let adds: Vec<Msg> = self
					.regs
					.iter()
					.map(|(reg, entry)| Msg::Add {
						reg: *reg,
						key: entry.key.into(),
					})
					.collect();
				let evicts: Vec<Msg> = self
					.evicts
					.iter()
					.map(|(reg, evict)| Msg::Evict {
						reg: *reg,
						key: evict.key.into(),
					})
					.collect();
				let reads: Vec<Msg> = self
					.reads
					.iter()
					.map(|(req, read)| Msg::Read {
						req: *req,
						request: read.request.clone(),
					})
					.collect();
				let purges: Vec<Msg> = self
					.purges
					.keys()
					.map(|req| Msg::Purge { req: *req })
					.collect();
				for body in adds.into_iter().chain(evicts).chain(reads).chain(purges) {
					self.send_to_owner(body);
				}
				self.ping_all();
			}
			Msg::OwnerLeaving if current == Some(frame.epoch) => {
				self.owner = None;
				self.no_owner = (now, false);
				self.progress_at = now;
				self.owner_idle(now);
			}
			Msg::Status { messages } if current == Some(frame.epoch) => {
				self.owner_alive(now);
				self.note_progress(&messages, now);
				let _ = self.notices.send(WorkerNotice::Mirror(messages));
			}
			// An owner answers its purges as it leaves, so the answer may come from an owner that
			// is gone already: it is taken from any owner this follower has known, under the
			// epoch an earlier follower on this worker did not use.
			Msg::PurgeAck { peer, req, result } if peer == self.peer.0 => {
				let known = self.last_epoch.is_some_and(|last| frame.epoch <= last)
					&& self.left_epoch.is_none_or(|left| frame.epoch > left);
				if known && let Some(purge) = self.purges.remove(&req) {
					let _ = purge.ack.send(result.map_err(ErrorWire::into_error));
				}
			}
			_ => {}
		}
	}

	/// When the purge asked for at `since` fails with [`UNRESPONSIVE`] if no owner answered it:
	/// once [`BUSY_CEILING`] passed with no progress from the owner since it was asked, whatever
	/// the busy lock says, as for every other request. It need not wait longer: the mark it left
	/// carries it out once a worker installs the pool again (see `storage`).
	fn purge_deadline(&self, since: Instant) -> Instant {
		since.max(self.progress_at) + BUSY_CEILING
	}

	/// The earliest moment something waiting has to be looked at.
	fn next_wakeup(&self) -> Option<Instant> {
		let busy = self.busy_since.is_some();
		let adds = self.regs.values().filter_map(|reg| {
			reg.ack
				.as_ref()
				.filter(|_| !busy)
				.map(|(_, since)| *since + ADD_REMOTE_TIMEOUT)
		});
		let waiting = self.oldest_waiting();
		let no_owner =
			(self.owner.is_none() && !self.no_owner.1 && !self.asking_busy && waiting.is_some())
				.then(|| self.no_owner.0 + NO_OWNER_LIMIT);
		let liveness = match (&self.owner, self.probe, waiting) {
			(Some(_), Some(deadline), _) => (!self.asking_busy).then_some(deadline),
			(Some(_), None, Some(oldest)) if !self.unresponsive => {
				Some(oldest.max(self.alive_at) + LIVENESS_AFTER)
			}
			_ => None,
		};
		let purges = self
			.purges
			.values()
			.map(|purge| self.purge_deadline(purge.since));
		adds.chain(purges).chain(no_owner).chain(liveness).min()
	}

	fn oldest_waiting(&self) -> Option<Instant> {
		self.regs
			.values()
			.filter_map(|reg| reg.ack.as_ref().map(|(_, since)| *since))
			.chain(self.reads.values().map(|read| read.since))
			.chain(self.evicts.values().map(|evict| evict.since))
			.chain(self.purges.values().map(|purge| purge.since))
			.min()
	}

	/// Look at what is due. Whether to ask the locks if the owner is busy, for a verdict on it
	/// that is due (see [`Self::busy_answered`]).
	fn tick(&mut self, hello: &P, now: Instant) -> bool {
		self.reads.retain(|_, read| !read.reply.is_closed());
		self.purges.retain(|_, purge| !purge.ack.is_closed());
		let busy = self.busy_since.is_some();
		let expired: Vec<u64> = self
			.regs
			.iter()
			.filter(|(_, reg)| {
				!busy
					&& reg
						.ack
						.as_ref()
						.is_some_and(|(_, since)| now >= *since + ADD_REMOTE_TIMEOUT)
			})
			.map(|(id, _)| *id)
			.collect();
		for id in expired {
			self.give_up_add(id, ErrorKind::InvalidState, NO_ANSWER);
		}
		let overdue: Vec<u64> = self
			.purges
			.iter()
			.filter(|(_, purge)| now >= self.purge_deadline(purge.since))
			.map(|(req, _)| *req)
			.collect();
		for req in overdue {
			if let Some(purge) = self.purges.remove(&req) {
				let _ = purge
					.ack
					.send(Err(Error::custom(ErrorKind::InvalidState, UNRESPONSIVE)));
			}
		}
		if self.asking_busy {
			return false;
		}
		if self.owner.is_none() {
			self.asking_busy = !self.no_owner.1 && now >= self.no_owner.0 + NO_OWNER_LIMIT;
			return self.asking_busy;
		}
		match self.probe {
			// Unanswered, by an owner that may be applying: the locks are asked whether it resyncs,
			// which `Self::busy_answered` weighs against how long it has shown no progress.
			Some(deadline) if now >= deadline => {
				self.asking_busy = true;
				return true;
			}
			Some(_) => {}
			None if !self.unresponsive
				&& self
					.oldest_waiting()
					.is_some_and(|oldest| now >= oldest.max(self.alive_at) + LIVENESS_AFTER) =>
			{
				self.probe = Some(now + LIVENESS_WAIT);
				self.send_to_hello(hello, Msg::WhoOwns);
			}
			None => {}
		}
		false
	}

	/// Take on what an owner that handed over carried: its tab's registrations, acknowledged, and
	/// the reads they wait on, all sent to the next owner.
	fn carry_in(&mut self, carry: Carry, now: Instant) {
		let Carry {
			regs,
			reads,
			evicts,
			purges,
		} = carry;
		for CarriedReg { id, key, ping, ack } in regs {
			self.regs.insert(
				id,
				Reg {
					key,
					ping,
					ack: ack.map(|ack| (ack, now)),
				},
			);
		}
		for task in reads {
			let (request, reply) = task.into_parts();
			let req = self.next_req;
			self.next_req += 1;
			self.reads.insert(
				req,
				PendingRead {
					request,
					reply,
					since: now,
				},
			);
		}
		// An owner that hands over carries none today: one would go to the next owner like this
		// tab's own.
		for CarriedEvict { id, key, ack } in evicts {
			self.evicts.insert(
				id,
				PendingEvict {
					key,
					ack,
					since: now,
				},
			);
		}
		// Likewise a purge, which an owner answers before it hands over.
		for ack in purges {
			let req = self.next_req;
			self.next_req += 1;
			self.purges.insert(req, PendingPurge { ack, since: now });
		}
	}

	/// Whether the tab has nothing registered and waits on nothing.
	fn waits_on_nothing(&self) -> bool {
		self.regs.is_empty()
			&& self.reads.is_empty()
			&& self.evicts.is_empty()
			&& self.purges.is_empty()
	}

	fn into_carry(self) -> Carry {
		Carry {
			regs: self
				.regs
				.into_iter()
				.map(|(id, reg)| CarriedReg {
					id,
					key: reg.key,
					ping: reg.ping,
					ack: reg.ack.map(|(ack, _)| ack),
				})
				.collect(),
			reads: self
				.reads
				.into_values()
				.map(|read| ReadTask::new(read.request, read.reply))
				.collect(),
			evicts: self
				.evicts
				.into_iter()
				.map(|(id, evict)| CarriedEvict {
					id,
					key: evict.key,
					ack: evict.ack,
				})
				.collect(),
			purges: self.purges.into_values().map(|purge| purge.ack).collect(),
		}
	}
}

/// An error the owner tab reported, of which only the message crossed: what a forwarded eviction
/// fails with.
fn forwarded_error(message: String) -> CacheError {
	CacheError::db(
		rusqlite::Error::UserFunctionError(message.into()),
		"in the cache owner tab".to_owned(),
	)
}

/// Serve this tab's handles through the owner tab until the tab is done with the cache, or this
/// follower is granted the owner lock, starting with what `carry` holds (an owner that handed
/// over carries its tab's). The caller holds the peer lock from before this posts anything, and
/// while it runs.
pub(super) async fn run_follower<'a, B: Bus, L: Locks>(
	io: FollowerIo<'a, B, L>,
	channels: &mut WorkerChannels,
	carry: Carry,
) -> FollowerExit<L::Guard> {
	let FollowerIo {
		scope,
		peer,
		user_version,
		bus,
		locks,
		mut hello,
		mut inbox,
		notices,
		mut page,
		left_epoch,
		spawned_to_purge,
	} = io;
	let now = Instant::now();
	let mut follower = Follower::<B::Port> {
		peer,
		user_version,
		notices,
		owner: None,
		last_epoch: left_epoch,
		left_epoch,
		no_owner: (now, false),
		alive_at: now,
		probe: None,
		unresponsive: false,
		busy_since: None,
		progress_at: now,
		asking_busy: false,
		incompatible: false,
		regs: HashMap::new(),
		reads: HashMap::new(),
		evicts: HashMap::new(),
		purges: HashMap::new(),
		next_req: 0,
		hello_seq: 0,
	};
	follower.carry_in(carry, now);
	let queue = move || -> LocalBoxFuture<'a, L::Guard> {
		async move {
			match locks.acquire(scope.lock_name()).await {
				Ok(guard) => guard,
				Err(e) => {
					tracing::warn!("this tab cannot queue for the cache: {e}");
					std::future::pending().await
				}
			}
		}
		.boxed_local()
	};
	let visible_lock = scope.visible_lock(peer);
	let show = || {
		async {
			locks
				.acquire(&visible_lock)
				.await
				.inspect_err(|e| tracing::warn!("this tab cannot tell it is visible: {e}"))
				.ok()
		}
		.boxed_local()
	};
	let busy_lock = scope.busy_lock();
	// Whether the owner's busy lock is held, while the follower asks.
	let mut busy: Option<LocalBoxFuture<'_, Result<bool, Error>>> = None;
	let shown = *page.borrow_and_update();
	// Dropping it withdraws the request.
	let mut promotion = (shown != PageState::Cached).then(queue);
	// Its visible lock: held while the page is visible.
	let mut visible = Wanted::Not;
	visible.set(shown == PageState::Visible, show);
	let (mut reads_open, mut events_open, mut inbox_open, mut hello_open, mut page_open) =
		(true, true, true, true, true);
	follower.send_to_hello(&hello, Msg::WhoOwns);
	let mut wakeup_timer = LoopTimer::default();
	loop {
		// Its purge answered (or given up on by its asker), it has nothing left to do: granted the
		// owner lock, it would install the pool for nobody.
		if spawned_to_purge && follower.waits_on_nothing() {
			break;
		}
		let wakeup = follower.next_wakeup();
		tokio::select! {
			biased;
			message = channels.control.recv() => match message {
				Some(CacheControlMessage::Shutdown) | None => break,
				Some(message) => follower.control(message, Instant::now()),
			},
			changed = channels.stop.changed() => {
				// `Err` is the tab's handles gone.
				if changed.is_err() || *channels.stop.borrow_and_update() {
					break;
				}
			},
			Some(guard) = OptionFuture::from(promotion.as_mut()), if promotion.is_some() => {
				// Its visible lock goes with `visible`, before the worker serves as the owner.
				return FollowerExit::Promoted {
					guard,
					carry: follower.into_carry(),
				};
			},
			task = channels.read_tasks.recv(), if reads_open => match task {
				Some(task) => follower.read(task, Instant::now()),
				None => reads_open = false,
			},
			// A listing injected by hand (`update_list_dir_recursive`) is applied only where the DB
			// is. A socket event reaches a follower only from the listener of a turn this worker
			// owned, until the bridge drops it: the owner's own listener hears it.
			event = channels.events.recv(), if events_open => match event {
				Some(CacheThreadEvent::Manual(_)) => tracing::warn!(
					"dropping a manual cache event in a tab that does not hold the cache database"
				),
				Some(CacheThreadEvent::Socket(_)) => {}
				None => events_open = false,
			},
			bytes = inbox.inbox().recv(), if inbox_open => match bytes {
				Some(bytes) => follower.on_owner_frame(&bytes),
				None => inbox_open = false,
			},
			bytes = hello.inbox().recv(), if hello_open => match bytes {
				Some(bytes) => follower.on_hello_frame(&bytes, bus, scope, Instant::now()),
				None => hello_open = false,
			},
			() = wakeup_timer.until(wakeup) => {
				if follower.tick(&hello, Instant::now()) {
					busy = Some(async { locks.is_held_under(&busy_lock).await }.boxed_local());
				}
			},
			Some(held) = OptionFuture::from(busy.as_mut()), if busy.is_some() => {
				busy = None;
				let held = held.unwrap_or_else(|e| {
					tracing::warn!("cannot tell whether the cache owner tab resyncs: {e}");
					false
				});
				follower.busy_answered(held, Instant::now());
			},
			Some(guard) = OptionFuture::from(visible.taking()), if visible.is_taking() => {
				visible.granted(guard);
			},
			changed = page.changed(), if page_open => match changed {
				Ok(()) => {
					let shown = *page.borrow_and_update();
					match shown {
						PageState::Cached => promotion = None,
						PageState::Visible | PageState::Hidden => {
							if promotion.is_none() {
								promotion = Some(queue());
								follower.queued_again(Instant::now());
								follower.send_to_hello(&hello, Msg::WhoOwns);
							}
						}
					}
					visible.set(shown == PageState::Visible, show);
				}
				Err(_) => page_open = false,
			},
		}
	}
	follower.send_to_owner(Msg::Bye);
	FollowerExit::Left
}
