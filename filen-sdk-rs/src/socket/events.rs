use std::{borrow::Cow, ops::Deref};

use chrono::{DateTime, Utc};
use filen_macros::js_type;
use filen_types::{
	api::v3::{
		chat::messages::ChatMessageEncrypted,
		dir::color::DirColor,
		notes::NoteType,
		socket::{
			ChatEventType, ContactEventType, DriveEventType, GeneralEventType, LockEventType,
			MessageType, NoteEventType, PacketType, SocketEvent,
		},
	},
	auth::FileEncryptionVersion,
	crypto::{EncryptedString, MaybeEncrypted},
	fs::{StableUuid, Uuid},
	traits::CowHelpers,
};
use rsa::PrivateKey;
use stable_deref_trait::StableDeref;
use yoke::{Yoke, Yokeable};

pub use filen_types::api::v3::socket::{
	ChatConversationDeleted, ChatConversationParticipantLeft, ChatMessageDelete,
	ChatMessageEmbedDisabled, ChatTyping, ContactRequestReceived, FileArchived,
	FileDeletedPermanent, FileTrash, FolderColorChanged, FolderDeletedPermanent, FolderTrash,
	LockAnnouncement, NewEvent, NoteArchived, NoteDeleted, NoteParticipantPermissions,
	NoteParticipantRemoved, NoteRestored,
};

use crate::{
	Error, ErrorKind,
	chats::{Chat, ChatMessage, ChatParticipant},
	crypto::{
		notes_and_chats::{NoteOrChatCarrierCryptoExt, NoteOrChatKeyStruct},
		shared::MetaCrypter,
	},
	error::ResultExt,
	fs::{
		categories::{NonRootItemType, Normal},
		dir::{RemoteDirectory, meta::DirectoryMeta},
		file::{RemoteFile, meta::FileMeta},
	},
	notes::NoteParticipant,
	runtime,
};

use super::consts::{ARCHIVED_EVENT_PREFIX, AUTHED_TRUE};

pub(super) fn try_parse_message_from_str<T>(
	msg: T,
) -> Result<Option<Yoke<SocketEvent<'static>, T>>, Error>
where
	T: StableDeref,
	<T as Deref>::Target: AsRef<str> + 'static,
{
	let yoked: Yoke<Option<SocketEvent<'static>>, T> = Yoke::try_attach_to_cart(msg, |msg| {
		let msg = msg.as_ref();
		let mut text_bytes = msg.bytes();
		let Some(packet_type) = text_bytes.next() else {
			return Err(Error::custom(
				ErrorKind::Server,
				"Empty message received over WebSocket",
			));
		};

		match PacketType::try_from(packet_type) {
			Err(e) => {
				return Err(Error::custom(
					ErrorKind::Server,
					format!("Invalid packet type: {}", e),
				));
			}
			Ok(PacketType::Message) => {}
			Ok(PacketType::Connect) => {
				return Err(Error::custom(
					ErrorKind::InvalidState,
					"Received unexpected connect packet after initialization",
				));
			}
			Ok(_) => {
				return Ok(None);
			}
		}

		let Some(message_type) = text_bytes.next() else {
			return Err(Error::custom(
				ErrorKind::Server,
				"PacketType::Message received with no MessageType",
			));
		};

		match MessageType::try_from(message_type) {
			Err(e) => {
				return Err(Error::custom(
					ErrorKind::Server,
					format!("Invalid message type: {}", e),
				));
			}
			Ok(MessageType::Event) => {
				// continue
			}
			Ok(_) => {
				// ignore other message types for now
				return Ok(None);
			}
		}

		// Bytes 0 and 1 matched ASCII-digit packet and message types above: 2 is a char boundary.
		#[allow(clippy::string_slice)]
		let event_str = &msg[2..];

		if event_str == AUTHED_TRUE {
			// ignore authed true messages
			return Ok(None);
		}

		// these are duplicates of FileVersioned, so we can just ignore them
		if event_str.starts_with(ARCHIVED_EVENT_PREFIX) {
			return Ok(None);
		}

		match serde_json::from_str::<SocketEvent>(event_str) {
			Ok(parsed_event) => Ok(Some(parsed_event)),
			Err(e) => Err(Error::custom_with_source(
				ErrorKind::Conversion,
				e,
				Some("deserializing SocketEvent"),
			)),
		}
	})?;

	Ok(yoked
		.try_map_project(|maybe_event: Option<SocketEvent<'_>>, _| maybe_event.ok_or(()))
		.ok())
}

#[derive(Debug, Clone, PartialEq, Eq, CowHelpers, Yokeable)]
pub enum DecryptedSocketEvent<'a> {
	// Local events (not from wire, no message ID)
	AuthSuccess,
	AuthFailed,
	Reconnecting,
	Unsubscribed,

	// Wire events by category
	Drive {
		inner: DecryptedDriveEvent<'a>,
		drive_message_id: u64,
	},
	/// A drive event that was received (its id is known) but whose kind is
	/// unknown or whose payload could not be parsed/decrypted. Carries only the
	/// id so the cache watermark advances past it instead of forcing a resync,
	/// and is delivered to app listeners so they can advance their own drive
	/// counters past it.
	DriveMalformed {
		drive_message_id: u64,
	},
	Chat {
		inner: DecryptedChatEvent<'a>,
		chat_message_id: u64,
	},
	Note {
		inner: DecryptedNoteEvent<'a>,
		note_message_id: u64,
	},
	Contact {
		inner: DecryptedContactEvent<'a>,
		contact_message_id: u64,
	},
	General {
		inner: DecryptedGeneralEvent<'a>,
		general_message_id: u64,
	},
	/// A user lock's lease began or ended, whoever caused it. A hint for showing lock state,
	/// never proof of holding a lock: see [`LockEventType`].
	Lock {
		inner: DecryptedLockEvent<'a>,
		lock_message_id: u64,
	},
}

impl DecryptedSocketEvent<'_> {
	pub fn event_type(&self) -> &'static str {
		match self {
			Self::AuthSuccess => "authSuccess",
			Self::AuthFailed => "authFailed",
			Self::Reconnecting => "reconnecting",
			Self::Unsubscribed => "unsubscribed",
			Self::Drive { inner, .. } => inner.event_type(),
			Self::DriveMalformed { .. } => "driveMalformed",
			Self::Chat { inner, .. } => inner.event_type(),
			Self::Note { inner, .. } => inner.event_type(),
			Self::Contact { inner, .. } => inner.event_type(),
			Self::General { inner, .. } => inner.event_type(),
			Self::Lock { inner, .. } => inner.event_type(),
		}
	}

	pub fn message_id(&self) -> Option<u64> {
		match self {
			Self::AuthSuccess | Self::AuthFailed | Self::Reconnecting | Self::Unsubscribed => None,
			Self::Drive {
				drive_message_id, ..
			} => Some(*drive_message_id),
			Self::DriveMalformed { drive_message_id } => Some(*drive_message_id),
			Self::Chat {
				chat_message_id, ..
			} => Some(*chat_message_id),
			Self::Note {
				note_message_id, ..
			} => Some(*note_message_id),
			Self::Contact {
				contact_message_id, ..
			} => Some(*contact_message_id),
			Self::General {
				general_message_id, ..
			} => Some(*general_message_id),
			Self::Lock {
				lock_message_id, ..
			} => Some(*lock_message_id),
		}
	}
}

#[derive(Debug, Clone, PartialEq, Eq, CowHelpers)]
pub enum DecryptedDriveEvent<'a> {
	FileArchiveRestored(FileArchiveRestored),
	FileNew(FileNew),
	FileRestore(FileRestore),
	FileMove(FileMove),
	FileTrash(FileTrash),
	FileArchived(FileArchived),
	FolderTrash(FolderTrash),
	FolderMove(FolderMove),
	FolderSubCreated(FolderSubCreated),
	FolderRestore(FolderRestore),
	FolderColorChanged(FolderColorChanged<'a>),
	TrashEmpty,
	ItemFavorite(ItemFavorite),
	FileDeletedPermanent(FileDeletedPermanent),
	FolderMetadataChanged(FolderMetadataChanged<'a>),
	FolderDeletedPermanent(FolderDeletedPermanent),
	FileMetadataChanged(FileMetadataChanged<'a>),
	DeleteAll,
	DeleteVersioned,
}

impl<'a> DecryptedDriveEvent<'a> {
	/// Decrypt/convert one wire drive event. Only `ItemFavorite` is fallible (it
	/// requires server-supplied size/version/region/bucket/chunks/metadata);
	/// every other arm degrades gracefully. Extracted from `try_from_encrypted`
	/// so a failure here can be turned into a `DriveMalformed` event instead of
	/// losing the whole message and forcing a resync.
	fn try_blocking_from_encrypted(
		crypter: &impl MetaCrypter,
		inner: DriveEventType<'a>,
	) -> Result<Self, Error> {
		Ok(match inner {
			DriveEventType::FileRename(e) => DecryptedDriveEvent::FileMetadataChanged(
				FileMetadataChanged::blocking_from_encrypted(
					crypter,
					e.uuid,
					e.stable_uuid,
					e.metadata,
				),
			),
			DriveEventType::FileArchiveRestored(e) => DecryptedDriveEvent::FileArchiveRestored(
				FileArchiveRestored::blocking_from_encrypted(crypter, e),
			),
			DriveEventType::FileNew(e) => {
				DecryptedDriveEvent::FileNew(FileNew::blocking_from_encrypted(crypter, e))
			}
			DriveEventType::FileRestore(e) => {
				DecryptedDriveEvent::FileRestore(FileRestore::blocking_from_encrypted(crypter, e))
			}
			DriveEventType::FileMove(e) => {
				DecryptedDriveEvent::FileMove(FileMove::blocking_from_encrypted(crypter, e))
			}
			DriveEventType::FileTrash(e) => DecryptedDriveEvent::FileTrash(e),
			DriveEventType::FileArchived(e) => DecryptedDriveEvent::FileArchived(e),
			DriveEventType::FolderRename(e) => DecryptedDriveEvent::FolderMetadataChanged(
				FolderMetadataChanged::blocking_from_encrypted(crypter, e.uuid, e.name),
			),
			DriveEventType::FolderTrash(e) => DecryptedDriveEvent::FolderTrash(e),
			DriveEventType::FolderMove(e) => {
				DecryptedDriveEvent::FolderMove(FolderMove::blocking_from_encrypted(crypter, e))
			}
			DriveEventType::FolderSubCreated(e) => DecryptedDriveEvent::FolderSubCreated(
				FolderSubCreated::blocking_from_encrypted(crypter, e),
			),
			DriveEventType::FolderRestore(e) => DecryptedDriveEvent::FolderRestore(
				FolderRestore::blocking_from_encrypted(crypter, e),
			),
			DriveEventType::FolderColorChanged(e) => DecryptedDriveEvent::FolderColorChanged(e),
			DriveEventType::FolderMetadataChanged(e) => DecryptedDriveEvent::FolderMetadataChanged(
				FolderMetadataChanged::blocking_from_encrypted(crypter, e.uuid, e.meta),
			),
			DriveEventType::FolderDeletedPermanent(e) => {
				DecryptedDriveEvent::FolderDeletedPermanent(e)
			}
			DriveEventType::FileDeletedPermanent(e) => DecryptedDriveEvent::FileDeletedPermanent(e),
			DriveEventType::FileMetadataChanged(e) => DecryptedDriveEvent::FileMetadataChanged(
				FileMetadataChanged::blocking_from_encrypted(
					crypter,
					e.uuid,
					e.stable_uuid,
					e.metadata,
				),
			),
			DriveEventType::ItemFavorite(e) => DecryptedDriveEvent::ItemFavorite(
				ItemFavorite::try_blocking_from_encrypted(crypter, e)?,
			),
			DriveEventType::TrashEmpty => DecryptedDriveEvent::TrashEmpty,
			DriveEventType::DeleteAll => DecryptedDriveEvent::DeleteAll,
			DriveEventType::DeleteVersioned => DecryptedDriveEvent::DeleteVersioned,
		})
	}
}

#[derive(Debug, Clone, PartialEq, Eq, CowHelpers)]
pub enum DecryptedChatEvent<'a> {
	MessageNew(ChatMessageNew),
	Typing(ChatTyping<'a>),
	ConversationsNew(ChatConversationsNew),
	MessageDelete(ChatMessageDelete),
	MessageEmbedDisabled(ChatMessageEmbedDisabled),
	ConversationParticipantLeft(ChatConversationParticipantLeft),
	ConversationDeleted(ChatConversationDeleted),
	MessageEdited(ChatMessageEdited<'a>),
	ConversationNameEdited(ChatConversationNameEdited<'a>),
	ConversationParticipantNew(ChatConversationParticipantNew),
}

#[derive(Debug, Clone, PartialEq, Eq, CowHelpers)]
pub enum DecryptedNoteEvent<'a> {
	ContentEdited(NoteContentEdited<'a>),
	Archived(NoteArchived),
	Deleted(NoteDeleted),
	TitleEdited(NoteTitleEdited<'a>),
	ParticipantPermissions(NoteParticipantPermissions),
	Restored(NoteRestored),
	ParticipantRemoved(NoteParticipantRemoved),
	ParticipantNew(NoteParticipantNew),
	New(NoteNew),
}

#[derive(Debug, Clone, PartialEq, Eq, CowHelpers)]
pub enum DecryptedContactEvent<'a> {
	ContactRequestReceived(ContactRequestReceived<'a>),
}

#[derive(Debug, Clone, PartialEq, Eq, CowHelpers)]
pub enum DecryptedGeneralEvent<'a> {
	PasswordChanged,
	NewEvent(NewEvent<'a>),
}

impl DecryptedDriveEvent<'_> {
	pub fn event_type(&self) -> &'static str {
		match self {
			Self::FileArchiveRestored(_) => "fileArchiveRestored",
			Self::FileNew(_) => "fileNew",
			Self::FileRestore(_) => "fileRestore",
			Self::FileMove(_) => "fileMove",
			Self::FileTrash(_) => "fileTrash",
			Self::FileArchived(_) => "fileArchived",
			Self::FolderTrash(_) => "folderTrash",
			Self::FolderMove(_) => "folderMove",
			Self::FolderSubCreated(_) => "folderSubCreated",
			Self::FolderRestore(_) => "folderRestore",
			Self::FolderColorChanged(_) => "folderColorChanged",
			Self::TrashEmpty => "trashEmpty",
			Self::ItemFavorite(_) => "itemFavorite",
			Self::FileDeletedPermanent(_) => "fileDeletedPermanent",
			Self::FolderMetadataChanged(_) => "folderMetadataChanged",
			Self::FolderDeletedPermanent(_) => "folderDeletedPermanent",
			Self::FileMetadataChanged(_) => "fileMetadataChanged",
			Self::DeleteAll => "deleteAll",
			Self::DeleteVersioned => "deleteVersioned",
		}
	}
}

impl DecryptedChatEvent<'_> {
	pub fn event_type(&self) -> &'static str {
		match self {
			Self::MessageNew(_) => "chatMessageNew",
			Self::Typing(_) => "chatTyping",
			Self::ConversationsNew(_) => "chatConversationsNew",
			Self::MessageDelete(_) => "chatMessageDelete",
			Self::MessageEmbedDisabled(_) => "chatMessageEmbedDisabled",
			Self::ConversationParticipantLeft(_) => "chatConversationParticipantLeft",
			Self::ConversationDeleted(_) => "chatConversationDeleted",
			Self::MessageEdited(_) => "chatMessageEdited",
			Self::ConversationNameEdited(_) => "chatConversationNameEdited",
			Self::ConversationParticipantNew(_) => "chatConversationParticipantNew",
		}
	}
}

impl DecryptedNoteEvent<'_> {
	pub fn event_type(&self) -> &'static str {
		match self {
			Self::ContentEdited(_) => "noteContentEdited",
			Self::Archived(_) => "noteArchived",
			Self::Deleted(_) => "noteDeleted",
			Self::TitleEdited(_) => "noteTitleEdited",
			Self::ParticipantPermissions(_) => "noteParticipantPermissions",
			Self::Restored(_) => "noteRestored",
			Self::ParticipantRemoved(_) => "noteParticipantRemoved",
			Self::ParticipantNew(_) => "noteParticipantNew",
			Self::New(_) => "noteNew",
		}
	}
}

impl DecryptedContactEvent<'_> {
	pub fn event_type(&self) -> &'static str {
		match self {
			Self::ContactRequestReceived(_) => "contactRequestReceived",
		}
	}
}

impl DecryptedGeneralEvent<'_> {
	pub fn event_type(&self) -> &'static str {
		match self {
			Self::PasswordChanged => "passwordChanged",
			Self::NewEvent(_) => "newEvent",
		}
	}
}

/// A lock announcement; see [`LockEventType`] for what each kind means and what is not
/// guaranteed. Nothing in it is encrypted.
#[derive(Debug, Clone, PartialEq, Eq, CowHelpers)]
pub enum DecryptedLockEvent<'a> {
	Acquired(LockAnnouncement<'a>),
	Released(LockAnnouncement<'a>),
	Timeout(LockAnnouncement<'a>),
}

impl<'a> DecryptedLockEvent<'a> {
	pub fn event_type(&self) -> &'static str {
		match self {
			Self::Acquired(_) => "lockAcquired",
			Self::Released(_) => "lockReleased",
			Self::Timeout(_) => "lockTimeout",
		}
	}

	/// The lease the announcement is about, whichever kind it is.
	pub fn announcement(&self) -> &LockAnnouncement<'a> {
		match self {
			Self::Acquired(a) | Self::Released(a) | Self::Timeout(a) => a,
		}
	}
}

impl<'a> From<LockEventType<'a>> for DecryptedLockEvent<'a> {
	fn from(event: LockEventType<'a>) -> Self {
		match event {
			LockEventType::LockAcquired(a) => Self::Acquired(a),
			LockEventType::LockReleased(a) => Self::Released(a),
			LockEventType::LockTimeout(a) => Self::Timeout(a),
		}
	}
}

/// The `event_type()` string this wire event will present as AFTER decryption.
///
/// Mirrors the fold performed by [`DecryptedSocketEvent::try_from_encrypted`]:
/// the rename wire events are absorbed into `*MetadataChanged` (they have no
/// dispatch-side variant of their own); every other variant's name is identical
/// across the wire/dispatch boundary. The pre-decryption listener gate must key
/// on THIS name — the only one the exported listener API advertises — or
/// type-filtered listeners never see folded events: the wire name fails their
/// filter before decryption, and the dispatch name is only produced after it.
/// The drive match is deliberately exhaustive (no wildcard) so adding a wire
/// variant fails to compile here, forcing a decision about its fold; changing
/// the fold of an EXISTING variant in `try_blocking_from_encrypted` still
/// needs a matching edit below.
///
/// One fold is invisible here by construction: any drive event whose payload
/// FAILS to decrypt folds into `driveMalformed` at runtime, which cannot be
/// predicted from the wire variant. `should_decrypt_event` compensates by
/// passing every drive event through for `driveMalformed` filters.
pub(crate) fn dispatch_event_type(event: &SocketEvent<'_>) -> &'static str {
	match event {
		SocketEvent::Drive { inner, .. } => match inner {
			DriveEventType::FileRename(_) => "fileMetadataChanged",
			DriveEventType::FolderRename(_) => "folderMetadataChanged",
			DriveEventType::FileArchived(_)
			| DriveEventType::FileArchiveRestored(_)
			| DriveEventType::FileDeletedPermanent(_)
			| DriveEventType::FileMetadataChanged(_)
			| DriveEventType::FileMove(_)
			| DriveEventType::FileNew(_)
			| DriveEventType::FileRestore(_)
			| DriveEventType::FileTrash(_)
			| DriveEventType::FolderTrash(_)
			| DriveEventType::FolderMove(_)
			| DriveEventType::FolderSubCreated(_)
			| DriveEventType::FolderRestore(_)
			| DriveEventType::FolderColorChanged(_)
			| DriveEventType::FolderMetadataChanged(_)
			| DriveEventType::FolderDeletedPermanent(_)
			| DriveEventType::ItemFavorite(_)
			| DriveEventType::TrashEmpty
			| DriveEventType::DeleteAll
			| DriveEventType::DeleteVersioned => inner.event_type(),
		},
		other => other.event_type(),
	}
}

impl DecryptedSocketEvent<'_> {
	pub(crate) async fn try_from_encrypted<T>(
		crypter: &impl MetaCrypter,
		private_key: &PrivateKey,
		user_id: u64,
		event: Yoke<SocketEvent<'static>, T>,
	) -> Result<Yoke<DecryptedSocketEvent<'static>, T>, Error>
	where
		T: StableDeref + Send,
		<T as Deref>::Target: AsRef<str> + 'static,
	{
		runtime::do_cpu_intensive(|| {
			event.try_map_project(|e, _| {
				Ok(match e {
					SocketEvent::Drive {
						inner,
						drive_message_id,
					} => match DecryptedDriveEvent::try_blocking_from_encrypted(crypter, inner) {
						Ok(inner) => DecryptedSocketEvent::Drive {
							inner,
							drive_message_id,
						},
						// The event happened; its payload just couldn't be decrypted
						// (e.g. an item-favorite missing server-supplied fields). Surface
						// it with its id instead of dropping the whole message and
						// forcing a resync.
						Err(e) => {
							tracing::debug!(
								"drive event {drive_message_id} could not be decrypted, surfacing as malformed: {e}"
							);
							DecryptedSocketEvent::DriveMalformed { drive_message_id }
						}
					},
					SocketEvent::DriveMalformed { drive_message_id } => {
						DecryptedSocketEvent::DriveMalformed { drive_message_id }
					}
					SocketEvent::Chat {
						inner,
						chat_message_id,
					} => {
						let inner = match inner {
							ChatEventType::ChatMessageNew(e) => DecryptedChatEvent::MessageNew(
								ChatMessageNew::try_blocking_from_rsa_encrypted(private_key, e)?,
							),
							ChatEventType::ChatTyping(e) => DecryptedChatEvent::Typing(e),
							ChatEventType::ChatConversationsNew(e) => {
								DecryptedChatEvent::ConversationsNew(
									ChatConversationsNew::blocking_from_rsa_encrypted(
										private_key,
										user_id,
										e,
									),
								)
							}
							ChatEventType::ChatMessageDelete(e) => {
								DecryptedChatEvent::MessageDelete(e)
							}
							ChatEventType::ChatMessageEmbedDisabled(e) => {
								DecryptedChatEvent::MessageEmbedDisabled(e)
							}
							ChatEventType::ChatConversationParticipantLeft(e) => {
								DecryptedChatEvent::ConversationParticipantLeft(e)
							}
							ChatEventType::ChatConversationDeleted(e) => {
								DecryptedChatEvent::ConversationDeleted(e)
							}
							ChatEventType::ChatMessageEdited(e) => {
								DecryptedChatEvent::MessageEdited(
									ChatMessageEdited::try_blocking_from_rsa_encrypted(
										private_key,
										e,
									)?,
								)
							}
							ChatEventType::ChatConversationNameEdited(e) => {
								DecryptedChatEvent::ConversationNameEdited(
									ChatConversationNameEdited::try_blocking_from_rsa_encrypted(
										private_key,
										e,
									)?,
								)
							}
							ChatEventType::ChatConversationParticipantNew(e) => {
								DecryptedChatEvent::ConversationParticipantNew(e.into())
							}
						};
						DecryptedSocketEvent::Chat {
							inner,
							chat_message_id,
						}
					}
					SocketEvent::Note {
						inner,
						note_message_id,
					} => {
						let inner = match inner {
							NoteEventType::NoteContentEdited(e) => {
								DecryptedNoteEvent::ContentEdited(
									NoteContentEdited::try_blocking_from_rsa_encrypted(
										private_key,
										e,
									)?,
								)
							}
							NoteEventType::NoteArchived(e) => DecryptedNoteEvent::Archived(e),
							NoteEventType::NoteDeleted(e) => DecryptedNoteEvent::Deleted(e),
							NoteEventType::NoteTitleEdited(e) => DecryptedNoteEvent::TitleEdited(
								NoteTitleEdited::try_blocking_from_rsa_encrypted(private_key, e)?,
							),
							NoteEventType::NoteParticipantPermissions(e) => {
								DecryptedNoteEvent::ParticipantPermissions(e)
							}
							NoteEventType::NoteRestored(e) => DecryptedNoteEvent::Restored(e),
							NoteEventType::NoteParticipantRemoved(e) => {
								DecryptedNoteEvent::ParticipantRemoved(e)
							}
							NoteEventType::NoteParticipantNew(e) => {
								DecryptedNoteEvent::ParticipantNew(e.into())
							}
							NoteEventType::NoteNew(e) => DecryptedNoteEvent::New(e.into()),
						};
						DecryptedSocketEvent::Note {
							inner,
							note_message_id,
						}
					}
					SocketEvent::Contact {
						inner,
						contact_message_id,
					} => {
						let inner = match inner {
							ContactEventType::ContactRequestReceived(e) => {
								DecryptedContactEvent::ContactRequestReceived(e)
							}
						};
						DecryptedSocketEvent::Contact {
							inner,
							contact_message_id,
						}
					}
					SocketEvent::General {
						inner,
						general_message_id,
					} => {
						let inner = match inner {
							GeneralEventType::PasswordChanged => {
								DecryptedGeneralEvent::PasswordChanged
							}
							GeneralEventType::NewEvent(e) => DecryptedGeneralEvent::NewEvent(e),
						};
						DecryptedSocketEvent::General {
							inner,
							general_message_id,
						}
					}
					SocketEvent::Lock {
						inner,
						lock_message_id,
					} => DecryptedSocketEvent::Lock {
						inner: inner.into(),
						lock_message_id,
					},
				})
			})
		})
		.await
	}
}

#[derive(Debug, Clone, PartialEq, Eq, CowHelpers)]
pub struct FileRename<'a> {
	pub uuid: Uuid,
	pub metadata: FileMeta<'a>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileArchiveRestored {
	pub current_uuid: Uuid,
	pub file: RemoteFile,
}

impl<'a> FileArchiveRestored {
	fn blocking_from_encrypted(
		crypter: &impl MetaCrypter,
		event: filen_types::api::v3::socket::FileArchiveRestored<'a>,
	) -> Self {
		Self {
			current_uuid: event.current_uuid,
			file: RemoteFile {
				uuid: event.uuid,
				stable_uuid: event.stable_uuid,
				meta: FileMeta::blocking_from_encrypted(event.metadata, crypter, event.version)
					.into_owned_cow(),
				parent: event.parent,
				size: event.size,
				favorited: event.favorited,
				region: event.region.into_owned(),
				bucket: event.bucket.into_owned(),
				timestamp: event.timestamp,
				chunks: event.chunks,
			},
		}
	}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileNew(pub RemoteFile);

impl<'a> FileNew {
	fn blocking_from_encrypted(
		crypter: &impl MetaCrypter,
		event: filen_types::api::v3::socket::FileNew<'a>,
	) -> Self {
		Self(RemoteFile {
			uuid: event.uuid,
			stable_uuid: event.stable_uuid,
			meta: FileMeta::blocking_from_encrypted(event.metadata, crypter, event.version)
				.into_owned_cow(),
			parent: event.parent,
			size: event.size,
			favorited: event.favorited,
			region: event.region.into_owned(),
			bucket: event.bucket.into_owned(),
			timestamp: event.timestamp,
			chunks: event.chunks,
		})
	}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRestore(pub RemoteFile);

impl<'a> FileRestore {
	fn blocking_from_encrypted(
		crypter: &impl MetaCrypter,
		event: filen_types::api::v3::socket::FileRestore<'a>,
	) -> Self {
		Self(RemoteFile {
			uuid: event.uuid,
			stable_uuid: event.stable_uuid,
			meta: FileMeta::blocking_from_encrypted(event.metadata, crypter, event.version)
				.into_owned_cow(),
			parent: event.parent,
			size: event.size,
			favorited: event.favorited,
			region: event.region.into_owned(),
			bucket: event.bucket.into_owned(),
			timestamp: event.timestamp,
			chunks: event.chunks,
		})
	}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileMove(pub RemoteFile);
impl<'a> FileMove {
	fn blocking_from_encrypted(
		crypter: &impl MetaCrypter,
		event: filen_types::api::v3::socket::FileMove<'a>,
	) -> Self {
		Self(RemoteFile {
			uuid: event.uuid,
			stable_uuid: event.stable_uuid,
			meta: FileMeta::blocking_from_encrypted(event.metadata, crypter, event.version)
				.into_owned_cow(),
			parent: event.parent,
			size: event.size,
			favorited: event.favorited,
			region: event.region.into_owned(),
			bucket: event.bucket.into_owned(),
			timestamp: event.timestamp,
			chunks: event.chunks,
		})
	}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderMove(pub RemoteDirectory);
impl<'a> FolderMove {
	fn blocking_from_encrypted(
		crypter: &impl MetaCrypter,
		event: filen_types::api::v3::socket::FolderMove<'a>,
	) -> Self {
		Self(RemoteDirectory {
			uuid: event.uuid,
			parent: event.parent,
			color: DirColor::Default,
			favorited: event.favorited,
			timestamp: event.timestamp,
			meta: DirectoryMeta::blocking_from_encrypted(event.name, crypter).into_owned_cow(),
		})
	}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderSubCreated(pub RemoteDirectory);
impl<'a> FolderSubCreated {
	fn blocking_from_encrypted(
		crypter: &impl MetaCrypter,
		event: filen_types::api::v3::socket::FolderSubCreated<'a>,
	) -> Self {
		Self(RemoteDirectory {
			uuid: event.uuid,
			parent: event.parent,
			color: DirColor::Default,
			favorited: event.favorited,
			timestamp: event.timestamp,
			meta: DirectoryMeta::blocking_from_encrypted(event.name, crypter).into_owned_cow(),
		})
	}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderRestore(pub RemoteDirectory);
impl<'a> FolderRestore {
	fn blocking_from_encrypted(
		crypter: &impl MetaCrypter,
		event: filen_types::api::v3::socket::FolderRestore<'a>,
	) -> Self {
		Self(RemoteDirectory {
			uuid: event.uuid,
			parent: event.parent,
			color: DirColor::Default,
			favorited: event.favorited,
			timestamp: event.timestamp,
			meta: DirectoryMeta::blocking_from_encrypted(event.name, crypter).into_owned_cow(),
		})
	}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatMessageNew(pub ChatMessage);
impl<'a> ChatMessageNew {
	fn try_blocking_from_rsa_encrypted(
		private_key: &PrivateKey,
		event: filen_types::api::v3::socket::ChatMessageNew<'a>,
	) -> Result<Self, Error> {
		let key = NoteOrChatKeyStruct::blocking_try_decrypt_rsa(private_key, &event.metadata)?;
		let chat_message_encrypted = ChatMessageEncrypted {
			chat: event.chat,
			inner: event.inner,
			reply_to: event.reply_to,
			embed_disabled: event.embed_disabled,
			edited: false,
			edited_timestamp: DateTime::<Utc>::default(),
			sent_timestamp: event.sent_timestamp,
		};
		Ok(Self(ChatMessage::blocking_decrypt(
			chat_message_encrypted,
			Some(&key),
		)))
	}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatConversationsNew(pub Chat);
impl<'a> ChatConversationsNew {
	fn blocking_from_rsa_encrypted(
		private_key: &PrivateKey,
		user_id: u64,
		event: filen_types::api::v3::socket::ChatConversationsNew<'a>,
	) -> Self {
		let (key, _, _, participants) = crate::chats::blocking_decrypt_chat_parts(
			user_id,
			private_key,
			event.participants,
			None,
			None,
		);

		Self(Chat {
			uuid: event.uuid,
			last_message: None,
			owner_id: event.owner_id,
			key,
			name: None,
			participants,
			muted: false,
			created: event.added_timestamp,
			last_focus: None,
		})
	}
}

#[derive(Debug, Clone, PartialEq, Eq, CowHelpers)]
pub struct NoteContentEdited<'a> {
	pub note: Uuid,
	pub content: MaybeEncrypted<'a, str>,
	pub note_type: NoteType,
	pub editor_id: u64,
	pub edited_timestamp: DateTime<Utc>,
}

impl<'a> NoteContentEdited<'a> {
	fn try_blocking_from_rsa_encrypted(
		private_key: &PrivateKey,
		event: filen_types::api::v3::socket::NoteContentEdited<'a>,
	) -> Result<Self, Error> {
		let note_key = NoteOrChatKeyStruct::blocking_try_decrypt_rsa(private_key, &event.metadata)?;
		Ok(Self {
			note: event.note,
			note_type: event.note_type,
			editor_id: event.editor_id,
			edited_timestamp: event.edited_timestamp,
			content: match crate::notes::crypto::NoteContent::blocking_try_decrypt(
				&note_key,
				&event.content,
			) {
				Ok(decrypted_content) => MaybeEncrypted::Decrypted(Cow::Owned(decrypted_content)),
				Err(_) => MaybeEncrypted::Encrypted(event.content),
			},
		})
	}
}

#[derive(Debug, Clone, PartialEq, Eq, CowHelpers)]
pub struct NoteTitleEdited<'a> {
	pub note: Uuid,
	pub new_title: MaybeEncrypted<'a, str>,
}

impl<'a> NoteTitleEdited<'a> {
	fn try_blocking_from_rsa_encrypted(
		private_key: &PrivateKey,
		event: filen_types::api::v3::socket::NoteTitleEdited<'a>,
	) -> Result<Self, Error> {
		let note_key = NoteOrChatKeyStruct::blocking_try_decrypt_rsa(private_key, &event.metadata)
			.context("NoteTitleEdited")?;
		Ok(Self {
			note: event.note,
			new_title: match crate::notes::crypto::NoteTitle::blocking_try_decrypt(
				&note_key,
				&event.title,
			) {
				Ok(decrypted_title) => MaybeEncrypted::Decrypted(Cow::Owned(decrypted_title)),
				Err(_) => MaybeEncrypted::Encrypted(event.title),
			},
		})
	}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteParticipantNew {
	pub note: Uuid,
	pub participant: NoteParticipant,
}

impl From<filen_types::api::v3::socket::NoteParticipantNew<'_>> for NoteParticipantNew {
	fn from(value: filen_types::api::v3::socket::NoteParticipantNew<'_>) -> Self {
		Self {
			note: value.note,
			participant: value.participant.into(),
		}
	}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteNew {
	pub note: Uuid,
}
impl From<filen_types::api::v3::socket::NoteNew<'_>> for NoteNew {
	fn from(value: filen_types::api::v3::socket::NoteNew<'_>) -> Self {
		Self { note: value.note }
	}
}

#[derive(Debug, Clone, PartialEq, Eq, CowHelpers)]
pub struct ChatMessageEdited<'a> {
	pub chat: Uuid,
	pub uuid: Uuid,
	pub edited_timestamp: DateTime<Utc>,
	pub new_content: MaybeEncrypted<'a, str>,
}
impl<'a> ChatMessageEdited<'a> {
	fn try_blocking_from_rsa_encrypted(
		private_key: &PrivateKey,
		event: filen_types::api::v3::socket::ChatMessageEdited<'a>,
	) -> Result<Self, Error> {
		let chat_key = NoteOrChatKeyStruct::blocking_try_decrypt_rsa(private_key, &event.metadata)?;
		Ok(Self {
			chat: event.chat,
			uuid: event.uuid,
			edited_timestamp: event.edited_timestamp,
			new_content: match crate::chats::crypto::ChatMessage::blocking_try_decrypt(
				&chat_key,
				&event.message,
			) {
				Ok(decrypted_content) => MaybeEncrypted::Decrypted(Cow::Owned(decrypted_content)),
				Err(_) => MaybeEncrypted::Encrypted(event.message),
			},
		})
	}
}

#[derive(Debug, Clone, PartialEq, Eq, CowHelpers)]
pub struct ChatConversationNameEdited<'a> {
	pub chat: Uuid,
	pub new_name: MaybeEncrypted<'a, str>,
}

impl<'a> ChatConversationNameEdited<'a> {
	fn try_blocking_from_rsa_encrypted(
		private_key: &PrivateKey,
		event: filen_types::api::v3::socket::ChatConversationNameEdited<'a>,
	) -> Result<Self, Error> {
		let chat_key = NoteOrChatKeyStruct::blocking_try_decrypt_rsa(private_key, &event.metadata)
			.context("ChatConversationNameEdited")?;
		Ok(Self {
			chat: event.uuid,
			new_name: match crate::chats::crypto::ChatName::blocking_try_decrypt(
				&chat_key,
				&event.name,
			) {
				Ok(decrypted_name) => MaybeEncrypted::Decrypted(Cow::Owned(decrypted_name)),
				Err(_) => MaybeEncrypted::Encrypted(event.name),
			},
		})
	}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemFavorite(pub NonRootItemType<'static, Normal>);
impl<'a> ItemFavorite {
	fn try_blocking_from_encrypted(
		crypter: &impl MetaCrypter,
		event: filen_types::api::v3::socket::ItemFavorite<'a>,
	) -> Result<Self, Error> {
		Ok(ItemFavorite(match event.item_type {
			filen_types::fs::ObjectType::File => {
				let size = event.size.ok_or_else(|| {
					Error::custom(ErrorKind::Response, "missing size for file favorite event")
				})?;
				NonRootItemType::File(Cow::Owned(RemoteFile {
					uuid: event.uuid,
					stable_uuid: event.stable_uuid.ok_or_else(|| {
						Error::custom(
							ErrorKind::Response,
							"missing stableUUID for file favorite event",
						)
					})?,
					meta: FileMeta::blocking_from_encrypted(
						event.metadata.ok_or_else(|| {
							Error::custom(
								ErrorKind::Response,
								"missing metadata for file favorite event",
							)
						})?,
						crypter,
						event.version.ok_or_else(|| {
							Error::custom(
								ErrorKind::Response,
								"missing version for file favorite event",
							)
						})?,
					)
					.into_owned_cow(),
					parent: event.parent,
					size,
					favorited: event.value,
					region: event
						.region
						.ok_or_else(|| {
							Error::custom(
								ErrorKind::Response,
								"missing region for file favorite event",
							)
						})?
						.into_owned(),
					bucket: event
						.bucket
						.ok_or_else(|| {
							Error::custom(
								ErrorKind::Response,
								"missing bucket for file favorite event",
							)
						})?
						.into_owned(),
					timestamp: event.timestamp,
					chunks: event.chunks.ok_or_else(|| {
						Error::custom(
							ErrorKind::Response,
							"missing chunks for file favorite event",
						)
					})?,
				}))
			}
			filen_types::fs::ObjectType::Dir => NonRootItemType::Dir(Cow::Owned(RemoteDirectory {
				uuid: event.uuid,
				parent: event.parent,
				color: event.color.into_owned_cow(),
				favorited: event.value,
				timestamp: event.timestamp,
				meta: DirectoryMeta::blocking_from_encrypted(
					event.name_encrypted.ok_or_else(|| {
						Error::custom(
							ErrorKind::Response,
							"missing metadata for file favorite event",
						)
					})?,
					crypter,
				)
				.into_owned_cow(),
			})),
		}))
	}
}

#[filen_macros::napi_mirror(export)]
#[js_type]
pub struct ChatConversationParticipantNew {
	pub chat: Uuid,
	pub participant: ChatParticipant,
}

impl<'a> From<filen_types::api::v3::socket::ChatConversationParticipantNew<'a>>
	for ChatConversationParticipantNew
{
	fn from(event: filen_types::api::v3::socket::ChatConversationParticipantNew<'a>) -> Self {
		Self {
			chat: event.chat,
			participant: ChatParticipant {
				user_id: event.user_id,
				email: event.email.into_owned(),
				avatar: event.avatar.map(|a| a.into_owned()),
				nick_name: event.nick_name.map(|n| n.into_owned()),
				permissions_add: event.permissions_add,
				added: event.added_timestamp,
				appear_offline: event.appear_offline,
				last_active: event.last_active,
			},
		}
	}
}

#[derive(Debug, Clone, PartialEq, Eq, CowHelpers)]
pub struct FolderMetadataChanged<'a> {
	pub uuid: Uuid,
	pub meta: DirectoryMeta<'a>,
}

impl<'a> FolderMetadataChanged<'a> {
	fn blocking_from_encrypted(
		crypter: &impl MetaCrypter,
		uuid: Uuid,
		encrypted_string: EncryptedString<'a>,
	) -> Self {
		Self {
			uuid,
			meta: DirectoryMeta::blocking_from_encrypted(encrypted_string, crypter),
		}
	}
}

#[derive(Debug, Clone, PartialEq, Eq, CowHelpers)]
pub struct FileMetadataChanged<'a> {
	pub uuid: Uuid,
	pub stable_uuid: StableUuid,
	pub metadata: FileMeta<'a>,
}

/// Infers the file encryption version from the ciphertext prefix of an encrypted
/// metadata blob, mirroring `FileKey::from_string_and_meta`: V1 metadata is the
/// base64 OpenSSL EVP format ("U2FsdGVk"), V2 is prefixed "002", V3 is prefixed
/// "003". File-rename / file-metadata-changed wire events carry no version field,
/// so it must be recovered from the blob itself rather than assumed to be V2.
/// Unknown prefixes fall back to V2, the historical default for these events.
fn file_encryption_version_from_meta(meta: &EncryptedString<'_>) -> FileEncryptionVersion {
	if meta.0.starts_with("U2FsdGVk") {
		FileEncryptionVersion::V1
	} else if meta.0.starts_with("003") {
		FileEncryptionVersion::V3
	} else {
		FileEncryptionVersion::V2
	}
}

impl<'a> FileMetadataChanged<'a> {
	fn blocking_from_encrypted(
		crypter: &impl MetaCrypter,
		uuid: Uuid,
		stable_uuid: StableUuid,
		new_meta: EncryptedString<'a>,
	) -> Self {
		let version = file_encryption_version_from_meta(&new_meta);
		let metadata = FileMeta::blocking_from_encrypted(new_meta, crypter, version);

		Self {
			uuid,
			stable_uuid,
			metadata,
		}
	}
}

#[cfg(test)]
mod tests {
	use std::str::FromStr;

	use super::*;
	use crate::{crypto::v2::MasterKey, fs::meta_recovery::test_support::TEST_RSA_KEY};

	async fn decrypt_wire_message(msg: &str) -> Yoke<DecryptedSocketEvent<'static>, String> {
		let yoked = try_parse_message_from_str(msg.to_string())
			.expect("wire message should parse")
			.expect("wire message should contain an event");
		let key = MasterKey::from_str(&"a".repeat(32)).expect("valid 32-char key");
		DecryptedSocketEvent::try_from_encrypted(&key, &TEST_RSA_KEY, 1, yoked)
			.await
			.expect("decryption should not hard-fail")
	}

	/// An unknown drive event kind arrives as the wire `DriveMalformed` and must
	/// survive the decrypt step as `DecryptedSocketEvent::DriveMalformed` with its id.
	#[tokio::test]
	async fn unknown_drive_kind_decrypts_to_drive_malformed() {
		let decrypted =
			decrypt_wire_message(r#"42["file-brand-new-kind",{"driveMessageId":99}]"#).await;
		assert!(matches!(
			decrypted.get(),
			DecryptedSocketEvent::DriveMalformed {
				drive_message_id: 99
			}
		));
	}

	/// A well-formed wire event whose payload fails to decrypt/convert (an item-favorite
	/// missing the server-supplied file fields) must degrade to `DriveMalformed` with its
	/// id instead of erroring out and losing the message.
	#[tokio::test]
	async fn undecryptable_item_favorite_decrypts_to_drive_malformed() {
		let event_json = r#"["item-favorite",{"driveMessageId":77,"uuid":"11111111-1111-1111-1111-111111111111","type":"file","value":1,"parent":"22222222-2222-2222-2222-222222222222","timestamp":1000,"color":null}]"#;

		// Guard: the wire layer must parse this as a real ItemFavorite drive event —
		// otherwise this test would pass through the wire DriveMalformed path instead
		// of the decrypt-failure demotion it is meant to exercise.
		assert!(matches!(
			serde_json::from_str::<SocketEvent>(event_json).expect("wire event should parse"),
			SocketEvent::Drive {
				inner: DriveEventType::ItemFavorite(_),
				drive_message_id: 77,
			}
		));

		let decrypted = decrypt_wire_message(&format!("42{event_json}")).await;
		assert!(matches!(
			decrypted.get(),
			DecryptedSocketEvent::DriveMalformed {
				drive_message_id: 77
			}
		));
	}

	/// File-rename / file-metadata-changed wire events carry no key version, so the
	/// version has to be inferred from the encrypted metadata prefix. A V1 blob must
	/// resolve to V1 (previously hardcoded to V2, which mis-parsed V1 file keys and
	/// corrupted later downloads); V2/V3 and unknown prefixes must resolve correctly.
	#[test]
	fn file_version_is_inferred_from_meta_prefix() {
		use std::borrow::Cow;

		let v1 = EncryptedString(Cow::Borrowed("U2FsdGVkX1+deadbeef"));
		let v2 = EncryptedString(Cow::Borrowed("002deadbeef"));
		let v3 = EncryptedString(Cow::Borrowed("003deadbeef"));
		let unknown = EncryptedString(Cow::Borrowed("zzznotaversion"));

		assert_eq!(
			file_encryption_version_from_meta(&v1),
			FileEncryptionVersion::V1
		);
		assert_eq!(
			file_encryption_version_from_meta(&v2),
			FileEncryptionVersion::V2
		);
		assert_eq!(
			file_encryption_version_from_meta(&v3),
			FileEncryptionVersion::V3
		);
		assert_eq!(
			file_encryption_version_from_meta(&unknown),
			FileEncryptionVersion::V2
		);
	}
}
