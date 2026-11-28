//! The frames tabs exchange, and their encoding.
//!
//! One message is
//! `[magic "FCT1" (4)][PROTO, u16 little-endian (2)][sender (1)][pad (1)][rkyv archive]`. A
//! receiver checks the magic and the protocol version, then copies the archive into an aligned
//! buffer before the checked rkyv access: BroadcastChannel hands back a plain byte copy, whose
//! alignment is 1, and the archive needs its own. The header keeps this layout in every protocol
//! version, so a receiver can tell who sent a frame it cannot read (see [`Sender`]).

use uuid::Uuid;

use super::bus::Port;

use filen_types::fs::StableUuid;

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
use crate::cache::js_impl::{CacheStatusMessage, ResyncProgressMessage};

use crate::{
	Error, ErrorKind,
	cache::{
		CacheError, RootKey,
		handle::{CacheMessage, ResyncProgress},
		search::{ReadReply, ReadRequest},
	},
};

const MAGIC: [u8; 4] = *b"FCT1";
/// The protocol version. Tabs of another version cannot share a cache, and a follower that sees
/// an owner of one says so (see [`DecodeError::Skew`]).
pub(super) const PROTO: u16 = 1;

/// One message on the bus, from the worker `from` to the owner of `epoch` or from it.
#[derive(Debug, PartialEq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(super) struct Frame {
	pub(super) from: u64,
	pub(super) epoch: u64,
	/// Counts per sender and channel, from 0 for each epoch. A follower reads a gap on its own
	/// inbox as lost pings.
	pub(super) seq: u64,
	pub(super) body: Msg,
}

#[derive(Debug, PartialEq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(super) enum Msg {
	// Follower to owner, on the owner's inbox.
	/// Register `reg` (the follower's own id) for `key`, answered by [`Msg::AddAck`]. A repeat is
	/// answered again and registers nothing more.
	Add { reg: u64, key: KeyWire },
	/// Remove `reg`, keeping its cached subtree. One the owner never saw stays removed.
	Remove { reg: u64 },
	/// Remove `reg` and evict its subtree, answered by [`Msg::EvictAck`]. `key` is `reg`'s, for an
	/// owner that never held `reg`: the follower registered it with an earlier owner.
	Evict { reg: u64, key: KeyWire },
	/// Run a search read, answered by [`Msg::ReadReply`]. Re-sent under the same `req` after an
	/// owner change.
	Read { req: u64, request: ReadRequest },
	/// Delete the persisted cache, answered by [`Msg::PurgeAck`] once it is gone. Re-sent under
	/// the same `req` after an owner change.
	Purge { req: u64 },
	/// The follower is leaving. Best effort: its peer lock is the reliable signal.
	Bye,
	// Follower to every tab, on the hello channel.
	/// Who owns the cache? Answered by [`Msg::OwnerReady`].
	WhoOwns,
	// Owner to one follower, on its inbox.
	AddAck {
		reg: u64,
		result: Result<(), AddErrorWire>,
	},
	EvictAck {
		reg: u64,
		result: Result<bool, String>,
	},
	ReadReply {
		req: u64,
		result: Result<ReadReply, String>,
	},
	/// A batch touching `reg`'s root committed.
	Ping { reg: u64 },
	/// The owner removed `reg` (its root was deleted, or failed validation): terminal.
	RegistrationEnded { reg: u64 },
	// Owner to every tab, on the hello channel.
	/// The frame's sender owns the cache under the frame's epoch.
	OwnerReady { user_version: i64 },
	/// The owner of the frame's epoch is going; wait for the next one.
	OwnerLeaving,
	/// The answer to the purge `req` of the follower `peer`. On this channel, not the follower's
	/// inbox: two channels keep no order between them, while this one delivers it before the
	/// owner's `OwnerLeaving`, and before the next owner's `OwnerReady`, which is posted only once
	/// this owner has let go of the lock. So a follower never asks the next owner for a purge this
	/// one carried out, which would delete the new owner's cache again.
	PurgeAck {
		peer: u64,
		req: u64,
		result: Result<(), ErrorWire>,
	},
	/// The owner's status messages, for the followers' status callbacks.
	Status { messages: Vec<StatusWire> },
}

/// A [`RootKey`] on the wire.
#[derive(Debug, Clone, Copy, PartialEq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(super) enum KeyWire {
	Dir(Uuid),
	File(StableUuid),
}

impl From<RootKey> for KeyWire {
	fn from(key: RootKey) -> Self {
		match key {
			RootKey::Dir(uuid) => Self::Dir(uuid),
			RootKey::File(stable) => Self::File(stable),
		}
	}
}

impl From<KeyWire> for RootKey {
	fn from(key: KeyWire) -> Self {
		match key {
			KeyWire::Dir(uuid) => Self::Dir(uuid),
			KeyWire::File(stable) => Self::File(stable),
		}
	}
}

/// Why the owner refused a registration, in the shapes a registration error is told apart by
/// (see `CacheError::registration_kind`).
#[derive(Debug, Clone, PartialEq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(super) enum AddErrorWire {
	InvalidSyncRoot {
		uuid: Uuid,
		message: String,
	},
	Unavailable {
		uuid: Uuid,
		kind: KindWire,
		message: String,
	},
	ListingRefused {
		uuid: Uuid,
		kind: KindWire,
		message: String,
	},
	/// Any other failure, with the kind its registration error has.
	Other {
		kind: KindWire,
		message: String,
	},
}

impl AddErrorWire {
	/// The owner's side: the registration's error as it crosses. Only its message can.
	pub(super) fn from_cache_error(error: &CacheError) -> Self {
		match error {
			CacheError::InvalidSyncRoot { uuid, message } => Self::InvalidSyncRoot {
				uuid: *uuid,
				message: message.clone(),
			},
			CacheError::SyncRootUnavailable { uuid, error } => Self::Unavailable {
				uuid: *uuid,
				kind: error.kind().into(),
				message: error.to_string(),
			},
			CacheError::SyncRootListingRefused { uuid, error } => Self::ListingRefused {
				uuid: *uuid,
				kind: error.kind().into(),
				message: error.to_string(),
			},
			CacheError::FileCacheableConversion(_)
			| CacheError::DirCacheableConversion(_)
			| CacheError::DB(_)
			| CacheError::ResyncStorageFull(_)
			| CacheError::Serialization(_)
			| CacheError::SyncRootCallbackPanic(_) => Self::Other {
				kind: error.registration_kind().into(),
				message: error.to_string(),
			},
		}
	}

	/// The follower's side: the error its registration fails with, of the variant and kind the
	/// owner's had. One without a variant of its own here comes back as
	/// [`CacheError::SyncRootUnavailable`] for `key`, with its kind.
	pub(super) fn into_cache_error(self, key: RootKey) -> CacheError {
		match self {
			Self::InvalidSyncRoot { uuid, message } => {
				CacheError::InvalidSyncRoot { uuid, message }
			}
			Self::Unavailable {
				uuid,
				kind,
				message,
			} => CacheError::SyncRootUnavailable {
				uuid,
				error: Error::custom(kind.into(), message),
			},
			Self::ListingRefused {
				uuid,
				kind,
				message,
			} => CacheError::SyncRootListingRefused {
				uuid,
				error: Error::custom(kind.into(), message),
			},
			Self::Other { kind, message } => refused(key, kind.into(), message),
		}
	}
}

/// An [`Error`] on the wire: its kind and its message, which is all of it that can cross.
#[derive(Debug, Clone, PartialEq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(super) struct ErrorWire {
	kind: KindWire,
	message: String,
}

impl From<&Error> for ErrorWire {
	fn from(error: &Error) -> Self {
		Self {
			kind: error.kind().into(),
			message: error.to_string(),
		}
	}
}

impl ErrorWire {
	/// The error on the other side, of the kind the original had.
	pub(super) fn into_error(self) -> Error {
		Error::custom(self.kind.into(), self.message)
	}
}

/// A registration a follower fails itself (no owner, another version, an unforwardable listener):
/// [`CacheError::SyncRootUnavailable`] with `kind`, which its registration error takes.
pub(super) fn refused(
	key: RootKey,
	kind: ErrorKind,
	message: impl Into<std::borrow::Cow<'static, str>>,
) -> CacheError {
	let uuid = match key {
		RootKey::Dir(uuid) => uuid,
		RootKey::File(stable) => stable.into(),
	};
	CacheError::SyncRootUnavailable {
		uuid,
		error: Error::custom(kind, message),
	}
}

/// Declares [`KindWire`], one variant per [`ErrorKind`], and the conversions both ways. Both
/// matches are exhaustive, so a new kind fails to compile here until it is listed.
macro_rules! kind_wire {
	($($kind:ident),+ $(,)?) => {
		/// An [`ErrorKind`] on the wire.
		#[derive(Debug, Clone, Copy, PartialEq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
		pub(super) enum KindWire {
			$($kind),+
		}

		impl From<ErrorKind> for KindWire {
			fn from(kind: ErrorKind) -> Self {
				match kind {
					$(ErrorKind::$kind => Self::$kind),+
				}
			}
		}

		impl From<KindWire> for ErrorKind {
			fn from(kind: KindWire) -> Self {
				match kind {
					$(KindWire::$kind => Self::$kind),+
				}
			}
		}
	};
}

kind_wire!(
	Server,
	Unauthenticated,
	Reqwest,
	Response,
	RetryFailed,
	Conversion,
	IO,
	ChunkTooLarge,
	InvalidState,
	InvalidType,
	InvalidName,
	ImageError,
	MetadataWasNotDecrypted,
	Cancelled,
	HeifError,
	BadRecoveryKey,
	Internal,
	InsufficientMemory,
	Walk,
	FileChangedDuringSync,
	FolderNotFound,
	WrongPassword,
	MaxStorageReached,
	FileChunkNotFound,
	FileNotFound,
	EmailOrPasswordWrong,
	Enter2fa,
	Wrong2fa,
	StaleState,
	MissingStableUuid,
	ArchiveCorrupt,
	ArchiveUnsupported,
	ArchiveTooLarge,
	ArchiveWorkerDied,
	ArchivePasswordRequired,
	ArchiveWrongPassword,
	ArchiveSolidSkipExceeded,
	LockLost,
	TlsVerification,
	ContentHashMismatch,
	CacheStorageUnavailable,
);

/// A [`CacheMessage`] as a follower's status callback gets it, field for field what the JS status
/// mirror (`CacheStatusMessage`) carries: errors cross as their messages.
#[derive(Debug, Clone, PartialEq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(in crate::cache) enum StatusWire {
	Errors(Vec<String>),
	SyncRootsDeleted(Vec<Uuid>),
	Progress(ProgressWire),
}

/// A [`ResyncProgress`] on the wire, its counts widened to `u64`.
#[derive(Debug, Clone, PartialEq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(in crate::cache) enum ProgressWire {
	Started {
		roots: Vec<Uuid>,
	},
	Listing {
		root: Uuid,
		root_index: u64,
		root_count: u64,
		bytes_downloaded: u64,
		total_bytes: Option<u64>,
	},
	Applying,
	Finished {
		converged: bool,
	},
}

impl From<&CacheMessage> for StatusWire {
	fn from(message: &CacheMessage) -> Self {
		match message {
			CacheMessage::Error(errors) => {
				Self::Errors(errors.iter().map(ToString::to_string).collect())
			}
			CacheMessage::SyncRootsDeleted(roots) => Self::SyncRootsDeleted(roots.clone()),
			CacheMessage::ResyncProgress(progress) => Self::Progress(match progress {
				ResyncProgress::Started { roots } => ProgressWire::Started {
					roots: roots.clone(),
				},
				ResyncProgress::Listing {
					root,
					root_index,
					root_count,
					bytes_downloaded,
					total_bytes,
				} => ProgressWire::Listing {
					root: *root,
					root_index: widen(*root_index),
					root_count: widen(*root_count),
					bytes_downloaded: *bytes_downloaded,
					total_bytes: *total_bytes,
				},
				ResyncProgress::Applying => ProgressWire::Applying,
				ResyncProgress::Finished { converged } => ProgressWire::Finished {
					converged: *converged,
				},
			}),
		}
	}
}

impl StatusWire {
	/// The message a Rust status callback gets for this mirror, if it can carry it: progress and
	/// deleted roots can, while errors, whose structure stayed in the owner tab, cannot. The caller
	/// logs those instead.
	pub(in crate::cache) fn into_core(self) -> Result<CacheMessage, Vec<String>> {
		match self {
			Self::Errors(errors) => Err(errors),
			Self::SyncRootsDeleted(roots) => Ok(CacheMessage::SyncRootsDeleted(roots)),
			Self::Progress(progress) => Ok(CacheMessage::ResyncProgress(match progress {
				ProgressWire::Started { roots } => ResyncProgress::Started { roots },
				ProgressWire::Listing {
					root,
					root_index,
					root_count,
					bytes_downloaded,
					total_bytes,
				} => ResyncProgress::Listing {
					root,
					root_index: narrow(root_index),
					root_count: narrow(root_count),
					bytes_downloaded,
					total_bytes,
				},
				ProgressWire::Applying => ResyncProgress::Applying,
				ProgressWire::Finished { converged } => ResyncProgress::Finished { converged },
			})),
		}
	}
}

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
impl From<StatusWire> for CacheStatusMessage {
	fn from(status: StatusWire) -> Self {
		match status {
			StatusWire::Errors(errors) => Self::Errors { errors },
			StatusWire::SyncRootsDeleted(roots) => Self::SyncRootsDeleted { roots },
			StatusWire::Progress(progress) => Self::ResyncProgress {
				progress: match progress {
					ProgressWire::Started { roots } => ResyncProgressMessage::Started { roots },
					ProgressWire::Listing {
						root,
						root_index,
						root_count,
						bytes_downloaded,
						total_bytes,
					} => ResyncProgressMessage::Listing {
						root,
						root_index,
						root_count,
						bytes_downloaded,
						total_bytes,
					},
					ProgressWire::Applying => ResyncProgressMessage::Applying,
					ProgressWire::Finished { converged } => {
						ResyncProgressMessage::Finished { converged }
					}
				},
			},
		}
	}
}

/// `usize` is at most 64 bits on every target.
fn widen(n: usize) -> u64 {
	u64::try_from(n).unwrap_or(u64::MAX)
}

/// Which role a frame's sender has, in the header byte after the protocol version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Sender {
	Follower,
	Owner,
}

impl Sender {
	const OWNER_BYTE: u8 = 1;

	fn to_byte(self) -> u8 {
		match self {
			Self::Follower => 0,
			Self::Owner => Self::OWNER_BYTE,
		}
	}

	/// Only the owner's byte names an owner: a frame of another version claims to be one only if
	/// it says so.
	fn from_byte(byte: u8) -> Self {
		if byte == Self::OWNER_BYTE {
			Self::Owner
		} else {
			Self::Follower
		}
	}
}

impl Msg {
	/// The role every sender of this message has.
	fn sender(&self) -> Sender {
		match self {
			Self::Add { .. }
			| Self::Remove { .. }
			| Self::Evict { .. }
			| Self::Read { .. }
			| Self::Purge { .. }
			| Self::Bye
			| Self::WhoOwns => Sender::Follower,
			Self::AddAck { .. }
			| Self::EvictAck { .. }
			| Self::ReadReply { .. }
			| Self::Ping { .. }
			| Self::RegistrationEnded { .. }
			| Self::OwnerReady { .. }
			| Self::OwnerLeaving
			| Self::PurgeAck { .. }
			| Self::Status { .. } => Sender::Owner,
		}
	}
}

/// The counts started out as `usize` in the owner tab, on the same target.
fn narrow(n: u64) -> usize {
	usize::try_from(n).unwrap_or(usize::MAX)
}

/// Why a message did not decode.
#[derive(Debug, Clone, Copy)]
pub(super) enum DecodeError {
	/// Not one of ours.
	Foreign,
	/// Ours, from a tab of another protocol version, or not readable as this version's archive.
	/// `from` is the sender's role as its header gives it, a follower's for a header cut short.
	/// Only an owner's is a reason to stop: a tab of another version that only follows shares
	/// nothing with this one.
	Skew { from: Sender },
}

/// Encode `frame` and post it on `port`. A frame that does not encode is logged and lost, which the
/// protocol recovers from as from any lost frame.
pub(super) fn post<P: Port>(port: &P, frame: &Frame) {
	match encode(frame) {
		Ok(bytes) => port.post(&bytes),
		Err(e) => tracing::warn!("failed to encode a cache bus frame: {e}"),
	}
}

pub(super) fn encode(frame: &Frame) -> Result<Vec<u8>, rkyv::rancor::Error> {
	let archive = rkyv::to_bytes::<rkyv::rancor::Error>(frame)?;
	let mut bytes = Vec::with_capacity(8 + archive.len());
	bytes.extend_from_slice(&MAGIC);
	bytes.extend_from_slice(&PROTO.to_le_bytes());
	bytes.extend_from_slice(&[frame.body.sender().to_byte(), 0]);
	bytes.extend_from_slice(&archive);
	Ok(bytes)
}

pub(super) fn decode(bytes: &[u8]) -> Result<Frame, DecodeError> {
	let (magic, rest) = bytes.split_first_chunk::<4>().ok_or(DecodeError::Foreign)?;
	if *magic != MAGIC {
		return Err(DecodeError::Foreign);
	}
	let cut_short = DecodeError::Skew {
		from: Sender::Follower,
	};
	let (proto, rest) = rest.split_first_chunk::<2>().ok_or(cut_short)?;
	let ([sender, _pad], archive) = rest.split_first_chunk::<2>().ok_or(cut_short)?;
	let skew = DecodeError::Skew {
		from: Sender::from_byte(*sender),
	};
	if u16::from_le_bytes(*proto) != PROTO {
		return Err(skew);
	}
	let mut aligned = rkyv::util::AlignedVec::<16>::with_capacity(archive.len());
	aligned.extend_from_slice(archive);
	rkyv::from_bytes::<Frame, rkyv::rancor::Error>(&aligned).map_err(|_| skew)
}
