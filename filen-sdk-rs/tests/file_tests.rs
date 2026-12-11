use std::{
	borrow::Cow,
	sync::{
		Arc, Mutex,
		atomic::{AtomicU64, Ordering},
	},
};

use chrono::{SubsecRound, TimeZone, Utc};
use filen_macros::shared_test_runtime;

use filen_sdk_rs::{
	ErrorKind,
	auth::{Client, http::ClientConfig, unauth::UnauthClient},
	consts::CHUNK_SIZE_U64,
	error::ResultExt,
	fs::{
		HasName, HasParent, HasRemoteInfo, HasUUID,
		categories::NonRootFileType,
		dir::RemoteDirectory,
		file::{
			FileBuilderOptionalName,
			client_impl::FileReaderSharedClientExt,
			meta::{FileMeta, FileMetaChanges},
			traits::{HasFileInfo, HasFileMeta, HasRemoteFileInfo},
		},
		name::{EntryNameError, EntryNameErrorKind},
	},
	io::{
		FileUploadJournalStore, FilenMetaExt, UploadJournalStore, client_impl::IoSharedClientExt,
	},
	util::MaybeSendCallback,
};
use filen_types::fs::Uuid;
use futures::AsyncReadExt;
use rand::TryRng;
use test_utils::{
	upload_journal::{NotifyingJournalStore, resumable_upload_contents},
	with_versioning,
};

async fn assert_file_upload_download_equal(name: &str, contents_len: usize) {
	let mut contents = vec![0u8; contents_len];
	rand::rng().try_fill_bytes(&mut contents).unwrap();

	let contents = contents.as_ref();
	let (resources, _lock) = test_utils::RESOURCES.get_resources_with_lock().await;
	let client = &resources.client;
	let test_dir = &resources.dir;

	let file = client.make_file_builder(name, test_dir.uuid()).unwrap();
	let file = client.upload_file(file, contents).await.unwrap();

	let found_file = match client
		.find_item_at_path(&format!("{}/{}", test_dir.name().unwrap(), name))
		.await
		.unwrap()
	{
		Some(NonRootFileType::File(file)) => file.into_owned(),
		_ => panic!("Expected a file"),
	};
	assert_eq!(
		file, found_file,
		"Downloaded file didn't match uploaded file for {name}"
	);

	let buf = client.download_file(&file).await.unwrap();

	assert_eq!(buf.len(), contents.len(), "File size mismatch for {name}");
	assert_eq!(&buf, contents, "File contents mismatch for {name}");

	let got_file = client.get_file(file.uuid()).await.unwrap();
	assert_eq!(file, got_file, "File metadata mismatch for {name}");
}

#[shared_test_runtime]
async fn file_upload_download() {
	assert_file_upload_download_equal("small.txt", 10).await;
	assert_file_upload_download_equal("big_chunk_aligned_equal_to_threads.exe", 1024 * 1024 * 8)
		.await;
	assert_file_upload_download_equal("big_chunk_aligned_less_than_threads.exe", 1024 * 1024 * 7)
		.await;
	assert_file_upload_download_equal("big_chunk_aligned_more_than_threads.exe", 1024 * 1024 * 9)
		.await;
	assert_file_upload_download_equal("big_not_chunk_aligned_over.exe", 1024 * 1024 * 8 + 1).await;
	assert_file_upload_download_equal("big_not_chunk_aligned_under.exe", 1024 * 1024 * 8 - 1).await;
	assert_file_upload_download_equal("empty.json", 0).await;
	assert_file_upload_download_equal("one_chunk", 1024 * 1024).await;
}

async fn assert_file_upload_from_path_download_equal(name: &str, contents_len: usize) {
	let mut contents = vec![0u8; contents_len];
	rand::rng().try_fill_bytes(&mut contents).unwrap();
	let local_dir = tempfile::tempdir().unwrap();
	let path = local_dir.path().join(name);
	std::fs::write(&path, &contents).unwrap();

	let (resources, _lock) = test_utils::RESOURCES.get_resources_with_lock().await;
	let client = &resources.client;
	let (sender, receiver) = std::sync::mpsc::channel::<u64>();
	let (file, _local) = client
		.upload_file_from_path_with_builder(
			FileBuilderOptionalName::new(resources.dir.uuid()),
			path,
			Some(Arc::new(move |bytes: u64| {
				sender.send(bytes).unwrap();
			}) as MaybeSendCallback<u64>),
		)
		.await
		.unwrap();

	assert_eq!(file.name(), Some(name));
	assert_eq!(
		file.size(),
		contents_len as u64,
		"File size mismatch for {name}"
	);
	assert_eq!(
		file.hash(),
		Some(blake3::hash(&contents).into()),
		"File hash mismatch for {name}"
	);
	assert_eq!(
		receiver.try_iter().sum::<u64>(),
		contents_len as u64,
		"Progress mismatch for {name}"
	);
	let buf = client.download_file(&file).await.unwrap();
	assert_eq!(buf, contents, "File contents mismatch for {name}");

	let downloaded = local_dir.path().join("downloaded");
	let (sender, receiver) = std::sync::mpsc::channel::<u64>();
	client
		.download_file_to_path(
			&file,
			&downloaded,
			Some(Arc::new(move |bytes: u64| {
				sender.send(bytes).unwrap();
			}) as MaybeSendCallback<u64>),
		)
		.await
		.unwrap();
	assert_eq!(
		std::fs::read(&downloaded).unwrap(),
		contents,
		"Downloaded file mismatch for {name}"
	);
	assert_eq!(
		receiver.try_iter().sum::<u64>(),
		contents_len as u64,
		"Download progress mismatch for {name}"
	);
}

#[shared_test_runtime]
async fn file_upload_from_path_download() {
	assert_file_upload_from_path_download_equal("small.txt", 10).await;
	assert_file_upload_from_path_download_equal("one_chunk", 1024 * 1024).await;
	assert_file_upload_from_path_download_equal("chunk_aligned.exe", 1024 * 1024 * 8).await;
	assert_file_upload_from_path_download_equal("not_chunk_aligned_over.exe", 1024 * 1024 * 8 + 1)
		.await;
	assert_file_upload_from_path_download_equal("not_chunk_aligned_under.exe", 1024 * 1024 * 8 - 1)
		.await;
	assert_file_upload_from_path_download_equal("empty.json", 0).await;
}

#[shared_test_runtime]
async fn file_trash() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = &resources.dir;

	let file_name = "file.txt";
	let file = client
		.make_file_builder(file_name, test_dir.uuid())
		.unwrap();
	let mut file = client
		.upload_file(file, b"Hello World from Rust!")
		.await
		.unwrap();

	assert_eq!(
		client
			.find_item_at_path(&format!("{}/{}", test_dir.name().unwrap(), file_name))
			.await
			.unwrap(),
		Some(NonRootFileType::File(Cow::Borrowed(&file)))
	);

	let _lock = client
		.acquire_lock_with_default(test_utils::locks::TRASH)
		.await
		.unwrap();
	client.trash_file(&mut file).await.unwrap();

	assert!(
		client
			.find_item_at_path(&format!("{}/{}", test_dir.name().unwrap(), file_name))
			.await
			.unwrap()
			.is_none()
	);

	client.restore_file(&mut file).await.unwrap();
	assert_eq!(
		client
			.find_item_at_path(&format!("{}/{}", test_dir.name().unwrap(), file_name))
			.await
			.unwrap(),
		Some(NonRootFileType::File(Cow::Borrowed(&file)))
	);
}

#[shared_test_runtime]
async fn file_delete_permanently() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = &resources.dir;

	let file_name = "file.txt";
	let file = client
		.make_file_builder(file_name, test_dir.uuid())
		.unwrap();
	let mut file = client
		.upload_file(file, b"Hello World from Rust!")
		.await
		.unwrap();

	assert_eq!(
		client
			.find_item_at_path(&format!("{}/{}", test_dir.name().unwrap(), file_name))
			.await
			.unwrap(),
		Some(NonRootFileType::File(Cow::Borrowed(&file)))
	);

	client.delete_file_permanently(file.clone()).await.unwrap();

	assert!(
		client
			.find_item_at_path(&format!("{}/{}", test_dir.name().unwrap(), file_name))
			.await
			.unwrap()
			.is_none()
	);

	assert!(client.restore_file(&mut file).await.is_err());

	assert!(client.get_file(file.uuid()).await.is_err());

	// Uncomment this when the API immediately permanently deletes the file
	// let mut reader = file.into_reader(client.clone());
	// let mut buf = Vec::new();
	// assert!(reader.read_to_end(&mut buf).await.is_err());
}

#[shared_test_runtime]
async fn file_link() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = &resources.dir;

	let file_name = "file.txt";
	let file = client
		.make_file_builder(file_name, test_dir.uuid())
		.unwrap();
	let file = client
		.upload_file(file, b"Hello World from Rust!")
		.await
		.unwrap();

	let link = client.public_link_file(&file).await.unwrap();
	let got_link = client.get_file_link_status(&file).await.unwrap();
	assert_eq!(Some(&link), got_link.as_ref());
	client.remove_file_link(&file, link).await.unwrap();
	let got_link = client.get_file_link_status(&file).await.unwrap();
	assert_eq!(None, got_link);

	let mut link = client.public_link_file(&file).await.unwrap();
	let password = "test";
	link.set_password(password.to_owned());
	client.update_file_link(&file, &link).await.unwrap();
	let got_link = client.get_file_link_status(&file).await.unwrap();
	assert_eq!(Some(&link), got_link.as_ref());
	client.remove_file_link(&file, link).await.unwrap();
	let got_link = client.get_file_link_status(&file).await.unwrap();
	assert_eq!(None, got_link);
}

#[shared_test_runtime]
async fn file_move() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = &resources.dir;

	let file_name = "file.txt";
	let file = client
		.make_file_builder(file_name, test_dir.uuid())
		.unwrap();
	let mut file = client
		.upload_file(file, b"Hello World from Rust!")
		.await
		.unwrap();

	assert_eq!(
		client
			.find_item_at_path(&format!("{}/{}", test_dir.name().unwrap(), file_name))
			.await
			.unwrap(),
		Some(NonRootFileType::File(Cow::Borrowed(&file)))
	);

	let second_dir = client
		.create_dir(&test_dir.into(), "second_dir")
		.await
		.unwrap();
	client
		.move_file(&mut file, &(&second_dir).into())
		.await
		.unwrap();

	assert!(
		client
			.find_item_at_path(&format!("{}/{}", test_dir.name().unwrap(), file_name))
			.await
			.unwrap()
			.is_none(),
	);

	assert_eq!(
		client
			.find_item_at_path(&format!(
				"{}/{}/{}",
				test_dir.name().unwrap(),
				second_dir.name().unwrap(),
				file_name
			))
			.await
			.unwrap(),
		Some(NonRootFileType::File(Cow::Borrowed(&file)))
	);
}

#[shared_test_runtime]
async fn file_update_meta() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = &resources.dir;

	let file_name = "file.txt";
	let file = client
		.make_file_builder(file_name, test_dir.uuid())
		.unwrap();
	let mut file = client
		.upload_file(file, b"Hello World from Rust!")
		.await
		.unwrap();

	assert_eq!(
		client
			.find_item_at_path(&format!("{}/{}", test_dir.name().unwrap(), file_name))
			.await
			.unwrap(),
		Some(NonRootFileType::File(Cow::Borrowed(&file)))
	);

	client
		.update_file_metadata(
			&mut file,
			FileMetaChanges::default().name("new_name.json").unwrap(),
		)
		.await
		.unwrap();

	assert_eq!(file.name().unwrap(), "new_name.json");
	assert_eq!(
		client
			.find_item_at_path(&format!(
				"{}/{}",
				test_dir.name().unwrap(),
				file.name().unwrap()
			))
			.await
			.unwrap(),
		Some(NonRootFileType::File(Cow::Borrowed(&file)))
	);

	let created = Utc::now() - chrono::Duration::days(1);
	let modified = Utc::now();
	let new_mime = "application/json";

	client
		.update_file_metadata(
			&mut file,
			FileMetaChanges::default()
				.mime(new_mime.to_string())
				.last_modified(modified)
				.created(Some(created)),
		)
		.await
		.unwrap();
	assert_eq!(file.mime().unwrap(), new_mime);
	assert_eq!(file.created().unwrap(), created.round_subsecs(3));
	assert_eq!(file.last_modified().unwrap(), modified.round_subsecs(3));

	let found_file = client.get_file(file.uuid()).await.unwrap();
	assert_eq!(found_file.mime().unwrap(), new_mime);
	assert_eq!(found_file.created().unwrap(), created.round_subsecs(3));
	assert_eq!(
		found_file.last_modified().unwrap(),
		modified.round_subsecs(3)
	);
	assert_eq!(found_file, file);
}

#[shared_test_runtime]
async fn get_trashed_file() {
	let resouces = test_utils::RESOURCES.get_resources().await;
	let client = &resouces.client;
	let test_dir = &resouces.dir;

	// guard against a concurrent file_trash_empty: empty_trash() is account-global and would
	// permanently delete this file between the trash and the asserts below
	let _lock = client
		.acquire_lock_with_default(test_utils::locks::TRASH)
		.await
		.unwrap();

	let file = client
		.make_file_builder("file.txt", test_dir.uuid())
		.unwrap();
	let mut file = client.upload_file(file, b"asdf").await.unwrap();
	let got_file = client.get_file(file.uuid()).await.unwrap();
	assert_eq!(got_file, file);
	client.trash_file(&mut file).await.unwrap();
	assert_ne!(got_file, file);
	let got_trashed_file = client.get_file(file.uuid()).await.unwrap();
	assert_eq!(got_trashed_file, file);

	// trash is signaled via ParentUuid::Trash, not the `versioned` flag
	let trashed_info = client.get_file_with_info(file.uuid()).await.unwrap();
	assert!(!trashed_info.versioned);
}

// Pins the backend semantics a cached-file freshness check must design around: replacing a
// file (same name+parent re-upload) archives the old uuid as a *version* — it keeps resolving
// via v3/file, byte-identical, parent unchanged (NOT trashed). A uuid-keyed revalidation of a
// cached file therefore cannot detect a remote replace; only a name-based parent re-list can.
#[shared_test_runtime]
async fn get_replaced_file() {
	let resouces = test_utils::RESOURCES.get_resources().await;
	let client = &resouces.client;
	let test_dir = &resouces.dir;

	// replace-archives-a-version semantics require account-wide versioning to be ON; don't
	// rely on ambient state (user_tests pins the versioning-off behavior)
	with_versioning(client, true, async {
		let file = client
			.make_file_builder("replaced.txt", test_dir.uuid())
			.unwrap();
		let old_file = client.upload_file(file, b"old contents").await.unwrap();

		let file = client
			.make_file_builder("replaced.txt", test_dir.uuid())
			.unwrap();
		let new_file = client.upload_file(file, b"new contents").await.unwrap();
		assert_ne!(old_file.uuid(), new_file.uuid());

		// Stable identity across the replace: the first upload minted the lineage
		// id (stable == uuid), and the replacing upload reports that it edited the
		// existing lineage (stable == the original's id, != its own fresh uuid).
		assert_eq!(old_file.stable_uuid(), old_file.uuid());
		assert_eq!(new_file.stable_uuid(), old_file.uuid());
		assert_ne!(new_file.stable_uuid(), new_file.uuid());

		let versions = client.list_file_versions(&new_file).await.unwrap();
		assert_eq!(versions.len(), 2);
		// every version row carries the single lineage stable id
		for version in &versions {
			assert_eq!(version.stable_uuid(), old_file.stable_uuid());
		}

		let got_old = client.get_file(old_file.uuid()).await.unwrap();
		assert_eq!(got_old, old_file);

		// `versioned` is the discriminator the RemoteFile alone cannot carry.
		let old_info = client.get_file_with_info(old_file.uuid()).await.unwrap();
		assert!(old_info.versioned);
		assert_eq!(old_info.file, old_file);
		// a superseded uuid still resolves the lineage's stable id — this is how a
		// cache can recover a file's identity after a remote edit
		assert_eq!(old_info.file.stable_uuid(), old_file.stable_uuid());
		let new_info = client.get_file_with_info(new_file.uuid()).await.unwrap();
		assert!(!new_info.versioned);
		assert_eq!(new_info.file, new_file);
	})
	.await;
}

#[shared_test_runtime]
async fn file_exists() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = &resources.dir;

	let file_name = "file.txt";

	assert!(
		client
			.file_exists(file_name, &test_dir.into())
			.await
			.unwrap()
			.is_none()
	);

	let file = client
		.make_file_builder(file_name, test_dir.uuid())
		.unwrap();
	let mut file = client
		.upload_file(file, b"Hello World from Rust!")
		.await
		.unwrap();

	assert_eq!(
		client
			.file_exists(file.name().unwrap(), &test_dir.into())
			.await
			.unwrap(),
		Some(file.uuid())
	);

	let new_name = "new_name.json";
	client
		.update_file_metadata(
			&mut file,
			FileMetaChanges::default().name(new_name).unwrap(),
		)
		.await
		.unwrap();

	assert_eq!(
		client
			.file_exists(new_name, &test_dir.into())
			.await
			.unwrap(),
		Some(file.uuid())
	);

	assert!(
		client
			.file_exists(file_name, &test_dir.into())
			.await
			.unwrap()
			.is_none(),
	);
}

// The upload path stores the NFC-normalized name, so file_exists must also
// normalize before hashing; otherwise an NFD-decomposed query hashes to a
// different value and wrongly reports the file as absent.
#[shared_test_runtime]
async fn file_exists_normalizes_nfc() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = &resources.dir;

	// "café": composed é (U+00E9) vs decomposed e + combining acute (U+0301).
	let nfc = "caf\u{00E9}.txt";
	let nfd = "cafe\u{0301}.txt";
	assert_ne!(nfc, nfd, "NFC and NFD forms must differ byte-wise");

	let file = client.make_file_builder(nfc, test_dir.uuid()).unwrap();
	let file = client.upload_file(file, b"hello").await.unwrap();

	// Querying with the NFD form must still find the NFC-stored file.
	assert_eq!(
		client.file_exists(nfd, &test_dir.into()).await.unwrap(),
		Some(file.uuid())
	);
}

#[shared_test_runtime]
async fn file_trash_empty() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = &resources.dir;

	let file_name = "file.txt";
	let file = client
		.make_file_builder(file_name, test_dir.uuid())
		.unwrap();
	let mut file = client
		.upload_file(file, b"Hello World from Rust!")
		.await
		.unwrap();

	assert_eq!(
		client
			.find_item_at_path(&format!("{}/{}", test_dir.name().unwrap(), file_name))
			.await
			.unwrap(),
		Some(NonRootFileType::File(Cow::Borrowed(&file)))
	);
	let _lock = client
		.acquire_lock_with_default(test_utils::locks::TRASH)
		.await
		.unwrap();
	client.trash_file(&mut file).await.unwrap();
	assert!(
		client
			.find_item_at_path(&format!("{}/{}", test_dir.name().unwrap(), file_name))
			.await
			.unwrap()
			.is_none()
	);

	assert_eq!(&client.get_file(file.uuid()).await.unwrap(), &file);
	client.empty_trash().await.unwrap();
	// emptying trash is asynchronous, so we need to wait a bit
	tokio::time::sleep(std::time::Duration::from_secs(300)).await;
	assert!(client.get_file(file.uuid()).await.is_err());
}

async fn test_callback_sums(client: &Client, test_dir: &RemoteDirectory, contents_len: usize) {
	let mut contents = vec![0u8; contents_len];
	rand::rng().try_fill_bytes(&mut contents).unwrap();
	let file_name = format!("file_{contents_len}.txt");
	let file = client
		.make_file_builder(&file_name, test_dir.uuid())
		.unwrap();
	let (sender, receiver) = std::sync::mpsc::channel::<u64>();
	client
		.upload_file_from_reader(
			file,
			&mut &contents[..],
			Some(Arc::new(|bytes_read: u64| {
				sender.send(bytes_read).unwrap();
			}) as MaybeSendCallback<u64>),
			None,
		)
		.await
		.unwrap();
	std::mem::drop(sender); // Close the sender to stop the loop
	let mut total_bytes = 0;
	while let Ok(bytes_read) = receiver.recv() {
		total_bytes += bytes_read;
	}
	assert_eq!(total_bytes, contents.len() as u64);
}

#[shared_test_runtime]
async fn file_callbacks() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = &resources.dir;

	test_callback_sums(client, test_dir, 10).await;
	test_callback_sums(client, test_dir, 1024 * 1024).await;
	test_callback_sums(client, test_dir, 1024 * 1024 * 8).await;
	test_callback_sums(client, test_dir, 1024 * 1024 * 8 + 1).await;
	test_callback_sums(client, test_dir, 1024 * 1024 * 8 - 1).await;
	test_callback_sums(client, test_dir, 0).await;
}

/// Uploads `contents_len` bytes from a reader declared to hold `known_size`, which must differ,
/// and checks that the upload fails with `expected_message` and leaves no file.
async fn assert_size_mismatch_fails(
	client: &Client,
	test_dir: &RemoteDirectory,
	contents_len: usize,
	known_size: u64,
	expected_message: &str,
) {
	let mut contents = vec![0u8; contents_len];
	rand::rng().try_fill_bytes(&mut contents).unwrap();
	let file_name = format!("size_mismatch_{contents_len}_declared_{known_size}.bin");
	let file = client
		.make_file_builder(&file_name, test_dir.uuid())
		.unwrap();

	let err = client
		.upload_file_from_reader(file, &mut &contents[..], None, Some(known_size))
		.await
		.unwrap_err();

	assert_eq!(err.kind(), ErrorKind::IO, "{file_name}: {err}");
	assert_eq!(
		err.downcast_ref::<std::io::Error>()
			.map(std::io::Error::kind),
		Some(std::io::ErrorKind::InvalidData),
		"{file_name}: {err}"
	);
	assert_eq!(
		err.inner_message().as_deref(),
		Some(expected_message),
		"{file_name}"
	);
	assert!(
		client
			.find_item_at_path(&format!("{}/{}", test_dir.name().unwrap(), file_name))
			.await
			.unwrap()
			.is_none(),
		"{file_name}: a failed upload left a file"
	);
}

#[shared_test_runtime]
async fn file_upload_from_reader_fails_when_the_reader_does_not_match_its_declared_size() {
	let (resources, _lock) = test_utils::RESOURCES.get_resources_with_lock().await;
	let client = &resources.client;
	let test_dir = &resources.dir;
	let multi_chunk = usize::try_from(CHUNK_SIZE_U64 * 3).unwrap();

	for len in [10, multi_chunk] {
		let short_of = u64::try_from(len + 1).unwrap();
		assert_size_mismatch_fails(
			client,
			test_dir,
			len,
			short_of,
			&format!(
				"reader produced fewer bytes than the declared size of {short_of} bytes: it ended after {len} bytes"
			),
		)
		.await;
		let past = u64::try_from(len - 1).unwrap();
		assert_size_mismatch_fails(
			client,
			test_dir,
			len,
			past,
			&format!("reader produced more bytes than the declared size of {past} bytes"),
		)
		.await;
	}
}

#[shared_test_runtime]
async fn file_favorite() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = &resources.dir;

	let file = client.make_file_builder("test", test_dir.uuid()).unwrap();
	let mut file = client.upload_file(file, b"").await.unwrap();

	assert!(!file.favorited());

	client.set_file_favorite(&mut file, true).await.unwrap();
	assert!(file.favorited());

	client.set_file_favorite(&mut file, false).await.unwrap();
	assert!(!file.favorited());
}

#[shared_test_runtime]
async fn file_read_range() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = &resources.dir;

	let file = client.make_file_builder("test", test_dir.uuid()).unwrap();
	let file = client.upload_file(file, b"Hello, Filen!").await.unwrap();

	let mut reader = client.get_file_reader_for_range(&file, 6, 1000000);
	let mut buf = Vec::new();
	reader.read_to_end(&mut buf).await.unwrap();
	assert_eq!(str::from_utf8(&buf).unwrap(), " Filen!");
	buf.clear();
	let mut reader = client.get_file_reader_for_range(&file, 0, 5);
	reader.read_to_end(&mut buf).await.unwrap();
	assert_eq!(str::from_utf8(&buf).unwrap(), "Hello");

	let file = client.make_file_builder("test2", test_dir.uuid()).unwrap();

	let border_contents = b"Hello, Filen";
	let mut big_contents = vec![0u8; 1024 * 1024 * 3 + border_contents.len() / 2];
	big_contents
		[1024 * 1024 * 2 - border_contents.len() / 2..1024 * 1024 * 2 + border_contents.len() / 2]
		.copy_from_slice(&border_contents[..]);

	let file = client.upload_file(file, &big_contents).await.unwrap();

	let mut reader = client.get_file_reader_for_range(
		&file,
		(1024 * 1024 * 2 - border_contents.len() / 2) as u64,
		(1024 * 1024 * 2 + border_contents.len() / 2) as u64,
	);
	buf.clear();
	reader.read_to_end(&mut buf).await.unwrap();
	assert_eq!(str::from_utf8(&buf).unwrap(), "Hello, Filen");
}

#[shared_test_runtime]
async fn file_versions() {
	let resources = test_utils::RESOURCES.get_resources().await;

	let client = &resources.client;
	let test_dir = &resources.dir;
	with_versioning(client, true, async {
		let mut versions = Vec::new();
		// TODO: when backend supports size in version info, use different lengths for these strings
		for content in ["Version 1", "Version a 2", "Version as 3", "Version asd 4"] {
			let base_file = client.make_file_builder("test", test_dir.uuid()).unwrap();
			let file = client
				.upload_file(base_file, content.as_bytes())
				.await
				.unwrap();
			// we do this because timestamps have a resolution of 1 second on the backend
			tokio::time::sleep(std::time::Duration::from_secs(2)).await;
			versions.push((file, content));
		}
		let mut current = versions.pop().unwrap().0;

		let mut listed_versions = client.list_file_versions(&current).await.unwrap();

		let current_version = listed_versions.remove(0);

		assert_eq!(current_version.metadata(), current.get_meta());
		assert_eq!(current_version.timestamp(), current.timestamp);

		assert_eq!(listed_versions.len(), versions.len());
		for (listed, (expected, expected_content)) in
			listed_versions.into_iter().zip(versions.iter_mut().rev())
		{
			assert_eq!(listed.metadata(), expected.get_meta());
			assert_eq!(listed.size(), expected.size());
			assert_eq!(listed.timestamp(), expected.timestamp());
			client
				.restore_file_version(&mut current, listed)
				.await
				.unwrap();
			let downloaded = client.download_file(&current).await.unwrap();
			assert_eq!(&downloaded, expected_content.as_bytes());
			let mut old_last_modified = None;
			if let (FileMeta::Decoded(expected_meta), FileMeta::Decoded(meta)) =
				(&mut expected.meta, &current.meta)
			{
				// restore file version updates the last modified time to fix a bug in the old sync engine
				// so we need to adjust that here before we assert_eq
				old_last_modified = Some(expected_meta.last_modified);
				expected_meta.last_modified = meta.last_modified;
			}
			assert_eq!(&current, expected);

			if let Some(old_last_modified) = old_last_modified {
				if let FileMeta::Decoded(expected) = &mut expected.meta {
					// undo the previous change for the next iteration
					expected.last_modified = old_last_modified;
				} else {
					unreachable!();
				}
			}
		}

		// restoring the already-current version is a success no-op that leaves the
		// file's identity untouched (the newest-first sort is by ORIGINAL upload
		// timestamp, so after the restores above the head is not element 0 — pick
		// it by uuid)
		let head = client
			.list_file_versions(&current)
			.await
			.unwrap()
			.into_iter()
			.find(|v| v.uuid() == current.uuid())
			.expect("the live head must appear in its own version list");
		let before_uuid = current.uuid();
		let before_stable = current.stable_uuid();
		client
			.restore_file_version(&mut current, head)
			.await
			.unwrap();
		assert_eq!(current.uuid(), before_uuid);
		assert_eq!(current.stable_uuid(), before_stable);
	})
	.await;
}

/// HTTP provider tests.
///
/// Run with: `cargo test -p filen-sdk-rs --features http-provider,uniffi --test file_tests`
#[cfg(feature = "http-provider")]
mod http_provider_tests {
	use filen_macros::shared_test_runtime;
	use filen_sdk_rs::{fs::HasUUID, http_provider::client_impl::HttpProviderSharedClientExt};

	// ─── helpers ─────────────────────────────────────────────────────────────

	async fn upload_test_file(
		client: &filen_sdk_rs::auth::Client,
		test_dir: &filen_sdk_rs::fs::dir::RemoteDirectory,
		name: &str,
		contents: &[u8],
	) -> filen_sdk_rs::fs::file::RemoteFile {
		let file = client.make_file_builder(name, test_dir.uuid()).unwrap();
		client.upload_file(file, contents).await.unwrap()
	}

	/// Parses a `multipart/byteranges` response body into `(headers, body)` pairs.
	async fn parse_multipart_body(
		body: bytes::Bytes,
		content_type: &str,
	) -> Vec<(http::HeaderMap, bytes::Bytes)> {
		let boundary = content_type
			.split(';')
			.map(str::trim)
			.find_map(|s| s.strip_prefix("boundary="))
			.unwrap_or_else(|| panic!("no boundary in content-type: {content_type}"))
			.to_string();
		let stream = futures::stream::once(async move { Ok::<_, std::convert::Infallible>(body) });
		let mut multipart = multer::Multipart::new(stream, boundary);
		let mut parts = Vec::new();
		while let Some(field) = multipart.next_field().await.unwrap() {
			let headers = field.headers().clone();
			let body = field.bytes().await.unwrap();
			parts.push((headers, body));
		}
		parts
	}

	// ─── basic serving ────────────────────────────────────────────────────────

	/// The provider serves the full file when no Range header is sent:
	/// 200 OK, correct Content-Length, Accept-Ranges: bytes, and correct body.
	#[shared_test_runtime]
	async fn http_provider_full_file_download() {
		let resources = test_utils::RESOURCES.get_resources().await;
		let client = &resources.client;
		let test_dir = &resources.dir;

		let content = b"Hello, HTTP Provider!";
		let file = upload_test_file(client, test_dir, "http_provider_full.txt", content).await;

		let handle = client.start_http_provider(None).await.unwrap();
		let url = handle.get_file_url((&file).into());

		let response = reqwest::get(&url).await.unwrap();
		assert_eq!(response.status(), 200);

		let content_length: u64 = response
			.headers()
			.get("content-length")
			.and_then(|v| v.to_str().ok())
			.and_then(|v| v.parse().ok())
			.expect("server must set Content-Length");
		assert_eq!(content_length, content.len() as u64);

		assert_eq!(
			response
				.headers()
				.get("accept-ranges")
				.and_then(|v| v.to_str().ok()),
			Some("bytes"),
			"server must advertise Accept-Ranges: bytes"
		);

		let body = response.bytes().await.unwrap();
		assert_eq!(&body[..], content);
	}

	/// The provider correctly starts and the port is non-zero.
	#[shared_test_runtime]
	async fn http_provider_starts_and_returns_port() {
		let resources = test_utils::RESOURCES.get_resources().await;
		let client = &resources.client;

		let handle = client.start_http_provider(None).await.unwrap();
		let port = handle.port();
		assert_ne!(port, 0, "provider should bind to an ephemeral port");
	}

	/// Calling `start_http_provider` twice returns a handle to the same server instance
	/// (same port number).
	#[shared_test_runtime]
	async fn http_provider_reuses_existing_instance() {
		let resources = test_utils::RESOURCES.get_resources().await;
		let client = &resources.client;

		let handle1 = client.start_http_provider(None).await.unwrap();
		let port1 = handle1.port();

		let handle2 = client.start_http_provider(None).await.unwrap();
		let port2 = handle2.port();

		assert_eq!(port1, port2, "both calls should return the same provider");
	}

	/// Dropping all handles eventually stops the provider.
	/// After dropping, the port should refuse new connections.
	#[shared_test_runtime]
	async fn http_provider_stops_on_drop() {
		let resources = test_utils::RESOURCES.get_resources().await;
		let client = &resources.client;

		let handle = client.start_http_provider(None).await.unwrap();
		let port = handle.port();
		drop(handle);

		// Graceful shutdown is not instantaneous, and under load it can take well over any fixed
		// sleep, so poll for the actual condition — the port refusing connections — rather than
		// asserting after a single deadline (which made this test flaky under heavy load).
		let stopped = tokio::time::timeout(std::time::Duration::from_secs(10), async {
			loop {
				if reqwest::get(format!("http://127.0.0.1:{port}/file?file=x"))
					.await
					.is_err()
				{
					return true;
				}
				tokio::time::sleep(std::time::Duration::from_millis(100)).await;
			}
		})
		.await
		.unwrap_or(false);
		assert!(
			stopped,
			"provider must refuse new connections after its last handle is dropped"
		);
	}

	// ─── single-range requests ────────────────────────────────────────────────

	/// A partial range request (bytes=7-12) returns 206 with a correct Content-Range
	/// header, correct Content-Length, and the expected byte slice.
	#[shared_test_runtime]
	async fn http_provider_range_request() {
		let resources = test_utils::RESOURCES.get_resources().await;
		let client = &resources.client;
		let test_dir = &resources.dir;

		// "Hello, Filen!" — bytes 7-12 inclusive are "Filen!"
		let content = b"Hello, Filen!";
		let file = upload_test_file(client, test_dir, "http_provider_range.txt", content).await;

		let handle = client.start_http_provider(None).await.unwrap();
		let url = handle.get_file_url((&file).into());

		let response = reqwest::Client::new()
			.get(&url)
			.header("Range", "bytes=7-12")
			.send()
			.await
			.unwrap();

		assert_eq!(response.status(), 206, "partial request must return 206");

		// RFC 7233 §4.1 requires a Content-Range header in 206 responses.
		assert_eq!(
			response
				.headers()
				.get("content-range")
				.and_then(|v| v.to_str().ok()),
			Some(format!("bytes 7-12/{}", content.len()).as_str()),
			"206 response must include Content-Range"
		);

		let content_length: u64 = response
			.headers()
			.get("content-length")
			.and_then(|v| v.to_str().ok())
			.and_then(|v| v.parse().ok())
			.expect("server must set Content-Length");
		assert_eq!(content_length, 6, "bytes 7-12 is 6 bytes");

		let body = response.bytes().await.unwrap();
		assert_eq!(&body[..], b"Filen!");
	}

	/// A range that spans the entire file returns 200 OK (not 206 Partial Content),
	/// per RFC 7233 §4.1.
	#[shared_test_runtime]
	async fn http_provider_range_full_file() {
		let resources = test_utils::RESOURCES.get_resources().await;
		let client = &resources.client;
		let test_dir = &resources.dir;

		let content = b"Full range test content";
		let file =
			upload_test_file(client, test_dir, "http_provider_range_full.txt", content).await;

		let handle = client.start_http_provider(None).await.unwrap();
		let url = handle.get_file_url((&file).into());

		let len = content.len() as u64;
		let response = reqwest::Client::new()
			.get(&url)
			.header("Range", format!("bytes=0-{}", len - 1))
			.send()
			.await
			.unwrap();

		assert_eq!(response.status(), 200);

		let body = response.bytes().await.unwrap();
		assert_eq!(&body[..], content);
	}

	/// `bytes=0-N` (start=0, explicit end) returns 206 with the correct slice.
	#[shared_test_runtime]
	async fn http_provider_range_from_start() {
		let resources = test_utils::RESOURCES.get_resources().await;
		let client = &resources.client;
		let test_dir = &resources.dir;

		let content = b"Hello, Filen!";
		let file =
			upload_test_file(client, test_dir, "http_provider_range_start.txt", content).await;

		let handle = client.start_http_provider(None).await.unwrap();
		let url = handle.get_file_url((&file).into());

		// bytes 0-4 inclusive → "Hello"
		let response = reqwest::Client::new()
			.get(&url)
			.header("Range", "bytes=0-4")
			.send()
			.await
			.unwrap();

		assert_eq!(response.status(), 206);
		let body = response.bytes().await.unwrap();
		assert_eq!(&body[..], b"Hello");
	}

	/// `bytes=N-` (open-ended range from offset N) returns 206 with every byte from N
	/// to the end of the file.
	#[shared_test_runtime]
	async fn http_provider_open_ended_range() {
		let resources = test_utils::RESOURCES.get_resources().await;
		let client = &resources.client;
		let test_dir = &resources.dir;

		let content = b"Hello, Filen!";
		let file =
			upload_test_file(client, test_dir, "http_provider_open_ended.txt", content).await;

		let handle = client.start_http_provider(None).await.unwrap();
		let url = handle.get_file_url((&file).into());

		let response = reqwest::Client::new()
			.get(&url)
			.header("Range", "bytes=7-")
			.send()
			.await
			.unwrap();

		assert_eq!(response.status(), 206);

		assert_eq!(
			response
				.headers()
				.get("content-range")
				.and_then(|v| v.to_str().ok()),
			Some(format!("bytes 7-12/{}", content.len()).as_str()),
		);

		let body = response.bytes().await.unwrap();
		assert_eq!(&body[..], b"Filen!");
	}

	/// `bytes=-N` (suffix range: last N bytes) returns 206 with the last N bytes.
	#[shared_test_runtime]
	async fn http_provider_suffix_range() {
		let resources = test_utils::RESOURCES.get_resources().await;
		let client = &resources.client;
		let test_dir = &resources.dir;

		let content = b"Hello, Filen!";
		let file = upload_test_file(client, test_dir, "http_provider_suffix.txt", content).await;

		let handle = client.start_http_provider(None).await.unwrap();
		let url = handle.get_file_url((&file).into());

		let response = reqwest::Client::new()
			.get(&url)
			.header("Range", "bytes=-5")
			.send()
			.await
			.unwrap();

		assert_eq!(response.status(), 206);

		let body = response.bytes().await.unwrap();
		assert_eq!(&body[..], b"ilen!");
	}

	/// A large file (spanning multiple encrypted chunks) is served correctly without a
	/// Range header.
	#[shared_test_runtime]
	async fn http_provider_large_file_download() {
		let resources = test_utils::RESOURCES.get_resources().await;
		let client = &resources.client;
		let test_dir = &resources.dir;

		let content: Vec<u8> = (0u8..=255).cycle().take(1024 * 1024 * 3).collect();
		let file = upload_test_file(client, test_dir, "http_provider_large.bin", &content).await;

		let handle = client.start_http_provider(None).await.unwrap();
		let url = handle.get_file_url((&file).into());

		let response = reqwest::get(&url).await.unwrap();
		assert_eq!(response.status(), 200);
		let body = response.bytes().await.unwrap();
		assert_eq!(&body[..], &content[..]);
	}

	/// An empty file (size 0) is served as 200 OK with an empty body and Content-Length: 0.
	#[shared_test_runtime]
	async fn http_provider_empty_file() {
		let resources = test_utils::RESOURCES.get_resources().await;
		let client = &resources.client;
		let test_dir = &resources.dir;

		let file = upload_test_file(client, test_dir, "http_provider_empty.txt", b"").await;

		let handle = client.start_http_provider(None).await.unwrap();
		let url = handle.get_file_url((&file).into());

		let response = reqwest::get(&url).await.unwrap();
		assert_eq!(response.status(), 200);

		let content_length: u64 = response
			.headers()
			.get("content-length")
			.and_then(|v| v.to_str().ok())
			.and_then(|v| v.parse().ok())
			.unwrap_or(u64::MAX);
		assert_eq!(content_length, 0);

		let body = response.bytes().await.unwrap();
		assert_eq!(&body[..], b"");
	}

	/// A Range header whose bounds lie entirely beyond EOF returns 416 Range Not
	/// Satisfiable with a `Content-Range: bytes */size` header (RFC 7233 §4.4).
	#[shared_test_runtime]
	async fn http_provider_unsatisfiable_range() {
		let resources = test_utils::RESOURCES.get_resources().await;
		let client = &resources.client;
		let test_dir = &resources.dir;

		let content = b"Short file";
		let file = upload_test_file(client, test_dir, "http_provider_unsat.txt", content).await;

		let handle = client.start_http_provider(None).await.unwrap();
		let url = handle.get_file_url((&file).into());

		let response = reqwest::Client::new()
			.get(&url)
			.header("Range", "bytes=9999-99999")
			.send()
			.await
			.unwrap();

		assert_eq!(
			response.status(),
			416,
			"unsatisfiable range must return 416"
		);
		assert_eq!(
			response
				.headers()
				.get("content-range")
				.and_then(|v| v.to_str().ok()),
			Some(format!("bytes */{}", content.len()).as_str()),
			"416 response must include Content-Range: bytes */size"
		);
	}

	// ─── multi-range (multipart/byteranges) requests ──────────────────────────

	/// A multi-range request (`Range: bytes=0-4, 7-12`) returns a proper
	/// `multipart/byteranges` response (RFC 7233 §4.1) with the correct bytes in each part.
	#[shared_test_runtime]
	async fn http_provider_multipart_range() {
		let resources = test_utils::RESOURCES.get_resources().await;
		let client = &resources.client;
		let test_dir = &resources.dir;

		// "Hello, Filen!" (13 bytes)
		// bytes 0-4  → "Hello"
		// bytes 7-12 → "Filen!"
		let content = b"Hello, Filen!";
		let file = upload_test_file(client, test_dir, "http_provider_multipart.txt", content).await;

		let handle = client.start_http_provider(None).await.unwrap();
		let url = handle.get_file_url((&file).into());

		let response = reqwest::Client::new()
			.get(&url)
			.header("Range", "bytes=0-4, 7-12")
			.send()
			.await
			.unwrap();

		assert_eq!(response.status(), 206);

		let ct = response
			.headers()
			.get("content-type")
			.and_then(|v| v.to_str().ok())
			.unwrap_or("")
			.to_string();
		assert!(
			ct.starts_with("multipart/byteranges"),
			"multi-range response must use multipart/byteranges, got: {ct}"
		);

		let raw_body = response.bytes().await.unwrap();
		let parts = parse_multipart_body(raw_body, &ct).await;

		assert_eq!(parts.len(), 2, "expected exactly 2 parts");

		let size = content.len();

		// Each part must carry both Content-Type and Content-Range headers.
		for (i, (headers, _)) in parts.iter().enumerate() {
			assert!(
				headers.contains_key(http::header::CONTENT_TYPE),
				"part {i} is missing Content-Type header"
			);
			assert!(
				headers.contains_key(http::header::CONTENT_RANGE),
				"part {i} is missing Content-Range header"
			);
		}

		assert_eq!(
			parts[0]
				.0
				.get(http::header::CONTENT_RANGE)
				.and_then(|v| v.to_str().ok()),
			Some(format!("bytes 0-4/{size}").as_str()),
			"part 0 Content-Range mismatch"
		);
		assert_eq!(&parts[0].1[..], b"Hello", "part 0 body mismatch");

		assert_eq!(
			parts[1]
				.0
				.get(http::header::CONTENT_RANGE)
				.and_then(|v| v.to_str().ok()),
			Some(format!("bytes 7-12/{size}").as_str()),
			"part 1 Content-Range mismatch"
		);
		assert_eq!(&parts[1].1[..], b"Filen!", "part 1 body mismatch");
	}

	/// Adjacent ranges in a multi-range request are each returned as a separate part
	/// with correct headers and body bytes, not merged.
	#[shared_test_runtime]
	async fn http_provider_multipart_adjacent_ranges() {
		let resources = test_utils::RESOURCES.get_resources().await;
		let client = &resources.client;
		let test_dir = &resources.dir;

		// "ABCDEFGHIJKLMNOPQRSTUVWXYZ" (26 bytes)
		let content: Vec<u8> = (b'A'..=b'Z').collect();
		let file = upload_test_file(
			client,
			test_dir,
			"http_provider_multipart_adj.txt",
			&content,
		)
		.await;

		let handle = client.start_http_provider(None).await.unwrap();
		let url = handle.get_file_url((&file).into());

		let response = reqwest::Client::new()
			.get(&url)
			.header("Range", "bytes=0-9, 10-19, 20-25")
			.send()
			.await
			.unwrap();

		assert_eq!(response.status(), 206);

		let ct = response
			.headers()
			.get("content-type")
			.and_then(|v| v.to_str().ok())
			.unwrap_or("")
			.to_string();
		assert!(
			ct.starts_with("multipart/byteranges"),
			"expected multipart/byteranges, got: {ct}"
		);

		let raw_body = response.bytes().await.unwrap();
		let parts = parse_multipart_body(raw_body, &ct).await;

		assert_eq!(parts.len(), 3, "expected 3 parts for 3 ranges");

		let size = content.len();

		assert_eq!(
			parts[0]
				.0
				.get(http::header::CONTENT_RANGE)
				.and_then(|v| v.to_str().ok()),
			Some(format!("bytes 0-9/{size}").as_str()),
		);
		assert_eq!(&parts[0].1[..], b"ABCDEFGHIJ");

		assert_eq!(
			parts[1]
				.0
				.get(http::header::CONTENT_RANGE)
				.and_then(|v| v.to_str().ok()),
			Some(format!("bytes 10-19/{size}").as_str()),
		);
		assert_eq!(&parts[1].1[..], b"KLMNOPQRST");

		assert_eq!(
			parts[2]
				.0
				.get(http::header::CONTENT_RANGE)
				.and_then(|v| v.to_str().ok()),
			Some(format!("bytes 20-25/{size}").as_str()),
		);
		assert_eq!(&parts[2].1[..], b"UVWXYZ");
	}

	/// When a multi-range request mixes satisfiable and unsatisfiable sub-ranges, only
	/// the satisfiable ones are served as a `multipart/byteranges` response.
	/// RFC 7233 §4.4: 416 is returned only when ALL sub-ranges are unsatisfiable.
	#[shared_test_runtime]
	async fn http_provider_multipart_partial_satisfiable() {
		let resources = test_utils::RESOURCES.get_resources().await;
		let client = &resources.client;
		let test_dir = &resources.dir;

		// "Short" (5 bytes): bytes=0-2 and bytes=3-4 are satisfiable;
		// bytes=9999-99999 is not and gets filtered out before reaching the handler.
		let content = b"Short";
		let file = upload_test_file(
			client,
			test_dir,
			"http_provider_multipart_partial.txt",
			content,
		)
		.await;

		let handle = client.start_http_provider(None).await.unwrap();
		let url = handle.get_file_url((&file).into());

		let response = reqwest::Client::new()
			.get(&url)
			.header("Range", "bytes=0-2, 3-4, 9999-99999")
			.send()
			.await
			.unwrap();

		assert_eq!(response.status(), 206);

		let ct = response
			.headers()
			.get("content-type")
			.and_then(|v| v.to_str().ok())
			.unwrap_or("")
			.to_string();
		assert!(
			ct.starts_with("multipart/byteranges"),
			"two satisfiable ranges should produce multipart/byteranges, got: {ct}"
		);

		let raw_body = response.bytes().await.unwrap();
		let parts = parse_multipart_body(raw_body, &ct).await;

		// Only the two satisfiable sub-ranges are served.
		assert_eq!(
			parts.len(),
			2,
			"expected 2 parts (unsatisfiable range filtered out)"
		);

		let size = content.len();

		assert_eq!(
			parts[0]
				.0
				.get(http::header::CONTENT_RANGE)
				.and_then(|v| v.to_str().ok()),
			Some(format!("bytes 0-2/{size}").as_str()),
		);
		assert_eq!(&parts[0].1[..], b"Sho");

		assert_eq!(
			parts[1]
				.0
				.get(http::header::CONTENT_RANGE)
				.and_then(|v| v.to_str().ok()),
			Some(format!("bytes 3-4/{size}").as_str()),
		);
		assert_eq!(&parts[1].1[..], b"rt");
	}

	// ─── read-ahead window (`?buffer=`) ──────────────────────────────────────

	/// A small read-ahead window (set via `get_file_url_with_buffer_size`) must still serve
	/// the full file correctly — the cap bounds memory, it must not truncate or corrupt the
	/// stream even when the file is many times larger than the window.
	#[shared_test_runtime]
	async fn http_provider_small_buffer_serves_full_file() {
		let resources = test_utils::RESOURCES.get_resources().await;
		let client = &resources.client;
		let test_dir = &resources.dir;

		// ~5 MiB: several chunks, far larger than the 1 MiB window below.
		let content: Vec<u8> = (0..1024 * 1024 * 5 + 123)
			.map(|i| (i % 251) as u8)
			.collect();
		let file =
			upload_test_file(client, test_dir, "http_provider_small_buffer.bin", &content).await;

		let handle = client.start_http_provider(None).await.unwrap();
		let url = handle.get_file_url_with_buffer_size((&file).into(), 1024 * 1024);

		let response = reqwest::get(&url).await.unwrap();
		assert_eq!(response.status(), 200);
		let body = response.bytes().await.unwrap();
		assert_eq!(
			body.len(),
			content.len(),
			"a capped stream must still serve the whole file"
		);
		assert_eq!(&body[..], &content[..], "capped stream content must match");
	}

	/// A capped stream must also honour Range requests (including ones that cross a chunk
	/// boundary) correctly.
	#[shared_test_runtime]
	async fn http_provider_small_buffer_range_request() {
		let resources = test_utils::RESOURCES.get_resources().await;
		let client = &resources.client;
		let test_dir = &resources.dir;

		let content: Vec<u8> = (0..1024 * 1024 * 3).map(|i| (i % 251) as u8).collect();
		let file = upload_test_file(
			client,
			test_dir,
			"http_provider_small_buffer_range.bin",
			&content,
		)
		.await;

		let handle = client.start_http_provider(None).await.unwrap();
		let url = handle.get_file_url_with_buffer_size((&file).into(), 1024 * 1024);

		// A range that straddles a chunk boundary, with a window smaller than the range.
		let start: usize = 1024 * 1024 - 10;
		let end: usize = 1024 * 1024 + 2048;
		let response = reqwest::Client::new()
			.get(&url)
			.header(http::header::RANGE, format!("bytes={start}-{}", end - 1))
			.send()
			.await
			.unwrap();
		assert_eq!(response.status(), 206);
		let body = response.bytes().await.unwrap();
		assert_eq!(body.len(), end - start);
		assert_eq!(&body[..], &content[start..end]);
	}
}

#[cfg(feature = "malformed")]
#[shared_test_runtime]
async fn download_chunk_for_random_uuid_returns_file_chunk_not_found_kind() {
	let client = test_utils::RESOURCES.client().await;

	// Pick the same defaults that the SDK uses when a file is created locally —
	// the egest endpoint will respond with 404 for a UUID it has never seen.
	let err = client
		.download_file_chunk_by_uuid("de-1", "filen-empty", Uuid::new_v4(), 0)
		.await
		.unwrap_err();
	assert_eq!(
		err.kind(),
		ErrorKind::FileChunkNotFound,
		"expected FileChunkNotFound, got {err:?}"
	);
}

/// A file whose content no longer hashes to the BLAKE3 its metadata declares must fail every
/// whole-file download, and a download to a path must leave the file at the path as it was and
/// nothing beside it.
#[cfg(feature = "malformed")]
#[shared_test_runtime]
async fn downloads_of_a_file_not_matching_its_hash_fail() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = &resources.dir;

	let contents = b"the bytes the uploader wrote";
	let file = client
		.make_file_builder("hash_mismatch.txt", test_dir.uuid())
		.unwrap();
	let mut file = client.upload_file(file, contents).await.unwrap();
	let wrong = blake3::hash(b"other bytes").into();
	client.replace_file_hash(&mut file, wrong).await.unwrap();
	// as listed from the server, so the declared hash is the one the metadata now carries
	let file = client.get_file(file.uuid()).await.unwrap();
	assert_eq!(file.hash(), Some(wrong));

	let error = client.download_file(&file).await.unwrap_err();
	assert_eq!(error.kind(), ErrorKind::ContentHashMismatch, "{error}");

	let download_dir = tempfile::tempdir().unwrap();
	let download_path = download_dir.path().join("hash_mismatch.txt");
	// of another size than the file, so the download goes ahead rather than keeping it
	let before = b"what the path held before the download";
	std::fs::write(&download_path, before).unwrap();
	let error = client
		.download_file_to_path(&file, &download_path, None)
		.await
		.unwrap_err();
	assert_eq!(error.kind(), ErrorKind::ContentHashMismatch, "{error}");
	assert_eq!(std::fs::read(&download_path).unwrap(), before);
	let left: Vec<_> = std::fs::read_dir(download_dir.path())
		.unwrap()
		.map(|entry| entry.unwrap().file_name())
		.collect();
	assert_eq!(left, ["hash_mismatch.txt"]);

	// a range is not checked
	let mut reader = client.get_file_reader_for_range(&file, 0, 3);
	let mut head = Vec::new();
	reader.read_to_end(&mut head).await.unwrap();
	assert_eq!(head, contents[..3]);
}

#[cfg(feature = "malformed")]
#[shared_test_runtime]
async fn file_malformed_meta() {
	use filen_sdk_rs::fs::file::{meta::FileMeta, traits::HasFileMeta};

	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = &resources.dir;

	let uuid = client
		.create_malformed_file(
			&test_dir.into(),
			"malformed_meta",
			"malformed_meta",
			"asdfsadfasfd",
			"asdfsaf",
		)
		.await
		.unwrap();

	let file = client.get_file(uuid).await.unwrap();
	assert!(matches!(file.get_meta(), FileMeta::Encrypted(_)));

	let files = client
		.list_dir(&test_dir.into(), None::<&fn(u64, Option<u64>)>)
		.await
		.unwrap()
		.1;
	assert!(files.iter().any(|f| f.uuid() == uuid));
	assert_eq!(files.len(), 1);
}

// ── Name validation: FileMetaChanges ────────────────────────────────

#[test]
fn file_meta_changes_rejects_invalid_names() {
	// Helper: the error FileMetaChanges::name is expected to return
	fn expect_kind(name: &str, kind: EntryNameErrorKind) {
		assert_eq!(
			FileMetaChanges::default().name(name).unwrap_err(),
			EntryNameError {
				name: name.to_string(),
				kind,
			}
		);
	}

	expect_kind("", EntryNameErrorKind::Empty);
	expect_kind(".", EntryNameErrorKind::DotEntry);
	expect_kind("..", EntryNameErrorKind::DotEntry);
	expect_kind(" leading", EntryNameErrorKind::LeadingSpace);
	expect_kind("trailing.", EntryNameErrorKind::TrailingDotOrSpace);
	expect_kind("trailing ", EntryNameErrorKind::TrailingDotOrSpace);
	for ch in ['/', '\\', ':', '*', '?', '"', '<', '>', '|'] {
		expect_kind(
			&format!("a{ch}b"),
			EntryNameErrorKind::ForbiddenChar { ch, pos: 1 },
		);
	}
	for name in ["CON", "con", "PRN", "AUX", "NUL", "COM1", "LPT9"] {
		expect_kind(name, EntryNameErrorKind::ReservedName);
	}
	assert!(matches!(
		FileMetaChanges::default().name(&"x".repeat(256)),
		Err(EntryNameError {
			kind: EntryNameErrorKind::TooLong { .. },
			..
		})
	));
}

#[test]
fn file_meta_changes_accepts_valid_names() {
	for name in [
		"hello.txt",
		"file",
		".hidden",
		"CON.txt",
		"NUL.log",
		"COM1.dat",
		"CONSOLE",
		"NULL",
		"日本語.txt",
		"café.doc",
	] {
		assert!(
			FileMetaChanges::default().name(name).is_ok(),
			"expected {name:?} to be accepted"
		);
	}
}

// ── Name validation: make_file_builder ──────────────────────────────

#[shared_test_runtime]
async fn make_file_builder_rejects_invalid_names() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = &resources.dir;

	assert!(matches!(
		client.make_file_builder("", test_dir.uuid()),
		Err(EntryNameError {
			kind: EntryNameErrorKind::Empty,
			..
		})
	));
	assert!(matches!(
		client.make_file_builder("CON", test_dir.uuid()),
		Err(EntryNameError {
			kind: EntryNameErrorKind::ReservedName,
			..
		})
	));
	assert!(matches!(
		client.make_file_builder("foo/bar", test_dir.uuid()),
		Err(EntryNameError {
			kind: EntryNameErrorKind::ForbiddenChar { ch: '/', .. },
			..
		})
	));
	assert!(matches!(
		client.make_file_builder("trail.", test_dir.uuid()),
		Err(EntryNameError {
			kind: EntryNameErrorKind::TrailingDotOrSpace,
			..
		})
	));
}

#[shared_test_runtime]
async fn make_file_builder_normalizes_nfc() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = &resources.dir;

	// NFD: e + combining acute accent
	let nfd_name = "caf\u{0065}\u{0301}.txt";
	let nfc_name = "caf\u{00E9}.txt";

	let builder = client.make_file_builder(nfd_name, test_dir.uuid()).unwrap();
	assert_eq!(builder.get_name(), nfc_name);
}

#[shared_test_runtime]
async fn file_upload_normalizes_nfc() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = &resources.dir;

	let nfd_name = "caf\u{0065}\u{0301}.txt";
	let nfc_name = "caf\u{00E9}.txt";

	let file = client.make_file_builder(nfd_name, test_dir.uuid()).unwrap();
	let file = client.upload_file(file, b"nfc test").await.unwrap();
	assert_eq!(file.name().unwrap(), nfc_name);

	// Should be findable by NFC name
	let found = client
		.find_item_at_path(&format!("{}/{}", test_dir.name().unwrap(), nfc_name))
		.await
		.unwrap();
	assert!(matches!(found, Some(NonRootFileType::File(_))));
}

// ── Name validation: update_file_metadata ───────────────────────────

#[shared_test_runtime]
async fn update_file_meta_rejects_invalid_name() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = &resources.dir;

	let file = client
		.make_file_builder("valid.txt", test_dir.uuid())
		.unwrap();
	let mut file = client.upload_file(file, b"content").await.unwrap();

	assert!(FileMetaChanges::default().name("").is_err());
	assert!(FileMetaChanges::default().name("CON").is_err());
	assert!(FileMetaChanges::default().name("a*b").is_err());

	// Valid rename should work
	client
		.update_file_metadata(
			&mut file,
			FileMetaChanges::default().name("renamed.txt").unwrap(),
		)
		.await
		.unwrap();
	assert_eq!(file.name().unwrap(), "renamed.txt");
}

#[shared_test_runtime]
async fn update_file_meta_normalizes_nfc() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = &resources.dir;

	let file = client
		.make_file_builder("nfc_test.txt", test_dir.uuid())
		.unwrap();
	let mut file = client.upload_file(file, b"content").await.unwrap();

	let nfd_name = "u\u{0308}ber.txt"; // ü as u + combining diaeresis
	let nfc_name = "\u{00FC}ber.txt"; // ü as single codepoint

	client
		.update_file_metadata(
			&mut file,
			FileMetaChanges::default().name(nfd_name).unwrap(),
		)
		.await
		.unwrap();
	assert_eq!(file.name().unwrap(), nfc_name);
}

// ── FileNotFound / optional() ───────────────────────────────────────

#[shared_test_runtime]
async fn get_file_for_random_uuid_returns_file_not_found_kind() {
	let client = test_utils::RESOURCES.client().await;

	let err = client.get_file(Uuid::new_v4()).await.unwrap_err();
	assert_eq!(
		err.kind(),
		ErrorKind::FileNotFound,
		"expected FileNotFound, got {err:?}"
	);
}

#[shared_test_runtime]
async fn get_file_optional_returns_none_for_random_uuid() {
	let client = test_utils::RESOURCES.client().await;

	let result = client.get_file(Uuid::new_v4()).await.optional().unwrap();
	assert!(result.is_none(), "expected None for random uuid");
}

#[shared_test_runtime]
async fn get_file_optional_returns_some_for_existing_file() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = &resources.dir;

	let file = client
		.make_file_builder("optional_get.txt", test_dir.uuid())
		.unwrap();
	let file = client
		.upload_file(file, b"optional get contents")
		.await
		.unwrap();

	let got = client.get_file(file.uuid()).await.optional().unwrap();
	let got = got.expect("expected Some for an existing file");
	assert_eq!(got, file);
}

#[shared_test_runtime]
async fn download_file_to_path_creates_nonexistent_file() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = &resources.dir;

	let contents = b"download_file_to_path test contents";
	let file = client
		.make_file_builder("download_to_path.txt", test_dir.uuid())
		.unwrap();
	let file = client.upload_file(file, contents).await.unwrap();

	let download_dir = std::env::temp_dir().join(format!(
		"test_download_to_path_{}_{}",
		std::process::id(),
		uuid::Uuid::new_v4()
	));
	tokio::fs::create_dir_all(&download_dir).await.unwrap();
	let download_path = download_dir.join("downloaded.txt");
	assert!(
		!download_path.exists(),
		"precondition: target path should not exist"
	);

	let result = client
		.download_file_to_path(&file, &download_path, None)
		.await;

	let cleanup = async || {
		let _ = tokio::fs::remove_dir_all(&download_dir).await;
	};

	if let Err(e) = result {
		cleanup().await;
		panic!("download_file_to_path failed: {e}");
	}

	let downloaded = tokio::fs::read(&download_path).await.unwrap();
	assert_eq!(downloaded, contents, "downloaded contents do not match");

	cleanup().await;
}

/// Downloading over an existing local file whose mtime differs from the remote file's must replace
/// it. The "modified during download" guard compares the destination's mtime before and after the
/// download; it used to re-stat the temp file instead, whose mtime had just been set to the
/// remote's, so this case always failed with `FileChangedDuringSync`.
#[shared_test_runtime]
async fn download_file_to_path_overwrites_existing_changed_file() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = &resources.dir;

	let remote_contents = b"the new remote content, different length";
	// Pinned far from the local copy's mtime (written just before the download), so the two
	// always differ.
	let remote_mtime = Utc.with_ymd_and_hms(2015, 1, 1, 0, 0, 0).unwrap();
	let file = client
		.make_file_builder("overwrite_changed.txt", test_dir.uuid())
		.unwrap()
		.modified(remote_mtime);
	let file = client.upload_file(file, remote_contents).await.unwrap();

	let download_dir = tempfile::tempdir().unwrap();
	let download_path = download_dir.path().join("overwrite_changed.txt");
	tokio::fs::write(&download_path, b"stale local content")
		.await
		.unwrap();

	client
		.download_file_to_path(&file, &download_path, None)
		.await
		.unwrap_or_else(|e| panic!("re-download over an existing changed file failed: {e}"));

	let downloaded = tokio::fs::read(&download_path).await.unwrap();
	assert_eq!(
		downloaded, remote_contents,
		"the existing local file should be overwritten with the remote content"
	);
	let local_mtime = FilenMetaExt::modified(&tokio::fs::metadata(&download_path).await.unwrap());
	assert_eq!(local_mtime, remote_mtime);
}

#[shared_test_runtime]
async fn download_file_to_path_fails_when_parent_missing() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = &resources.dir;

	let file = client
		.make_file_builder("download_missing_parent.txt", test_dir.uuid())
		.unwrap();
	let file = client
		.upload_file(file, b"parent missing test")
		.await
		.unwrap();

	let missing_parent = std::env::temp_dir().join(format!(
		"test_download_missing_parent_{}_{}",
		std::process::id(),
		uuid::Uuid::new_v4()
	));
	assert!(
		!missing_parent.exists(),
		"precondition: parent directory should not exist"
	);
	let download_path = missing_parent.join("downloaded.txt");

	let result = client
		.download_file_to_path(&file, &download_path, None)
		.await;

	assert!(
		result.is_err(),
		"expected download to fail when parent directory is missing, got Ok"
	);
	assert!(
		!download_path.exists(),
		"target file should not have been created when parent is missing"
	);
}

// A restore whose `current` lost a race must come back as StaleState, so the caller knows to
// refresh and try again rather than treating it as a permanent failure. The server rejects a stale
// `current` with invalid_params, which is also its generic validation bucket — the mapping is only
// allowed to claim a race when the head really did move.
#[shared_test_runtime]
async fn restore_file_version_reports_a_raced_head_as_stale() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = &resources.dir;
	with_versioning(client, true, async {
		let mut uploaded = Vec::new();
		for content in ["v1", "vv2", "vvv3"] {
			let builder = client
				.make_file_builder("stale_restore", test_dir.uuid())
				.unwrap();
			uploaded.push(
				client
					.upload_file(builder, content.as_bytes())
					.await
					.unwrap(),
			);
			// backend timestamps have a resolution of one second
			tokio::time::sleep(std::time::Duration::from_secs(2)).await;
		}
		let head = uploaded.pop().unwrap();
		let superseded = uploaded.pop().unwrap();
		let oldest = uploaded.pop().unwrap();
		assert_ne!(superseded.uuid(), head.uuid());

		let versions = client.list_file_versions(&head).await.unwrap();
		let oldest_version = versions
			.into_iter()
			.find(|v| v.uuid() == oldest.uuid())
			.expect("the first upload must still be listed as a version");

		// The caller is still holding a head that has since been superseded.
		let mut stale = superseded;
		let err = client
			.restore_file_version(&mut stale, oldest_version)
			.await
			.expect_err("restoring against a superseded head must fail");
		assert_eq!(
			err.kind(),
			ErrorKind::StaleState,
			"a raced restore must be reported as stale, got: {err:?}"
		);
	})
	.await;
}

// A restore that fails for a reason other than a lost race must not be reported as retryable —
// telling the caller to refresh and retry a request that can never succeed is an infinite loop.
//
// Note what this does and does not pin. The server answers a deleted version with code
// `file_not_found`, not `invalid_params`, so this never reaches the invalid_params branch and would
// pass under the old blanket mapping too (verified by mutation). It guards the outcome — a missing
// version stays FileNotFound — rather than the message check that narrows invalid_params. That
// check is deliberately untested: every invalid_params this endpoint could be made to produce
// mentions `current`, so the branch it guards could not be reached from the outside.
#[shared_test_runtime]
async fn restore_file_version_does_not_report_a_deleted_version_as_stale() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = &resources.dir;
	with_versioning(client, true, async {
		let first = client
			.upload_file(
				client
					.make_file_builder("stale_restore_deleted", test_dir.uuid())
					.unwrap(),
				b"v1",
			)
			.await
			.unwrap();
		// backend timestamps have a resolution of one second
		tokio::time::sleep(std::time::Duration::from_secs(2)).await;
		let mut head = client
			.upload_file(
				client
					.make_file_builder("stale_restore_deleted", test_dir.uuid())
					.unwrap(),
				b"vv2",
			)
			.await
			.unwrap();

		let older = client
			.list_file_versions(&head)
			.await
			.unwrap()
			.into_iter()
			.find(|v| v.uuid() == first.uuid())
			.expect("the first upload must be listed as a version");
		client.delete_file_version(older.clone()).await.unwrap();

		// `current` is the live head, so nothing here is stale — the version is simply gone.
		let err = client
			.restore_file_version(&mut head, older)
			.await
			.expect_err("restoring a deleted version must fail");
		assert_ne!(
			err.kind(),
			ErrorKind::StaleState,
			"a deleted version is not a race and must not be reported as retryable, got: {err:?}"
		);
	})
	.await;
}

/// A content edit re-mints the file's `uuid` — only the server-minted whole-life id follows the
/// lineage — so a by-stable fetch must resolve to the NEW head, not the superseded row.
#[shared_test_runtime]
async fn get_file_by_stable_uuid_returns_the_edited_head() {
	let resources = test_utils::RESOURCES.get_resources().await;
	// A same-name upload keeps the old file as a version (same stable id) only with versioning on.
	with_versioning(&resources.client, true, async {
		let client = &resources.client;
		let test_dir = &resources.dir;

		let first = client
			.upload_file(
				client
					.make_file_builder("stable_lineage.txt", test_dir.uuid())
					.unwrap(),
				b"v1",
			)
			.await
			.unwrap();
		// backend timestamps have a resolution of one second
		tokio::time::sleep(std::time::Duration::from_secs(2)).await;
		let edited = client
			.upload_file(
				client
					.make_file_builder("stable_lineage.txt", test_dir.uuid())
					.unwrap(),
				b"edited contents",
			)
			.await
			.unwrap();
		assert_ne!(edited.uuid(), first.uuid(), "an edit re-mints the uuid");
		assert_eq!(
			edited.stable_uuid(),
			first.stable_uuid(),
			"an edit keeps the lineage's stable id"
		);

		let head = client
			.get_file_by_stable_uuid(first.stable_uuid())
			.await
			.unwrap();

		assert_eq!(
			head.uuid(),
			edited.uuid(),
			"the by-stable fetch must return the live head, not the superseded uuid"
		);
		assert_ne!(head.uuid(), first.uuid());
		assert_eq!(
			head.stable_uuid(),
			first.stable_uuid(),
			"the head carries the same whole-life id it was fetched by"
		);
		assert_eq!(head.name().unwrap(), "stable_lineage.txt");
		assert_eq!(
			client.download_file(&head).await.unwrap(),
			b"edited contents",
			"the head's content metadata must describe the edit"
		);
	})
	.await;
}

/// The definitive-not-found contract of `v3/file/stable`: a lineage the server does not know —
/// permanently deleted, or never minted — answers `FileNotFound`, and nothing else does. The
/// reconciliation paths treat exactly that kind as "gone for good" (and everything else as "could
/// not ask"), so this is the answer they are built on.
#[shared_test_runtime]
async fn get_file_by_stable_uuid_answers_file_not_found_for_a_dead_lineage() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = &resources.dir;

	let file = client
		.upload_file(
			client
				.make_file_builder("stable_dead_lineage.txt", test_dir.uuid())
				.unwrap(),
			b"short-lived",
		)
		.await
		.unwrap();
	let stable = file.stable_uuid();
	client.delete_file_permanently(file).await.unwrap();

	let err = client
		.get_file_by_stable_uuid(stable)
		.await
		.expect_err("a permanently deleted lineage must not resolve");
	assert_eq!(
		err.kind(),
		ErrorKind::FileNotFound,
		"deleted lineage must answer the typed not-found, got: {err}"
	);

	// A stable id that never existed answers the same way — the post-wipe identifier
	// resolution path relies on this to tell "gone" from "cannot ask".
	let err = client
		.get_file_by_stable_uuid(filen_types::fs::StableUuid::new_for_test(Uuid::new_v4()))
		.await
		.expect_err("a never-minted lineage must not resolve");
	assert_eq!(err.kind(), ErrorKind::FileNotFound);
}

/// A trashed head still resolves by its whole-life id, carrying the parent a restore would put it
/// back in as a `Trash` parent. The trash-phantom reconciliation asks exactly this question.
#[shared_test_runtime]
async fn get_file_by_stable_uuid_resolves_a_trashed_head() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = &resources.dir;

	let mut file = client
		.upload_file(
			client
				.make_file_builder("stable_trashed_head.txt", test_dir.uuid())
				.unwrap(),
			b"into the trash",
		)
		.await
		.unwrap();
	let stable = file.stable_uuid();
	client.trash_file(&mut file).await.unwrap();

	let head = client.get_file_by_stable_uuid(stable).await.unwrap();
	assert_eq!(head.uuid(), file.uuid());
	assert_eq!(
		head.parent(),
		&filen_types::fs::ParentUuid::Trash(test_dir.uuid()),
		"a trashed head must carry its restore target as a Trash parent"
	);
}

/// Contents spanning two chunks, and a download path in a fresh directory beside which a resumed
/// download keeps its temp file, named after the file's uuid.
fn resumable_download_case(
	file: &impl HasUUID,
) -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("resumed.bin");
	let tmp = dir.path().join(format!("{}.filendl", file.uuid()));
	(dir, path, tmp)
}

fn two_chunks_of_contents() -> Vec<u8> {
	(0..1024 * 1024 + 512 * 1024 + 7)
		.map(|i: u32| u8::try_from(i % 251).unwrap())
		.collect()
}

#[shared_test_runtime]
async fn a_resumed_download_continues_from_the_bytes_an_earlier_one_left() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let contents = two_chunks_of_contents();
	let file = client
		.make_file_builder("resumed.bin", resources.dir.uuid())
		.unwrap();
	let file = client.upload_file(file, &contents).await.unwrap();
	assert!(
		file.hash().is_some(),
		"precondition: the upload declares a hash"
	);

	let (_dir, path, tmp) = resumable_download_case(&file);
	// Ends inside the second chunk, so the download continues mid-chunk.
	std::fs::write(&tmp, &contents[..1_200_000]).unwrap();

	let downloaded = Arc::new(AtomicU64::new(0));
	let resumed = Arc::new(Mutex::new(Vec::new()));
	client
		.download_file_to_path_resuming(
			&file,
			&path,
			Some(Arc::new({
				let downloaded = Arc::clone(&downloaded);
				move |bytes| {
					downloaded.fetch_add(bytes, Ordering::Relaxed);
				}
			}) as MaybeSendCallback<u64>),
			Some(Arc::new({
				let resumed = Arc::clone(&resumed);
				move |bytes| resumed.lock().unwrap().push(bytes)
			}) as MaybeSendCallback<u64>),
		)
		.await
		.unwrap();

	// The second chunk, which the earlier download stopped in, is downloaded whole.
	assert_eq!(*resumed.lock().unwrap(), [CHUNK_SIZE_U64]);
	assert_eq!(
		downloaded.load(Ordering::Relaxed),
		u64::try_from(contents.len()).unwrap() - CHUNK_SIZE_U64
	);

	assert!(
		std::fs::read(&path).unwrap() == contents,
		"the resumed file differs"
	);
	assert!(!tmp.exists(), "the temp file was left behind");
}

fn journal_files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
	std::fs::read_dir(dir)
		.unwrap()
		.map(|entry| entry.unwrap().path())
		.collect()
}

/// A client of the test account, signed in as `client` is, as another process would be.
fn another_client(client: &Client) -> Client {
	UnauthClient::from_config(ClientConfig::default())
		.expect("building an unauthenticated client")
		.from_stringified(client.to_stringified())
		.expect("restoring the signed-in client")
}

/// Uploads `path` into `parent` with `store`, and drops the upload once the store saved its
/// journal.
async fn interrupt_upload_after_first_save(
	client: &Client,
	parent: Uuid,
	path: &std::path::Path,
	store: &NotifyingJournalStore,
) {
	tokio::select! {
		result = client.upload_file_from_path_resuming(
			FileBuilderOptionalName::new(parent),
			path.to_owned(),
			store,
			None,
			None,
		) => panic!("the upload ended before its journal was saved: {:?}", result.map(|(file, _)| file.uuid)),
		() = store.saved.notified() => {}
	}
}

/// A resuming upload with callbacks that sum the bytes sent and record what `on_resumed` reports.
async fn upload_resuming_counted(
	client: &Client,
	parent: Uuid,
	path: &std::path::Path,
	store: &dyn UploadJournalStore,
) -> (filen_sdk_rs::fs::file::RemoteFile, u64, Vec<u64>) {
	let sent = Arc::new(AtomicU64::new(0));
	let resumed = Arc::new(Mutex::new(Vec::new()));
	let (file, _) = client
		.upload_file_from_path_resuming(
			FileBuilderOptionalName::new(parent),
			path.to_owned(),
			store,
			Some(Arc::new({
				let sent = Arc::clone(&sent);
				move |bytes| {
					sent.fetch_add(bytes, Ordering::Relaxed);
				}
			}) as MaybeSendCallback<u64>),
			Some(Arc::new({
				let resumed = Arc::clone(&resumed);
				move |bytes| resumed.lock().unwrap().push(bytes)
			}) as MaybeSendCallback<u64>),
		)
		.await
		.unwrap();
	let resumed = resumed.lock().unwrap().clone();
	(file, sent.load(Ordering::Relaxed), resumed)
}

#[shared_test_runtime]
async fn an_interrupted_upload_resumes_in_a_new_client_sending_fewer_bytes() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let local = tempfile::tempdir().unwrap();
	let path = local.path().join("resumed_upload.bin");
	let contents = resumable_upload_contents(0);
	std::fs::write(&path, &contents).unwrap();
	let journals = tempfile::tempdir().unwrap();
	let store = NotifyingJournalStore::open(journals.path(), false).await;
	interrupt_upload_after_first_save(client, resources.dir.uuid(), &path, &store).await;

	let other = another_client(client);
	let store = FileUploadJournalStore::open(journals.path().to_owned())
		.await
		.unwrap();
	let (uploaded, sent, resumed) =
		upload_resuming_counted(&other, resources.dir.uuid(), &path, &store).await;

	let size = u64::try_from(contents.len()).unwrap();
	assert!(sent < size, "every byte was sent again: {sent} of {size}");
	// The first upload was dropped with chunks left to send, not after it finished.
	assert!(sent > 0, "nothing was sent, the first upload was finished");
	assert_eq!(resumed.len(), 1, "{resumed:?}");
	assert!(resumed[0] > 0, "nothing was resumed: {resumed:?}");
	assert_eq!(resumed[0] + sent, size);
	assert!(
		client.download_file(&uploaded).await.unwrap() == contents,
		"the resumed upload differs"
	);
	assert_eq!(
		journal_files(journals.path()),
		Vec::<std::path::PathBuf>::new()
	);
	let (_, files) = client
		.list_dir(&(&resources.dir).into(), None::<&fn(u64, Option<u64>)>)
		.await
		.unwrap();
	assert_eq!(
		files
			.iter()
			.filter(|file| file.name() == Some("resumed_upload.bin"))
			.count(),
		1
	);
}

#[shared_test_runtime]
async fn a_resumed_upload_whose_source_changed_starts_fresh() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let local = tempfile::tempdir().unwrap();
	let path = local.path().join("changed_upload.bin");
	std::fs::write(&path, resumable_upload_contents(0)).unwrap();
	let journals = tempfile::tempdir().unwrap();
	let store = NotifyingJournalStore::open(journals.path(), false).await;
	interrupt_upload_after_first_save(client, resources.dir.uuid(), &path, &store).await;

	let changed = resumable_upload_contents(1);
	let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
	std::fs::write(&path, &changed).unwrap();
	std::fs::File::options()
		.write(true)
		.open(&path)
		.unwrap()
		.set_modified(modified + std::time::Duration::from_secs(10))
		.unwrap();
	let (uploaded, sent, resumed) =
		upload_resuming_counted(client, resources.dir.uuid(), &path, &store).await;

	assert_eq!(resumed, Vec::<u64>::new());
	assert_eq!(sent, u64::try_from(changed.len()).unwrap());
	assert!(
		client.download_file(&uploaded).await.unwrap() == changed,
		"the upload does not hold the changed source"
	);
	assert_eq!(
		journal_files(journals.path()),
		Vec::<std::path::PathBuf>::new()
	);
}

#[shared_test_runtime]
async fn a_lost_done_finishes_from_the_uploaded_file() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let local = tempfile::tempdir().unwrap();
	let name = "lost_done_upload.bin";
	let path = local.path().join(name);
	let contents = resumable_upload_contents(2);
	std::fs::write(&path, &contents).unwrap();
	let journals = tempfile::tempdir().unwrap();
	// The upload finishes, but its journal survives, as if the answer to upload/done was lost.
	let keeping = NotifyingJournalStore::open(journals.path(), true).await;
	let (first, _) = client
		.upload_file_from_path_resuming(
			FileBuilderOptionalName::new(resources.dir.uuid()),
			path.clone(),
			&keeping,
			None,
			None,
		)
		.await
		.unwrap();
	assert_eq!(journal_files(journals.path()).len(), 1);

	let store = FileUploadJournalStore::open(journals.path().to_owned())
		.await
		.unwrap();
	let (uploaded, sent, resumed) =
		upload_resuming_counted(client, resources.dir.uuid(), &path, &store).await;

	assert_eq!(sent, 0);
	assert_eq!(resumed, [u64::try_from(contents.len()).unwrap()]);
	assert_eq!(uploaded.uuid(), first.uuid());
	assert_eq!(
		journal_files(journals.path()),
		Vec::<std::path::PathBuf>::new()
	);
	let test_dir = &resources.dir;
	let (_, files) = client
		.list_dir(&test_dir.into(), None::<&fn(u64, Option<u64>)>)
		.await
		.unwrap();
	assert_eq!(
		files
			.iter()
			.filter(|file| file.name() == Some(name))
			.count(),
		1
	);
}

#[shared_test_runtime]
async fn a_resumed_download_whose_start_was_changed_starts_over_next_time() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let contents = two_chunks_of_contents();
	let file = client
		.make_file_builder("resumed_changed.bin", resources.dir.uuid())
		.unwrap();
	let file = client.upload_file(file, &contents).await.unwrap();
	assert!(
		file.hash().is_some(),
		"precondition: the upload declares a hash"
	);

	let (_dir, path, tmp) = resumable_download_case(&file);
	std::fs::write(&tmp, vec![0u8; 700_000]).unwrap();

	let err = client
		.download_file_to_path_resuming(&file, &path, None, None)
		.await
		.unwrap_err();
	assert_eq!(err.kind(), ErrorKind::IO);
	assert!(
		err.to_string().contains("does not match the file's hash"),
		"{err}"
	);
	assert!(!tmp.exists(), "the mismatched temp file was kept");
	assert!(!path.exists(), "the mismatched file was put in place");

	client
		.download_file_to_path_resuming(&file, &path, None, None)
		.await
		.unwrap();
	assert!(
		std::fs::read(&path).unwrap() == contents,
		"the new download differs"
	);
}
