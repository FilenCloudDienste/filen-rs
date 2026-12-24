use std::borrow::Cow;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use filen_macros::js_type;
use filen_types::{
	api::v3::dir::link::info::LinkPasswordSalt,
	fs::{Uuid, UuidStr},
};
use rsa::PublicKey;

#[cfg(any(all(target_family = "wasm", target_os = "unknown"), feature = "napi"))]
use crate::auth::js_impls::UnauthJsClient;
use crate::{
	Error,
	auth::{JsClient, shared_client::SharedClient},
	connect::{FilePublicLink, PasswordState, PublicLinkSharedClientExt, fs::SharingRole},
	js::{
		AnySharedDir, Dir, DirPublicLink, DirPublicLinkRW, File, LinkedFile, LinkedRootDir,
		NormalDirsAndFiles, SharedDir, SharedFile, SharedInItem, SharedRootDir, SharedRootItem,
	},
	runtime::{self, do_on_commander},
};
#[cfg(feature = "uniffi")]
use crate::{
	auth::js_impls::UnauthJsClient, fs::dir::js_impl::DirContentDownloadProgressCallback,
	js::spawn_ordered_dispatch,
};
#[cfg(any(feature = "uniffi", all(target_family = "wasm", target_os = "unknown")))]
use crate::{
	fs::categories::{DirType, Linked},
	js::{AnyLinkedDir, LinkedDir, LinkedDirsAndFiles},
};

#[js_type(import, export, napi)]
pub struct Contact {
	pub uuid: Uuid,
	pub user_id: u64,
	pub email: String,
	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		tsify(type = "string"),
		serde(default, skip_serializing_if = "Option::is_none")
	)]
	#[cfg_attr(feature = "uniffi", uniffi(default = None))]
	pub avatar: Option<String>,
	pub nick_name: Option<String>,
	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		tsify(type = "bigint"),
		serde(with = "chrono::serde::ts_milliseconds")
	)]
	pub last_active: DateTime<Utc>,
	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		tsify(type = "bigint"),
		serde(with = "chrono::serde::ts_milliseconds")
	)]
	pub timestamp: DateTime<Utc>,
	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		tsify(type = "string"),
		serde(with = "filen_types::serde::rsa::public_key_der")
	)]
	pub public_key: PublicKey,
}

impl From<filen_types::api::v3::contacts::Contact<'_>> for Contact {
	fn from(c: filen_types::api::v3::contacts::Contact<'_>) -> Self {
		Self {
			uuid: c.uuid,
			user_id: c.user_id,
			email: c.email.into_owned(),
			avatar: c.avatar.map(|a| a.into_owned()),
			nick_name: c.nick_name,
			last_active: c.last_active,
			timestamp: c.timestamp,
			public_key: c.public_key,
		}
	}
}

impl From<Contact> for filen_types::api::v3::contacts::Contact<'static> {
	fn from(c: Contact) -> Self {
		Self {
			uuid: c.uuid,
			user_id: c.user_id,
			email: Cow::Owned(c.email),
			avatar: c.avatar.map(Cow::Owned),
			nick_name: c.nick_name,
			last_active: c.last_active,
			timestamp: c.timestamp,
			public_key: c.public_key,
		}
	}
}

#[js_type(import, export, napi)]
pub struct BlockedContact {
	pub uuid: Uuid,
	pub user_id: u64,
	pub email: String,
	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		tsify(type = "string"),
		serde(default, skip_serializing_if = "Option::is_none")
	)]
	#[cfg_attr(feature = "uniffi", uniffi(default = None))]
	pub avatar: Option<String>,
	pub nick_name: String,
	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		tsify(type = "bigint"),
		serde(with = "chrono::serde::ts_milliseconds")
	)]
	pub timestamp: DateTime<Utc>,
}

impl From<filen_types::api::v3::contacts::blocked::BlockedContact<'_>> for BlockedContact {
	fn from(c: filen_types::api::v3::contacts::blocked::BlockedContact<'_>) -> Self {
		Self {
			uuid: c.uuid,
			user_id: c.user_id,
			email: c.email.into_owned(),
			avatar: c.avatar.map(|a| a.into_owned()),
			nick_name: c.nick_name.into_owned(),
			timestamp: c.timestamp,
		}
	}
}

#[js_type(export)]
pub struct ContactRequestIn {
	pub uuid: Uuid,
	pub user_id: u64,
	pub email: String,
	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		tsify(type = "string"),
		serde(default, skip_serializing_if = "Option::is_none")
	)]
	#[cfg_attr(feature = "uniffi", uniffi(default = None))]
	pub avatar: Option<String>,
	pub nick_name: String,
}

impl From<filen_types::api::v3::contacts::requests::r#in::ContactRequestIn<'_>>
	for ContactRequestIn
{
	fn from(c: filen_types::api::v3::contacts::requests::r#in::ContactRequestIn<'_>) -> Self {
		Self {
			uuid: c.uuid,
			user_id: c.user_id,
			email: c.email.into_owned(),
			avatar: c.avatar.map(|a| a.into_owned()),
			nick_name: c.nick_name.into_owned(),
		}
	}
}

impl<'a> From<&'a ContactRequestIn>
	for filen_types::api::v3::contacts::requests::r#in::ContactRequestIn<'a>
{
	fn from(c: &'a ContactRequestIn) -> Self {
		Self {
			uuid: c.uuid,
			user_id: c.user_id,
			email: Cow::Borrowed(&c.email),
			avatar: c.avatar.as_deref().map(Cow::Borrowed),
			nick_name: Cow::Borrowed(&c.nick_name),
		}
	}
}

#[js_type(export)]
pub struct ContactRequestOut {
	pub uuid: Uuid,
	pub email: String,
	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		tsify(type = "string"),
		serde(default, skip_serializing_if = "Option::is_none")
	)]
	#[cfg_attr(feature = "uniffi", uniffi(default = None))]
	pub avatar: Option<String>,
	pub nick_name: String,
}

impl From<filen_types::api::v3::contacts::requests::out::ContactRequestOut<'_>>
	for ContactRequestOut
{
	fn from(c: filen_types::api::v3::contacts::requests::out::ContactRequestOut<'_>) -> Self {
		Self {
			uuid: c.uuid,
			email: c.email.into_owned(),
			avatar: c.avatar.map(|a| a.into_owned()),
			nick_name: c.nick_name.into_owned(),
		}
	}
}

impl<'a> From<&'a ContactRequestOut>
	for filen_types::api::v3::contacts::requests::out::ContactRequestOut<'a>
{
	fn from(c: &'a ContactRequestOut) -> Self {
		Self {
			uuid: c.uuid,
			email: Cow::Borrowed(&c.email),
			avatar: c.avatar.as_deref().map(Cow::Borrowed),
			nick_name: Cow::Borrowed(&c.nick_name),
		}
	}
}

#[js_type(export, napi)]
pub struct SharedDirsAndFiles {
	pub dirs: Vec<SharedDir>,
	pub files: Vec<File>,
}

#[js_type(export, no_deser, napi)]
pub struct SharedRootDirsAndFiles {
	pub dirs: Vec<SharedRootDir>,
	pub files: Vec<SharedFile>,
}

/// The `items_callback` a directory job gets on the commander: sends each
/// `(items processed, items in total)` to the thread that calls the caller's callback.
#[cfg(any(feature = "uniffi", all(target_family = "wasm", target_os = "unknown")))]
fn send_items_progress(
	sender: tokio::sync::mpsc::UnboundedSender<(u64, u64)>,
) -> impl Fn(u64, u64) + Send + Sync {
	move |items_processed, total_items| {
		let _ = sender.send((items_processed, total_items));
	}
}

/// Returns once every report sent before the job ended was delivered: the job dropped its
/// sender, which ends the dispatch.
#[cfg(any(feature = "uniffi", all(target_family = "wasm", target_os = "unknown")))]
async fn items_delivered(delivered: Option<tokio::sync::oneshot::Receiver<()>>) {
	if let Some(delivered) = delivered {
		let _ = delivered.await;
	}
}

/// Gets `(items processed, items in total)` while a directory's items are linked or shared.
#[cfg(feature = "uniffi")]
#[uniffi::export(with_foreign)]
pub trait ItemsProgressCallback: Send + Sync {
	fn on_progress(&self, items_processed: u64, total_items: u64);
}

/// Calls `callback` with each `(items processed, items in total)` sent to the returned sender,
/// in order, off the runtime; the receiver resolves once every report was delivered.
#[cfg(feature = "uniffi")]
fn foreign_items_dispatch(
	callback: Arc<dyn ItemsProgressCallback>,
) -> (
	tokio::sync::mpsc::UnboundedSender<(u64, u64)>,
	tokio::sync::oneshot::Receiver<()>,
) {
	spawn_ordered_dispatch(move |(items_processed, total_items)| {
		callback.on_progress(items_processed, total_items);
	})
}

#[cfg(feature = "uniffi")]
// We need to separate these out because otherwise we get
// implementation of `std::marker::Send` is not general enough
// errors.
// Probably due to compiler bugs with async.
impl JsClient {
	async fn inner_public_link_dir<F>(
		&self,
		dir: Dir,
		callback: Option<F>,
		items_callback: Option<Arc<dyn ItemsProgressCallback>>,
	) -> Result<DirPublicLinkRW, Error>
	where
		F: Fn(u64, Option<u64>) + Send + Sync + 'static,
	{
		let this = self.inner();
		let (items_sender, delivered) = items_callback.map(foreign_items_dispatch).unzip();
		let result = runtime::do_on_commander(move || async move {
			let dir = dir.into();
			let items_callback = items_sender.map(send_items_progress);
			this.public_link_dir(
				&dir,
				callback.as_ref(),
				items_callback.as_ref().map(|c| c as _),
			)
			.await
			.map(|link| link.into())
		})
		.await;
		items_delivered(delivered).await;
		result
	}

	async fn inner_share_dir<F>(
		&self,
		dir: Dir,
		contact: Contact,
		callback: Option<F>,
		items_callback: Option<Arc<dyn ItemsProgressCallback>>,
	) -> Result<(), Error>
	where
		F: Fn(u64, Option<u64>) + Send + Sync + 'static,
	{
		let this = self.inner();
		let (items_sender, delivered) = items_callback.map(foreign_items_dispatch).unzip();
		let result = do_on_commander(move || {
			let contact = contact.into();
			let dir = dir.into();
			async move {
				let items_callback = items_sender.map(send_items_progress);
				this.share_dir(
					&dir,
					&contact,
					callback.as_ref(),
					items_callback.as_ref().map(|c| c as _),
				)
				.await
			}
		})
		.await;
		items_delivered(delivered).await;
		result
	}
}

#[cfg(feature = "uniffi")]
#[uniffi::export]
impl JsClient {
	/// `callback` gets `(bytes listed, total bytes)` while the tree is listed, `items_callback`
	/// `(items linked, items in total)` while they are linked: `(0, total)` once the listing is
	/// in, then after each item, the directory itself counted. Every items report is delivered
	/// before the call returns.
	#[uniffi::method(default(items_callback = None))]
	pub async fn public_link_dir(
		&self,
		dir: Dir,
		callback: Option<Arc<dyn DirContentDownloadProgressCallback>>,
		items_callback: Option<Arc<dyn ItemsProgressCallback>>,
	) -> Result<DirPublicLinkRW, Error> {
		self.inner_public_link_dir(
			dir,
			callback.map(|cb| {
				move |downloaded, total| {
					let callback = Arc::clone(&cb);
					tokio::task::spawn_blocking(move || {
						callback.on_progress(downloaded, total);
					});
				}
			}),
			items_callback,
		)
		.await
	}

	/// `callback` gets `(bytes listed, total bytes)` while the tree is listed, `items_callback`
	/// `(items shared, items in total)` while they are shared: `(0, total)` once the listing is
	/// in, then after each item, the directory itself counted. Every items report is delivered
	/// before the call returns.
	#[uniffi::method(default(items_callback = None))]
	pub async fn share_dir(
		&self,
		dir: Dir,
		contact: Contact,
		callback: Option<Arc<dyn DirContentDownloadProgressCallback>>,
		items_callback: Option<Arc<dyn ItemsProgressCallback>>,
	) -> Result<(), Error> {
		self.inner_share_dir(
			dir,
			contact,
			callback.map(|cb| {
				move |downloaded, total| {
					let callback = Arc::clone(&cb);
					tokio::task::spawn_blocking(move || {
						callback.on_progress(downloaded, total);
					});
				}
			}),
			items_callback,
		)
		.await
	}
}

#[filen_macros::js_exports]
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
#[wasm_bindgen::prelude::wasm_bindgen(js_class = "Client")]
impl JsClient {
	/// `callback` gets `(bytes listed, total bytes)` while the tree is listed, `items_callback`
	/// `(items linked, items in total)` while they are linked: `(0, total)` once the listing is
	/// in, then after each item, the directory itself counted. Every items report is delivered
	/// before the promise settles.
	#[wasm_bindgen::prelude::wasm_bindgen(js_name = "publicLinkDir")]
	pub async fn public_link_dir(
		&self,
		dir: Dir,
		#[wasm_bindgen(
			unchecked_param_type = "(downloadedBytes: number, totalBytes: number | undefined) => void | undefined"
		)]
		callback: web_sys::js_sys::Function,
		#[wasm_bindgen(
			unchecked_param_type = "((linkedItems: number, totalItems: number) => void) | void"
		)]
		items_callback: Option<web_sys::js_sys::Function>,
	) -> Result<DirPublicLinkRW, Error> {
		use crate::runtime;
		use wasm_bindgen::JsValue;
		let callback = if callback.is_undefined() || callback.is_null() {
			None
		} else {
			let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();

			runtime::spawn_local(async move {
				while let Some((downloaded, total)) = receiver.recv().await {
					let _ = callback.call2(
						&JsValue::UNDEFINED,
						&JsValue::from_f64(downloaded as f64),
						&match total {
							Some(v) => JsValue::from_f64(v as f64),
							None => JsValue::UNDEFINED,
						},
					);
				}
			});
			Some(move |downloaded, total| {
				let _ = sender.send((downloaded, total));
			})
		};

		let (items_sender, delivered) = items_callback.map(js_items_dispatch).unzip();

		let this = self.inner();
		let result = runtime::do_on_commander(move || async move {
			let dir = dir.into();
			let items_callback = items_sender.map(send_items_progress);
			this.public_link_dir(
				&dir,
				callback.as_ref(),
				items_callback.as_ref().map(|c| c as _),
			)
			.await
			.map(|link| link.into())
		})
		.await;
		items_delivered(delivered).await;
		result
	}

	/// `callback` gets `(bytes listed, total bytes)` while the tree is listed, `items_callback`
	/// `(items shared, items in total)` while they are shared: `(0, total)` once the listing is
	/// in, then after each item, the directory itself counted. Every items report is delivered
	/// before the promise settles.
	#[wasm_bindgen::prelude::wasm_bindgen(js_name = "shareDir")]
	pub async fn share_dir(
		&self,
		dir: Dir,
		contact: Contact,
		#[wasm_bindgen(
			unchecked_param_type = "(downloadedBytes: number, totalBytes: number | undefined) => void | undefined"
		)]
		callback: web_sys::js_sys::Function,
		#[wasm_bindgen(
			unchecked_param_type = "((sharedItems: number, totalItems: number) => void) | void"
		)]
		items_callback: Option<web_sys::js_sys::Function>,
	) -> Result<(), Error> {
		use crate::runtime;
		use wasm_bindgen::JsValue;

		let callback = if callback.is_undefined() || callback.is_null() {
			None
		} else {
			let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();

			runtime::spawn_local(async move {
				while let Some((downloaded, total)) = receiver.recv().await {
					let _ = callback.call2(
						&JsValue::UNDEFINED,
						&JsValue::from_f64(downloaded as f64),
						&match total {
							Some(v) => JsValue::from_f64(v as f64),
							None => JsValue::UNDEFINED,
						},
					);
				}
			});
			Some(move |downloaded, total| {
				let _ = sender.send((downloaded, total));
			})
		};

		let (items_sender, delivered) = items_callback.map(js_items_dispatch).unzip();

		let this = self.inner();

		let result = do_on_commander(move || {
			let contact = contact.into();
			let dir = dir.into();
			async move {
				let items_callback = items_sender.map(send_items_progress);
				this.share_dir(
					&dir,
					&contact,
					callback.as_ref(),
					items_callback.as_ref().map(|c| c as _),
				)
				.await
			}
		})
		.await;
		items_delivered(delivered).await;
		result
	}
}

/// Calls `callback` with each `(items processed, items in total)` sent to the returned sender,
/// in order, on this thread; the receiver resolves once every report was delivered.
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
fn js_items_dispatch(
	callback: web_sys::js_sys::Function,
) -> (
	tokio::sync::mpsc::UnboundedSender<(u64, u64)>,
	tokio::sync::oneshot::Receiver<()>,
) {
	crate::js::spawn_local_dispatch(move |(items_processed, total_items): (u64, u64)| {
		let _ = callback.call2(
			&wasm_bindgen::JsValue::UNDEFINED,
			&wasm_bindgen::JsValue::from_f64(items_processed as f64),
			&wasm_bindgen::JsValue::from_f64(total_items as f64),
		);
	})
}

#[filen_macros::js_exports]
#[cfg_attr(
	all(target_family = "wasm", target_os = "unknown"),
	wasm_bindgen::prelude::wasm_bindgen(js_class = "Client")
)]
#[cfg_attr(feature = "uniffi", uniffi::export)]
impl JsClient {
	// Public Links

	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen::prelude::wasm_bindgen(js_name = "updateDirLink")
	)]
	pub async fn update_dir_link(
		&self,
		dir: Dir,
		link: DirPublicLinkRW,
	) -> Result<DirPublicLinkRW, Error> {
		let this = self.inner();
		// If JS sets the password to a new value, it probably hasn't set the salt
		// So if the salt is missing but the password is present
		// we should assume that the password was updated and generate a new salt for it
		let mut link = crate::connect::DirPublicLinkRW::try_from(link)?;
		if link.salt == LinkPasswordSalt::None
			&& let PasswordState::Known(_) = link.password
		{
			let PasswordState::Known(password) =
				std::mem::replace(&mut link.password, PasswordState::None)
			else {
				unreachable!()
			};
			link.set_password(password);
		}
		runtime::do_on_commander(move || async move {
			this.update_dir_link(&dir.into(), &link)
				.await
				.map(|()| link.into())
		})
		.await
	}

	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen::prelude::wasm_bindgen(js_name = "getDirLinkStatus")
	)]
	pub async fn get_dir_link_status(&self, dir: Dir) -> Result<Option<DirPublicLinkRW>, Error> {
		let this = self.inner();
		runtime::do_on_commander(move || async move {
			this.get_dir_link_rw(&dir.into())
				.await
				.map(|maybe_link| maybe_link.map(|link| link.into()))
		})
		.await
	}

	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen::prelude::wasm_bindgen(js_name = "removeDirLink")
	)]
	pub async fn remove_dir_link(&self, dir: Dir) -> Result<(), Error> {
		let this = self.inner();
		runtime::do_on_commander(move || async move { this.remove_dir_link(&dir.into()).await })
			.await
	}

	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen::prelude::wasm_bindgen(js_name = "updateFileLink")
	)]
	pub async fn update_file_link(
		&self,
		file: File,
		mut link: FilePublicLink,
	) -> Result<FilePublicLink, Error> {
		let this = self.inner();
		// If JS sets the password to a new value, it probably hasn't set the salt
		// So if the salt is missing but the password is present
		// we should assume that the password was updated and generate a new salt for it
		if link.salt == LinkPasswordSalt::None
			&& let PasswordState::Known(_) = link.password
		{
			let PasswordState::Known(password) =
				std::mem::replace(&mut link.password, PasswordState::None)
			else {
				unreachable!()
			};
			link.set_password(password);
		}
		runtime::do_on_commander(move || async move {
			this.update_file_link(&file.try_into()?, &link)
				.await
				.map(|()| link)
		})
		.await
	}

	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen::prelude::wasm_bindgen(js_name = "removeFileLink")
	)]
	pub async fn remove_file_link(&self, file: File, link: FilePublicLink) -> Result<(), Error> {
		let this = self.inner();
		runtime::do_on_commander(move || async move {
			this.remove_file_link(&file.try_into()?, link).await
		})
		.await
	}

	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen::prelude::wasm_bindgen(js_name = "getFileLinkStatus")
	)]
	pub async fn get_file_link_status(&self, file: File) -> Result<Option<FilePublicLink>, Error> {
		let this = self.inner();
		runtime::do_on_commander(move || async move {
			this.get_file_link_status(&file.try_into()?).await
		})
		.await
	}

	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen::prelude::wasm_bindgen(js_name = "publicLinkFile")
	)]
	pub async fn public_link_file(&self, file: File) -> Result<FilePublicLink, Error> {
		let this = self.inner();
		runtime::do_on_commander(
			move || async move { this.public_link_file(&file.try_into()?).await },
		)
		.await
	}

	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen::prelude::wasm_bindgen(js_name = "listLinkedItems")
	)]
	pub async fn list_linked_items(&self) -> Result<NormalDirsAndFiles, Error> {
		let this = self.inner();
		let (dirs, files) = runtime::do_on_commander(move || async move {
			this.list_linked(None::<&fn(u64, Option<u64>)>)
				.await
				.map(|(d, f)| {
					(
						d.into_iter().map(Dir::from).collect(),
						f.into_iter().map(File::from).collect(),
					)
				})
		})
		.await?;

		Ok(NormalDirsAndFiles { dirs, files })
	}

	// Contacts

	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen::prelude::wasm_bindgen(js_name = "getContacts")
	)]
	#[napi_export]
	pub async fn get_contacts(&self) -> Result<Vec<Contact>, Error> {
		let this = self.inner();
		let contacts = runtime::do_on_commander(move || async move {
			this.get_contacts()
				.await
				.map(|contacts| contacts.into_iter().map(Contact::from).collect::<Vec<_>>())
		})
		.await?;
		Ok(contacts)
	}

	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen::prelude::wasm_bindgen(js_name = "sendContactRequest")
	)]
	pub async fn send_contact_request(&self, email: String) -> Result<UuidStr, Error> {
		let this = self.inner();
		do_on_commander(move || async move {
			this.send_contact_request(&email).await.map(UuidStr::from)
		})
		.await
	}

	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen::prelude::wasm_bindgen(js_name = "cancelContactRequest")
	)]
	pub async fn cancel_contact_request(&self, contact_uuid: UuidStr) -> Result<(), Error> {
		let this = self.inner();
		do_on_commander(
			move || async move { this.cancel_contact_request(contact_uuid.into()).await },
		)
		.await
	}

	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen::prelude::wasm_bindgen(js_name = "acceptContactRequest")
	)]
	pub async fn accept_contact_request(&self, contact_uuid: UuidStr) -> Result<UuidStr, Error> {
		let this = self.inner();
		do_on_commander(move || async move {
			this.accept_contact_request(contact_uuid.into())
				.await
				.map(UuidStr::from)
		})
		.await
	}

	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen::prelude::wasm_bindgen(js_name = "denyContactRequest")
	)]
	pub async fn deny_contact_request(&self, contact_uuid: UuidStr) -> Result<(), Error> {
		let this = self.inner();
		do_on_commander(move || async move { this.deny_contact_request(contact_uuid.into()).await })
			.await
	}

	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen::prelude::wasm_bindgen(js_name = "deleteContact")
	)]
	pub async fn delete_contact(&self, contact_uuid: UuidStr) -> Result<(), Error> {
		let this = self.inner();
		do_on_commander(move || async move { this.delete_contact(contact_uuid.into()).await }).await
	}

	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen::prelude::wasm_bindgen(js_name = "listIncomingContactRequests",)
	)]
	pub async fn list_incoming_contact_requests(&self) -> Result<Vec<ContactRequestIn>, Error> {
		let this = self.inner();
		let requests = do_on_commander(move || async move {
			this.list_incoming_contact_requests().await.map(|requests| {
				requests
					.into_iter()
					.map(ContactRequestIn::from)
					.collect::<Vec<_>>()
			})
		})
		.await?;
		Ok(requests)
	}

	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen::prelude::wasm_bindgen(js_name = "listOutgoingContactRequests",)
	)]
	pub async fn list_outgoing_contact_requests(&self) -> Result<Vec<ContactRequestOut>, Error> {
		let this = self.inner();
		let requests = do_on_commander(move || async move {
			this.list_outgoing_contact_requests().await.map(|requests| {
				requests
					.into_iter()
					.map(ContactRequestOut::from)
					.collect::<Vec<_>>()
			})
		})
		.await?;
		Ok(requests)
	}

	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen::prelude::wasm_bindgen(js_name = "getBlockedContacts")
	)]
	#[napi_export]
	pub async fn get_blocked_contacts(&self) -> Result<Vec<BlockedContact>, Error> {
		let this = self.inner();
		let contacts = do_on_commander(move || async move {
			this.get_blocked_contacts().await.map(|contacts| {
				contacts
					.into_iter()
					.map(BlockedContact::from)
					.collect::<Vec<_>>()
			})
		})
		.await?;
		Ok(contacts)
	}

	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen::prelude::wasm_bindgen(js_name = "blockContact")
	)]
	pub async fn block_contact(&self, email: String) -> Result<UuidStr, Error> {
		let this = self.inner();
		do_on_commander(move || async move { this.block_contact(&email).await.map(UuidStr::from) })
			.await
	}

	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen::prelude::wasm_bindgen(js_name = "unblockContact")
	)]
	pub async fn unblock_contact(&self, contact_uuid: UuidStr) -> Result<(), Error> {
		let this = self.inner();
		do_on_commander(move || async move { this.unblock_contact(contact_uuid.into()).await })
			.await
	}

	// Sharing

	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen::prelude::wasm_bindgen(js_name = "shareFile")
	)]
	pub async fn share_file(&self, file: File, contact: Contact) -> Result<(), Error> {
		let this = self.inner();
		do_on_commander(
			move || async move { this.share_file(&file.try_into()?, &contact.into()).await },
		)
		.await
	}

	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen::prelude::wasm_bindgen(js_name = "listSharedDir")
	)]
	#[napi_export]
	pub async fn list_shared_dir(
		&self,
		dir: AnySharedDir,
		role: SharingRole,
	) -> Result<SharedDirsAndFiles, Error> {
		let this = self.inner();
		let (dirs, files) = runtime::do_on_commander(move || async move {
			this.list_shared_dir(&dir.into(), &role, None::<&fn(u64, Option<u64>)>)
				.await
				.map(|(dirs, files)| {
					(
						dirs.into_iter().map(SharedDir::from).collect::<Vec<_>>(),
						files.into_iter().map(File::from).collect::<Vec<_>>(),
					)
				})
		})
		.await?;
		Ok(SharedDirsAndFiles { dirs, files })
	}

	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen::prelude::wasm_bindgen(js_name = "listInShared")
	)]
	#[napi_export]
	pub async fn list_in_shared_root(&self) -> Result<SharedRootDirsAndFiles, Error> {
		let this = self.inner();
		let (dirs, files) = runtime::do_on_commander(move || async move {
			this.list_in_shared_root(None::<&fn(u64, Option<u64>)>)
				.await
				.map(|(dirs, files)| {
					(
						dirs.into_iter()
							.map(SharedRootDir::from)
							.collect::<Vec<_>>(),
						files.into_iter().map(SharedFile::from).collect::<Vec<_>>(),
					)
				})
		})
		.await?;
		Ok(SharedRootDirsAndFiles { dirs, files })
	}

	/// Looks up an item shared with this account by its uuid. Resolves with `undefined` only when
	/// the server checked and the item is not shared with this account; every other failure
	/// rejects, since it cannot tell. See `Client::get_shared_in_item` for the details.
	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen::prelude::wasm_bindgen(js_name = "getSharedInItem")
	)]
	pub async fn get_shared_in_item(&self, uuid: UuidStr) -> Result<Option<SharedInItem>, Error> {
		let this = self.inner();
		do_on_commander(move || async move {
			this.get_shared_in_item(uuid.into())
				.await
				.map(|item| item.map(SharedInItem::from))
		})
		.await
	}

	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen::prelude::wasm_bindgen(js_name = "listOutShared")
	)]
	pub async fn list_out_shared(
		&self,
		contact: Option<Contact>,
	) -> Result<SharedRootDirsAndFiles, Error> {
		let this = self.inner();
		let (dirs, files) = runtime::do_on_commander(move || async move {
			this.list_out_shared(
				contact.map(Into::into).as_ref(),
				None::<&fn(u64, Option<u64>)>,
			)
			.await
			.map(|(dirs, files)| {
				(
					dirs.into_iter()
						.map(SharedRootDir::from)
						.collect::<Vec<_>>(),
					files.into_iter().map(SharedFile::from).collect::<Vec<_>>(),
				)
			})
		})
		.await?;
		Ok(SharedRootDirsAndFiles { dirs, files })
	}

	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen::prelude::wasm_bindgen(js_name = "removeSharedItem")
	)]
	pub async fn remove_shared_item(&self, item: SharedRootItem) -> Result<(), Error> {
		let this = self.inner();
		do_on_commander(move || async move { this.remove_shared_item(&item.try_into()?).await })
			.await
	}
}

async fn get_linked_file<T>(
	client: Arc<T>,
	link_uuid: Uuid,
	file_key: String,
	link_password: Option<String>,
) -> Result<LinkedFile, Error>
where
	T: SharedClient + Send + Sync + 'static,
{
	runtime::do_on_commander(move || async move {
		client
			.get_linked_file(link_uuid, &file_key, link_password.as_deref())
			.await
			.map(LinkedFile::from)
	})
	.await
}

// The linked listings' bindings, which napi does not export.
#[cfg(any(feature = "uniffi", all(target_family = "wasm", target_os = "unknown")))]
async fn list_linked_dir_inner_generic<F, T>(
	client: Arc<T>,
	dir: AnyLinkedDir,
	link: DirPublicLink,
	callback: Option<F>,
) -> Result<LinkedDirsAndFiles, Error>
where
	F: Fn(u64, Option<u64>) + Send + Sync + 'static,
	T: SharedClient + Send + Sync + 'static,
{
	let (dirs, files) = runtime::do_on_commander(move || async move {
		client
			.list_linked_dir(
				&DirType::<Linked>::from(dir),
				&link.try_into()?,
				callback.as_ref(),
			)
			.await
			.map(|(dirs, files)| {
				(
					dirs.into_iter().map(LinkedDir::from).collect::<Vec<_>>(),
					files.into_iter().map(File::from).collect::<Vec<_>>(),
				)
			})
	})
	.await?;

	Ok(LinkedDirsAndFiles { dirs, files })
}

// The linked listings' bindings, which napi does not export.
#[cfg(any(feature = "uniffi", all(target_family = "wasm", target_os = "unknown")))]
async fn list_linked_dir_recursive_inner_generic<F, T>(
	client: Arc<T>,
	dir: AnyLinkedDir,
	link: DirPublicLink,
	callback: Option<F>,
) -> Result<LinkedDirsAndFiles, Error>
where
	F: Fn(u64, Option<u64>) + Send + Sync + 'static,
	T: SharedClient + Send + Sync + 'static,
{
	let (dirs, files) = runtime::do_on_commander(move || async move {
		client
			.list_linked_dir_recursive(
				&DirType::<Linked>::from(dir),
				&link.try_into()?,
				callback.as_ref(),
			)
			.await
			.map(|(dirs, files)| {
				(
					dirs.into_iter().map(LinkedDir::from).collect::<Vec<_>>(),
					files.into_iter().map(File::from).collect::<Vec<_>>(),
				)
			})
	})
	.await?;

	Ok(LinkedDirsAndFiles { dirs, files })
}

#[cfg(feature = "uniffi")]
async fn list_linked_dir_uniffi<T>(
	client: Arc<T>,
	dir: AnyLinkedDir,
	link: DirPublicLink,
	callback: Option<Arc<dyn DirContentDownloadProgressCallback>>,
) -> Result<LinkedDirsAndFiles, Error>
where
	T: SharedClient + Send + Sync + 'static,
{
	list_linked_dir_inner_generic(
		client,
		dir,
		link,
		callback.map(|cb| {
			move |downloaded, total| {
				let callback = Arc::clone(&cb);
				tokio::task::spawn_blocking(move || {
					callback.on_progress(downloaded, total);
				});
			}
		}),
	)
	.await
}

#[cfg(feature = "uniffi")]
async fn list_linked_dir_recursive_uniffi<T>(
	client: Arc<T>,
	dir: AnyLinkedDir,
	link: DirPublicLink,
	callback: Option<Arc<dyn DirContentDownloadProgressCallback>>,
) -> Result<LinkedDirsAndFiles, Error>
where
	T: SharedClient + Send + Sync + 'static,
{
	list_linked_dir_recursive_inner_generic(
		client,
		dir,
		link,
		callback.map(|cb| {
			move |downloaded, total| {
				let callback = Arc::clone(&cb);
				tokio::task::spawn_blocking(move || {
					callback.on_progress(downloaded, total);
				});
			}
		}),
	)
	.await
}

#[cfg(feature = "uniffi")]
#[uniffi::export]
impl JsClient {
	pub async fn list_linked_dir(
		&self,
		dir: AnyLinkedDir,
		link: DirPublicLink,
		callback: Option<Arc<dyn DirContentDownloadProgressCallback>>,
	) -> Result<LinkedDirsAndFiles, Error> {
		list_linked_dir_uniffi(self.inner(), dir, link, callback).await
	}

	pub async fn list_linked_dir_recursive(
		&self,
		dir: AnyLinkedDir,
		link: DirPublicLink,
		callback: Option<Arc<dyn DirContentDownloadProgressCallback>>,
	) -> Result<LinkedDirsAndFiles, Error> {
		list_linked_dir_recursive_uniffi(self.inner(), dir, link, callback).await
	}
}

#[cfg(feature = "uniffi")]
#[uniffi::export]
impl UnauthJsClient {
	pub async fn list_linked_dir(
		&self,
		dir: AnyLinkedDir,
		link: DirPublicLink,
		callback: Option<Arc<dyn DirContentDownloadProgressCallback>>,
	) -> Result<LinkedDirsAndFiles, Error> {
		list_linked_dir_uniffi(self.inner(), dir, link, callback).await
	}

	pub async fn list_linked_dir_recursive(
		&self,
		dir: AnyLinkedDir,
		link: DirPublicLink,
		callback: Option<Arc<dyn DirContentDownloadProgressCallback>>,
	) -> Result<LinkedDirsAndFiles, Error> {
		list_linked_dir_recursive_uniffi(self.inner(), dir, link, callback).await
	}
}

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
async fn list_linked_dir_wasm<T>(
	client: Arc<T>,
	dir: AnyLinkedDir,
	link: DirPublicLink,
	callback: web_sys::js_sys::Function,
) -> Result<LinkedDirsAndFiles, Error>
where
	T: SharedClient + Send + Sync + 'static,
{
	use crate::runtime;
	use wasm_bindgen::JsValue;

	let callback = if callback.is_undefined() || callback.is_null() {
		None
	} else {
		let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();

		runtime::spawn_local(async move {
			while let Some((downloaded, total)) = receiver.recv().await {
				let _ = callback.call2(
					&JsValue::UNDEFINED,
					&JsValue::from_f64(downloaded as f64),
					&match total {
						Some(v) => JsValue::from_f64(v as f64),
						None => JsValue::UNDEFINED,
					},
				);
			}
		});
		Some(move |downloaded, total| {
			let _ = sender.send((downloaded, total));
		})
	};

	list_linked_dir_inner_generic(client, dir, link, callback).await
}

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
async fn list_linked_dir_recursive_wasm<T>(
	client: Arc<T>,
	dir: AnyLinkedDir,
	link: DirPublicLink,
	callback: web_sys::js_sys::Function,
) -> Result<LinkedDirsAndFiles, Error>
where
	T: SharedClient + Send + Sync + 'static,
{
	use crate::runtime;
	use wasm_bindgen::JsValue;

	let callback = if callback.is_undefined() || callback.is_null() {
		None
	} else {
		let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();

		runtime::spawn_local(async move {
			while let Some((downloaded, total)) = receiver.recv().await {
				let _ = callback.call2(
					&JsValue::UNDEFINED,
					&JsValue::from_f64(downloaded as f64),
					&match total {
						Some(v) => JsValue::from_f64(v as f64),
						None => JsValue::UNDEFINED,
					},
				);
			}
		});
		Some(move |downloaded, total| {
			let _ = sender.send((downloaded, total));
		})
	};

	list_linked_dir_recursive_inner_generic(client, dir, link, callback).await
}

#[filen_macros::js_exports]
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
#[wasm_bindgen::prelude::wasm_bindgen(js_class = "Client")]
impl JsClient {
	#[wasm_bindgen::prelude::wasm_bindgen(js_name = "listLinkedDir")]
	pub async fn list_linked_dir(
		&self,
		dir: AnyLinkedDir,
		link: DirPublicLink,
		#[wasm_bindgen(
			unchecked_param_type = "(downloadedBytes: number, totalBytes: number | undefined) => void | undefined"
		)]
		callback: web_sys::js_sys::Function,
	) -> Result<LinkedDirsAndFiles, Error> {
		list_linked_dir_wasm(self.inner(), dir, link, callback).await
	}

	#[wasm_bindgen::prelude::wasm_bindgen(js_name = "listLinkedDirRecursive")]
	pub async fn list_linked_dir_recursive(
		&self,
		dir: AnyLinkedDir,
		link: DirPublicLink,
		#[wasm_bindgen(
			unchecked_param_type = "(downloadedBytes: number, totalBytes: number | undefined) => void | undefined"
		)]
		callback: web_sys::js_sys::Function,
	) -> Result<LinkedDirsAndFiles, Error> {
		list_linked_dir_recursive_wasm(self.inner(), dir, link, callback).await
	}
}

#[filen_macros::js_exports]
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
#[wasm_bindgen::prelude::wasm_bindgen(js_class = "UnauthClient")]
impl UnauthJsClient {
	#[wasm_bindgen::prelude::wasm_bindgen(js_name = "listLinkedDir")]
	pub async fn list_linked_dir(
		&self,
		dir: AnyLinkedDir,
		link: DirPublicLink,
		#[wasm_bindgen(
			unchecked_param_type = "(downloadedBytes: number, totalBytes: number | undefined) => void | undefined"
		)]
		callback: web_sys::js_sys::Function,
	) -> Result<LinkedDirsAndFiles, Error> {
		list_linked_dir_wasm(self.inner(), dir, link, callback).await
	}

	#[wasm_bindgen::prelude::wasm_bindgen(js_name = "listLinkedDirRecursive")]
	pub async fn list_linked_dir_recursive(
		&self,
		dir: AnyLinkedDir,
		link: DirPublicLink,
		#[wasm_bindgen(
			unchecked_param_type = "(downloadedBytes: number, totalBytes: number | undefined) => void | undefined"
		)]
		callback: web_sys::js_sys::Function,
	) -> Result<LinkedDirsAndFiles, Error> {
		list_linked_dir_recursive_wasm(self.inner(), dir, link, callback).await
	}
}

#[js_type(export)]
pub struct DirPublicInfo {
	root: LinkedRootDir,
	link: DirPublicLink,
	has_password: bool,
}

impl From<crate::connect::DirPublicInfo> for DirPublicInfo {
	fn from(info: crate::connect::DirPublicInfo) -> Self {
		Self {
			root: info.root.into(),
			link: info.link.into(),
			has_password: info.has_password,
		}
	}
}

#[filen_macros::js_exports]
#[cfg_attr(feature = "uniffi", uniffi::export)]
#[cfg_attr(
	feature = "wasm-full",
	wasm_bindgen::prelude::wasm_bindgen(js_class = "Client")
)]
impl JsClient {
	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen::prelude::wasm_bindgen(js_name = "getDirPublicLinkInfo")
	)]
	pub async fn get_dir_public_link_info(
		&self,
		link_uuid: UuidStr,
		link_key: String,
	) -> Result<DirPublicInfo, Error> {
		let this = self.inner();
		runtime::do_on_commander(move || async move {
			this.get_dir_public_link_info(link_uuid.into(), &link_key)
				.await
				.map(DirPublicInfo::from)
		})
		.await
	}

	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen::prelude::wasm_bindgen(js_name = "getLinkedFile")
	)]
	pub async fn get_linked_file(
		&self,
		link_uuid: UuidStr,
		file_key: String,
		link_password: Option<String>,
	) -> Result<LinkedFile, Error> {
		get_linked_file(self.inner(), link_uuid.into(), file_key, link_password).await
	}
}

#[filen_macros::js_exports]
#[cfg_attr(feature = "uniffi", uniffi::export)]
#[cfg_attr(
	feature = "wasm-full",
	wasm_bindgen::prelude::wasm_bindgen(js_class = "UnauthClient")
)]
impl UnauthJsClient {
	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen::prelude::wasm_bindgen(js_name = "getDirPublicLinkInfo")
	)]
	pub async fn get_dir_public_link_info(
		&self,
		link_uuid: UuidStr,
		link_key: String,
	) -> Result<DirPublicInfo, Error> {
		let this = self.inner();
		runtime::do_on_commander(move || async move {
			this.get_dir_public_link_info(link_uuid.into(), &link_key)
				.await
				.map(DirPublicInfo::from)
		})
		.await
	}

	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen::prelude::wasm_bindgen(js_name = "getLinkedFile")
	)]
	pub async fn get_linked_file(
		&self,
		link_uuid: UuidStr,
		file_key: String,
		link_password: Option<String>,
	) -> Result<LinkedFile, Error> {
		get_linked_file(self.inner(), link_uuid.into(), file_key, link_password).await
	}
}

#[cfg(all(test, feature = "uniffi"))]
mod tests {
	use filen_types::{api::v3::dir::color::DirColor, auth::MetaEncryptionVersion, fs::Uuid};

	use super::*;
	use crate::{
		auth::{MetaKey, unauth::test_support::offline_client},
		connect::{LinkPasswordSalt, PasswordState},
		fs::dir::{RootDirectoryWithMeta, meta::DirectoryMeta},
	};

	/// The error of a call names the request that failed, and only the recursive listing asks for
	/// the whole tree.
	#[tokio::test(start_paused = true)]
	async fn a_linked_directory_is_listed_with_all_below_it_when_asked_for() {
		let client = JsClient::new(offline_client());
		let dir = || {
			AnyLinkedDir::Root(
				RootDirectoryWithMeta::from_meta(
					Uuid::from_u128(6),
					DirColor::Default,
					DateTime::<Utc>::UNIX_EPOCH,
					DirectoryMeta::DecryptedRaw(Cow::Owned(vec![9])),
				)
				.into(),
			)
		};
		let link = || {
			DirPublicLink::from(crate::connect::DirPublicLink {
				link_uuid: Uuid::from_u128(7),
				link_key: MetaKey::from_str_and_version(
					"0123456789abcdefghijklmnopqrstuv",
					MetaEncryptionVersion::V2,
				)
				.unwrap(),
				password: PasswordState::None,
				enable_download: true,
				salt: LinkPasswordSalt::None,
			})
		};

		let recursive = client
			.list_linked_dir_recursive(dir(), link(), None)
			.await
			.unwrap_err();
		assert!(
			recursive.to_string().contains("v3/dir/download/link"),
			"{recursive}"
		);

		let level = client
			.list_linked_dir(dir(), link(), None)
			.await
			.unwrap_err();
		assert!(level.to_string().contains("v3/dir/link/content"), "{level}");
	}
}
