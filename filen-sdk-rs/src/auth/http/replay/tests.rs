use std::{collections::BTreeSet, fs, path::Path};

use reqwest::{Method, Url};

use super::is_replay_safe;
use crate::consts::gateway_url;

/// The GETs that can be sent a second time.
const REPLAY_SAFE_GETS: [&str; 18] = [
	"v3/chat/conversations",
	"v3/chat/unread",
	"v3/contacts",
	"v3/contacts/blocked",
	"v3/contacts/requests/in",
	"v3/contacts/requests/in/count",
	"v3/contacts/requests/out",
	"v3/health",
	"v3/messageIds",
	"v3/notes",
	"v3/notes/tags",
	"v3/user/account",
	"v3/user/baseFolder",
	"v3/user/dek",
	"v3/user/gdpr",
	"v3/user/info",
	"v3/user/keyPair/info",
	"v3/user/settings",
];

/// The POSTs that can be sent a second time.
const REPLAY_SAFE_POSTS: [&str; 71] = [
	"v3/auth/info",
	"v3/bulk/delete/permanent",
	"v3/bulk/dir/color",
	"v3/bulk/dir/create",
	"v3/bulk/exists",
	"v3/bulk/file/stable",
	"v3/bulk/linked",
	"v3/bulk/present",
	"v3/bulk/shared",
	"v3/bulk/trash",
	"v3/chat/conversations/online",
	"v3/chat/conversations/unread",
	"v3/chat/messages",
	"v3/chat/mute",
	"v3/dir",
	"v3/dir/color",
	"v3/dir/content",
	"v3/dir/create",
	"v3/dir/delete/permanent",
	"v3/dir/download",
	"v3/dir/download/link",
	"v3/dir/download/shared",
	"v3/dir/exists",
	"v3/dir/link/content",
	"v3/dir/link/info",
	"v3/dir/link/status",
	"v3/dir/metadata",
	"v3/dir/move",
	"v3/dir/size",
	"v3/dir/size/link",
	"v3/dir/trash",
	"v3/file",
	"v3/file/delete/permanent",
	"v3/file/exists",
	"v3/file/link/info",
	"v3/file/link/password",
	"v3/file/link/status",
	"v3/file/metadata",
	"v3/file/move",
	"v3/file/stable",
	"v3/file/trash",
	"v3/file/version/restore",
	"v3/file/versions",
	"v3/item/linked",
	"v3/item/linked/rename",
	"v3/item/shared",
	"v3/item/shared/out/remove",
	"v3/item/shared/rename",
	"v3/notes/content",
	"v3/notes/favorite",
	"v3/notes/history",
	"v3/notes/pinned",
	"v3/notes/tag",
	"v3/notes/tags/favorite",
	"v3/notes/tags/rename",
	"v3/notes/trash",
	"v3/notes/untag",
	"v3/shared/in",
	"v3/shared/in/item",
	"v3/shared/out",
	"v3/upload/done",
	"v3/upload/empty",
	"v3/user/didExportMasterKeys",
	"v3/user/event",
	"v3/user/events",
	"v3/user/invoice",
	"v3/user/keyPair/update",
	"v3/user/masterKeys",
	"v3/user/publicKey",
	"v3/user/sub/cancel",
	"v3/user/sub/withdraw",
];

/// The gateway's URL of `endpoint`.
fn api(endpoint: &str) -> Url {
	Url::parse(&gateway_url(endpoint)).unwrap()
}

/// Adds to `endpoints` every `ENDPOINT` the sources under `dir` declare.
fn collect_endpoints(dir: &Path, endpoints: &mut BTreeSet<String>) {
	for entry in fs::read_dir(dir).unwrap() {
		let path = entry.unwrap().path();
		if path.is_dir() {
			collect_endpoints(&path, endpoints);
			continue;
		}
		let source = fs::read_to_string(&path).unwrap();
		endpoints.extend(source.lines().filter_map(|line| {
			let (_, endpoint) = line.split_once("pub const ENDPOINT: &str = \"")?;
			Some(endpoint.strip_suffix("\";")?.to_owned())
		}));
	}
}

/// Every endpoint `filen-types` names, whether or not anything calls it, read from its sources
/// so that one added there cannot go unnoticed here.
fn endpoints() -> BTreeSet<String> {
	let mut endpoints = BTreeSet::new();
	let sources = Path::new(env!("CARGO_MANIFEST_DIR")).join("../filen-types/src/api/v3");
	collect_endpoints(&sources, &mut endpoints);
	assert!(endpoints.len() >= 174, "found only {}", endpoints.len());
	endpoints
}

/// Pins the whole list: of every endpoint there is, exactly the ones named above can be sent a
/// second time, each by the method named. A new endpoint, or one added to the list or taken off
/// it, fails here until the tables say the same.
#[test]
fn exactly_the_listed_endpoints_are_replay_safe() {
	for endpoint in &endpoints() {
		let url = api(endpoint);
		assert_eq!(
			is_replay_safe(&Method::GET, &url),
			REPLAY_SAFE_GETS.contains(&endpoint.as_str()),
			"GET {endpoint}"
		);
		assert_eq!(
			is_replay_safe(&Method::POST, &url),
			REPLAY_SAFE_POSTS.contains(&endpoint.as_str()),
			"POST {endpoint}"
		);
	}
}

/// The tables name no endpoint that does not exist, so each of their entries was checked above.
#[test]
fn every_listed_endpoint_exists() {
	let endpoints = endpoints();
	for endpoint in REPLAY_SAFE_GETS.iter().chain(&REPLAY_SAFE_POSTS) {
		assert!(endpoints.contains(*endpoint), "{endpoint}");
	}
}

/// The requests a transfer and the lock are made of are not told by their path: their callers
/// mark them. By path alone a chunk upload and every lock operation stay off the list.
#[test]
fn a_chunk_upload_and_the_lock_are_not_listed_by_path() {
	for endpoint in ["v3/upload", "v3/user/lock"] {
		let url = api(endpoint);
		assert!(!is_replay_safe(&Method::POST, &url), "POST {endpoint}");
		assert!(!is_replay_safe(&Method::GET, &url), "GET {endpoint}");
	}
}

/// An endpoint is told by its exact path: none that merely starts or ends like a listed one
/// passes, by either method. Its query is no part of it.
#[test]
fn a_path_that_only_resembles_a_listed_one_is_not_replay_safe() {
	for path in [
		"v3/upload/done/",
		"v3/upload/donex",
		"v3/upload/done/x",
		"v3/upload/empty/",
		"v3/upload/emptyx",
		"v3/upload/other",
		"v3/user",
		"v3/user/info/",
		"v3/user/infox",
		"x/v3/user/info",
		"v3/dir/",
		"v3/dir/createx",
		"v3/dir/create/x",
		"v3",
		"v4/dir/create",
		"V3/DIR/CREATE",
		"/v3/upload/done",
		"/v3/dir/create",
		"/v3/user/info",
		"",
	] {
		let url = api(path);
		assert!(!is_replay_safe(&Method::POST, &url), "POST {url}");
		assert!(!is_replay_safe(&Method::GET, &url), "GET {url}");
	}
	assert!(is_replay_safe(
		&Method::POST,
		&api("v3/upload/done?uuid=u&uploadKey=k")
	));
}

/// The SDK sends nothing but GETs and POSTs, so no other method is replay-safe.
#[test]
fn no_other_method_is_replay_safe() {
	for method in [Method::PUT, Method::DELETE, Method::PATCH, Method::HEAD] {
		for endpoint in REPLAY_SAFE_GETS.iter().chain(&REPLAY_SAFE_POSTS) {
			assert!(
				!is_replay_safe(&method, &api(endpoint)),
				"{method} {endpoint}"
			);
		}
	}
}
