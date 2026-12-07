//! Which requests of the API can be sent a second time.
//!
//! A request is replay-safe when a repeat of it, sent after the first or while the first is
//! still under way, changes nothing more and is answered as the first was. Only such a request
//! is sent again after a failure that leaves open whether it was processed (see
//! `tag_failed_attempt`): its connection died under it, it was answered a 5xx or 408, or its
//! answer was lost or cut short.
//!
//! [`is_replay_safe`] is the single place that says which those are, by method and exact path,
//! on every target. The chunks of a transfer and a lock Acquire are no part of it: their callers
//! mark them (see `Replay`), as `v3/user/lock` is one path for operations that differ.
//!
//! An endpoint belongs here only once a repeat of it is known to be harmless whether it follows
//! the first or overlaps it. Every other endpoint is left off, for one of these reasons, and
//! the module's tests name each endpoint there is:
//!
//! - a repeat can do it a second time: create a second item, send a second email, add back
//!   someone who left in between;
//! - a repeat can remove or mark what arrived in between;
//! - a repeat notifies the other participants again;
//! - a repeat answers an error although the first attempt did it, or can fail although it did;
//! - a late repeat can put an older value back over a newer one from another device, where no
//!   lock of the client's serializes the two;
//! - nothing calls it: a bulk route is listed only once something sends it, and then only if the
//!   single route it mirrors is.

use filen_types::api::v3;
use reqwest::{Method, Url};

/// Whether a `method` request to `url` can be sent a second time, by the path of `url`.
pub(crate) fn is_replay_safe(method: &Method, url: &Url) -> bool {
	let path = url.path();
	let endpoint = path.strip_prefix('/').unwrap_or(path);
	if *method == Method::GET {
		is_read_by_get(endpoint)
	} else if *method == Method::POST {
		is_read_by_post(endpoint)
			|| is_upload_registration(endpoint)
			|| is_repeatable_write(endpoint)
	} else {
		false
	}
}

/// The GETs, all of which only read.
fn is_read_by_get(endpoint: &str) -> bool {
	matches!(
		endpoint,
		v3::chat::conversations::ENDPOINT
			| v3::chat::unread::ENDPOINT
			| v3::contacts::ENDPOINT
			| v3::contacts::blocked::ENDPOINT
			| v3::contacts::requests::r#in::ENDPOINT
			| v3::contacts::requests::r#in::count::ENDPOINT
			| v3::contacts::requests::out::ENDPOINT
			| v3::health::ENDPOINT
			| v3::message_ids::ENDPOINT
			| v3::notes::ENDPOINT
			| v3::notes::tags::ENDPOINT
			| v3::user::account::ENDPOINT
			| v3::user::base_folder::ENDPOINT
			| v3::user::dek::ENDPOINT
			| v3::user::gdpr::ENDPOINT
			| v3::user::info::ENDPOINT
			| v3::user::key_pair::info::ENDPOINT
			| v3::user::settings::ENDPOINT
	)
}

/// The POSTs that only read.
fn is_read_by_post(endpoint: &str) -> bool {
	matches!(
		endpoint,
		v3::auth::info::ENDPOINT
			| v3::bulk::exists::ENDPOINT
			| v3::bulk::file::stable::ENDPOINT
			| v3::bulk::linked::ENDPOINT
			| v3::bulk::present::ENDPOINT
			| v3::bulk::shared::ENDPOINT
			| v3::chat::conversations::online::ENDPOINT
			| v3::chat::conversations::unread::ENDPOINT
			| v3::chat::messages::ENDPOINT
			| v3::dir::ENDPOINT
			| v3::dir::content::ENDPOINT
			| v3::dir::download::ENDPOINT
			| v3::dir::download::link::ENDPOINT
			| v3::dir::download::shared::ENDPOINT
			| v3::dir::exists::ENDPOINT
			| v3::dir::link::content::ENDPOINT
			| v3::dir::link::info::ENDPOINT
			| v3::dir::link::status::ENDPOINT
			| v3::dir::size::ENDPOINT
			| v3::dir::size::link::ENDPOINT
			| v3::file::ENDPOINT
			| v3::file::exists::ENDPOINT
			| v3::file::link::info::ENDPOINT
			| v3::file::link::password::ENDPOINT
			| v3::file::link::status::ENDPOINT
			| v3::file::stable::ENDPOINT
			| v3::file::versions::ENDPOINT
			| v3::item::linked::ENDPOINT
			| v3::item::shared::ENDPOINT
			| v3::notes::content::ENDPOINT
			| v3::notes::history::ENDPOINT
			| v3::shared::in_item::ENDPOINT
			| v3::shared::in_root::ENDPOINT
			| v3::shared::out_root::ENDPOINT
			| v3::user::event::ENDPOINT
			| v3::user::events::ENDPOINT
			| v3::user::invoice::ENDPOINT
			| v3::user::public_key::ENDPOINT
	)
}

/// The POSTs that register an uploaded file: a repeat answers the finished file. Their callers
/// send them under the drive lock, confirmed right before (see `register_upload_under_lock`).
fn is_upload_registration(endpoint: &str) -> bool {
	matches!(
		endpoint,
		v3::upload::done::ENDPOINT | v3::upload::empty::ENDPOINT
	)
}

/// The POSTs that write, and whose repeat changes nothing more and is answered as the first
/// was. The comment over each group says why.
fn is_repeatable_write(endpoint: &str) -> bool {
	matches!(
		endpoint,
		// Bulk forms of single routes below, sent under the same lock of the client's.
		v3::bulk::delete::permanent::ENDPOINT
			| v3::bulk::dir::color::ENDPOINT
			| v3::bulk::dir::create::ENDPOINT
			| v3::bulk::trash::ENDPOINT
			// Set the given value, under a lock of the client's that keeps another device's
			// newer value from landing in between.
			| v3::chat::mute::ENDPOINT
			| v3::dir::color::ENDPOINT
			| v3::dir::metadata::ENDPOINT
			| v3::file::metadata::ENDPOINT
			| v3::item::linked::rename::ENDPOINT
			| v3::item::shared::rename::ENDPOINT
			| v3::notes::favorite::ENDPOINT
			| v3::notes::pinned::ENDPOINT
			| v3::notes::tags::favorite::ENDPOINT
			| v3::notes::tags::rename::ENDPOINT
			| v3::notes::trash::ENDPOINT
			// Set a value no later request sets back, so a late repeat overrides nothing.
			| v3::user::did_export_master_keys::ENDPOINT
			| v3::user::key_pair::update::ENDPOINT
			// A repeat answers the directory the first made.
			| v3::dir::create::ENDPOINT
			// An item already gone, trashed or in the target answers success. Under the drive
			// lock.
			| v3::dir::delete::permanent::ENDPOINT
			| v3::dir::r#move::ENDPOINT
			| v3::dir::trash::ENDPOINT
			| v3::file::delete::permanent::ENDPOINT
			| v3::file::r#move::ENDPOINT
			| v3::file::trash::ENDPOINT
			| v3::item::shared::out::remove::ENDPOINT
			// A repeat answers the version already restored.
			| v3::file::version::restore::ENDPOINT
			// A note already tagged, or not tagged, answers success. Under the notes lock.
			| v3::notes::tag::ENDPOINT
			| v3::notes::untag::ENDPOINT
			// Stores the keys only while none are stored, and answers the stored ones.
			| v3::user::master_keys::ENDPOINT
			// A repeat answers the subscription as the first left it.
			| v3::user::sub::cancel::ENDPOINT
			| v3::user::sub::withdraw::ENDPOINT
	)
}

#[cfg(test)]
mod tests;
