use std::{
	borrow::Cow,
	collections::HashMap,
	fmt::Debug,
	sync::{Arc, MutexGuard, PoisonError, Weak},
};

use chrono::{DateTime, Utc};
use filen_macros::js_type;
use filen_types::{
	api::v3::{
		contacts::Contact,
		dir::{
			color::DirColor,
			link::{PublicLinkExpiration, info::LinkPasswordSalt},
		},
		file::link::edit::FileLinkAction,
		item::{linked::ListedPublicLink, shared::SharedUser},
	},
	crypto::{LinkHashedPassword, LinkHashedPasswordStatic},
	fs::{ObjectType, Uuid},
	traits::CowHelpers,
};
use fs::{SharedDirectory, SharedInItem, SharedRootFile};
use futures::stream::{FuturesUnordered, StreamExt};

use crate::{
	ErrorKind, api,
	auth::{Client, MetaKey, http::dyn_progress, shared_client::SharedClient},
	connect::fs::{SharedRootDirectory, SharingRole},
	crypto::{file::FileKey, shared::MetaCrypter},
	error::{Error, MetadataWasNotDecryptedError},
	fs::{
		HasMeta, HasMetaExt, HasParent, HasType, HasUUID,
		categories::{
			DirType, Linked, NonRootItemType, Normal, RootItemType, Shared,
			fs::CategoryFS,
			shared::{get_in_shared_item, list_all_in_shared, list_all_out_shared},
		},
		dir::{LinkedDirectory, RemoteDirectory, RootDirectoryWithMeta, meta::DirectoryMeta},
		file::{AnonymousRemoteFile, LinkedFile, RemoteFile},
	},
	runtime::do_cpu_intensive,
	sync::lock::{ResourceLock, confirm_or_retake},
	util::MaybeSendBoxFuture,
};

pub mod contacts;
pub mod fs;
#[cfg(any(feature = "wasm-full", feature = "uniffi", feature = "napi"))]
pub mod js_impls;

/// The expiry a link status reports: `None` for a link that never expires, whatever timestamp the
/// server sends with it.
fn reported_expiry(
	expiration: PublicLinkExpiration,
	expires_at: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
	match expiration {
		PublicLinkExpiration::Never => None,
		PublicLinkExpiration::OneHour
		| PublicLinkExpiration::SixHours
		| PublicLinkExpiration::OneDay
		| PublicLinkExpiration::ThreeDays
		| PublicLinkExpiration::OneWeek
		| PublicLinkExpiration::TwoWeeks
		| PublicLinkExpiration::ThirtyDays => Some(expires_at),
	}
}

pub(crate) trait MakePasswordSaltAndHash {
	fn password(&self) -> &PasswordState;
	fn salt(&self) -> &LinkPasswordSalt;

	fn get_password_hash(&self) -> Result<LinkHashedPassword<'_>, Error> {
		let password = match self.password() {
			PasswordState::None => None,
			PasswordState::Known(password) => Some(password.as_str()),
			PasswordState::Hashed(password_vec) => {
				return Ok(password_vec.as_borrowed_cow());
			}
		};
		Ok(crate::crypto::connect::derive_password_for_link(
			password,
			self.salt(),
		)?)
	}
}

#[derive(Default, Debug, Clone, PartialEq, Eq)]
#[cfg_attr(
	all(target_family = "wasm", target_os = "unknown"),
	derive(serde::Serialize, serde::Deserialize, tsify::Tsify),
	// internally tagged enums cannot (de)serialize newtype variants wrapping a
	// non-struct (e.g. `Known(String)`), so an explicit content key is required:
	// https://github.com/serde-rs/serde/issues/1307
	serde(tag = "type", content = "data", rename_all = "camelCase"),
)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
#[filen_macros::napi_mirror(import, export)]
pub enum PasswordState {
	Known(String),
	Hashed(LinkHashedPasswordStatic),
	#[default]
	None,
}

impl PasswordState {
	fn is_known(&self) -> bool {
		match self {
			PasswordState::None => false,
			PasswordState::Hashed(_) => true,
			PasswordState::Known(_) => true,
		}
	}
}

#[derive(Debug, Clone, Eq)]
#[js_type(import, export, no_default)]
pub struct FilePublicLink {
	link_uuid: Uuid,
	password: PasswordState,
	expiration: PublicLinkExpiration,
	/// When the link expires, as the server reported it when the link was read. `None` for a link
	/// that never expires, and for one whose expiry the server has not reported: a link this
	/// client created, or one whose expiration was changed since it was read.
	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown", feature = "wasm-full"),
		tsify(type = "bigint"),
		serde(
			with = "filen_types::serde::time::optional",
			skip_serializing_if = "Option::is_none",
			default
		)
	)]
	expires_at: Option<DateTime<Utc>>,
	downloadable: bool,
	salt: LinkPasswordSalt,
}

impl PartialEq for FilePublicLink {
	fn eq(&self, other: &Self) -> bool {
		let password_match = match (&self.password, &self.salt, &other.password, &other.salt) {
			(PasswordState::Known(a), _, PasswordState::Known(b), _) => a == b,
			(PasswordState::Hashed(a), _, PasswordState::Hashed(b), _) => a == b,
			(PasswordState::None, _, PasswordState::None, _) => true,
			(PasswordState::Known(a), a_salt, PasswordState::Hashed(b), b_salt)
			| (PasswordState::Hashed(b), b_salt, PasswordState::Known(a), a_salt) => {
				if a_salt != b_salt {
					return false;
				} else {
					match crate::crypto::connect::derive_password_for_link(Some(a), a_salt) {
						Ok(hash) => b == &hash,
						Err(_) => false,
					}
				}
			}
			_ => false,
		};

		// `expires_at` is left out: it is the server's reading of when the link runs out, not one
		// of the link's settings, so a link compares equal to the one it was read back as.
		self.link_uuid == other.link_uuid
			&& password_match
			&& self.expiration == other.expiration
			&& self.downloadable == other.downloadable
			&& self.salt == other.salt
	}
}

impl FilePublicLink {
	pub fn password(&self) -> &PasswordState {
		&self.password
	}

	pub fn uuid(&self) -> Uuid {
		self.link_uuid
	}

	pub fn expiration(&self) -> PublicLinkExpiration {
		self.expiration
	}

	/// When the link expires, see [`FilePublicLink`]'s field of the same name.
	pub fn expires_at(&self) -> Option<DateTime<Utc>> {
		self.expires_at
	}

	pub fn downloadable(&self) -> bool {
		self.downloadable
	}

	pub fn set_password(&mut self, password: String) {
		if let PasswordState::Known(ref current) = self.password
			&& &password == current
		{
			return;
		}
		if let PasswordState::Hashed(ref current_hashed) = self.password
			&& let Ok(new_hashed) =
				crate::crypto::connect::derive_password_for_link(Some(&password), &self.salt)
			&& &new_hashed == current_hashed
		{
			return;
		}
		self.password = PasswordState::Known(password);
		self.salt = crate::crypto::connect::new_random_salt();
	}

	pub fn clear_password(&mut self) {
		self.password = PasswordState::None;
		self.salt = crate::crypto::connect::new_random_salt();
	}

	/// Sets the expiration, and forgets the expiry the server reported, which the server
	/// computes anew from the expiration on the update.
	pub fn set_expiration(&mut self, expiration: PublicLinkExpiration) {
		self.expiration = expiration;
		self.expires_at = None;
	}

	pub fn set_downloadable(&mut self, enable_download: bool) {
		self.downloadable = enable_download;
	}
}

impl FilePublicLink {
	pub(crate) fn new() -> Self {
		Self {
			link_uuid: Uuid::new_v4(),
			password: PasswordState::None,
			expiration: PublicLinkExpiration::Never,
			expires_at: None,
			downloadable: true,
			salt: LinkPasswordSalt::None,
		}
	}
}

impl MakePasswordSaltAndHash for FilePublicLink {
	fn password(&self) -> &PasswordState {
		&self.password
	}

	fn salt(&self) -> &LinkPasswordSalt {
		&self.salt
	}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirPublicLink {
	pub(crate) link_uuid: Uuid,
	pub(crate) link_key: MetaKey,
	pub(crate) password: PasswordState,
	pub(crate) enable_download: bool,
	pub(crate) salt: LinkPasswordSalt,
}

impl DirPublicLink {
	pub(crate) fn crypter(&self) -> &impl MetaCrypter {
		&self.link_key
	}

	// Test seam: the live tests encrypt `bulk/dir/link/add` items with the link's key. Gated
	// behind the `test-seams` feature, which production builds never enable.
	/// The link key's crypter, for [`HasMetaExt::get_encrypted_meta`] as
	/// [`Client::public_link_dir`] uses it. Test code only.
	#[cfg(feature = "test-seams")]
	pub fn crypter_for_test(&self) -> &impl MetaCrypter {
		self.crypter()
	}

	pub fn uuid(&self) -> &Uuid {
		&self.link_uuid
	}

	pub fn key_string(&self) -> String {
		self.link_key.to_string()
	}

	pub fn set_password(&mut self, password: String) {
		self.password = PasswordState::Known(password);
	}

	pub(crate) fn get_password_hash(&self) -> Result<LinkHashedPassword<'_>, Error> {
		let password = match &self.password {
			PasswordState::None => None,
			PasswordState::Known(password) => Some(password.as_str()),
			PasswordState::Hashed(password_hash) => {
				return Ok(password_hash.as_borrowed_cow());
			}
		};
		Ok(crate::crypto::connect::derive_password_for_link(
			password, &self.salt,
		)?)
	}
}

#[derive(Debug, Eq)]
pub struct DirPublicLinkRW {
	pub(crate) link_uuid: Uuid,
	pub(crate) link_key: Option<MetaKey>,
	pub(crate) password: PasswordState,
	pub(crate) expiration: PublicLinkExpiration,
	/// When the link expires, as the server reported it when the link was read. `None` for a link
	/// that never expires, and for one whose expiry the server has not reported: a link this
	/// client created, or one whose expiration was changed since it was read.
	pub(crate) expires_at: Option<DateTime<Utc>>,
	pub(crate) enable_download: bool,
	pub(crate) salt: LinkPasswordSalt,
}

impl PartialEq for DirPublicLinkRW {
	fn eq(&self, other: &Self) -> bool {
		let Self {
			link_uuid,
			link_key,
			password,
			expiration,
			// left out: the server's reading of when the link runs out, not one of the link's
			// settings, so a link compares equal to the one it was read back as
			expires_at: _,
			enable_download,
			salt,
		} = self;
		*link_uuid == other.link_uuid
			&& *link_key == other.link_key
			&& *password == other.password
			&& *expiration == other.expiration
			&& *enable_download == other.enable_download
			&& *salt == other.salt
	}
}

impl TryFrom<DirPublicLinkRW> for DirPublicLink {
	type Error = Error;

	fn try_from(value: DirPublicLinkRW) -> Result<Self, Self::Error> {
		Ok(Self {
			link_uuid: value.link_uuid,
			link_key: value.link_key.ok_or_else(|| {
				Error::custom(
					ErrorKind::MetadataWasNotDecrypted,
					"Cannot convert DirPublicLinkRW without decrypted link key to DirPublicLink",
				)
			})?,
			password: value.password,
			enable_download: value.enable_download,
			salt: value.salt,
		})
	}
}

impl DirPublicLinkRW {
	pub(crate) fn new(link_key: MetaKey) -> Self {
		Self {
			link_uuid: Uuid::new_v4(),
			link_key: Some(link_key),
			password: PasswordState::None,
			expiration: PublicLinkExpiration::Never,
			expires_at: None,
			enable_download: true,
			salt: LinkPasswordSalt::None,
		}
	}
}

impl DirPublicLinkRW {
	pub fn uuid(&self) -> Uuid {
		self.link_uuid
	}

	pub fn key_string(&self) -> Option<String> {
		self.link_key.as_ref().map(|k| k.to_string())
	}

	pub fn password(&self) -> &PasswordState {
		&self.password
	}

	pub fn expiration(&self) -> PublicLinkExpiration {
		self.expiration
	}

	/// When the link expires, see [`DirPublicLinkRW`]'s field of the same name.
	pub fn expires_at(&self) -> Option<DateTime<Utc>> {
		self.expires_at
	}

	pub fn download_enabled(&self) -> bool {
		self.enable_download
	}

	pub fn set_password(&mut self, password: String) {
		self.password = PasswordState::Known(password);
		self.salt = crate::crypto::connect::new_random_salt()
	}

	pub fn clear_password(&mut self) {
		self.password = PasswordState::None;
		self.salt = LinkPasswordSalt::None;
	}

	/// Sets the expiration, and forgets the expiry the server reported, which the server
	/// computes anew from the expiration on the update.
	pub fn set_expiration(&mut self, expiration: PublicLinkExpiration) {
		self.expiration = expiration;
		self.expires_at = None;
	}

	pub fn set_enable_download(&mut self, enable_download: bool) {
		self.enable_download = enable_download;
	}
}

impl MakePasswordSaltAndHash for DirPublicLinkRW {
	fn password(&self) -> &PasswordState {
		&self.password
	}

	fn salt(&self) -> &LinkPasswordSalt {
		&self.salt
	}
}

/// Drives every future to completion, collecting the errors from any that fail instead of
/// aborting on the first one.
///
/// Used when propagating a metadata update to all connected links and shared receivers: the
/// primary operation (create/upload/rename) has already been committed server-side, so a
/// failure to update one connected copy must not cancel the updates to the others, nor make
/// the already-succeeded primary operation report failure to the caller.
async fn drain_collecting_errors(
	mut futures: FuturesUnordered<MaybeSendBoxFuture<'_, Result<(), Error>>>,
) -> Vec<Error> {
	let mut errors = Vec::new();
	while let Some(result) = futures.next().await {
		if let Err(e) = result {
			errors.push(e);
		}
	}
	errors
}

/// Drives one post per item to completion, returning the first error, and reports
/// `(items posted, items in total)` to `callback`: `(0, total)` once before any post completes,
/// then once after each one that succeeds.
async fn drain_reporting_items(
	mut futures: FuturesUnordered<MaybeSendBoxFuture<'_, Result<(), Error>>>,
	callback: Option<&(dyn Fn(u64, u64) + Send + Sync)>,
) -> Result<(), Error> {
	let total = futures.len() as u64;
	let report = |posted| {
		if let Some(callback) = callback {
			callback(posted, total);
		}
	};
	report(0);
	let mut posted = 0;
	while let Some(result) = futures.next().await {
		result?;
		posted += 1;
		report(posted);
	}
	Ok(())
}

/// Which of its parent's links and shares an item is added to.
#[derive(Clone, Copy)]
pub(crate) enum ParentTargets {
	/// All of them: a write just created the item, or moved or restored it into the parent.
	All,
	/// Only those the item is not in yet: it was already in the parent, and an earlier
	/// propagation may have reached some or none of them.
	Missing,
}

/// A public link a directory belongs to, with its key decrypted.
#[derive(Clone)]
pub(crate) struct ConnectedLink {
	link: ListedPublicLink<'static>,
	crypter: MetaKey,
}

/// The public links and shared users that items created inside a directory must be
/// propagated to. New items inherit their parent's links and shares, so one snapshot of the
/// destination covers every item created below it.
#[derive(Clone, Default)]
pub(crate) struct ConnectedTargets {
	links: Vec<ConnectedLink>,
	users: Vec<SharedUser<'static>>,
}

/// Each directory's [`ConnectedTargets`] as looked up during one hold of the drive lock.
///
/// While this client holds the drive lock no other device changes which links and shares a
/// directory belongs to, so a lookup stays true until the hold ends, its lease is lost or goes
/// unconfirmed ([`ResourceLock::is_valid`]), or this client changes them itself
/// ([`Client::connected_targets_change`]). A new hold, a retaken lock included, starts empty.
/// Nothing is answered or kept while such a change runs: the hold is shared in-process, so an
/// upload can finalize in the middle of one.
///
/// Nothing kept for a hold is answered once it ends. The entries themselves go at the first lookup
/// of the next hold, or, after a sync pass, as soon as the pass lets go of a hold nothing else in
/// the process shares ([`Client::forget_ended_hold_targets`]).
///
/// One change escapes the lock: a recipient leaving one of this account's shares
/// ([`Client::remove_shared_item`] on their side) changes the sharer's shares without it. Until the
/// hold ends, what is added under the shared directory is still posted as shared with that user.
#[derive(Default)]
pub(crate) struct HeldTargets {
	// Kept as a `Weak` so the allocation outlives the hold: a later lock cannot reuse its address
	// and pass for the hold that stored these entries.
	hold: Weak<ResourceLock>,
	// Bumped whenever `dirs` is cleared, so a lookup begun before the clear stores nothing.
	generation: u64,
	// The [`TargetsChange`] guards alive now.
	changing: usize,
	// Shared, so every directory created under one parent keeps its parent's allocation.
	dirs: HashMap<Uuid, Arc<ConnectedTargets>>,
}

/// A directory's [`ConnectedTargets`] as [`Client::held_connected_targets`] answered them, with what
/// [`Client::inherit_connected_targets`] needs to keep them for a new directory inside it.
pub(crate) struct HeldLookup {
	pub(crate) targets: Arc<ConnectedTargets>,
	/// The [`HeldTargets::generation`] the lookup began in.
	// Read only by `inherit_connected_targets`, which only the sync engine calls; gating the field
	// as well would split every construction of the lookup by feature.
	#[cfg_attr(
		not(all(
			feature = "sync-engine",
			not(all(target_family = "wasm", target_os = "unknown"))
		)),
		allow(dead_code)
	)]
	generation: u64,
}

impl HeldTargets {
	/// The targets of `dir` kept during `hold`, or the generation a lookup begun now must hand
	/// to [`keep`](Self::keep).
	fn cached(&mut self, hold: &Arc<ResourceLock>, dir: Uuid) -> Result<HeldLookup, u64> {
		if !std::ptr::eq(self.hold.as_ptr(), Arc::as_ptr(hold)) {
			self.hold = Arc::downgrade(hold);
			self.forget();
		}
		// A lost or unconfirmed lock means another device may already hold the drive and change
		// membership: what was kept under it is dropped, not just left unanswered.
		if !hold.is_valid() {
			self.forget();
			return Err(self.generation);
		}
		if self.changing > 0 {
			return Err(self.generation);
		}
		match self.dirs.get(&dir) {
			Some(targets) => Ok(HeldLookup {
				targets: Arc::clone(targets),
				generation: self.generation,
			}),
			None => Err(self.generation),
		}
	}

	/// Stores `targets` for `dir`, unless the hold changed or was lost, a change is running, or the
	/// entries were forgotten since the lookup that answered `generation` began.
	fn keep(
		&mut self,
		hold: &Arc<ResourceLock>,
		dir: Uuid,
		targets: Arc<ConnectedTargets>,
		generation: u64,
	) {
		if std::ptr::eq(self.hold.as_ptr(), Arc::as_ptr(hold))
			&& hold.is_valid()
			&& self.changing == 0
			&& generation == self.generation
		{
			self.dirs.insert(dir, targets);
		}
	}

	fn forget(&mut self) {
		self.dirs.clear();
		self.generation = self.generation.wrapping_add(1);
	}
}

/// Keeps every looked-up [`ConnectedTargets`] from being answered or stored while alive, and
/// forgets them when dropped, which includes an error return and a dropped future. See
/// [`Client::connected_targets_change`].
pub(crate) struct TargetsChange<'a> {
	client: &'a Client,
}

impl Drop for TargetsChange<'_> {
	fn drop(&mut self) {
		let mut held = self.client.lock_held_targets();
		held.changing = held.changing.saturating_sub(1);
		held.forget();
	}
}

impl ConnectedTargets {
	/// True when the directory has no usable link and no share, so nothing needs propagating.
	pub(crate) fn is_empty(&self) -> bool {
		self.links.is_empty() && self.users.is_empty()
	}

	/// The links and users in `self` but not in `other`.
	pub(crate) fn without(&self, other: &Self) -> Self {
		Self {
			links: self
				.links
				.iter()
				.filter(|link| {
					!other
						.links
						.iter()
						.any(|o| o.link.link_uuid == link.link.link_uuid)
				})
				.cloned()
				.collect(),
			users: self
				.users
				.iter()
				.filter(|user| !other.users.iter().any(|o| o.id == user.id))
				.cloned()
				.collect(),
		}
	}

	/// Targets with `users` shared users (ids `1..=users`) and no links.
	#[cfg(test)]
	pub(crate) fn with_test_users(users: u64) -> Self {
		let key = rsa::PrivateKey::new(&mut rand::rng(), 1024)
			.unwrap()
			.to_public_key();
		Self {
			links: Vec::new(),
			users: (1..=users)
				.map(|id| SharedUser {
					id,
					email: Cow::Owned(format!("user{id}@example.com")),
					public_key: key.clone(),
				})
				.collect(),
		}
	}

	/// One operation per (link, item) and (user, item) pair: links first, then users.
	fn operations<'t, 'i, 'a>(
		&'t self,
		items: &'i [NonRootItemType<'a, Normal>],
	) -> impl Iterator<Item = PropagationOp<'t, 'i, 'a>> {
		let links = self.links.iter().flat_map(move |link| {
			items
				.iter()
				.map(move |item| PropagationOp::Link { link, item })
		});
		let users = self.users.iter().flat_map(move |user| {
			items
				.iter()
				.map(move |item| PropagationOp::Share { user, item })
		});
		links.chain(users)
	}
}

enum PropagationOp<'t, 'i, 'a> {
	Link {
		link: &'t ConnectedLink,
		item: &'i NonRootItemType<'a, Normal>,
	},
	Share {
		user: &'t SharedUser<'static>,
		item: &'i NonRootItemType<'a, Normal>,
	},
}

impl Client {
	async fn update_shared_item_meta<I>(&self, item: &I, user: &SharedUser<'_>) -> Result<(), Error>
	where
		I: HasMeta + HasUUID + Debug,
	{
		api::v3::item::shared::rename::post(
			self.client(),
			&api::v3::item::shared::rename::Request {
				uuid: item.uuid(),
				receiver_id: user.id,
				metadata: item
					.get_rsa_encrypted_meta(&user.public_key)
					.await
					.ok_or(MetadataWasNotDecryptedError)?,
			},
		)
		.await
	}

	async fn update_linked_item_meta<I>(
		&self,
		item: &I,
		link_uuid: Uuid,
		crypter: &impl MetaCrypter,
	) -> Result<(), Error>
	where
		I: HasMeta + HasUUID,
	{
		api::v3::item::linked::rename::post(
			self.client(),
			&api::v3::item::linked::rename::Request {
				uuid: item.uuid(),
				link_uuid,
				metadata: item
					.get_encrypted_meta(crypter)
					.await
					.ok_or(MetadataWasNotDecryptedError)?,
			},
		)
		.await
	}

	/// Updates `item`'s metadata in the links and shares it is in, after a change to it that
	/// already landed. The caller holds the drive lock `lock`. Once its lease is lost, the lock
	/// is taken again and the links and shares read again under it: the update is not skipped
	/// for the lost lease, and not sent to a link or share another client removed meanwhile.
	pub(crate) async fn update_maybe_connected_item<I>(
		&self,
		lock: &Arc<ResourceLock>,
		item: &I,
	) -> Result<(), Error>
	where
		I: HasMeta + HasUUID + Send + Sync + Debug,
	{
		let mut retaken = None;
		let (linked, shared) = loop {
			let held = retaken.as_ref().unwrap_or(lock);
			let (linked, shared) = futures::try_join!(
				async {
					api::v3::item::linked::post(
						self.client(),
						&api::v3::item::linked::Request { uuid: item.uuid() },
					)
					.await
				},
				async {
					api::v3::item::shared::post(
						self.client(),
						&api::v3::item::shared::Request { uuid: item.uuid() },
					)
					.await
				},
			)?;
			// The requests below are issued together, so the lease is confirmed once here; one
			// the HTTP stack queues past the lease is not checked again.
			match confirm_or_retake(held, || self.lock_drive()).await {
				Ok(None) => break (linked, shared),
				Ok(Some(new)) => retaken = Some(new),
				Err(error) => {
					tracing::warn!(
						"could not confirm the drive lock to update {} in its links and shares, \
						 leaving them as they are: {error}",
						item.uuid()
					);
					return Ok(());
				}
			}
		};

		let futures = FuturesUnordered::new();
		for link in linked.links {
			futures.push(Box::pin(async move {
				let crypter = self
					.decrypt_meta_key(&link.link_key)
					.await
					.map_err(|_| MetadataWasNotDecryptedError)?;
				self.update_linked_item_meta(item, link.link_uuid, &crypter)
					.await
			}) as MaybeSendBoxFuture<'_, Result<(), Error>>);
		}
		for user in shared.users {
			futures.push(
				Box::pin(async move { self.update_shared_item_meta(item, &user).await })
					as MaybeSendBoxFuture<'_, Result<(), Error>>,
			);
		}

		let errors = drain_collecting_errors(futures).await;
		for error in &errors {
			tracing::warn!(
				"failed to propagate metadata update to a connected link or shared user: {error}"
			);
		}
		Ok(())
	}

	/// Snapshot of the public links and shared users that items created inside `dir` must be
	/// propagated to. A link whose key cannot be decrypted is skipped (with a warning) so it
	/// cannot block propagation to the others.
	pub(crate) async fn fetch_connected_targets(
		&self,
		dir: Uuid,
	) -> Result<ConnectedTargets, Error> {
		let linked_request = api::v3::item::linked::Request { uuid: dir };
		let shared_request = api::v3::item::shared::Request { uuid: dir };
		let (linked, shared) = futures::try_join!(
			api::v3::item::linked::post(self.client(), &linked_request),
			api::v3::item::shared::post(self.client(), &shared_request),
		)?;

		let mut links = Vec::with_capacity(linked.links.len());
		for link in linked.links {
			match self.decrypt_meta_key(&link.link_key).await {
				Ok(crypter) => links.push(ConnectedLink { link, crypter }),
				Err(error) => {
					tracing::warn!(
						"failed to decrypt link key for connected link {}, skipping: {error}",
						link.link_uuid
					);
				}
			}
		}

		Ok(ConnectedTargets {
			links,
			users: shared.users,
		})
	}

	fn lock_held_targets(&self) -> MutexGuard<'_, HeldTargets> {
		self.held_targets
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
	}

	/// Forgets what was kept for a hold of the drive lock that has ended: one that nothing in the
	/// process holds any more. A hold still shared with another holder keeps its entries.
	#[cfg(all(
		feature = "sync-engine",
		not(all(target_family = "wasm", target_os = "unknown"))
	))]
	pub(crate) fn forget_ended_hold_targets(&self) {
		let mut held = self.lock_held_targets();
		if held.hold.strong_count() == 0 {
			held.forget();
		}
	}

	/// [`fetch_connected_targets`](Self::fetch_connected_targets), answered from what was looked
	/// up earlier in `hold` when it can be. A failed lookup is not kept.
	pub(crate) async fn held_connected_targets(
		&self,
		hold: &Arc<ResourceLock>,
		dir: Uuid,
	) -> Result<HeldLookup, Error> {
		// A statement of its own, so the guard drops before the await below.
		let cached = self.lock_held_targets().cached(hold, dir);
		let generation = match cached {
			Ok(lookup) => return Ok(lookup),
			Err(generation) => generation,
		};
		let targets = Arc::new(self.fetch_connected_targets(dir).await?);
		self.lock_held_targets()
			.keep(hold, dir, Arc::clone(&targets), generation);
		Ok(HeldLookup {
			targets,
			generation,
		})
	}

	/// Keeps the targets `lookup` answered for the directory `dir` created inside the directory it
	/// looked up, which a new directory belongs to as soon as it has been added to them, for the
	/// rest of `hold`. Nothing is kept when the entries were forgotten since `lookup` began.
	#[cfg(all(
		feature = "sync-engine",
		not(all(target_family = "wasm", target_os = "unknown"))
	))]
	pub(crate) fn inherit_connected_targets(
		&self,
		hold: &Arc<ResourceLock>,
		dir: Uuid,
		lookup: &HeldLookup,
	) {
		self.lock_held_targets()
			.keep(hold, dir, Arc::clone(&lookup.targets), lookup.generation);
	}

	/// Marks a change to which links and shares some directories belong to: until the returned
	/// guard drops, every lookup goes to the server and nothing is kept, and when it drops every
	/// looked-up [`ConnectedTargets`] is forgotten. Take it right after the drive lock, so it
	/// drops first and forgets while the lock is still held.
	pub(crate) fn connected_targets_change(&self) -> TargetsChange<'_> {
		let mut held = self.lock_held_targets();
		held.changing += 1;
		held.forget();
		TargetsChange { client: self }
	}

	/// Adds every item to every link and shares it with every user in `targets`. Each item's
	/// parent must already be propagated. All operations run to completion; the errors of the
	/// failed ones are returned rather than aborting the rest. The caller holds the drive lock,
	/// its lease confirmed right before: the requests are issued together, so a lease lost while
	/// the HTTP stack queues one of them is not noticed.
	pub(crate) async fn propagate_to_targets(
		&self,
		targets: &ConnectedTargets,
		items: &[NonRootItemType<'_, Normal>],
	) -> Vec<Error> {
		let futures = targets
			.operations(items)
			.map(|op| match op {
				PropagationOp::Link { link, item } => Box::pin(async move {
					self.add_item_to_directory_link(item, &link.link, &link.crypter)
						.await
				})
					as MaybeSendBoxFuture<'_, Result<(), Error>>,
				PropagationOp::Share { user, item } => {
					Box::pin(async move { self.inner_share_item(item, user).await })
						as MaybeSendBoxFuture<'_, Result<(), Error>>
				}
			})
			.collect::<FuturesUnordered<_>>();
		drain_collecting_errors(futures).await
	}

	/// Adds `item`, and a directory's subtree, to the links and shares of its parent (`which` of
	/// them), after the write that created, moved or restored it landed, or that found it already
	/// there. The caller holds the drive lock `lock`.
	/// Once its lease is lost, the lock is taken again and the targets and the subtree read
	/// again under it: the item is not left out for the lost lease, and not added to a link or
	/// share another client removed meanwhile. The parent's targets are looked up once per hold
	/// of the drive lock ([`Self::held_connected_targets`]).
	pub(crate) async fn update_item_with_maybe_connected_parent(
		&self,
		lock: &Arc<ResourceLock>,
		item: NonRootItemType<'_, Normal>,
		which: ParentTargets,
	) -> Result<(), Error> {
		let uuid = (*item.parent()).try_into()?;

		let mut retaken = None;
		let errors = loop {
			let held = retaken.as_ref().unwrap_or(lock);
			let mut targets = self.held_connected_targets(held, uuid).await?.targets;
			if matches!(which, ParentTargets::Missing) && !targets.is_empty() {
				targets =
					Arc::new(targets.without(&self.fetch_connected_targets(item.uuid()).await?));
			}
			// Without a link or share there is nothing to add the item (or a directory's
			// subtree) to, so skip the recursive listing entirely.
			if targets.is_empty() {
				return Ok(());
			}
			let items_to_process = self.items_with_subtree(item.as_borrowed_cow()).await?;
			// after the listing, which can take long
			match confirm_or_retake(held, || self.lock_drive()).await {
				Ok(None) => break self.propagate_to_targets(&targets, &items_to_process).await,
				Ok(Some(new)) => retaken = Some(new),
				Err(error) => {
					tracing::warn!(
						"could not confirm the drive lock to add {} to its parent's links and \
						 shares, leaving them as they are: {error}",
						item.uuid()
					);
					return Ok(());
				}
			}
		};
		for error in &errors {
			tracing::warn!(
				"failed to propagate a connected-parent update to a link or shared user: {error}"
			);
		}
		Ok(())
	}

	/// `item`, followed for a directory by every directory and then every file below it.
	pub(crate) async fn items_with_subtree<'a>(
		&self,
		item: NonRootItemType<'a, Normal>,
	) -> Result<Vec<NonRootItemType<'a, Normal>>, Error> {
		let NonRootItemType::Dir(dir) = item else {
			return Ok(vec![item]);
		};
		let (dirs, files) = Normal::list_dir_recursive(
			self,
			&DirType::Dir(Cow::Borrowed(dir.as_ref())),
			None::<&fn(u64, Option<u64>)>,
			(),
		)
		.await?;

		// not using the closure here causes a borrow checker error
		#[allow(clippy::redundant_closure)]
		Ok(std::iter::once(NonRootItemType::<Normal>::Dir(dir))
			.chain(dirs.into_iter().map(|d| NonRootItemType::from(d)))
			.chain(files.into_iter().map(|f| NonRootItemType::from(f)))
			.collect())
	}

	pub(crate) async fn add_item_to_directory_link(
		&self,
		item: &NonRootItemType<'_, Normal>,
		link: &ListedPublicLink<'_>,
		link_crypter: &impl MetaCrypter,
	) -> Result<(), Error> {
		let meta = match item {
			NonRootItemType::Dir(cow) => cow.get_encrypted_meta(link_crypter).await,
			NonRootItemType::File(cow) => cow.get_encrypted_meta(link_crypter).await,
		};

		api::v3::dir::link::add::post(
			self.client(),
			&api::v3::dir::link::add::Request {
				uuid: item.uuid(),
				parent: Some((*item.parent()).try_into()?),
				link_uuid: link.link_uuid,
				r#type: item.object_type(),
				metadata: meta.ok_or(MetadataWasNotDecryptedError)?,
				key: link.link_key.as_borrowed_cow(),
				expiration: PublicLinkExpiration::Never,
			},
		)
		.await?;
		Ok(())
	}

	/// Links `dir` and everything below it in a new public link.
	///
	/// `progress_callback` gets `(bytes listed, total bytes)` while the tree is listed, and
	/// `items_callback` `(items linked, items in total)` while they are linked: `(0, total)` once
	/// the listing is in, then after each item. The total counts `dir` itself.
	pub async fn public_link_dir<F>(
		&self,
		dir: &RemoteDirectory,
		progress_callback: Option<&F>,
		items_callback: Option<&(dyn Fn(u64, u64) + Send + Sync)>,
	) -> Result<DirPublicLinkRW, Error>
	where
		F: Fn(u64, Option<u64>) + Send + Sync,
	{
		// Hold the drive lock across the recursive listing and every link post, matching the
		// other mutating flows. Otherwise a concurrent upload between the listing and the posts
		// is neither seen by the lister nor covered by its own connected-parent propagation
		// (the link root row does not exist yet), so it is silently absent from the link.
		let lock = self.lock_drive().await?;
		let _targets = self.connected_targets_change();
		let public_link = DirPublicLinkRW::new(self.make_meta_key());
		let (dirs, files) = self
			.list_dir_recursive::<Normal, _>(
				&DirType::Dir(Cow::Borrowed(dir)),
				progress_callback,
				(),
			)
			.await?;
		let link = ListedPublicLink {
			link_uuid: public_link.link_uuid,
			link_key: self
				.encrypt_meta_key(
					public_link
						.link_key
						.as_ref()
						.ok_or(MetadataWasNotDecryptedError)?,
				)
				.await,
		};

		// The listing above, which can take long, was read under this lock: once it is lost
		// nothing is linked or shared. The posts below are issued together, so the lease is
		// confirmed once here; one the HTTP stack queues past the lease is not checked again.
		lock.confirm().await?;
		let futures = FuturesUnordered::new();

		// link main dir
		let link = &link;
		let key = public_link.link_key.as_ref();
		let key = key.ok_or(MetadataWasNotDecryptedError)?;
		futures.push(Box::pin(async move {
			api::v3::dir::link::add::post(
				self.client(),
				&api::v3::dir::link::add::Request {
					uuid: dir.uuid(),
					parent: None,
					link_uuid: public_link.link_uuid,
					r#type: ObjectType::Dir,
					metadata: dir
						.get_encrypted_meta(key)
						.await
						.ok_or(MetadataWasNotDecryptedError)?,
					key: link.link_key.as_borrowed_cow(),
					expiration: PublicLinkExpiration::Never,
				},
			)
			.await
		}) as MaybeSendBoxFuture<'_, Result<(), Error>>);

		// link descendants
		for dir in dirs {
			futures.push(Box::pin(async move {
				self.add_item_to_directory_link(&(&dir).into(), link, key)
					.await
			}) as MaybeSendBoxFuture<'_, Result<(), Error>>);
		}
		for file in files {
			futures.push(Box::pin(async move {
				self.add_item_to_directory_link(&(&file).into(), link, key)
					.await
			}) as MaybeSendBoxFuture<'_, Result<(), Error>>);
		}

		drain_reporting_items(futures, items_callback).await?;
		Ok(public_link)
	}

	pub async fn public_link_file(&self, file: &RemoteFile) -> Result<FilePublicLink, Error> {
		let file_link = FilePublicLink::new();

		// why does this just hash_name empty? Who knows,
		// we should fix this with the v4 api
		let password_hashed = do_cpu_intensive(|| {
			crate::crypto::connect::derive_password_for_link(None, &file_link.salt)
		})
		.await?;

		api::v3::file::link::edit::post(
			self.client(),
			&api::v3::file::link::edit::Request {
				uuid: file_link.link_uuid,
				file_uuid: file.uuid(),
				expiration: PublicLinkExpiration::Never,
				password: false,
				password_hashed,
				salt: file_link.salt(),
				download_btn: true,
				r#type: FileLinkAction::Enable,
			},
		)
		.await?;

		Ok(file_link)
	}

	pub async fn update_dir_link(
		&self,
		dir: &RemoteDirectory,
		link: &DirPublicLinkRW,
	) -> Result<(), Error> {
		api::v3::dir::link::edit::post(
			self.client(),
			&api::v3::dir::link::edit::Request {
				uuid: dir.uuid(),
				expiration: link.expiration,
				password: link.password().is_known(),
				password_hashed: do_cpu_intensive(|| link.get_password_hash()).await?,
				salt: link.salt(),
				download_btn: link.enable_download,
			},
		)
		.await?;

		Ok(())
	}

	pub async fn update_file_link(
		&self,
		file: &RemoteFile,
		link: &FilePublicLink,
	) -> Result<(), Error> {
		api::v3::file::link::edit::post(
			self.client(),
			&api::v3::file::link::edit::Request {
				uuid: link.link_uuid,
				file_uuid: file.uuid(),
				expiration: link.expiration,
				password: link.password().is_known(),
				password_hashed: do_cpu_intensive(|| link.get_password_hash()).await?,
				salt: link.salt(),
				download_btn: link.downloadable,
				r#type: FileLinkAction::Enable,
			},
		)
		.await?;
		Ok(())
	}

	pub async fn remove_file_link(
		&self,
		file: &RemoteFile,
		link: FilePublicLink,
	) -> Result<(), Error> {
		api::v3::file::link::edit::post(
			self.client(),
			&api::v3::file::link::edit::Request {
				uuid: link.link_uuid,
				file_uuid: file.uuid(),
				expiration: PublicLinkExpiration::Never,
				password: false,
				password_hashed: crate::crypto::connect::empty_hash(),
				salt: link.salt(),
				download_btn: false,
				r#type: FileLinkAction::Disable,
			},
		)
		.await
	}

	pub async fn get_file_link_status(
		&self,
		file: &RemoteFile,
	) -> Result<Option<FilePublicLink>, Error> {
		let response = api::v3::file::link::status::post(
			self.client(),
			&api::v3::file::link::status::Request { uuid: file.uuid() },
		)
		.await?;

		let link_status = match response.0 {
			None => {
				return Ok(None);
			}
			Some(link_status) => link_status,
		};

		let password_response = api::v3::file::link::password::post(
			self.unauthed(),
			&api::v3::file::link::password::Request {
				uuid: link_status.uuid,
			},
		)
		.await?;

		let password = match link_status.password {
			Some(password) => PasswordState::Hashed(password),
			None => PasswordState::None,
		};

		Ok(Some(FilePublicLink {
			link_uuid: link_status.uuid,
			password,
			expiration: link_status.expiration_text,
			expires_at: reported_expiry(link_status.expiration_text, link_status.expiration),
			downloadable: link_status.download_btn,
			salt: password_response.salt,
		}))
	}

	// doesn't require auth, should be moved to a different module in the future

	pub async fn get_dir_link_rw(
		&self,
		dir: &RemoteDirectory,
	) -> Result<Option<DirPublicLinkRW>, Error> {
		let response = api::v3::dir::link::status::post(
			self.client(),
			&api::v3::dir::link::status::Request { uuid: dir.uuid() },
		)
		.await?;

		let link_status = match response.0 {
			None => {
				return Ok(None);
			}
			Some(link_status) => link_status,
		};

		let (info_response, decrypted_link_key) = futures::join!(
			async {
				api::v3::dir::link::info::post(
					self.unauthed(),
					&api::v3::dir::link::info::Request {
						uuid: link_status.uuid,
					},
				)
				.await
			},
			self.decrypt_meta_key(&link_status.key)
		);

		let info_response = info_response?;
		let password = match link_status.password {
			Some(password) => PasswordState::Hashed(password),
			None => PasswordState::None,
		};
		Ok(Some(DirPublicLinkRW {
			link_uuid: link_status.uuid,
			link_key: decrypted_link_key.ok(),
			password,
			expiration: link_status.expiration_text,
			expires_at: reported_expiry(link_status.expiration_text, link_status.expiration),
			enable_download: link_status.download_btn,
			salt: info_response.salt.unwrap_or_default(),
		}))
	}

	/// Removes the public link from `dir`.
	///
	/// The `v3/dir/link/remove` endpoint identifies the link to remove by the linked directory's
	/// uuid (matching `dir/link/{edit,status}`), not by the link's own uuid.
	///
	/// Holds the drive lock for the request, as [`public_link_dir`](Self::public_link_dir) does
	/// for the additions, so another device holding the lock never sees the set of links that
	/// contain a directory change under it.
	pub async fn remove_dir_link(&self, dir: &RemoteDirectory) -> Result<(), Error> {
		let _lock = self.lock_drive().await?;
		let _targets = self.connected_targets_change();
		api::v3::dir::link::remove::post(
			self.client(),
			&api::v3::dir::link::remove::Request { uuid: dir.uuid() },
		)
		.await?;
		Ok(())
	}

	async fn inner_share_item(
		&self,
		item: &NonRootItemType<'_, Normal>,
		user: &SharedUser<'_>,
	) -> Result<(), Error> {
		let meta = match item {
			NonRootItemType::Dir(cow) => cow.get_rsa_encrypted_meta(&user.public_key).await,
			NonRootItemType::File(cow) => cow.get_rsa_encrypted_meta(&user.public_key).await,
		};
		api::v3::item::share::post(
			self.client(),
			&api::v3::item::share::Request {
				uuid: item.uuid(),
				parent: Some((*item.parent()).try_into()?),
				email: user.email.as_borrowed_cow(),
				r#type: item.object_type(),
				metadata: meta.ok_or(MetadataWasNotDecryptedError)?,
			},
		)
		.await?;
		Ok(())
	}

	/// Shares `dir` and everything below it with `client`.
	///
	/// `progress_callback` gets `(bytes listed, total bytes)` while the tree is listed, and
	/// `items_callback` `(items shared, items in total)` while they are shared: `(0, total)` once
	/// the listing is in, then after each item. The total counts `dir` itself.
	pub async fn share_dir<F>(
		&self,
		dir: &RemoteDirectory,
		client: &Contact<'_>,
		progress_callback: Option<&F>,
		items_callback: Option<&(dyn Fn(u64, u64) + Send + Sync)>,
	) -> Result<(), Error>
	where
		F: Fn(u64, Option<u64>) + Send + Sync,
	{
		// Hold the drive lock across the recursive listing and every share post, matching the
		// other mutating flows. Otherwise a concurrent upload between the listing and the posts
		// is neither seen by the lister nor covered by its own connected-parent propagation
		// (the share root row does not exist yet), so it is silently absent from the share.
		let lock = self.lock_drive().await?;
		let _targets = self.connected_targets_change();
		let (dirs, files) =
			Normal::list_dir_recursive(self, &dir.into(), progress_callback, ()).await?;
		// The listing above, which can take long, was read under this lock: once it is lost
		// nothing is linked or shared. The posts below are issued together, so the lease is
		// confirmed once here; one the HTTP stack queues past the lease is not checked again.
		lock.confirm().await?;

		let shared_user = client.into();
		let shared_user = &shared_user;

		let futures = FuturesUnordered::new();

		futures.push(Box::pin(async move {
			api::v3::item::share::post(
				self.client(),
				&api::v3::item::share::Request {
					uuid: dir.uuid(),
					parent: None,
					email: client.email.as_borrowed_cow(),
					r#type: ObjectType::Dir,
					metadata: dir
						.get_rsa_encrypted_meta(&client.public_key)
						.await
						.ok_or(MetadataWasNotDecryptedError)?,
				},
			)
			.await
		}) as MaybeSendBoxFuture<'_, Result<(), Error>>);

		for dir in dirs {
			futures.push(Box::pin(async move {
				self.inner_share_item(&(&dir).into(), shared_user).await
			}) as MaybeSendBoxFuture<'_, Result<(), Error>>);
		}

		for file in files {
			futures.push(Box::pin(async move {
				self.inner_share_item(&(&file).into(), shared_user).await
			}) as MaybeSendBoxFuture<'_, Result<(), Error>>);
		}
		drain_reporting_items(futures, items_callback).await
	}

	pub async fn share_file(&self, file: &RemoteFile, contact: &Contact<'_>) -> Result<(), Error> {
		api::v3::item::share::post(
			self.client(),
			&api::v3::item::share::Request {
				uuid: file.uuid(),
				parent: None,
				email: contact.email.as_borrowed_cow(),
				r#type: ObjectType::File,
				metadata: file
					.get_rsa_encrypted_meta(&contact.public_key)
					.await
					.ok_or(MetadataWasNotDecryptedError)?,
			},
		)
		.await
	}

	pub async fn list_out_shared<F>(
		&self,
		contact: Option<&Contact<'_>>,
		callback: Option<&F>,
	) -> Result<(Vec<SharedRootDirectory>, Vec<SharedRootFile>), Error>
	where
		F: Fn(u64, Option<u64>) + Send + Sync,
	{
		list_all_out_shared(self, contact.map(|c| c.user_id), dyn_progress(callback)).await
	}

	pub async fn list_shared_dir<F>(
		&self,
		dir: &DirType<'_, Shared>,
		sharer_info: &SharingRole,
		callback: Option<&F>,
	) -> Result<(Vec<SharedDirectory>, Vec<AnonymousRemoteFile>), Error>
	where
		F: Fn(u64, Option<u64>) + Send + Sync,
	{
		Shared::list_dir(self, dir, callback, sharer_info).await
	}

	pub async fn list_shared_dir_recursive<F>(
		&self,
		dir: &DirType<'_, Shared>,
		sharer_info: &SharingRole,
		callback: Option<&F>,
	) -> Result<(Vec<SharedDirectory>, Vec<AnonymousRemoteFile>), Error>
	where
		F: Fn(u64, Option<u64>) + Send + Sync,
	{
		Shared::list_dir_recursive(self, dir, callback, sharer_info).await
	}

	pub async fn list_in_shared_root<F>(
		&self,
		callback: Option<&F>,
	) -> Result<(Vec<SharedRootDirectory>, Vec<SharedRootFile>), Error>
	where
		F: Fn(u64, Option<u64>) + Send + Sync,
	{
		list_all_in_shared(self, dyn_progress(callback)).await
	}

	/// Looks up an item shared with this account by its uuid, through `v3/shared/in/item`.
	///
	/// `Ok(None)` means the server checked and the item is not shared with this account: it was
	/// trashed, deleted, revoked, left or moved out of the shared tree, its sharer's account no
	/// longer exists, or it is in this account's own drive or someone else's, or it never
	/// existed. A revoke or a leave reads so once the server's background job has deleted the
	/// share root record; a trash or a move out of the shared tree reads so at once. Every other
	/// failure (transport, server, a server without the endpoint, a malformed body) is an `Err`:
	/// it cannot tell whether the item is still shared. There is no fallback walk of the listings.
	///
	/// A share root comes back as [`SharedInItem::RootDir`] or [`SharedInItem::RootFile`], whose
	/// parent is in the sharer's drive and not visible; an item inside a shared folder as
	/// [`SharedInItem::Dir`] or [`SharedInItem::File`], with its parent and the role
	/// [`list_shared_dir`](Self::list_shared_dir) takes to keep browsing. Leaving the share still
	/// needs the root, from [`list_in_shared_root`](Self::list_in_shared_root), since
	/// [`remove_shared_item`](Self::remove_shared_item) takes a root item. An item shared on its
	/// own and also inside a shared folder comes back as the share root.
	///
	/// The uuid of an older version of a file shared with this account comes back as the current
	/// version, whose uuid differs from `uuid`: the item was replaced by a new version, and a
	/// caller keeping it by uuid moves to the returned one.
	///
	/// The sharer's email is read when the lookup runs, so it can be newer than the one
	/// [`list_in_shared_root`](Self::list_in_shared_root) carries, which is stored when the item
	/// is shared.
	pub async fn get_shared_in_item(&self, uuid: Uuid) -> Result<Option<SharedInItem>, Error> {
		get_in_shared_item(self, uuid).await
	}

	/// Leaves a share someone else made with this account, or revokes one this account made.
	///
	/// Revoking holds the drive lock for the request, as [`share_dir`](Self::share_dir) does for
	/// the additions, so another device holding the lock never sees the set of shares that
	/// contain a directory change under it. Leaving takes no lock: it changes the sharer's
	/// shares, which this account's lock does not serialize with.
	pub async fn remove_shared_item(&self, item: &RootItemType<'_, Shared>) -> Result<(), Error> {
		let share_role = match item {
			RootItemType::Dir(dir) => &dir.info.sharing_role,
			RootItemType::File(file) => &file.sharing_role,
		};
		match share_role {
			fs::SharingRole::Sharer(_) => {
				api::v3::item::shared::r#in::remove::post(
					self.client(),
					&api::v3::item::shared::r#in::remove::Request { uuid: item.uuid() },
				)
				.await
			}
			fs::SharingRole::Receiver(share_info) => {
				let _lock = self.lock_drive().await?;
				let _targets = self.connected_targets_change();
				api::v3::item::shared::out::remove::post(
					self.client(),
					&api::v3::item::shared::out::remove::Request {
						uuid: item.uuid(),
						receiver_id: share_info.id,
					},
				)
				.await
			}
		}
	}
}

#[allow(private_bounds, async_fn_in_trait)]
pub trait PublicLinkSharedClientExt: SharedClient {
	async fn get_linked_file(
		&self,
		link_uuid: Uuid,
		file_key: &str,
		password: Option<&str>,
	) -> Result<LinkedFile, Error> {
		let (password, salt) = match password {
			None => (None, LinkPasswordSalt::None),
			Some(password) => {
				let resp = api::v3::file::link::password::post(
					self.get_unauth_client(),
					&api::v3::file::link::password::Request { uuid: link_uuid },
				)
				.await?;
				(Some(password), resp.salt)
			}
		};
		let password_hashed =
			do_cpu_intensive(|| crate::crypto::connect::derive_password_for_link(password, &salt))
				.await?;
		let response = api::v3::file::link::info::post(
			self.get_unauth_client(),
			&api::v3::file::link::info::Request {
				uuid: link_uuid,
				password: password_hashed,
			},
		)
		.await?;

		let key = FileKey::from_string_and_meta(file_key, &response.mime)?;
		do_cpu_intensive(|| LinkedFile::blocking_from_response(key, response)).await
	}

	async fn list_linked_dir<F>(
		&self,
		dir: &DirType<'_, Linked>,
		link: &DirPublicLink,
		callback: Option<&F>,
	) -> Result<(Vec<LinkedDirectory>, Vec<AnonymousRemoteFile>), Error>
	where
		F: Fn(u64, Option<u64>) + Send + Sync,
	{
		Linked::list_dir(self.get_unauth_client(), dir, callback, Cow::Borrowed(link)).await
	}

	/// The returned dirs here should not be used as normal RemoteDirectories,
	/// they can only be listed via list_linked_dir again.
	async fn list_linked_dir_recursive<F>(
		&self,
		dir: &DirType<'_, Linked>,
		link: &DirPublicLink,
		callback: Option<&F>,
	) -> Result<(Vec<LinkedDirectory>, Vec<AnonymousRemoteFile>), Error>
	where
		F: Fn(u64, Option<u64>) + Send + Sync,
	{
		Linked::list_dir_recursive(self.get_unauth_client(), dir, callback, Cow::Borrowed(link))
			.await
	}

	async fn get_dir_public_link_info(
		&self,
		link_uuid: Uuid,
		link_key: &str,
	) -> Result<DirPublicInfo, Error> {
		let resp = api::v3::dir::link::info::post(
			self.get_unauth_client(),
			&api::v3::dir::link::info::Request { uuid: link_uuid },
		)
		.await?;

		let key = MetaKey::from_str_and_meta(link_key, &resp.metadata)?;

		let meta =
			do_cpu_intensive(|| DirectoryMeta::blocking_from_encrypted(resp.metadata, &key)).await;
		let root =
			RootDirectoryWithMeta::from_meta(resp.parent, DirColor::Default, resp.timestamp, meta);

		let link = DirPublicLink {
			link_uuid,
			link_key: key,
			password: PasswordState::None,
			enable_download: resp.download_btn,
			salt: resp.salt.unwrap_or_default(),
		};

		Ok(DirPublicInfo {
			root,
			link,
			has_password: resp.has_password,
		})
	}
}

pub struct DirPublicInfo {
	pub root: RootDirectoryWithMeta,
	pub link: DirPublicLink,
	pub has_password: bool,
}

impl<T> PublicLinkSharedClientExt for T where T: SharedClient {}

/// What a hold of the drive lock has kept, set and read by the sync engine's tests, which never
/// reach a server.
#[cfg(all(
	test,
	feature = "sync-engine",
	not(all(target_family = "wasm", target_os = "unknown"))
))]
pub(crate) mod test_support {
	use std::sync::Arc;

	use filen_types::fs::Uuid;

	use super::ConnectedTargets;
	use crate::{auth::Client, sync::lock::ResourceLock};

	impl Client {
		/// Keeps `targets` for `dir` in `hold`, as a lookup that answered them would.
		pub(crate) fn keep_held_targets(
			&self,
			hold: &Arc<ResourceLock>,
			dir: Uuid,
			targets: ConnectedTargets,
		) {
			let mut held = self.lock_held_targets();
			// Switches the entries to `hold` first, as a lookup does.
			let _ = held.cached(hold, dir);
			let generation = held.generation;
			held.keep(hold, dir, Arc::new(targets), generation);
		}

		/// The targets kept for `dir` in `hold`, if any.
		pub(crate) fn kept_held_targets(
			&self,
			hold: &Arc<ResourceLock>,
			dir: Uuid,
		) -> Option<Arc<ConnectedTargets>> {
			self.lock_held_targets()
				.cached(hold, dir)
				.ok()
				.map(|lookup| lookup.targets)
		}
	}
}

#[cfg(test)]
mod tests;
