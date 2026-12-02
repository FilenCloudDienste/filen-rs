use anyhow::{Context, Result, anyhow};
use filen_types::fs::Uuid;
use sha1::{Digest, Sha1};
use std::fmt::Display;

/// Represents a path to a remote file or directory.
#[derive(Clone, Eq, PartialEq, Hash, Debug)]
pub(crate) struct RemotePath(pub(crate) String);

impl RemotePath {
	/// The normalized path of `path`, read from the root whether or not it starts with '/'.
	pub(crate) fn new(path: &str) -> Self {
		RemotePath(String::from("/")).navigate(path)
	}

	/// Navigate to a new path.
	/// If the path starts with '/', it replaces the current path, otherwise it interprets it as a relative path.
	/// Supports ".." and ".", and ignores empty segments, so a trailing or doubled '/' changes
	/// nothing. Paths will always start with "/" and never end with one, except the root.
	pub(crate) fn navigate(&self, navigation: &str) -> Self {
		let mut segments: Vec<&str> = if navigation.starts_with('/') {
			Vec::new()
		} else {
			self.0.split('/').filter(|part| !part.is_empty()).collect()
		};
		for part in navigation.split('/') {
			match part {
				"" | "." => {}
				// the root is its own parent
				".." => {
					segments.pop();
				}
				name => segments.push(name),
			}
		}
		RemotePath(format!("/{}", segments.join("/")))
	}

	/// Returns the base name (last segment) of the path.
	/// If the path is root ("/") or otherwise ends in "/", returns None.
	pub(crate) fn basename(&self) -> Option<&str> {
		let basename = self.0.rsplit_once('/').map(|(_, name)| name).unwrap(); // always starts with "/"
		if !basename.is_empty() {
			Some(basename)
		} else {
			None
		}
	}

	/// Returns the parent path, or itself if this is the root path
	pub(crate) fn parent(&self) -> RemotePath {
		if self.0 == "/" {
			self.clone()
		} else {
			let (parent, _) = self.0.rsplit_once('/').unwrap_or(("/", ""));
			RemotePath::new(parent)
		}
	}

	pub(crate) fn is_root(&self) -> bool {
		self.0 == "/"
	}
}

impl Display for RemotePath {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "{}", self.0)
	}
}

/// The most bytes one keyring entry holds of a [`LongKeyringEntry`]'s value.
const KEYRING_CHUNK_LEN: usize = 1000;

/// A store of named string values, which [`LongKeyringEntry`] splits a long value across.
pub(crate) trait ChunkStore {
	/// The value stored under `key`, or `None` if there is none.
	fn get(&self, key: &str) -> Result<Option<String>>;
	/// Store `value` under `key`, replacing any value stored there.
	fn set(&self, key: &str, value: &str) -> Result<()>;
	/// Delete the value stored under `key`. Returns false if there was none.
	fn delete(&self, key: &str) -> Result<bool>;
}

/// The system keyring, with each value an entry of one service.
pub(crate) struct KeyringChunkStore {
	service: &'static str,
}

impl KeyringChunkStore {
	pub(crate) fn new(service: &'static str) -> Self {
		KeyringChunkStore { service }
	}

	fn entry(&self, key: &str) -> Result<keyring::Entry> {
		keyring::Entry::new(self.service, key).context("Failed to create keyring entry")
	}
}

impl ChunkStore for KeyringChunkStore {
	fn get(&self, key: &str) -> Result<Option<String>> {
		let entry = self.entry(key)?;
		match retry_kwallet_session_failures(|| entry.get_password()) {
			Ok(value) => Ok(Some(value)),
			Err(keyring::Error::NoEntry) => Ok(None),
			Err(e) => Err(keyring_failure(e)).context("Failed to read keyring entry"),
		}
	}

	fn set(&self, key: &str, value: &str) -> Result<()> {
		let entry = self.entry(key)?;
		retry_kwallet_session_failures(|| entry.set_password(value))
			.map_err(keyring_failure)
			.context("Failed to save chunk to keyring")
	}

	fn delete(&self, key: &str) -> Result<bool> {
		let entry = self.entry(key)?;
		match retry_kwallet_session_failures(|| entry.delete_credential()) {
			Ok(()) => Ok(true),
			Err(keyring::Error::NoEntry) => Ok(false),
			Err(e) => Err(keyring_failure(e)).context("Failed to delete keyring entry"),
		}
	}
}

/// How many times in all a keyring call is tried while it fails with a
/// [`KwalletSessionFailure`]. Each try opens a new session, and a read fails about once in 128.
const KEYRING_ATTEMPTS: usize = 3;

/// `operation`, tried again while it fails with a [`KwalletSessionFailure`], up to
/// [`KEYRING_ATTEMPTS`] tries in all. Such a failure leaves the keyring as it was, so a keyring
/// call can be tried again.
fn retry_kwallet_session_failures<T>(
	mut operation: impl FnMut() -> keyring::Result<T>,
) -> keyring::Result<T> {
	let mut attempt = 1;
	loop {
		match operation() {
			Err(e) if attempt < KEYRING_ATTEMPTS && is_kwallet_session_failure(&e) => {
				log::warn!("Trying again a keyring call that failed to open a session: {e}");
				attempt += 1;
			}
			result => return result,
		}
	}
}

/// `error` as an [`anyhow::Error`], as a [`KwalletSessionFailure`] if it is one.
fn keyring_failure(error: keyring::Error) -> anyhow::Error {
	if is_kwallet_session_failure(&error) {
		anyhow!(KwalletSessionFailure(error))
	} else {
		anyhow!(error)
	}
}

/// A keyring call that failed because KWallet 6.24 and older open some Secret Service sessions
/// wrongly (<https://bugs.kde.org/show_bug.cgi?id=514194>, fixed in KWallet 6.25): KWallet
/// refuses our public key when it is shorter than 128 bytes, about once in 256, and derives a
/// different session key from ours when the shared secret starts with a zero byte, again about
/// once in 256, so that our side cannot decrypt the secret it sends. Its message names the bug
/// and the fix.
#[derive(Debug)]
pub(crate) struct KwalletSessionFailure(keyring::Error);

impl Display for KwalletSessionFailure {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(
			f,
			"{}. KWallet 6.24 and older fail like this now and then, and KWallet 6.25 fixes it \
			 (https://bugs.kde.org/show_bug.cgi?id=514194)",
			self.0
		)
	}
}

// The keyring error is part of the message and not a source, which `{:#}` would print again.
impl std::error::Error for KwalletSessionFailure {}

/// The Secret Service backend, which `keyring` uses on these targets.
#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd"))]
mod secret_service {
	/// The message KWallet 6.24 and older refuse a public key shorter than 128 bytes with, an
	/// `org.freedesktop.DBus.Error.InvalidArgs`.
	const KWALLET_SHORT_KEY_MESSAGE: &str = "Client public key size is invalid";

	/// Whether `error` is a [`KwalletSessionFailure`](super::KwalletSessionFailure): KWallet
	/// refused our public key, or the secret it sent could not be decrypted, which a session key
	/// different from ours causes.
	pub(super) fn is_kwallet_session_failure(error: &keyring::Error) -> bool {
		let keyring::Error::PlatformFailure(source) = error else {
			return false;
		};
		match source.downcast_ref::<dbus_secret_service::Error>() {
			Some(dbus_secret_service::Error::Dbus(e)) => {
				e.name() == Some("org.freedesktop.DBus.Error.InvalidArgs")
					&& e.message() == Some(KWALLET_SHORT_KEY_MESSAGE)
			}
			Some(dbus_secret_service::Error::Crypto(e)) => {
				e.downcast_ref::<block_padding::UnpadError>().is_some()
			}
			// every other failure of the backend, whose error enum is non-exhaustive
			_ => false,
		}
	}

	#[cfg(test)]
	mod tests {
		use super::*;
		use crate::util::{keyring_failure, retry_kwallet_session_failures};

		/// The failure `keyring` reports for `error` from its Secret Service backend.
		fn secret_service_failure(error: dbus_secret_service::Error) -> keyring::Error {
			keyring::Error::PlatformFailure(Box::new(error))
		}

		/// The failure KWallet 6.24 and older refuse a public key shorter than 128 bytes with.
		fn short_key_refused() -> keyring::Error {
			secret_service_failure(dbus_secret_service::Error::Dbus(dbus::Error::new_custom(
				"org.freedesktop.DBus.Error.InvalidArgs",
				"Client public key size is invalid",
			)))
		}

		/// The failure to decrypt a secret sent with a session key different from ours.
		fn secret_undecryptable() -> keyring::Error {
			secret_service_failure(dbus_secret_service::Error::Crypto(Box::new(
				block_padding::UnpadError,
			)))
		}

		#[test]
		fn kwallet_refusing_a_short_public_key_is_a_kwallet_session_failure() {
			assert!(is_kwallet_session_failure(&short_key_refused()));
		}

		#[test]
		fn a_secret_that_cannot_be_decrypted_is_a_kwallet_session_failure() {
			assert!(is_kwallet_session_failure(&secret_undecryptable()));
		}

		#[test]
		fn other_keyring_failures_are_not_kwallet_session_failures() {
			let other_invalid_args = secret_service_failure(dbus_secret_service::Error::Dbus(
				dbus::Error::new_custom("org.freedesktop.DBus.Error.InvalidArgs", "Invalid path"),
			));
			assert!(!is_kwallet_session_failure(&other_invalid_args));
			assert!(!is_kwallet_session_failure(&secret_service_failure(
				dbus_secret_service::Error::Locked
			)));
			assert!(!is_kwallet_session_failure(&keyring::Error::NoEntry));
		}

		#[test]
		fn a_call_that_kwallet_fails_twice_succeeds_on_the_third_try() {
			let mut tries = 0;
			let result = retry_kwallet_session_failures(|| {
				tries += 1;
				match tries {
					1 => Err(short_key_refused()),
					2 => Err(secret_undecryptable()),
					_ => Ok("value"),
				}
			});
			assert_eq!(result.unwrap(), "value");
			assert_eq!(tries, 3);
		}

		#[test]
		fn a_call_that_kwallet_keeps_failing_is_tried_three_times() {
			let mut tries = 0;
			let result = retry_kwallet_session_failures(|| -> keyring::Result<()> {
				tries += 1;
				Err(short_key_refused())
			});
			assert!(is_kwallet_session_failure(&result.unwrap_err()));
			assert_eq!(tries, 3);
		}

		#[test]
		fn a_kwallet_session_failure_names_the_bug_and_the_fix() {
			let error =
				keyring_failure(secret_undecryptable()).context("Failed to read keyring entry");
			assert_eq!(
				format!("{error:#}"),
				"Failed to read keyring entry: Platform secure storage failure: Crypto error: Unpad \
				 Error. KWallet 6.24 and older fail like this now and then, and KWallet 6.25 fixes it \
				 (https://bugs.kde.org/show_bug.cgi?id=514194)"
			);
		}
	}
}

#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd"))]
use secret_service::is_kwallet_session_failure;

/// Whether `error` is a [`KwalletSessionFailure`], which only the Secret Service backend fails
/// with.
#[cfg(not(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd")))]
fn is_kwallet_session_failure(_error: &keyring::Error) -> bool {
	false
}

/// Provides an interface for reading and writing keyring entries that exceed the character limit.
/// It splits the entry up into multiple entries with a numerical suffix.
pub(crate) struct LongKeyringEntry<'a> {
	store: &'a dyn ChunkStore,
	name: &'a str,
}

impl<'a> LongKeyringEntry<'a> {
	pub(crate) fn new(store: &'a dyn ChunkStore, name: &'a str) -> Self {
		LongKeyringEntry { store, name }
	}

	fn chunk_key(&self, i: usize) -> String {
		format!("{}_{}", self.name, i)
	}

	pub(crate) fn read(&self) -> Result<Option<String>> {
		let mut result = None::<String>;
		for i in 0.. {
			let Some(chunk) = self.store.get(&self.chunk_key(i))? else {
				break;
			};
			result.get_or_insert_default().push_str(&chunk);
		}
		Ok(result)
	}

	/// Store `value`, and delete the chunks a longer value written before left behind, which
	/// [`LongKeyringEntry::read`] would otherwise append to it.
	pub(crate) fn write(&self, value: &str) -> Result<()> {
		let chunks = split_on_char_boundaries(value, KEYRING_CHUNK_LEN);
		for (i, chunk) in chunks.iter().enumerate() {
			self.store.set(&self.chunk_key(i), chunk)?;
		}
		self.delete_from(chunks.len())?;
		Ok(())
	}

	/// Returns true if the entry was deleted, false if it didn't exist.
	pub(crate) fn delete(&self) -> Result<bool> {
		self.delete_from(0)
	}

	/// Delete the chunks from the `first`th on, up to the first one missing. Returns whether there
	/// was one to delete.
	fn delete_from(&self, first: usize) -> Result<bool> {
		let mut deleted_any = false;
		for i in first.. {
			if !self.store.delete(&self.chunk_key(i))? {
				break;
			}
			deleted_any = true;
		}
		Ok(deleted_any)
	}
}

/// `value` split into consecutive parts of at most `max_len` bytes each, or of one character
/// where a character is longer, so that no part splits a character.
fn split_on_char_boundaries(value: &str, max_len: usize) -> Vec<&str> {
	let mut parts = Vec::new();
	let mut rest = value;
	while !rest.is_empty() {
		let end = match rest.floor_char_boundary(max_len) {
			// a character longer than max_len: take it whole, so that the loop makes progress
			0 => rest.ceil_char_boundary(1),
			end => end,
		};
		let (part, tail) = rest.split_at(end);
		parts.push(part);
		rest = tail;
	}
	parts
}

/// The version-5 (SHA-1, name-based) uuid of `name` in `namespace`, as RFC 9562 defines it and the
/// `uuid` npm package's `v5` computes it. The TypeScript CLI named each filen-sync pair, and with
/// it the pair's state directory, by the one of `"<local>:<remote>"` in the nil namespace, `local`
/// and `remote` as the user wrote them.
pub fn uuid_v5(namespace: Uuid, name: &str) -> Uuid {
	let digest = Sha1::new()
		.chain_update(namespace.as_bytes())
		.chain_update(name.as_bytes())
		.finalize();
	let mut bytes = *digest
		.first_chunk::<16>()
		.expect("a SHA-1 digest is 20 bytes (should be impossible)");
	// RFC 9562 section 5.5: the version (5) in the high nibble of byte 6, the variant (0b10) in the
	// top two bits of byte 8
	bytes[6] = (bytes[6] & 0x0f) | 0x50;
	bytes[8] = (bytes[8] & 0x3f) | 0x80;
	Uuid::from_bytes(bytes)
}

/// The device names Windows reserves, see [`is_windows_reserved_name`].
const WINDOWS_RESERVED_NAMES: &[&str] = &[
	"CON", "PRN", "AUX", "NUL", "COM0", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7",
	"COM8", "COM9", "COM¹", "COM²", "COM³", "LPT0", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6",
	"LPT7", "LPT8", "LPT9", "LPT¹", "LPT²", "LPT³",
];

/// Whether Windows refuses `name` as a file name because its stem (the text before the first `.`)
/// names a device: Windows refuses these whatever the extension, the case, or spaces before the
/// extension.
pub(crate) fn is_windows_reserved_name(name: &str) -> bool {
	let stem = name
		.split('.')
		.next()
		.unwrap_or_default()
		.trim_end_matches(' ');
	WINDOWS_RESERVED_NAMES
		.iter()
		.any(|reserved| stem.eq_ignore_ascii_case(reserved))
}

#[cfg(test)]
pub(crate) mod test_support {
	use std::{cell::RefCell, collections::HashMap};

	use super::*;

	/// A [`KwalletSessionFailure`] as the keyring store reports it.
	pub(crate) fn kwallet_session_failure() -> anyhow::Error {
		anyhow!(KwalletSessionFailure(keyring::Error::PlatformFailure(
			"session refused".into()
		)))
	}

	/// A [`ChunkStore`] in memory, in place of the system keyring.
	#[derive(Default)]
	pub(crate) struct MemoryChunkStore(RefCell<HashMap<String, String>>);

	impl MemoryChunkStore {
		/// The keys stored, sorted.
		pub(crate) fn keys(&self) -> Vec<String> {
			let mut keys = self.0.borrow().keys().cloned().collect::<Vec<_>>();
			keys.sort();
			keys
		}
	}

	impl ChunkStore for MemoryChunkStore {
		fn get(&self, key: &str) -> Result<Option<String>> {
			Ok(self.0.borrow().get(key).cloned())
		}

		fn set(&self, key: &str, value: &str) -> Result<()> {
			self.0.borrow_mut().insert(key.to_owned(), value.to_owned());
			Ok(())
		}

		fn delete(&self, key: &str) -> Result<bool> {
			Ok(self.0.borrow_mut().remove(key).is_some())
		}
	}
}

#[cfg(test)]
mod tests {
	use super::{test_support::MemoryChunkStore, *};

	#[test]
	fn a_call_that_fails_otherwise_is_not_tried_again() {
		let mut tries = 0;
		let result = retry_kwallet_session_failures(|| -> keyring::Result<()> {
			tries += 1;
			Err(keyring::Error::NoEntry)
		});
		assert!(matches!(result, Err(keyring::Error::NoEntry)));
		assert_eq!(tries, 1);
	}

	#[test]
	fn other_keyring_failures_keep_their_message() {
		let error = keyring_failure(keyring::Error::NoEntry);
		assert_eq!(format!("{error:#}"), keyring::Error::NoEntry.to_string());
		assert!(error.downcast_ref::<keyring::Error>().is_some());
		assert!(error.downcast_ref::<KwalletSessionFailure>().is_none());
	}

	#[test]
	fn a_shorter_value_replaces_a_longer_one_and_its_extra_chunks() {
		let store = MemoryChunkStore::default();
		let entry = LongKeyringEntry::new(&store, "sdk-config");
		let long = "a".repeat(2 * KEYRING_CHUNK_LEN + 1);
		entry.write(&long).unwrap();
		assert_eq!(
			store.keys(),
			["sdk-config_0", "sdk-config_1", "sdk-config_2"]
		);

		entry.write("short").unwrap();

		assert_eq!(entry.read().unwrap().as_deref(), Some("short"));
		assert_eq!(store.keys(), ["sdk-config_0"]);
	}

	#[test]
	fn a_value_over_several_chunks_reads_back_whole() {
		let store = MemoryChunkStore::default();
		let entry = LongKeyringEntry::new(&store, "sdk-config");
		let value = "abc".repeat(KEYRING_CHUNK_LEN);
		entry.write(&value).unwrap();
		assert_eq!(entry.read().unwrap(), Some(value));
	}

	#[test]
	fn an_entry_never_written_reads_as_none() {
		let store = MemoryChunkStore::default();
		assert_eq!(
			LongKeyringEntry::new(&store, "sdk-config").read().unwrap(),
			None
		);
	}

	#[test]
	fn deleting_an_entry_deletes_all_its_chunks() {
		let store = MemoryChunkStore::default();
		let entry = LongKeyringEntry::new(&store, "sdk-config");
		entry.write(&"a".repeat(2 * KEYRING_CHUNK_LEN)).unwrap();
		assert!(entry.delete().unwrap());
		assert!(store.keys().is_empty());
		assert!(!entry.delete().unwrap());
	}

	#[test]
	fn values_are_split_without_splitting_a_character() {
		assert_eq!(split_on_char_boundaries("aééb", 3), ["aé", "éb"]);
		assert_eq!(split_on_char_boundaries("€a", 2), ["€", "a"]);
		assert!(split_on_char_boundaries("", 3).is_empty());
	}

	#[test]
	fn remote_path() {
		let path = RemotePath::new("/root/dir");
		assert_eq!(path.navigate("subdir").0, "/root/dir/subdir");
		assert_eq!(path.navigate(".").0, "/root/dir");
		assert_eq!(path.navigate("..").0, "/root");
		assert_eq!(path.navigate("../..").0, "/");
		assert_eq!(path.navigate("./file.txt").0, "/root/dir/file.txt");
		assert_eq!(path.navigate("./../notthedir/.././adir").0, "/root/adir"); // complex
		assert_eq!(path.navigate("../../..").0, "/"); // root has no parent
		assert_eq!(path.basename(), Some("dir"));
		assert_eq!(RemotePath::new("/").basename(), None);
		assert_eq!(RemotePath::new("/").navigate(".").0, "/");
		assert_eq!(RemotePath::new("/").parent(), RemotePath::new("/"));
		assert_eq!(
			RemotePath::new("/dir/subdir").parent(),
			RemotePath::new("/dir")
		);
		assert_eq!(
			RemotePath::new("/dir/file.txt").parent(),
			RemotePath::new("/dir")
		);
	}

	#[test]
	fn an_absolute_path_resolves_parent_and_current_directory_segments() {
		let path = RemotePath::new("/root/dir");
		assert_eq!(path.navigate("/a/../b").0, "/b");
		assert_eq!(path.navigate("/a/./b").0, "/a/b");
		assert_eq!(path.navigate("/a/b/c/../../d/./e").0, "/a/d/e");
	}

	#[test]
	fn an_absolute_path_drops_a_trailing_slash() {
		let path = RemotePath::new("/root/dir").navigate("/a/b/");
		assert_eq!(path.0, "/a/b");
		assert_eq!(path.basename(), Some("b"));
		assert_eq!(path.parent(), RemotePath::new("/a"));
	}

	#[test]
	fn an_absolute_path_collapses_repeated_slashes() {
		let path = RemotePath::new("/root/dir");
		assert_eq!(path.navigate("//a//b").0, "/a/b");
		assert_eq!(path.navigate("/").0, "/");
		assert_eq!(path.navigate("//").0, "/");
	}

	#[test]
	fn an_absolute_path_never_goes_above_the_root() {
		let path = RemotePath::new("/root/dir");
		assert_eq!(path.navigate("/..").0, "/");
		assert_eq!(path.navigate("/../../a").0, "/a");
		assert_eq!(path.navigate("/..").basename(), None);
	}

	#[test]
	fn a_relative_path_drops_a_trailing_slash() {
		let path = RemotePath::new("/root").navigate("dir/sub/");
		assert_eq!(path.0, "/root/dir/sub");
		assert_eq!(path.basename(), Some("sub"));
		assert_eq!(path.parent(), RemotePath::new("/root/dir"));
	}

	#[test]
	fn a_new_path_is_normalized() {
		assert_eq!(RemotePath::new("a/../b/").0, "/b");
		assert_eq!(RemotePath::new("").0, "/");
		assert_eq!(RemotePath::new("/x//y/.").0, "/x/y");
	}

	/// RFC 9562's own example (appendix A.4), the DNS namespace and `www.example.com`.
	#[test]
	fn a_v5_uuid_matches_the_rfc_example() {
		let dns = Uuid::from_u128(0x6ba7b810_9dad_11d1_80b4_00c04fd430c8);
		assert_eq!(
			uuid_v5(dns, "www.example.com").to_string(),
			"2ed6657d-e927-568b-95e1-2665a8aea6a2"
		);
	}

	/// The TypeScript CLI's pair names in the nil namespace; the expected uuids are what Python's
	/// `uuid.uuid5(uuid.UUID(int=0), name)` gives.
	#[test]
	fn a_v5_uuid_in_the_nil_namespace_names_a_typescript_cli_pair() {
		assert_eq!(
			uuid_v5(Uuid::nil(), "/home/me/docs:/docs").to_string(),
			"6296c54b-2f1e-5c29-b6d4-224b6d6e99b3"
		);
		assert_eq!(
			uuid_v5(Uuid::nil(), "~/Documents:/Backups/Documents").to_string(),
			"dad62423-e0c8-5cda-923f-8c26137401e3"
		);
	}

	#[test]
	fn windows_reserved_names_ignore_case_extension_and_trailing_spaces() {
		for name in [
			"CON",
			"nul",
			"Aux.txt",
			"COM0",
			"lpt0",
			"COM9.md",
			"COM¹",
			"lpt³.x",
			"CON .txt",
			"PRN  ",
			"NUL.",
			"LPT2. .txt",
		] {
			assert!(is_windows_reserved_name(name), "{name} is reserved");
		}
		for name in [
			"Console", "COM10", "LPT", "COM⁴", " CON", "_CON", "CONx.txt", "", "a.CON",
		] {
			assert!(!is_windows_reserved_name(name), "{name} is not reserved");
		}
	}
}
