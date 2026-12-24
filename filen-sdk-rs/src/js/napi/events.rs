//! napi mirrors of the filen-types items that the socket events hold: filen-types derives their
//! uniffi types itself and has no napi build, so they are written here, in the shape ubrn prints
//! them. The events only go out to JS, so these are written and never read.

use filen_types::api::v3::{
	chat::typing::ChatTypingType,
	notes::NoteType,
	socket::{
		ChatConversationDeleted, ChatConversationParticipantLeft, ChatMessageDelete,
		ChatMessageEmbedDisabled, FileArchived, FileDeletedPermanent, FileTrash,
		FolderDeletedPermanent, FolderTrash, NoteArchived, NoteDeleted, NoteParticipantPermissions,
		NoteParticipantRemoved, NoteRestored,
	},
};
use napi::bindgen_prelude::BigInt;
use napi_derive::napi;

use super::{IntoWire, Wire};

/// A record whose only field is an item's `uuid`.
macro_rules! uuid_record {
	($($ty:ident => $mirror:ident($js_name:literal)),* $(,)?) => {$(
		#[napi(object, js_name = $js_name, object_from_js = false)]
		pub struct $mirror {
			#[napi(js_name = "uuid", ts_type = "string")]
			pub uuid: String,
		}

		#[deny(unsafe_code)]
		impl Wire for $ty {
			type Wire = $mirror;
		}

		#[deny(unsafe_code)]
		impl IntoWire for $ty {
			fn into_wire(self) -> $mirror {
				$mirror {
					uuid: self.uuid.into_wire(),
				}
			}
		}
	)*};
}

uuid_record!(
	ChatConversationDeleted => ChatConversationDeletedNapi("ChatConversationDeleted"),
	ChatMessageDelete => ChatMessageDeleteNapi("ChatMessageDelete"),
	ChatMessageEmbedDisabled => ChatMessageEmbedDisabledNapi("ChatMessageEmbedDisabled"),
	FolderDeletedPermanent => FolderDeletedPermanentNapi("FolderDeletedPermanent"),
);

/// A record whose only field is a note's uuid, `note`.
macro_rules! note_record {
	($($ty:ident => $mirror:ident($js_name:literal)),* $(,)?) => {$(
		#[napi(object, js_name = $js_name, object_from_js = false)]
		pub struct $mirror {
			#[napi(js_name = "note", ts_type = "string")]
			pub note: String,
		}

		#[deny(unsafe_code)]
		impl Wire for $ty {
			type Wire = $mirror;
		}

		#[deny(unsafe_code)]
		impl IntoWire for $ty {
			fn into_wire(self) -> $mirror {
				$mirror {
					note: self.note.into_wire(),
				}
			}
		}
	)*};
}

note_record!(
	NoteArchived => NoteArchivedNapi("NoteArchived"),
	NoteDeleted => NoteDeletedNapi("NoteDeleted"),
	NoteRestored => NoteRestoredNapi("NoteRestored"),
);

#[napi(
	object,
	js_name = "ChatConversationParticipantLeft",
	object_from_js = false
)]
pub struct ChatConversationParticipantLeftNapi {
	#[napi(js_name = "uuid", ts_type = "string")]
	pub uuid: String,
	#[napi(js_name = "userId", ts_type = "bigint")]
	pub user_id: BigInt,
}

#[deny(unsafe_code)]
impl Wire for ChatConversationParticipantLeft {
	type Wire = ChatConversationParticipantLeftNapi;
}

#[deny(unsafe_code)]
impl IntoWire for ChatConversationParticipantLeft {
	fn into_wire(self) -> ChatConversationParticipantLeftNapi {
		ChatConversationParticipantLeftNapi {
			uuid: self.uuid.into_wire(),
			user_id: self.user_id.into_wire(),
		}
	}
}

#[napi(object, js_name = "FileTrash", object_from_js = false)]
pub struct FileTrashNapi {
	#[napi(js_name = "uuid", ts_type = "string")]
	pub uuid: String,
	#[napi(js_name = "stableUuid", ts_type = "string")]
	pub stable_uuid: String,
	#[napi(js_name = "newUuid", ts_type = "string | undefined")]
	pub new_uuid: Option<String>,
}

#[deny(unsafe_code)]
impl Wire for FileTrash {
	type Wire = FileTrashNapi;
}

#[deny(unsafe_code)]
impl IntoWire for FileTrash {
	fn into_wire(self) -> FileTrashNapi {
		FileTrashNapi {
			uuid: self.uuid.into_wire(),
			stable_uuid: self.stable_uuid.into_wire(),
			new_uuid: self.new_uuid.into_wire(),
		}
	}
}

#[napi(object, js_name = "FileArchived", object_from_js = false)]
pub struct FileArchivedNapi {
	#[napi(js_name = "uuid", ts_type = "string")]
	pub uuid: String,
	#[napi(js_name = "stableUuid", ts_type = "string")]
	pub stable_uuid: String,
	#[napi(js_name = "newUuid", ts_type = "string | undefined")]
	pub new_uuid: Option<String>,
}

#[deny(unsafe_code)]
impl Wire for FileArchived {
	type Wire = FileArchivedNapi;
}

#[deny(unsafe_code)]
impl IntoWire for FileArchived {
	fn into_wire(self) -> FileArchivedNapi {
		FileArchivedNapi {
			uuid: self.uuid.into_wire(),
			stable_uuid: self.stable_uuid.into_wire(),
			new_uuid: self.new_uuid.into_wire(),
		}
	}
}

#[napi(object, js_name = "FileDeletedPermanent", object_from_js = false)]
pub struct FileDeletedPermanentNapi {
	#[napi(js_name = "uuid", ts_type = "string")]
	pub uuid: String,
	#[napi(js_name = "stableUuid", ts_type = "string | undefined")]
	pub stable_uuid: Option<String>,
	#[napi(js_name = "versioned", ts_type = "boolean")]
	pub versioned: bool,
}

#[deny(unsafe_code)]
impl Wire for FileDeletedPermanent {
	type Wire = FileDeletedPermanentNapi;
}

#[deny(unsafe_code)]
impl IntoWire for FileDeletedPermanent {
	fn into_wire(self) -> FileDeletedPermanentNapi {
		FileDeletedPermanentNapi {
			uuid: self.uuid.into_wire(),
			stable_uuid: self.stable_uuid.into_wire(),
			versioned: self.versioned,
		}
	}
}

#[napi(object, js_name = "FolderTrash", object_from_js = false)]
pub struct FolderTrashNapi {
	#[napi(js_name = "parent", ts_type = "string")]
	pub parent: String,
	#[napi(js_name = "uuid", ts_type = "string")]
	pub uuid: String,
}

#[deny(unsafe_code)]
impl Wire for FolderTrash {
	type Wire = FolderTrashNapi;
}

#[deny(unsafe_code)]
impl IntoWire for FolderTrash {
	fn into_wire(self) -> FolderTrashNapi {
		FolderTrashNapi {
			parent: self.parent.into_wire(),
			uuid: self.uuid.into_wire(),
		}
	}
}

#[napi(object, js_name = "NoteParticipantPermissions", object_from_js = false)]
pub struct NoteParticipantPermissionsNapi {
	#[napi(js_name = "note", ts_type = "string")]
	pub note: String,
	#[napi(js_name = "userId", ts_type = "bigint")]
	pub user_id: BigInt,
	#[napi(js_name = "permissionsWrite", ts_type = "boolean")]
	pub permissions_write: bool,
}

#[deny(unsafe_code)]
impl Wire for NoteParticipantPermissions {
	type Wire = NoteParticipantPermissionsNapi;
}

#[deny(unsafe_code)]
impl IntoWire for NoteParticipantPermissions {
	fn into_wire(self) -> NoteParticipantPermissionsNapi {
		NoteParticipantPermissionsNapi {
			note: self.note.into_wire(),
			user_id: self.user_id.into_wire(),
			permissions_write: self.permissions_write,
		}
	}
}

#[napi(object, js_name = "NoteParticipantRemoved", object_from_js = false)]
pub struct NoteParticipantRemovedNapi {
	#[napi(js_name = "note", ts_type = "string")]
	pub note: String,
	#[napi(js_name = "userId", ts_type = "bigint")]
	pub user_id: BigInt,
}

#[deny(unsafe_code)]
impl Wire for NoteParticipantRemoved {
	type Wire = NoteParticipantRemovedNapi;
}

#[deny(unsafe_code)]
impl IntoWire for NoteParticipantRemoved {
	fn into_wire(self) -> NoteParticipantRemovedNapi {
		NoteParticipantRemovedNapi {
			note: self.note.into_wire(),
			user_id: self.user_id.into_wire(),
		}
	}
}

/// Whether a chat participant started or stopped typing.
#[napi(js_name = "ChatTypingType")]
pub enum ChatTypingTypeNapi {
	Up,
	Down,
}

#[deny(unsafe_code)]
impl Wire for ChatTypingType {
	type Wire = ChatTypingTypeNapi;
}

#[deny(unsafe_code)]
impl IntoWire for ChatTypingType {
	fn into_wire(self) -> ChatTypingTypeNapi {
		match self {
			Self::Up => ChatTypingTypeNapi::Up,
			Self::Down => ChatTypingTypeNapi::Down,
		}
	}
}

/// The kind of a note's content.
#[napi(js_name = "NoteType")]
pub enum NoteTypeNapi {
	Text,
	Md,
	Code,
	Rich,
	Checklist,
}

#[deny(unsafe_code)]
impl Wire for NoteType {
	type Wire = NoteTypeNapi;
}

#[deny(unsafe_code)]
impl IntoWire for NoteType {
	fn into_wire(self) -> NoteTypeNapi {
		match self {
			Self::Text => NoteTypeNapi::Text,
			Self::Md => NoteTypeNapi::Md,
			Self::Code => NoteTypeNapi::Code,
			Self::Rich => NoteTypeNapi::Rich,
			Self::Checklist => NoteTypeNapi::Checklist,
		}
	}
}
