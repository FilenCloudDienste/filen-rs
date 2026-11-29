use std::{
	borrow::Cow,
	collections::HashMap,
	sync::{Arc, Mutex},
};

use chrono::{DateTime, SubsecRound, Utc};
use filen_macros::js_type;
use filen_types::{
	api::v3::{
		chat::{last_focus_update::ChatLastFocusValues, typing::ChatTypingType},
		contacts::Contact,
	},
	crypto::EncryptedString,
	fs::Uuid,
	traits::CowHelpers,
};
use futures::{StreamExt, stream::FuturesUnordered};
#[cfg(feature = "multi-threaded-crypto")]
use rayon::iter::ParallelIterator;
use rsa::PrivateKey;

use crate::{
	Error, ErrorKind, api,
	auth::Client,
	crypto::{
		notes_and_chats::{NoteOrChatCarrierCryptoExt, NoteOrChatKey, NoteOrChatKeyStruct},
		shared::{CreateRandom, MetaCrypter},
	},
	error::{MetadataWasNotDecryptedError, ResultExt},
	runtime::{blocking_join, do_cpu_intensive},
	util::IntoMaybeParallelIterator,
};

#[derive(Clone, Debug, Eq)]
#[js_type(import, export, no_default, napi)]
pub struct ChatParticipant {
	pub(crate) user_id: u64,
	pub(crate) email: String,
	#[cfg_attr(
		feature = "wasm-full",
		serde(default, skip_serializing_if = "Option::is_none"),
		tsify(type = "string")
	)]
	pub(crate) avatar: Option<String>,
	pub(crate) nick_name: Option<String>,
	pub(crate) permissions_add: bool,
	#[cfg_attr(
		feature = "wasm-full",
		serde(with = "chrono::serde::ts_milliseconds"),
		tsify(type = "bigint")
	)]
	pub(crate) added: DateTime<Utc>,
	pub(crate) appear_offline: bool,
	#[cfg_attr(
		feature = "wasm-full",
		serde(with = "chrono::serde::ts_milliseconds"),
		tsify(type = "bigint")
	)]
	pub(crate) last_active: DateTime<Utc>,
}

impl PartialEq for ChatParticipant {
	fn eq(&self, other: &Self) -> bool {
		self.user_id == other.user_id
			&& self.email == other.email
			&& self.avatar == other.avatar
			&& self.nick_name == other.nick_name
			&& self.permissions_add == other.permissions_add
			&& self.added == other.added
			&& self.appear_offline == other.appear_offline
		// ignore last_active in equality checks
	}
}

impl ChatParticipant {
	pub fn email(&self) -> &str {
		&self.email
	}
}

#[js_type(import, export, napi)]
pub struct Chat {
	pub(crate) uuid: Uuid,
	#[cfg_attr(
		feature = "wasm-full",
		serde(default, skip_serializing_if = "Option::is_none")
	)]
	pub(crate) last_message: Option<ChatMessage>,
	pub(crate) owner_id: u64,
	// none if decryption fails
	#[cfg_attr(
		feature = "wasm-full",
		serde(default, skip_serializing_if = "Option::is_none"),
		tsify(type = "string")
	)]
	pub(crate) key: Option<NoteOrChatKey>,
	#[cfg_attr(
		feature = "wasm-full",
		serde(default, skip_serializing_if = "Option::is_none"),
		tsify(type = "string")
	)]
	// none if decryption fails
	pub(crate) name: Option<String>,
	pub(crate) participants: Vec<ChatParticipant>,
	pub(crate) muted: bool,
	#[cfg_attr(
		feature = "wasm-full",
		serde(with = "chrono::serde::ts_milliseconds"),
		tsify(type = "bigint")
	)]
	pub(crate) created: DateTime<Utc>,
	#[cfg_attr(
		feature = "wasm-full",
		serde(with = "filen_types::serde::time::optional"),
		tsify(type = "bigint")
	)]
	pub(crate) last_focus: Option<DateTime<Utc>>,
}

impl Chat {
	pub fn uuid(&self) -> Uuid {
		self.uuid
	}

	pub fn name(&self) -> Option<&str> {
		self.name.as_deref()
	}

	pub fn participants(&self) -> &[ChatParticipant] {
		&self.participants
	}

	pub fn last_message(&self) -> Option<&ChatMessage> {
		self.last_message.as_ref()
	}

	pub fn last_focus(&self) -> Option<DateTime<Utc>> {
		self.last_focus
	}

	pub fn muted(&self) -> bool {
		self.muted
	}

	pub fn created(&self) -> DateTime<Utc> {
		self.created
	}

	pub async fn update_name_from_encrypted(
		&mut self,
		encrypted: &EncryptedString<'_>,
	) -> Result<(), Error> {
		let key = self
			.key
			.as_ref()
			.ok_or(MetadataWasNotDecryptedError)
			.context("update_name_from_encrypted")?;
		self.name = Some(
			do_cpu_intensive(|| crypto::ChatName::blocking_try_decrypt(key, encrypted)).await?,
		);
		Ok(())
	}

	pub async fn update_chat_message_from_encrypted(
		&self,
		message: &mut ChatMessage,
		encrypted: &EncryptedString<'_>,
		edited_timestamp: DateTime<Utc>,
	) -> Result<(), Error> {
		let key = self
			.key
			.as_ref()
			.ok_or(MetadataWasNotDecryptedError)
			.context("update_chat_message_from_encrypted")?;
		message.inner.message = Some(
			do_cpu_intensive(|| crypto::ChatMessage::blocking_try_decrypt(key, encrypted)).await?,
		);
		message.edited_timestamp = edited_timestamp.round_subsecs(3);
		message.edited = true;
		Ok(())
	}

	pub async fn decrypt_string(&self, encrypted: &EncryptedString<'_>) -> Result<String, Error> {
		let key = self
			.key
			.as_ref()
			.ok_or(MetadataWasNotDecryptedError)
			.context("decrypt_chat_message")?;
		key.decrypt_meta(encrypted)
			.await
			.context("decrypt_chat_message")
	}

	// Test seam: the live tests add participants through `bulk/chat/conversations/participants/add`.
	// Gated behind the `test-seams` feature, which production builds never enable.
	/// The `bulk/chat/conversations/participants/add` item that adds `contact` to this chat, with
	/// this chat's key wrapped for the contact as [`Client::add_chat_participant`] wraps it. Test
	/// code only.
	#[cfg(feature = "test-seams")]
	pub fn participant_item_for_test(
		&self,
		contact: &Contact<'_>,
	) -> Result<
		filen_types::api::v3::bulk::chat::conversations::participants::add::Item<'static>,
		Error,
	> {
		Ok(
			filen_types::api::v3::bulk::chat::conversations::participants::add::Item {
				contact_uuid: contact.uuid,
				metadata: NoteOrChatKeyStruct::blocking_try_encrypt_rsa(
					&contact.public_key,
					self.key.as_ref().ok_or(MetadataWasNotDecryptedError)?,
				)?,
			},
		)
	}

	pub(crate) fn blocking_decrypt(
		user_id: u64,
		private_key: &PrivateKey,
		encrypted: filen_types::api::v3::chat::conversations::ChatConversation<'_>,
	) -> Self {
		let (key, name, last_message, participants) = blocking_decrypt_chat_parts(
			user_id,
			private_key,
			encrypted.participants,
			encrypted.name.as_ref(),
			encrypted.last_message_full,
		);

		Chat {
			uuid: encrypted.uuid,
			last_message,
			owner_id: encrypted.owner_id,
			key,
			name,
			participants,
			muted: encrypted.muted,
			created: encrypted.created_timestamp,
			last_focus: encrypted.last_focus,
		}
	}
}

pub(crate) fn blocking_decrypt_chat_parts(
	user_id: u64,
	private_key: &PrivateKey,
	participants: Vec<filen_types::api::v3::chat::conversations::ChatConversationParticipant<'_>>,
	encrypted_name: Option<&EncryptedString<'_>>,
	encrypted_last_messsage: Option<filen_types::api::v3::chat::messages::ChatMessageEncrypted<'_>>,
) -> (
	Option<NoteOrChatKey>,
	Option<String>,
	Option<ChatMessage>,
	Vec<ChatParticipant>,
) {
	let key = blocking_decrypt_chat_key(private_key, user_id, &participants).ok();

	let participants_closure = || {
		let mut participants = participants
			.into_iter()
			.map(|p| ChatParticipant {
				user_id: p.user_id,
				email: p.email.into_owned(),
				avatar: p.avatar.map(Cow::into_owned),
				nick_name: p.nick_name,
				permissions_add: p.permissions_add,
				added: p.added_timestamp,
				appear_offline: p.appear_offline,
				// this is so that our own last_active is always 0
				// this is because otherwise it is impossible to test
				last_active: if p.user_id == user_id {
					DateTime::<Utc>::default()
				} else {
					p.last_active
				},
			})
			.collect::<Vec<_>>();

		participants.sort_by_key(|p| p.added);
		participants
	};

	let (name, last_message, participants) = match key.as_ref() {
		Some(k) => {
			blocking_join!(
				|| {
					encrypted_name
						.as_ref()
						.and_then(|name| crypto::ChatName::blocking_try_decrypt(k, name).ok())
				},
				|| {
					encrypted_last_messsage.map(|msg| ChatMessage::blocking_decrypt(msg, Some(k)))
				},
				participants_closure
			)
		}
		None => (None, None, participants_closure()),
	};
	(key, name, last_message, participants)
}

fn blocking_decrypt_chat_key(
	private_key: &PrivateKey,
	user_id: u64,
	participants: &[filen_types::api::v3::chat::conversations::ChatConversationParticipant<'_>],
) -> Result<NoteOrChatKey, Error> {
	let participant = participants
		.iter()
		.find(|p| p.user_id == user_id)
		.ok_or_else(|| {
			Error::custom(ErrorKind::Response, "User is not a participant in the chat")
		})?;

	NoteOrChatKeyStruct::blocking_try_decrypt_rsa(private_key, &participant.metadata)
}

#[filen_macros::napi_mirror(import, export)]
#[js_type(import)]
pub struct ChatMessagePartial {
	uuid: Uuid,
	sender_id: u64,
	sender_email: String,
	#[cfg_attr(
		feature = "wasm-full",
		serde(default, skip_serializing_if = "Option::is_none"),
		tsify(type = "string")
	)]
	sender_avatar: Option<String>,
	sender_nick_name: Option<String>,
	// none if decryption fails
	#[cfg_attr(
		feature = "wasm-full",
		serde(default, skip_serializing_if = "Option::is_none"),
		tsify(type = "string")
	)]
	message: Option<String>,
}

impl ChatMessagePartial {
	fn blocking_decrypt(
		encrypted: filen_types::api::v3::chat::messages::ChatMessagePartialEncrypted<'_>,
		chat_key: Option<&NoteOrChatKey>,
	) -> Self {
		Self {
			uuid: encrypted.uuid,
			sender_id: encrypted.sender_id,
			sender_email: encrypted.sender_email.into_owned(),
			sender_avatar: encrypted.sender_avatar.map(Cow::into_owned),
			sender_nick_name: encrypted.sender_nick_name,
			message: match chat_key {
				None => None,
				Some(chat_key) => {
					crypto::ChatMessage::blocking_try_decrypt(chat_key, &encrypted.message).ok()
				}
			},
		}
	}
}

#[js_type(import, export, napi)]
pub struct ChatMessage {
	chat: Uuid,
	#[cfg_attr(feature = "wasm-full", serde(flatten))]
	inner: ChatMessagePartial,
	#[cfg_attr(
		feature = "wasm-full",
		serde(default, skip_serializing_if = "Option::is_none",)
	)]
	reply_to: Option<ChatMessagePartial>,
	embed_disabled: bool,
	edited: bool,
	#[cfg_attr(
		feature = "wasm-full",
		serde(with = "chrono::serde::ts_milliseconds"),
		tsify(type = "bigint")
	)]
	edited_timestamp: DateTime<Utc>,
	#[cfg_attr(
		feature = "wasm-full",
		serde(with = "chrono::serde::ts_milliseconds"),
		tsify(type = "bigint")
	)]
	sent_timestamp: DateTime<Utc>,
}

impl ChatMessage {
	pub(crate) fn blocking_decrypt(
		encrypted: filen_types::api::v3::chat::messages::ChatMessageEncrypted<'_>,
		private_key: Option<&NoteOrChatKey>,
	) -> Self {
		let (inner, reply_to) = blocking_join!(
			|| { ChatMessagePartial::blocking_decrypt(encrypted.inner, private_key) },
			|| {
				encrypted
					.reply_to
					.map(|r| ChatMessagePartial::blocking_decrypt(r, private_key))
			}
		);

		Self {
			chat: encrypted.chat,
			inner,
			reply_to,
			embed_disabled: encrypted.embed_disabled,
			edited: encrypted.edited,
			edited_timestamp: encrypted.edited_timestamp,
			sent_timestamp: encrypted.sent_timestamp,
		}
	}

	pub fn message(&self) -> Option<&str> {
		self.inner.message.as_deref()
	}

	pub fn uuid(&self) -> &Uuid {
		&self.inner.uuid
	}

	pub fn into_inner(self) -> ChatMessagePartial {
		self.inner
	}

	pub fn embed_disabled(&self) -> bool {
		self.embed_disabled
	}
}

/// Picks the newest message out of a list returned by `list_messages`, which is
/// sorted ascending by `sent_timestamp`. The newest message is therefore the
/// last element, not the first.
fn newest_message(messages: Vec<ChatMessage>) -> Option<ChatMessage> {
	messages.into_iter().next_back()
}

pub(crate) mod crypto {
	use std::borrow::Cow;

	use serde::{Deserialize, Serialize};

	use crate::crypto::notes_and_chats::impl_note_or_chat_carrier_crypto;

	#[derive(Deserialize, Serialize)]
	pub(crate) struct ChatName<'a> {
		#[serde(borrow)]
		name: Cow<'a, str>,
	}
	impl_note_or_chat_carrier_crypto!(ChatName, name, "chat name", str);

	#[derive(Deserialize, Serialize)]
	pub(crate) struct ChatMessage<'a> {
		#[serde(borrow)]
		message: Cow<'a, str>,
	}
	impl_note_or_chat_carrier_crypto!(ChatMessage, message, "chat message", str);
}

impl Client {
	pub async fn list_messages(&self, chat: &Chat) -> Result<Vec<ChatMessage>, Error> {
		self.list_messages_before(chat, chrono::Utc::now() + chrono::Duration::days(1))
			.await
	}

	#[tracing::instrument(name = "list_messages", skip_all, fields(chat_uuid = %chat.uuid()))]
	pub async fn list_messages_before(
		&self,
		chat: &Chat,
		before: DateTime<Utc>,
	) -> Result<Vec<ChatMessage>, Error> {
		let resp = api::v3::chat::messages::post(
			self.client(),
			&api::v3::chat::messages::Request {
				conversation: chat.uuid,
				timestamp: before,
			},
		)
		.await?;

		let id_to_avatar_map = chat
			.participants()
			.iter()
			.map(|p| (p.user_id, p))
			.collect::<HashMap<_, _>>();

		let messages = do_cpu_intensive(|| {
			let mut resp = resp
				.0
				.into_maybe_par_iter()
				.map(|message| {
					let mut msg = ChatMessage::blocking_decrypt(message, chat.key.as_ref());
					if let Some(v) = id_to_avatar_map.get(&msg.inner.sender_id) {
						if let Some(avatar_url) = &v.avatar {
							msg.inner.sender_avatar = Some(avatar_url.clone());
						}
						if let Some(nick_name) = &v.nick_name {
							msg.inner.sender_nick_name = Some(nick_name.clone());
						}
					}
					msg
				})
				.collect::<Vec<_>>();
			resp.sort_by(|a, b| {
				let order = a.sent_timestamp.cmp(&b.sent_timestamp);
				if order == std::cmp::Ordering::Equal {
					a.inner.uuid.cmp(&b.inner.uuid)
				} else {
					order
				}
			});
			resp
		})
		.await;

		Ok(messages)
	}

	#[tracing::instrument(name = "list_chats", skip_all)]
	pub async fn list_chats(&self) -> Result<Vec<Chat>, Error> {
		let resp = api::v3::chat::conversations::get(self.client()).await?;

		let user_id = self.user_id;
		let private_key = self.private_key();

		Ok(do_cpu_intensive(|| {
			let mut chats = resp
				.0
				.into_maybe_par_iter()
				.map(|chat| Chat::blocking_decrypt(user_id, private_key, chat))
				.collect::<Vec<_>>();
			chats.sort_by_key(|c| {
				c.last_message()
					.map(|m| m.sent_timestamp)
					.unwrap_or(c.created)
			});
			chats
		})
		.await)
	}

	pub async fn get_chat(&self, uuid: Uuid) -> Result<Option<Chat>, Error> {
		let chats = self.list_chats().await?;
		Ok(chats.into_iter().find(|c| c.uuid == uuid))
	}

	async fn inner_add_chat_participant(
		&self,
		key: &NoteOrChatKey,
		chat_uuid: Uuid,
		contact: &Contact<'_>,
	) -> Result<ChatParticipant, Error> {
		let (metadata, _lock) = futures::join!(
			do_cpu_intensive(|| NoteOrChatKeyStruct::blocking_try_encrypt_rsa(
				&contact.public_key,
				key
			)),
			self.lock_chats()
		);
		let _lock = _lock?;
		let resp = api::v3::chat::conversations::participants::add::post(
			self.client(),
			&api::v3::chat::conversations::participants::add::Request {
				uuid: chat_uuid,
				contact_uuid: contact.uuid,
				metadata: metadata?,
			},
		)
		.await?;

		Ok(ChatParticipant {
			user_id: contact.user_id,
			email: contact.email.to_string(),
			avatar: contact.avatar.as_ref().map(|a| a.clone().into_owned()),
			nick_name: contact.nick_name.clone(),
			permissions_add: true,
			added: resp.timestamp,
			appear_offline: resp.appear_offline,
			last_active: resp.last_active,
		})
	}

	pub async fn create_chat(&self, contacts: &[Contact<'_>]) -> Result<Chat, Error> {
		let uuid = Uuid::new_v4();
		let key = NoteOrChatKey::generate();

		let crypter = self.crypter();

		let (key_string, key_asymm_string, _lock) = futures::join!(
			do_cpu_intensive(|| NoteOrChatKeyStruct::blocking_encrypt_symmetric(&*crypter, &key)),
			do_cpu_intensive(|| NoteOrChatKeyStruct::blocking_try_encrypt_rsa(
				self.public_key(),
				&key
			)),
			self.lock_chats()
		);
		let _lock = _lock?;

		let req = api::v3::chat::conversations::create::Request {
			uuid,
			metadata: key_asymm_string?,
			owner_metadata: key_string.as_borrowed_cow(),
		};

		let (resp, avatar_url, nick_name) = futures::try_join!(
			api::v3::chat::conversations::create::post(self.client(), &req,),
			async { Ok(self.get_avatar_url().await) },
			async { Ok(self.get_nick_name().await) },
		)?;

		let mut participants = Vec::with_capacity(contacts.len() + 1);
		participants.push(ChatParticipant {
			user_id: self.user_id,
			email: self.email().to_string(),
			avatar: avatar_url.map(|a| a.to_string()),
			nick_name: nick_name.map(|n| n.to_string()),
			permissions_add: true,
			added: resp.timestamp,
			appear_offline: false,
			last_active: DateTime::<Utc>::default(),
		});

		let participants = Arc::new(Mutex::new(participants));

		let mut participant_futures = contacts
			.iter()
			.map(|contact| {
				let participants = participants.clone();
				let key = &key;
				async move {
					let participant = self.inner_add_chat_participant(key, uuid, contact).await?;
					participants
						.lock()
						.unwrap_or_else(|e| e.into_inner())
						.push(participant);
					Ok::<(), Error>(())
				}
			})
			.collect::<FuturesUnordered<_>>();

		let mut participant_error = None;
		while let Some(res) = participant_futures.next().await {
			if let Err(e) = res {
				participant_error = Some(e.with_context("add chat participant"));
				break;
			}
		}
		std::mem::drop(participant_futures);

		if let Some(e) = participant_error {
			// The conversation was already created server-side but is only partially
			// populated. Best-effort delete it so a caller retry doesn't leak a
			// half-built conversation (which otherwise accumulates against the
			// server-side create rate limit).
			let _ = api::v3::chat::conversations::delete::post(
				self.client(),
				&api::v3::chat::conversations::delete::Request { uuid: resp.uuid },
			)
			.await;
			return Err(e);
		}

		let participants = match Arc::try_unwrap(participants) {
			Ok(mutex) => Mutex::into_inner(mutex).unwrap_or_else(|e| e.into_inner()),
			// should be unreachable
			Err(arc) => arc.lock().unwrap_or_else(|e| e.into_inner()).clone(),
		};

		Ok(Chat {
			uuid: resp.uuid,
			last_message: None,
			owner_id: self.user_id,
			key: Some(key),
			name: None,
			participants,
			muted: false,
			created: resp.timestamp,
			last_focus: None,
		})
	}

	pub async fn rename_chat(&self, chat: &mut Chat, new_name: String) -> Result<(), Error> {
		let key = chat
			.key
			.as_ref()
			.ok_or(MetadataWasNotDecryptedError)
			.context("rename_chat")?;

		let (encrypted_name, _lock) = futures::join!(
			do_cpu_intensive(|| crypto::ChatName::blocking_encrypt(key, &new_name)),
			self.lock_chats()
		);
		let _lock = _lock?;

		api::v3::chat::conversations::name::edit::post(
			self.client(),
			&api::v3::chat::conversations::name::edit::Request {
				uuid: chat.uuid,
				name: encrypted_name,
			},
		)
		.await?;

		chat.name = Some(new_name);

		Ok(())
	}

	pub async fn delete_chat(&self, chat: Chat) -> Result<(), Error> {
		let _lock = self.lock_chats().await?;

		api::v3::chat::conversations::delete::post(
			self.client(),
			&api::v3::chat::conversations::delete::Request { uuid: chat.uuid },
		)
		.await
	}

	pub async fn send_chat_message<'a>(
		&self,
		chat: &'a mut Chat,
		message: String,
		reply_to: Option<ChatMessagePartial>,
	) -> Result<&'a ChatMessage, Error> {
		let key = chat
			.key
			.as_ref()
			.ok_or(MetadataWasNotDecryptedError)
			.context("send_chat_message")?;
		let uuid = Uuid::new_v4();

		let encrypted_message =
			do_cpu_intensive(|| crypto::ChatMessage::blocking_encrypt(key, &message)).await;

		let resp = api::v3::chat::send::post(
			self.client(),
			&api::v3::chat::send::Request {
				conversation: chat.uuid,
				uuid,
				message: encrypted_message,
				reply_to: reply_to.as_ref().map(|r| r.uuid),
			},
		)
		.await?;

		chat.last_message = Some(ChatMessage {
			chat: chat.uuid,
			inner: ChatMessagePartial {
				uuid,
				sender_id: self.user_id,
				sender_email: self.email().to_string(),
				// todo get real avatar
				sender_avatar: self.get_avatar_url().await.map(|a| a.to_string()),
				sender_nick_name: self.get_nick_name().await.map(|n| n.to_string()),
				message: Some(message),
			},
			reply_to,
			embed_disabled: false,
			edited: false,
			edited_timestamp: DateTime::<Utc>::default(),
			sent_timestamp: resp.timestamp,
		});

		Ok(chat.last_message.as_ref().expect("we just set it above"))
	}

	// this API is a bit annoying because ideally we'd want to allow the consumer to pass in a mutable reference to
	// the last message in the conversation if it exists, so we can update it in place
	// but we can't do this because we also need a reference to the inner key
	// and we don't want to expose that part of the struct publicly
	pub async fn edit_message(
		&self,
		chat: &Chat,
		message: &mut ChatMessage,
		new_message: String,
	) -> Result<(), Error> {
		let key = chat
			.key
			.as_ref()
			.ok_or(MetadataWasNotDecryptedError)
			.context("edit_message")?;

		let encrypted_message =
			do_cpu_intensive(|| crypto::ChatMessage::blocking_encrypt(key, &new_message)).await;

		let resp = api::v3::chat::edit::post(
			self.client(),
			&api::v3::chat::edit::Request {
				conversation: message.chat,
				uuid: message.inner.uuid,
				message: encrypted_message,
			},
		)
		.await?;

		message.inner.message = Some(new_message);
		message.edited = true;
		message.edited_timestamp = resp.timestamp;

		Ok(())
	}

	pub async fn delete_message(
		&self,
		chat: &mut Chat,
		message: &ChatMessage,
	) -> Result<(), Error> {
		let _lock = self.lock_chats().await?;

		api::v3::chat::delete::post(
			self.client(),
			&api::v3::chat::delete::Request {
				uuid: message.inner.uuid,
			},
		)
		.await?;

		// is there a last message
		if let Some(last_message) = &chat.last_message
			// is it the same message
			&& last_message.inner.uuid == message.inner.uuid
		{
			let messages = self.list_messages(chat).await?;
			chat.last_message = newest_message(messages);
		}

		Ok(())
	}

	pub async fn disable_message_embed(&self, message: &mut ChatMessage) -> Result<(), Error> {
		api::v3::chat::message::embed::disable::post(
			self.client(),
			&api::v3::chat::message::embed::disable::Request {
				uuid: message.inner.uuid,
			},
		)
		.await?;

		message.embed_disabled = true;
		Ok(())
	}

	pub async fn send_typing_signal(
		&self,
		chat: &Chat,
		signal_type: ChatTypingType,
	) -> Result<(), Error> {
		api::v3::chat::typing::post(
			self.client(),
			&api::v3::chat::typing::Request {
				conversation: chat.uuid,
				signal_type,
			},
		)
		.await
	}

	pub async fn add_chat_participant(
		&self,
		chat: &mut Chat,
		contact: &Contact<'_>,
	) -> Result<(), Error> {
		let key = chat
			.key
			.as_ref()
			.ok_or(MetadataWasNotDecryptedError)
			.context("add_chat_participant")?;

		let participant = self
			.inner_add_chat_participant(key, chat.uuid, contact)
			.await?;

		chat.participants.push(participant);

		Ok(())
	}

	pub async fn remove_chat_participant(
		&self,
		chat: &mut Chat,
		participant_id: u64,
	) -> Result<(), Error> {
		let _lock = self.lock_chats().await?;

		api::v3::chat::conversations::participants::remove::post(
			self.client(),
			&api::v3::chat::conversations::participants::remove::Request {
				uuid: chat.uuid,
				user_id: participant_id,
			},
		)
		.await?;

		chat.participants.retain(|p| p.user_id != participant_id);
		Ok(())
	}

	pub async fn mark_chat_read(&self, chat: &Chat) -> Result<(), Error> {
		api::v3::chat::conversations::read::post(
			self.client(),
			&api::v3::chat::conversations::read::Request { uuid: chat.uuid },
		)
		.await
	}

	pub async fn get_chat_unread_count(&self, chat: &Chat) -> Result<u64, Error> {
		Ok(api::v3::chat::conversations::unread::post(
			self.client(),
			&api::v3::chat::conversations::unread::Request { uuid: chat.uuid },
		)
		.await?
		.unread)
	}

	pub async fn get_all_chats_unread_count(&self) -> Result<u64, Error> {
		Ok(api::v3::chat::unread::get(self.client()).await?.unread)
	}

	pub async fn update_chat_online_status(&self, chat: &mut Chat) -> Result<(), Error> {
		let resp = api::v3::chat::conversations::online::post(
			self.client(),
			&api::v3::chat::conversations::online::Request {
				conversation: chat.uuid,
			},
		)
		.await?;
		chat.participants.iter_mut().for_each(|p| {
			if p.user_id == self.user_id {
				// our own status is always 0
				p.last_active = DateTime::<Utc>::default();
				return;
			}
			let status = resp.0.iter().find(|s| s.user_id == p.user_id);

			p.last_active = status.map_or(p.last_active, |s| s.last_active);
			p.appear_offline = status.map_or(p.appear_offline, |s| s.appear_offline);
		});

		Ok(())
	}

	pub async fn leave_chat(&self, chat: &Chat) -> Result<(), Error> {
		if self.user_id == chat.owner_id {
			return Err(
				Error::custom(ErrorKind::Server, "Owner cannot leave the chat")
					.with_context("leave conversation"),
			);
		}

		let _lock = self.lock_chats().await?;
		api::v3::chat::conversations::leave::post(
			self.client(),
			&api::v3::chat::conversations::leave::Request { uuid: chat.uuid },
		)
		.await
	}

	pub async fn update_last_chat_focus_times_now(&self, chats: &mut [Chat]) -> Result<(), Error> {
		let now = Utc::now().round_subsecs(3);
		api::v3::chat::last_focus_update::post(
			self.client(),
			&api::v3::chat::last_focus_update::Request {
				conversations: chats
					.iter()
					.map(|c| ChatLastFocusValues {
						uuid: c.uuid,
						last_focus: now,
					})
					.collect(),
			},
		)
		.await?;
		chats.iter_mut().for_each(|c| c.last_focus = Some(now));
		Ok(())
	}

	pub async fn mute_chat(&self, chat: &mut Chat, mute: bool) -> Result<(), Error> {
		let _lock = self.lock_chats().await?;
		api::v3::chat::mute::post(
			self.client(),
			&api::v3::chat::mute::Request {
				uuid: chat.uuid,
				mute,
			},
		)
		.await?;

		chat.muted = mute;

		Ok(())
	}
}

#[cfg(any(feature = "wasm-full", feature = "uniffi", feature = "napi"))]
pub mod js_impls {
	use chrono::TimeZone;
	use filen_types::{api::v3::chat::typing::ChatTypingType, fs::UuidStr};

	use crate::{
		Error, auth::JsClient, connect::js_impls::Contact, runtime::do_on_commander,
		util::WasmResultExt,
	};

	use super::{Chat, ChatMessage, ChatMessagePartial};

	#[filen_macros::js_exports]
	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen::prelude::wasm_bindgen(js_class = "Client")
	)]
	#[cfg_attr(feature = "uniffi", uniffi::export)]
	impl JsClient {
		#[cfg_attr(
			all(target_family = "wasm", target_os = "unknown"),
			wasm_bindgen::prelude::wasm_bindgen(js_name = "listMessages")
		)]
		pub async fn list_messages(&self, chat: Chat) -> Result<Vec<ChatMessage>, Error> {
			let this = self.inner();
			do_on_commander(move || async move { this.list_messages(&chat).await }).await
		}

		#[cfg_attr(
			all(target_family = "wasm", target_os = "unknown"),
			wasm_bindgen::prelude::wasm_bindgen(js_name = "listMessagesBefore")
		)]
		pub async fn list_messages_before(
			&self,
			chat: Chat,
			// todo make sure this is bigint in ts
			before: i64,
		) -> Result<Vec<ChatMessage>, Error> {
			let this = self.inner();
			do_on_commander(move || async move {
				this.list_messages_before(
					&chat,
					chrono::Utc
						.timestamp_millis_opt(before)
						.latest()
						.expect_or_throw("valid timestamp"),
				)
				.await
			})
			.await
		}

		#[cfg_attr(
			all(target_family = "wasm", target_os = "unknown"),
			wasm_bindgen::prelude::wasm_bindgen(js_name = "listChats")
		)]
		#[napi_export]
		pub async fn list_chats(&self) -> Result<Vec<Chat>, Error> {
			let this = self.inner();
			do_on_commander(move || async move { this.list_chats().await }).await
		}

		#[cfg_attr(
			all(target_family = "wasm", target_os = "unknown"),
			wasm_bindgen::prelude::wasm_bindgen(js_name = "getChat")
		)]
		pub async fn get_chat(&self, uuid: UuidStr) -> Result<Option<Chat>, Error> {
			let this = self.inner();
			do_on_commander(move || async move { this.get_chat(uuid.into()).await }).await
		}

		#[cfg_attr(
			all(target_family = "wasm", target_os = "unknown"),
			wasm_bindgen::prelude::wasm_bindgen(js_name = "createChat")
		)]
		pub async fn create_chat(&self, contacts: Vec<Contact>) -> Result<Chat, Error> {
			let this = self.inner();
			do_on_commander(move || async move {
				this.create_chat(&contacts.into_iter().map(|c| c.into()).collect::<Vec<_>>())
					.await
			})
			.await
		}

		#[cfg_attr(
			all(target_family = "wasm", target_os = "unknown"),
			wasm_bindgen::prelude::wasm_bindgen(js_name = "renameChat")
		)]
		pub async fn rename_chat(&self, chat: Chat, new_name: String) -> Result<Chat, Error> {
			let this = self.inner();
			do_on_commander(move || async move {
				let mut chat = chat;
				this.rename_chat(&mut chat, new_name).await?;
				Ok(chat)
			})
			.await
		}

		#[cfg_attr(
			all(target_family = "wasm", target_os = "unknown"),
			wasm_bindgen::prelude::wasm_bindgen(js_name = "deleteChat")
		)]
		pub async fn delete_chat(&self, chat: Chat) -> Result<(), Error> {
			let this = self.inner();
			do_on_commander(move || async move { this.delete_chat(chat).await }).await
		}

		#[cfg_attr(
			all(target_family = "wasm", target_os = "unknown"),
			wasm_bindgen::prelude::wasm_bindgen(js_name = "sendChatMessage")
		)]
		pub async fn send_chat_message(
			&self,
			mut chat: Chat,
			message: String,
			reply_to: Option<ChatMessagePartial>,
		) -> Result<Chat, Error> {
			let this = self.inner();
			do_on_commander(move || async move {
				this.send_chat_message(&mut chat, message, reply_to).await?;
				Ok(chat)
			})
			.await
		}

		#[cfg_attr(
			all(target_family = "wasm", target_os = "unknown"),
			wasm_bindgen::prelude::wasm_bindgen(js_name = "editMessage")
		)]
		pub async fn edit_message(
			&self,
			chat: Chat,
			mut message: ChatMessage,
			new_message: String,
		) -> Result<ChatMessage, Error> {
			let this = self.inner();
			do_on_commander(move || async move {
				this.edit_message(&chat, &mut message, new_message).await?;
				Ok(message)
			})
			.await
		}

		#[cfg_attr(
			all(target_family = "wasm", target_os = "unknown"),
			wasm_bindgen::prelude::wasm_bindgen(js_name = "deleteMessage")
		)]
		pub async fn delete_message(
			&self,
			mut chat: Chat,
			message: ChatMessage,
		) -> Result<Chat, Error> {
			let this = self.inner();
			do_on_commander(move || async move {
				this.delete_message(&mut chat, &message).await?;
				Ok(chat)
			})
			.await
		}

		#[cfg_attr(
			all(target_family = "wasm", target_os = "unknown"),
			wasm_bindgen::prelude::wasm_bindgen(js_name = "disableMessageEmbed")
		)]
		pub async fn disable_message_embed(
			&self,
			mut message: ChatMessage,
		) -> Result<ChatMessage, Error> {
			let this = self.inner();
			do_on_commander(move || async move {
				this.disable_message_embed(&mut message).await?;
				Ok(message)
			})
			.await
		}

		#[cfg_attr(
			all(target_family = "wasm", target_os = "unknown"),
			wasm_bindgen::prelude::wasm_bindgen(js_name = "sendTypingSignal")
		)]
		pub async fn send_typing_signal(
			&self,
			chat: Chat,
			signal_type: ChatTypingType,
		) -> Result<(), Error> {
			let this = self.inner();
			do_on_commander(
				move || async move { this.send_typing_signal(&chat, signal_type).await },
			)
			.await
		}

		#[cfg_attr(
			all(target_family = "wasm", target_os = "unknown"),
			wasm_bindgen::prelude::wasm_bindgen(js_name = "addChatParticipant")
		)]
		pub async fn add_chat_participant(
			&self,
			mut chat: Chat,
			contact: Contact,
		) -> Result<Chat, Error> {
			let this = self.inner();
			do_on_commander(move || async move {
				this.add_chat_participant(&mut chat, &contact.into())
					.await?;
				Ok(chat)
			})
			.await
		}

		#[cfg_attr(
			all(target_family = "wasm", target_os = "unknown"),
			wasm_bindgen::prelude::wasm_bindgen(js_name = "removeChatParticipant")
		)]
		pub async fn remove_chat_participant(
			&self,
			mut chat: Chat,
			participant_id: u64,
		) -> Result<Chat, Error> {
			let this = self.inner();
			do_on_commander(move || async move {
				this.remove_chat_participant(&mut chat, participant_id)
					.await?;
				Ok(chat)
			})
			.await
		}

		#[cfg_attr(
			all(target_family = "wasm", target_os = "unknown"),
			wasm_bindgen::prelude::wasm_bindgen(js_name = "markChatRead")
		)]
		pub async fn mark_chat_read(&self, chat: Chat) -> Result<(), Error> {
			let this = self.inner();
			do_on_commander(move || async move { this.mark_chat_read(&chat).await }).await
		}

		#[cfg_attr(
			all(target_family = "wasm", target_os = "unknown"),
			wasm_bindgen::prelude::wasm_bindgen(js_name = "getChatUnreadCount")
		)]
		pub async fn get_chat_unread_count(&self, chat: Chat) -> Result<u64, Error> {
			let this = self.inner();
			do_on_commander(move || async move { this.get_chat_unread_count(&chat).await }).await
		}

		#[cfg_attr(
			all(target_family = "wasm", target_os = "unknown"),
			wasm_bindgen::prelude::wasm_bindgen(js_name = "getAllChatsUnreadCount")
		)]
		pub async fn get_all_chats_unread_count(&self) -> Result<u64, Error> {
			let this = self.inner();
			do_on_commander(move || async move { this.get_all_chats_unread_count().await }).await
		}

		#[cfg_attr(
			all(target_family = "wasm", target_os = "unknown"),
			wasm_bindgen::prelude::wasm_bindgen(js_name = "updateChatOnlineStatus")
		)]
		pub async fn update_chat_online_status(&self, mut chat: Chat) -> Result<Chat, Error> {
			let this = self.inner();
			do_on_commander(move || async move {
				this.update_chat_online_status(&mut chat).await?;
				Ok(chat)
			})
			.await
		}

		#[cfg_attr(
			all(target_family = "wasm", target_os = "unknown"),
			wasm_bindgen::prelude::wasm_bindgen(js_name = "leaveChat")
		)]
		pub async fn leave_chat(&self, chat: Chat) -> Result<(), Error> {
			let this = self.inner();
			do_on_commander(move || async move { this.leave_chat(&chat).await }).await
		}

		#[cfg_attr(
			all(target_family = "wasm", target_os = "unknown"),
			wasm_bindgen::prelude::wasm_bindgen(js_name = "updateLastChatFocusTimesNow")
		)]
		pub async fn update_last_chat_focus_times_now(
			&self,
			mut chats: Vec<Chat>,
		) -> Result<Vec<Chat>, Error> {
			let this = self.inner();
			do_on_commander(move || async move {
				this.update_last_chat_focus_times_now(&mut chats).await?;
				Ok(chats)
			})
			.await
		}

		#[cfg_attr(
			all(target_family = "wasm", target_os = "unknown"),
			wasm_bindgen::prelude::wasm_bindgen(js_name = "muteChat")
		)]
		pub async fn mute_chat(&self, mut chat: Chat, mute: bool) -> Result<Chat, Error> {
			let this = self.inner();
			do_on_commander(move || async move {
				this.mute_chat(&mut chat, mute).await?;
				Ok(chat)
			})
			.await
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn message_at(secs: i64) -> ChatMessage {
		ChatMessage {
			chat: Uuid::new_v4(),
			inner: ChatMessagePartial {
				uuid: Uuid::new_v4(),
				sender_id: 1,
				sender_email: "sender@example.com".to_string(),
				sender_avatar: None,
				sender_nick_name: None,
				message: None,
			},
			reply_to: None,
			embed_disabled: false,
			edited: false,
			edited_timestamp: DateTime::<Utc>::from_timestamp(secs, 0).unwrap(),
			sent_timestamp: DateTime::<Utc>::from_timestamp(secs, 0).unwrap(),
		}
	}

	#[test]
	fn newest_message_returns_last_of_ascending_list() {
		// list_messages returns messages sorted ascending by sent_timestamp,
		// so the newest message is the last element.
		let oldest = message_at(100);
		let middle = message_at(200);
		let newest = message_at(300);
		let expected_uuid = newest.inner.uuid;

		let picked = newest_message(vec![oldest, middle, newest]).unwrap();

		assert_eq!(picked.inner.uuid, expected_uuid);
	}

	#[test]
	fn newest_message_of_empty_list_is_none() {
		assert!(newest_message(Vec::new()).is_none());
	}
}
