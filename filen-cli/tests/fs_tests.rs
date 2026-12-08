#[cfg(unix)]
use std::{
	io::Read as _,
	process::{Command, Stdio},
	time::Instant,
};
use std::{sync::Arc, time::Duration};

use assert_cmd::cargo::cargo_bin_cmd;
use chrono::{TimeZone as _, Utc};
use filen_macros::shared_test_runtime;
use filen_sdk_rs::consts::CHUNK_SIZE;
use filen_sdk_rs::{
	auth::Client,
	fs::{
		HasName, HasParent as _, HasRemoteInfo as _, HasUUID,
		categories::{NonRootFileType, Normal},
		dir::RemoteDirectory,
		file::{RemoteFile, traits::HasFileInfo as _},
	},
	io::client_impl::IoSharedClientExt,
	sync::lock::ResourceLock,
};
use filen_types::fs::ParentUuid;
use test_utils::{
	authenticated_cli_with_args,
	cli::{
		exists, file_content, is_file, is_in_trash, logged_out_command,
		run_authenticated_cli_with_args, stderr_of, stdout_of, upload,
	},
	with_versioning,
};

#[shared_test_runtime]
async fn mv_into_a_directory_named_with_a_trailing_slash_keeps_the_source_name() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	test_utils::create_remote_file_structure_outline(
		client,
		resources.dir.clone(),
		&["a.txt", "dest/"],
	)
	.await
	.unwrap();

	authenticated_cli_with_args!(
		"mv",
		&format!("{test_dir}/a.txt"),
		&format!("{test_dir}/dest/")
	)
	.success();

	assert!(is_file(client, &format!("{test_dir}/dest/a.txt")).await);
}

#[shared_test_runtime]
async fn mv_with_an_invalid_name_into_another_directory_fails_without_moving() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	test_utils::create_remote_file_structure_outline(
		client,
		resources.dir.clone(),
		&["a.txt", "dest/"],
	)
	.await
	.unwrap();

	authenticated_cli_with_args!(
		"mv",
		&format!("{test_dir}/a.txt"),
		&format!("{test_dir}/dest/b.")
	)
	.failure();

	assert!(is_file(client, &format!("{test_dir}/a.txt")).await);
	assert!(!exists(client, &format!("{test_dir}/dest/a.txt")).await);
}

#[shared_test_runtime]
async fn mv_to_a_missing_directory_named_with_a_trailing_slash_fails_without_renaming() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	test_utils::create_remote_file_structure_outline(client, resources.dir.clone(), &["a.txt"])
		.await
		.unwrap();

	authenticated_cli_with_args!(
		"mv",
		&format!("{test_dir}/a.txt"),
		&format!("{test_dir}/missing/")
	)
	.failure()
	.stderr(predicates::str::contains(format!(
		"No such destination directory: {test_dir}/missing"
	)));

	assert!(is_file(client, &format!("{test_dir}/a.txt")).await);
	assert!(!exists(client, &format!("{test_dir}/missing")).await);
}

#[shared_test_runtime]
async fn mkdir_recursive_creates_a_path_with_a_trailing_slash() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());

	authenticated_cli_with_args!("mkdir", "-r", &format!("{test_dir}/x/y/"))
		.success()
		.stdout(predicates::str::contains(format!(
			"Directory created: {test_dir}/x/y"
		)));

	assert!(matches!(
		client
			.find_item_at_path(&format!("{test_dir}/x/y"))
			.await
			.unwrap(),
		Some(NonRootFileType::Dir(_))
	));
}

#[shared_test_runtime]
async fn mkdir_recursive_with_an_invalid_name_fails_without_creating_parents() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());

	authenticated_cli_with_args!("mkdir", "-r", &format!("{test_dir}/a/b/c.")).failure();

	assert!(!exists(client, &format!("{test_dir}/a")).await);
}

#[shared_test_runtime]
async fn mkdir_of_an_existing_directory_says_it_exists() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let test_dir = format!("/{}", resources.dir.name().unwrap());

	authenticated_cli_with_args!("mkdir", &format!("{test_dir}/x"))
		.success()
		.stdout(predicates::str::contains(format!(
			"Directory created: {test_dir}/x"
		)));
	authenticated_cli_with_args!("mkdir", &format!("{test_dir}/x"))
		.success()
		.stdout(predicates::str::contains(format!(
			"Directory already exists: {test_dir}/x"
		)));
}

#[shared_test_runtime]
async fn mkdir_of_a_name_differing_only_in_case_says_which_directory_exists() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	test_utils::create_remote_file_structure_outline(client, resources.dir.clone(), &["Docs/"])
		.await
		.unwrap();

	authenticated_cli_with_args!("mkdir", &format!("{test_dir}/docs"))
		.success()
		.stdout(predicates::str::contains(format!(
			"Directory already exists: {test_dir}/Docs"
		)));
}

#[shared_test_runtime]
async fn mkdir_of_a_file_fails() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	test_utils::create_remote_file_structure_outline(client, resources.dir.clone(), &["a.txt"])
		.await
		.unwrap();

	authenticated_cli_with_args!("mkdir", &format!("{test_dir}/a.txt"))
		.failure()
		.stderr(predicates::str::contains(format!(
			"Not a directory: {test_dir}/a.txt"
		)));
}

#[shared_test_runtime]
async fn cp_refuses_a_file_whose_name_exists_in_the_destination() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	test_utils::create_remote_file_structure_outline(
		client,
		resources.dir.clone(),
		&["a.txt", "dest/A.TXT"],
	)
	.await
	.unwrap();
	let Some(NonRootFileType::File(existing)) = client
		.find_item_at_path(&format!("{test_dir}/dest/A.TXT"))
		.await
		.unwrap()
	else {
		panic!("Expected a file");
	};
	let existing_uuid = existing.uuid;

	authenticated_cli_with_args!(
		"cp",
		&format!("{test_dir}/a.txt"),
		&format!("{test_dir}/dest")
	)
	.failure()
	.stderr(predicates::str::contains(format!(
		"Destination already exists: {test_dir}/dest/A.TXT"
	)));

	// an upload under the same name would have replaced the file with a new uuid
	let Some(NonRootFileType::File(current)) = client
		.find_item_at_path(&format!("{test_dir}/dest/A.TXT"))
		.await
		.unwrap()
	else {
		panic!("Expected a file");
	};
	assert_eq!(current.uuid, existing_uuid);
}

#[shared_test_runtime]
async fn cp_refuses_a_directory_whose_name_exists_in_the_destination() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	test_utils::create_remote_file_structure_outline(
		client,
		resources.dir.clone(),
		&["src/inner.txt", "dest/src/"],
	)
	.await
	.unwrap();

	authenticated_cli_with_args!(
		"cp",
		&format!("{test_dir}/src"),
		&format!("{test_dir}/dest")
	)
	.failure()
	.stderr(predicates::str::contains(format!(
		"Destination already exists: {test_dir}/dest/src"
	)));

	assert!(!exists(client, &format!("{test_dir}/dest/src/inner.txt")).await);
}

#[shared_test_runtime]
async fn mv_refuses_a_destination_whose_name_differs_only_in_case() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	test_utils::create_remote_file_structure_outline(
		client,
		resources.dir.clone(),
		&["a.txt", "dest/A.TXT"],
	)
	.await
	.unwrap();

	authenticated_cli_with_args!(
		"mv",
		&format!("{test_dir}/a.txt"),
		&format!("{test_dir}/dest")
	)
	.failure()
	.stderr(predicates::str::contains(format!(
		"Destination already exists: {test_dir}/dest/A.TXT"
	)));

	assert!(is_file(client, &format!("{test_dir}/a.txt")).await);
}

#[shared_test_runtime]
async fn mv_renames_an_item_to_a_name_differing_only_in_case() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	test_utils::create_remote_file_structure_outline(client, resources.dir.clone(), &["a.txt"])
		.await
		.unwrap();

	authenticated_cli_with_args!(
		"mv",
		&format!("{test_dir}/a.txt"),
		&format!("{test_dir}/A.txt")
	)
	.success();

	assert!(is_file(client, &format!("{test_dir}/A.txt")).await);
}

#[shared_test_runtime]
async fn cp_copies_a_file_into_a_directory() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	test_utils::create_remote_file_structure_outline(client, resources.dir.clone(), &["dest/"])
		.await
		.unwrap();
	upload(client, &resources.dir, "a.txt", b"the file to copy").await;

	authenticated_cli_with_args!(
		"cp",
		&format!("{test_dir}/a.txt"),
		&format!("{test_dir}/dest")
	)
	.success()
	.stdout(predicates::str::contains(format!(
		"Copied {test_dir}/a.txt to {test_dir}/dest/a.txt"
	)));

	assert_eq!(
		file_content(client, &format!("{test_dir}/dest/a.txt")).await,
		b"the file to copy"
	);
	assert_eq!(
		file_content(client, &format!("{test_dir}/a.txt")).await,
		b"the file to copy"
	);
}

#[shared_test_runtime]
async fn cp_copies_a_nested_directory_with_identical_content() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	test_utils::create_remote_file_structure_outline(
		client,
		resources.dir.clone(),
		&["src/sub/deeper/", "dest/"],
	)
	.await
	.unwrap();
	let find_dir = async |path: &str| {
		let Some(NonRootFileType::Dir(dir)) = client.find_item_at_path(path).await.unwrap() else {
			panic!("Expected a directory at {path}");
		};
		dir.into_owned()
	};
	let src = find_dir(&format!("{test_dir}/src")).await;
	let deeper = find_dir(&format!("{test_dir}/src/sub/deeper")).await;
	let binary = (0..=255u8).cycle().take(70_000).collect::<Vec<u8>>();
	upload(client, &src, "top.txt", b"at the top").await;
	upload(client, &deeper, "binary.bin", &binary).await;

	authenticated_cli_with_args!(
		"cp",
		&format!("{test_dir}/src"),
		&format!("{test_dir}/dest")
	)
	.success()
	.stdout(predicates::str::contains(format!(
		"Copied {test_dir}/src to {test_dir}/dest/src"
	)));

	assert_eq!(
		file_content(client, &format!("{test_dir}/dest/src/top.txt")).await,
		b"at the top"
	);
	assert_eq!(
		file_content(
			client,
			&format!("{test_dir}/dest/src/sub/deeper/binary.bin")
		)
		.await,
		binary
	);
}

#[shared_test_runtime]
async fn cp_copies_a_file_to_a_new_name() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	test_utils::create_remote_file_structure_outline(client, resources.dir.clone(), &["dest/"])
		.await
		.unwrap();
	upload(client, &resources.dir, "a.txt", b"copied under a new name").await;

	authenticated_cli_with_args!(
		"cp",
		&format!("{test_dir}/a.txt"),
		&format!("{test_dir}/dest/b.txt")
	)
	.success()
	.stdout(predicates::str::contains(format!(
		"Copied {test_dir}/a.txt to {test_dir}/dest/b.txt"
	)));

	assert_eq!(
		file_content(client, &format!("{test_dir}/dest/b.txt")).await,
		b"copied under a new name"
	);
	assert!(!exists(client, &format!("{test_dir}/dest/a.txt")).await);
}

#[shared_test_runtime]
async fn cp_copies_a_directory_to_a_new_name_next_to_it() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	test_utils::create_remote_file_structure_outline(
		client,
		resources.dir.clone(),
		&["src/inner.txt"],
	)
	.await
	.unwrap();

	authenticated_cli_with_args!(
		"cp",
		&format!("{test_dir}/src"),
		&format!("{test_dir}/copy")
	)
	.success();

	assert!(is_file(client, &format!("{test_dir}/copy/inner.txt")).await);
}

#[shared_test_runtime]
async fn cp_refuses_a_new_path_whose_name_exists_in_its_directory() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	test_utils::create_remote_file_structure_outline(
		client,
		resources.dir.clone(),
		&["a.txt", "b.txt"],
	)
	.await
	.unwrap();

	authenticated_cli_with_args!(
		"cp",
		&format!("{test_dir}/a.txt"),
		&format!("{test_dir}/B.TXT")
	)
	.failure()
	.stderr(predicates::str::contains(format!(
		"Destination already exists: {test_dir}/b.txt"
	)));

	assert!(!exists(client, &format!("{test_dir}/B.TXT")).await);
}

#[shared_test_runtime]
async fn cp_refuses_to_copy_a_directory_into_itself() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	test_utils::create_remote_file_structure_outline(
		client,
		resources.dir.clone(),
		&["src/inner.txt"],
	)
	.await
	.unwrap();

	authenticated_cli_with_args!(
		"cp",
		&format!("{test_dir}/src"),
		&format!("{test_dir}/src/copy")
	)
	.failure()
	.stderr(predicates::str::contains(format!(
		"Cannot copy {test_dir}/src into itself: {test_dir}/src/copy"
	)));

	assert!(!exists(client, &format!("{test_dir}/src/copy")).await);
}

/// Unix only: the CLI is interrupted the way a user interrupts it, with SIGINT.
#[cfg(unix)]
#[shared_test_runtime]
async fn cp_interrupted_by_ctrl_c_stops_and_says_what_it_copied() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	test_utils::create_remote_file_structure_outline(client, resources.dir.clone(), &["src/"])
		.await
		.unwrap();
	let Some(NonRootFileType::Dir(src)) = client
		.find_item_at_path(&format!("{test_dir}/src"))
		.await
		.unwrap()
	else {
		panic!("Expected a directory");
	};
	// enough that the copy is still running when its directory shows up
	let content = (0..=255u8)
		.cycle()
		.take(4 * 1024 * 1024)
		.collect::<Vec<u8>>();
	for i in 0..8 {
		upload(client, &src, &format!("{i}.bin"), &content).await;
	}

	let (_auth_config_dir, auth_config) = test_utils::cli::prepare_cli_auth_config().await;
	let mut cli = Command::new(env!("CARGO_BIN_EXE_filen-cli"))
		.args([
			"--auth-config-path",
			auth_config.to_str().unwrap(),
			"--skip-update",
			"cp",
			&format!("{test_dir}/src"),
			&format!("{test_dir}/copy"),
		])
		.stdout(Stdio::piped())
		.stderr(Stdio::piped())
		.spawn()
		.unwrap();
	let deadline = Instant::now() + Duration::from_secs(120);
	while !exists(client, &format!("{test_dir}/copy")).await {
		assert!(
			Instant::now() < deadline && cli.try_wait().unwrap().is_none(),
			"the copy never started"
		);
		tokio::time::sleep(Duration::from_millis(100)).await;
	}
	let interrupted = Command::new("kill")
		.args(["-INT", &cli.id().to_string()])
		.status()
		.unwrap();
	assert!(interrupted.success());
	let output = cli.wait_with_output().unwrap();
	let stderr = String::from_utf8_lossy(&output.stderr);

	assert_eq!(output.status.code(), Some(130), "stderr:\n{stderr}");
	assert!(
		stderr.contains("Copied only ") && stderr.contains(&format!("to {test_dir}/copy")),
		"stderr:\n{stderr}"
	);
}

/// Uploads a file named `name` into a new directory `dir` of the test directory, and trashes it.
async fn trashed_file(
	client: &Client,
	test_dir: &RemoteDirectory,
	dir: &str,
	name: &str,
) -> RemoteFile {
	let dir = client.create_dir(&test_dir.into(), dir).await.unwrap();
	let mut file = upload(client, &dir, name, b"trashed").await;
	client.trash_file(&mut file).await.unwrap();
	file
}

/// Holds the trash lock while the test touches the trash: the trash is the whole account's, and
/// other tests on the account empty it.
async fn lock_trash(client: &Client) -> Arc<ResourceLock> {
	client
		.acquire_lock_with_default(test_utils::locks::TRASH)
		.await
		.unwrap()
}

#[shared_test_runtime]
async fn trash_delete_deletes_the_trashed_item_it_names() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let _trash_lock = lock_trash(client).await;
	// the trash is the whole account's, so the name is this test's own
	let name = format!("{}.txt", resources.dir.name().unwrap());
	let file = trashed_file(client, &resources.dir, "a", &name).await;

	authenticated_cli_with_args!("trash-delete", &name, "--yes")
		.success()
		.stdout(predicates::str::contains(format!(
			"Permanently deleted file: {name}"
		)));

	assert!(!is_in_trash(client, &file).await);
}

#[shared_test_runtime]
async fn trash_delete_refuses_a_name_several_trashed_items_share() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let _trash_lock = lock_trash(client).await;
	let name = format!("{}.txt", resources.dir.name().unwrap());
	let first = trashed_file(client, &resources.dir, "a", &name).await;
	let second = trashed_file(client, &resources.dir, "b", &name).await;

	authenticated_cli_with_args!("trash-delete", &name, "--yes")
		.failure()
		.stderr(predicates::str::contains(format!(
			"2 trashed items are named {name}, so name one by its UUID"
		)))
		.stderr(predicates::str::contains(first.uuid().to_string()))
		.stderr(predicates::str::contains(second.uuid().to_string()));

	assert!(is_in_trash(client, &first).await);
	assert!(is_in_trash(client, &second).await);
	client.delete_file_permanently(first).await.unwrap();
	client.delete_file_permanently(second).await.unwrap();
}

#[shared_test_runtime]
async fn trash_delete_deletes_a_trashed_item_named_by_its_uuid() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let _trash_lock = lock_trash(client).await;
	let name = format!("{}.txt", resources.dir.name().unwrap());
	let first = trashed_file(client, &resources.dir, "a", &name).await;
	let second = trashed_file(client, &resources.dir, "b", &name).await;

	authenticated_cli_with_args!("trash-delete", &second.uuid().to_string(), "--yes").success();

	assert!(is_in_trash(client, &first).await);
	assert!(!is_in_trash(client, &second).await);
	client.delete_file_permanently(first).await.unwrap();
}

#[shared_test_runtime]
async fn trash_restore_restores_the_trashed_item_it_names() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let _trash_lock = lock_trash(client).await;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	let name = format!("{}.txt", resources.dir.name().unwrap());
	let file = trashed_file(client, &resources.dir, "a", &name).await;

	authenticated_cli_with_args!("trash-restore", &name)
		.success()
		.stdout(predicates::str::contains(format!("Restored file: {name}")));

	assert!(!is_in_trash(client, &file).await);
	let Some(NonRootFileType::File(restored)) = client
		.find_item_at_path(&format!("{test_dir}/a/{name}"))
		.await
		.unwrap()
	else {
		panic!("Expected the restored file at {test_dir}/a/{name}");
	};
	assert_eq!(restored.uuid(), file.uuid());
}

#[shared_test_runtime]
async fn trash_restore_refuses_a_name_several_trashed_items_share() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let _trash_lock = lock_trash(client).await;
	let name = format!("{}.txt", resources.dir.name().unwrap());
	let first = trashed_file(client, &resources.dir, "a", &name).await;
	let second = trashed_file(client, &resources.dir, "b", &name).await;

	authenticated_cli_with_args!("trash-restore", &name)
		.failure()
		.stderr(predicates::str::contains(format!(
			"2 trashed items are named {name}, so name one by its UUID"
		)));

	assert!(is_in_trash(client, &first).await);
	assert!(is_in_trash(client, &second).await);
	client.delete_file_permanently(first).await.unwrap();
	client.delete_file_permanently(second).await.unwrap();
}

#[shared_test_runtime]
async fn trash_restore_restores_every_trashed_item_it_names() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let _trash_lock = lock_trash(client).await;
	let first_name = format!("{}-1.txt", resources.dir.name().unwrap());
	let second_name = format!("{}-2.txt", resources.dir.name().unwrap());
	let first = trashed_file(client, &resources.dir, "a", &first_name).await;
	let second = trashed_file(client, &resources.dir, "b", &second_name).await;

	authenticated_cli_with_args!(
		"trash-restore",
		&first_name,
		&format!("uuid:{}", second.uuid())
	)
	.success()
	.stdout(format!(
		"✔ Restored file: {first_name}\n✔ Restored file: {second_name}\n"
	));

	assert!(!is_in_trash(client, &first).await);
	assert!(!is_in_trash(client, &second).await);
}

#[shared_test_runtime]
async fn trash_delete_deletes_every_trashed_item_it_names_with_yes() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let _trash_lock = lock_trash(client).await;
	let name = format!("{}.txt", resources.dir.name().unwrap());
	let first = trashed_file(client, &resources.dir, "a", &name).await;
	let second = trashed_file(client, &resources.dir, "b", &name).await;

	authenticated_cli_with_args!(
		"trash-delete",
		&first.uuid().to_string(),
		&format!("uuid:{}", second.uuid()),
		"--yes"
	)
	.success()
	.stdout(format!(
		"✔ Permanently deleted file: {name}\n✔ Permanently deleted file: {name}\n"
	));

	assert!(!is_in_trash(client, &first).await);
	assert!(!is_in_trash(client, &second).await);
}

#[shared_test_runtime]
async fn trash_delete_changes_nothing_when_one_item_it_names_is_not_in_the_trash() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let _trash_lock = lock_trash(client).await;
	let name = format!("{}.txt", resources.dir.name().unwrap());
	let missing = format!("{}-missing.txt", resources.dir.name().unwrap());
	let file = trashed_file(client, &resources.dir, "a", &name).await;

	authenticated_cli_with_args!("trash-delete", &name, &missing, "--yes")
		.failure()
		.stdout("")
		.stderr(predicates::str::ends_with(format!(
			"✘ No such item in the trash: {missing}\n"
		)));

	assert!(is_in_trash(client, &file).await);
	client.delete_file_permanently(file).await.unwrap();
}

#[shared_test_runtime]
async fn list_trash_long_shows_the_size_and_modified_date() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let _trash_lock = lock_trash(client).await;
	let name = format!("{}.txt", resources.dir.name().unwrap());
	let builder = client
		.make_file_builder(&name, resources.dir.uuid())
		.unwrap()
		.modified(Utc.with_ymd_and_hms(2024, 3, 9, 10, 20, 30).unwrap());
	let mut file = client.upload_file(builder, b"content").await.unwrap();
	client.trash_file(&mut file).await.unwrap();

	let assert = authenticated_cli_with_args!("list-trash", "-l").success();
	let stdout = stdout_of(&assert);
	let line = stdout
		.lines()
		.find(|line| line.ends_with(&format!("  {name}")))
		.unwrap_or_else(|| panic!("No {name} in:\n{stdout}"));
	// the size column is as wide as the trash's widest size
	assert_eq!(
		line.trim_start(),
		format!("7 B  2024-03-09 10:20:30 (UTC)  {name}")
	);
	client.delete_file_permanently(file).await.unwrap();
}

/// Runs the CLI with `args`, logged out and with no terminal on stdin.
fn run_logged_out_without_a_terminal(args: &[&str]) -> std::process::Output {
	let config_dir = assert_fs::TempDir::new().unwrap();
	logged_out_command(
		std::path::Path::new(env!("CARGO_BIN_EXE_filen-cli")),
		config_dir.path(),
	)
	.arg("--skip-update")
	.args(args)
	.stdin(std::process::Stdio::null())
	.output()
	.unwrap()
}

#[test]
fn trash_delete_of_a_named_item_without_yes_asks_for_it_before_logging_in() {
	let output = run_logged_out_without_a_terminal(&["trash-delete", "a.txt"]);

	assert_eq!(output.status.code(), Some(2));
	assert_eq!(
		console::strip_ansi_codes(&String::from_utf8(output.stderr).unwrap()),
		"✘ Cannot ask \"Permanently delete a.txt?\": stdin is not a terminal. Pass --yes to \
		 answer yes.\n"
	);
}

#[test]
fn trash_delete_of_several_items_without_yes_asks_for_it_before_logging_in() {
	let output = run_logged_out_without_a_terminal(&["trash-delete", "a.txt", "b.txt"]);

	assert_eq!(output.status.code(), Some(2));
	assert_eq!(
		console::strip_ansi_codes(&String::from_utf8(output.stderr).unwrap()),
		"✘ Cannot ask \"Permanently delete 2 items?\": stdin is not a terminal. Pass --yes to \
		 answer yes.\n"
	);
}

#[test]
fn trash_delete_all_without_yes_asks_for_it_before_logging_in() {
	let output = run_logged_out_without_a_terminal(&["trash-delete", "--all"]);

	assert_eq!(output.status.code(), Some(2));
	assert_eq!(
		console::strip_ansi_codes(&String::from_utf8(output.stderr).unwrap()),
		"✘ Cannot ask \"Permanently delete all trashed items?\": stdin is not a terminal. Pass \
		 --yes to answer yes.\n"
	);
}

#[test]
fn trash_restore_refuses_all_together_with_named_items() {
	let output = run_logged_out_without_a_terminal(&["trash-restore", "--all", "a.txt"]);

	assert_eq!(output.status.code(), Some(2));
}

#[test]
fn empty_trash_without_yes_asks_for_it_before_logging_in() {
	let output = run_logged_out_without_a_terminal(&["empty-trash"]);

	assert_eq!(output.status.code(), Some(2));
	assert_eq!(
		console::strip_ansi_codes(&String::from_utf8(output.stderr).unwrap()),
		"✘ Cannot ask \"Permanently delete all trashed items?\": stdin is not a terminal. Pass \
		 --yes to answer yes.\n"
	);
}

/// What the CLI printed on stdout, parsed as JSON.
fn printed_json(assert: &assert_cmd::assert::Assert) -> serde_json::Value {
	serde_json::from_slice(&assert.get_output().stdout).unwrap()
}

/// The printed JSON listing's object for the item with `uuid`.
fn listed<'a>(listing: &'a serde_json::Value, uuid: &str) -> &'a serde_json::Value {
	listing
		.as_array()
		.unwrap()
		.iter()
		.find(|item| item["uuid"] == uuid)
		.unwrap_or_else(|| panic!("No item {uuid} in {listing}"))
}

#[shared_test_runtime]
async fn ls_a_file_prints_that_file() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	let file = upload(client, &resources.dir, "a.txt", b"content").await;

	authenticated_cli_with_args!("ls", &format!("{test_dir}/a.txt"))
		.success()
		.stdout("a.txt\n");

	let assert =
		authenticated_cli_with_args!("ls", &format!("{test_dir}/a.txt"), "--json").success();
	let listing = printed_json(&assert);
	assert_eq!(listing.as_array().unwrap().len(), 1, "{listing}");
	assert_eq!(listing[0]["name"], "a.txt");
	assert_eq!(listing[0]["type"], "file");
	assert_eq!(listing[0]["size"], 7);
	assert_eq!(listing[0]["uuid"], file.uuid().to_string());
}

#[shared_test_runtime]
async fn ls_long_shows_the_modified_date_and_marks_favorites() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	let modified = Utc.with_ymd_and_hms(2024, 3, 9, 10, 20, 30).unwrap();
	let builder = client
		.make_file_builder("a.txt", resources.dir.uuid())
		.unwrap()
		.modified(modified);
	let mut file = client.upload_file(builder, b"content").await.unwrap();
	client.set_file_favorite(&mut file, true).await.unwrap();
	upload(client, &resources.dir, "b.txt", b"content").await;

	let assert = authenticated_cli_with_args!("ls", "-l", &test_dir).success();
	let stdout = stdout_of(&assert);
	let lines = stdout.lines().collect::<Vec<&str>>();
	assert_eq!(lines.len(), 2, "{stdout}");
	assert_eq!(lines[0], "7 B  2024-03-09 10:20:30 (UTC)  a.txt (*)");
	assert!(lines[1].starts_with("7 B  20"), "{stdout}");
	assert!(lines[1].ends_with("  b.txt"), "{stdout}");
}

#[shared_test_runtime]
async fn ls_json_prints_an_object_per_item_directories_first() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	let file = upload(client, &resources.dir, "a.txt", b"content").await;
	let dir = client
		.create_dir(&(&resources.dir).into(), "docs")
		.await
		.unwrap();

	let assert = authenticated_cli_with_args!("ls", &test_dir, "--json").success();
	let listing = printed_json(&assert);

	assert_eq!(
		listing,
		serde_json::json!([
			{
				"name": "docs",
				"type": "directory",
				"created": dir.created(),
				"favorited": false,
				"color": "default",
				"uuid": dir.uuid().to_string(),
			},
			{
				"name": "a.txt",
				"type": "file",
				"size": 7,
				"modified": file.last_modified(),
				"created": file.created(),
				"favorited": false,
				"uuid": file.uuid().to_string(),
			},
		])
	);
}

#[shared_test_runtime]
async fn list_favorites_json_gives_each_items_path() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	let mut file = upload(client, &resources.dir, "a.txt", b"content").await;
	client.set_file_favorite(&mut file, true).await.unwrap();

	let assert = authenticated_cli_with_args!("list-favorites", "--json").success();
	// the favorites are the whole account's, so the test looks at its own file only
	client.set_file_favorite(&mut file, false).await.unwrap();
	let listing = printed_json(&assert);
	let item = listed(&listing, &file.uuid().to_string());
	assert_eq!(item["name"], "a.txt");
	assert_eq!(item["path"], format!("{test_dir}/a.txt"));
	assert_eq!(item["type"], "file");
	assert_eq!(item["favorited"], true);
}

#[shared_test_runtime]
async fn list_recents_json_gives_each_items_path() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	let file = upload(client, &resources.dir, "a.txt", b"content").await;

	let assert = authenticated_cli_with_args!("list-recents", "--json").success();
	let listing = printed_json(&assert);
	let item = listed(&listing, &file.uuid().to_string());
	assert_eq!(item["name"], "a.txt");
	assert_eq!(item["path"], format!("{test_dir}/a.txt"));
	assert_eq!(item["type"], "file");
	assert_eq!(item["size"], 7);
}

/// What `args` printed on stdout, as bytes.
async fn printed_bytes(args: &[&str]) -> Vec<u8> {
	run_authenticated_cli_with_args(&mut cargo_bin_cmd!("filen-cli"), args)
		.await
		.success()
		.get_output()
		.stdout
		.clone()
}

#[shared_test_runtime]
async fn cat_prints_a_binary_file_byte_for_byte() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	// more than two chunks, with every byte value and no newline at the end
	let content = (0..=255u8)
		.cycle()
		.take(2 * CHUNK_SIZE + 1000)
		.collect::<Vec<u8>>();
	upload(client, &resources.dir, "a.bin", &content).await;

	let printed = printed_bytes(&["cat", &format!("{test_dir}/a.bin")]).await;

	assert_eq!(printed.len(), content.len());
	assert!(
		printed == content,
		"the printed bytes differ from the file's"
	);
}

#[shared_test_runtime]
async fn head_and_tail_print_whole_lines_as_they_are() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	upload(client, &resources.dir, "a.txt", b"one\ntwo\r\nthree").await;
	let path = format!("{test_dir}/a.txt");

	assert_eq!(
		printed_bytes(&["head", "-n", "2", &path]).await,
		b"one\ntwo\r\n"
	);
	assert_eq!(
		printed_bytes(&["head", "-n", "5", &path]).await,
		b"one\ntwo\r\nthree"
	);
	assert_eq!(printed_bytes(&["tail", "-n", "1", &path]).await, b"three");
	assert_eq!(
		printed_bytes(&["tail", "-n", "2", &path]).await,
		b"two\r\nthree"
	);
	assert_eq!(printed_bytes(&["tail", "-n", "0", &path]).await, b"");
}

#[shared_test_runtime]
async fn head_and_tail_of_a_file_of_several_chunks_print_lines_across_chunks() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	// the long line spans the boundary of the first two chunks
	let long_line = [vec![b'x'; CHUNK_SIZE + 10], b"\n".to_vec()].concat();
	let content = [b"first\n".to_vec(), long_line.clone(), b"last\n".to_vec()].concat();
	upload(client, &resources.dir, "a.txt", &content).await;
	let path = format!("{test_dir}/a.txt");

	assert_eq!(printed_bytes(&["head", "-n", "1", &path]).await, b"first\n");
	assert!(
		printed_bytes(&["head", "-n", "2", &path]).await
			== [b"first\n".as_slice(), &long_line].concat()
	);
	assert!(
		printed_bytes(&["tail", "-n", "2", &path]).await
			== [long_line.as_slice(), b"last\n"].concat()
	);
}

#[shared_test_runtime]
async fn cat_and_head_json_print_the_text() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	upload(client, &resources.dir, "a.txt", "héllo\nworld".as_bytes()).await;
	let path = format!("{test_dir}/a.txt");

	let assert = authenticated_cli_with_args!("cat", &path, "--json").success();
	assert_eq!(
		printed_json(&assert),
		serde_json::json!({ "text": "héllo\nworld" })
	);
	let assert = authenticated_cli_with_args!("head", "-n", "1", &path, "--json").success();
	assert_eq!(
		printed_json(&assert),
		serde_json::json!({ "text": "héllo\n" })
	);
}

#[shared_test_runtime]
async fn cat_json_of_a_binary_file_fails() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	upload(client, &resources.dir, "a.bin", b"\x00\xff\xfe").await;
	let path = format!("{test_dir}/a.bin");

	authenticated_cli_with_args!("cat", &path, "--json")
		.failure()
		.stdout("")
		.stderr(predicates::str::contains(format!(
			"Not UTF-8 text: {path}. Use cat without --json for binary content"
		)));
}

#[shared_test_runtime]
async fn write_writes_its_arguments_joined_by_spaces() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	let path = format!("{test_dir}/a.txt");

	authenticated_cli_with_args!("write", &path, "hello", "world")
		.success()
		.stdout(predicates::str::contains(format!("Wrote to {path}")));
	assert_eq!(file_content(client, &path).await, b"hello world");

	authenticated_cli_with_args!("write", &path, "replaced").success();
	assert_eq!(file_content(client, &path).await, b"replaced");
}

#[shared_test_runtime]
async fn write_without_content_arguments_writes_what_stdin_reads() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	let path = format!("{test_dir}/a.bin");
	let content = (0..=255u8).cycle().take(300_000).collect::<Vec<u8>>();

	let (_auth_config_dir, auth_config) = test_utils::cli::prepare_cli_auth_config().await;
	cargo_bin_cmd!("filen-cli")
		.args([
			"--auth-config-path",
			auth_config.to_str().unwrap(),
			"--skip-update",
			"write",
			&path,
		])
		.write_stdin(content.clone())
		.assert()
		.success();

	assert!(
		file_content(client, &path).await == content,
		"the written bytes differ"
	);
}

#[shared_test_runtime]
async fn write_into_a_missing_directory_fails() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let test_dir = format!("/{}", resources.dir.name().unwrap());

	authenticated_cli_with_args!("write", &format!("{test_dir}/missing/a.txt"), "x")
		.failure()
		.stderr(predicates::str::contains(format!(
			"No such directory: {test_dir}/missing"
		)));
}

#[shared_test_runtime]
async fn write_to_a_directory_fails() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	test_utils::create_remote_file_structure_outline(client, resources.dir.clone(), &["Dir/"])
		.await
		.unwrap();

	authenticated_cli_with_args!("touch", &format!("{test_dir}/dir"))
		.failure()
		.stderr(predicates::str::contains(format!(
			"Not a file: {test_dir}/Dir"
		)));
	authenticated_cli_with_args!("write", &format!("{test_dir}/Dir"), "x")
		.failure()
		.stderr(predicates::str::contains(format!(
			"Not a file: {test_dir}/Dir"
		)));
}

#[shared_test_runtime]
async fn touch_on_an_existing_file_keeps_its_content_and_sets_its_modification_date() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	let modified = Utc.with_ymd_and_hms(2020, 1, 2, 3, 4, 5).unwrap();
	let builder = client
		.make_file_builder("a.txt", resources.dir.uuid())
		.unwrap()
		.modified(modified);
	let file = client.upload_file(builder, b"content").await.unwrap();
	let before_touch = Utc::now() - chrono::Duration::minutes(5);

	// a name differing only in case names the same file, as the server compares names
	authenticated_cli_with_args!("touch", &format!("{test_dir}/A.TXT"))
		.success()
		.stdout(predicates::str::contains(format!(
			"Updated the modification date of {test_dir}/a.txt"
		)));

	let Some(NonRootFileType::File(touched)) = client
		.find_item_at_path(&format!("{test_dir}/a.txt"))
		.await
		.unwrap()
	else {
		panic!("Expected a file");
	};
	assert_eq!(touched.uuid(), file.uuid());
	assert!(touched.last_modified().unwrap() > before_touch);
	assert_eq!(
		file_content(client, &format!("{test_dir}/a.txt")).await,
		b"content"
	);
}

#[shared_test_runtime]
async fn touch_creates_an_empty_file() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	let path = format!("{test_dir}/new.txt");

	authenticated_cli_with_args!("touch", &path)
		.success()
		.stdout(predicates::str::contains(format!(
			"Created empty file: {path}"
		)));

	assert_eq!(file_content(client, &path).await, b"");
}

#[test]
fn pwd_prints_the_working_path_without_logging_in() {
	let output = run_logged_out_without_a_terminal(&["pwd"]);

	assert_eq!(output.status.code(), Some(0));
	assert_eq!(String::from_utf8(output.stdout).unwrap(), "/\n");
}

#[shared_test_runtime]
async fn pwd_prints_the_working_path_it_is_given() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let test_dir = format!("/{}", resources.dir.name().unwrap());

	authenticated_cli_with_args!("--working-path", &test_dir, "pwd")
		.success()
		.stdout(format!("{test_dir}\n"));
}

#[shared_test_runtime]
async fn view_json_prints_the_web_drive_url_of_a_files_directory() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	test_utils::create_remote_file_structure_outline(client, resources.dir.clone(), &["sub/a.txt"])
		.await
		.unwrap();
	let Some(NonRootFileType::Dir(sub)) = client
		.find_item_at_path(&format!("{test_dir}/sub"))
		.await
		.unwrap()
	else {
		panic!("Expected a directory");
	};

	let assert = authenticated_cli_with_args!(
		"--json",
		"view",
		"--no-open",
		&format!("{test_dir}/sub/a.txt")
	)
	.success();

	assert_eq!(
		printed_json(&assert),
		serde_json::json!({
			"url": format!(
				"https://app.filen.io/#/drive/{}/{}/{}",
				client.root().uuid(),
				resources.dir.uuid(),
				sub.uuid()
			)
		})
	);
}

/// An executable shell script at `path` with `body` after its shebang line.
#[cfg(unix)]
fn write_script(path: &std::path::Path, body: &str) {
	use std::os::unix::fs::PermissionsExt as _;
	std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
	std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// `edit` of `file`, with `editor` as `$EDITOR`, the temporary files in `tmp_dir`, and `markers`
/// as `$MARKERS` for the editor.
#[cfg(unix)]
async fn spawn_edit(
	file: &str,
	editor: &std::path::Path,
	tmp_dir: &std::path::Path,
	markers: &std::path::Path,
) -> (assert_fs::TempDir, std::process::Child) {
	let (auth_config_dir, auth_config) = test_utils::cli::prepare_cli_auth_config().await;
	let cli = Command::new(env!("CARGO_BIN_EXE_filen-cli"))
		.args([
			"--auth-config-path",
			auth_config.to_str().unwrap(),
			"--skip-update",
			"edit",
			file,
		])
		.env("EDITOR", editor)
		.env_remove("VISUAL")
		.env("TMPDIR", tmp_dir)
		.env("MARKERS", markers)
		.stdin(Stdio::null())
		.stdout(Stdio::piped())
		.stderr(Stdio::piped())
		.spawn()
		.unwrap();
	(auth_config_dir, cli)
}

/// The paths of the files under `dir`, at any depth.
#[cfg(unix)]
fn files_under(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
	let mut files = Vec::new();
	for entry in std::fs::read_dir(dir).unwrap() {
		let path = entry.unwrap().path();
		if path.is_dir() {
			files.extend(files_under(&path));
		} else {
			files.push(path);
		}
	}
	files
}

#[cfg(unix)]
#[shared_test_runtime]
async fn edit_uploads_what_the_editor_changed_and_leaves_no_temporary_files() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	upload(client, &resources.dir, "a.txt", b"original\n").await;
	let local = assert_fs::TempDir::new().unwrap();
	let editor = local.path().join("editor.sh");
	write_script(&editor, "printf 'appended\\n' >> \"$1\"");
	let tmp_dir = local.path().join("tmp");
	std::fs::create_dir(&tmp_dir).unwrap();

	let (_auth, cli) = spawn_edit(
		&format!("{test_dir}/a.txt"),
		&editor,
		&tmp_dir,
		local.path(),
	)
	.await;
	let output = cli.wait_with_output().unwrap();
	let stdout = String::from_utf8_lossy(&output.stdout);

	assert!(
		output.status.success(),
		"stderr:\n{}",
		String::from_utf8_lossy(&output.stderr)
	);
	assert!(
		stdout.contains(&format!("Uploaded your changes to {test_dir}/a.txt")),
		"stdout:\n{stdout}"
	);
	assert_eq!(
		file_content(client, &format!("{test_dir}/a.txt")).await,
		b"original\nappended\n"
	);
	assert_eq!(files_under(&tmp_dir), Vec::<std::path::PathBuf>::new());
}

#[cfg(unix)]
#[shared_test_runtime]
async fn edit_without_changes_uploads_nothing() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	let file = upload(client, &resources.dir, "a.txt", b"original\n").await;
	let local = assert_fs::TempDir::new().unwrap();
	let editor = local.path().join("editor.sh");
	write_script(&editor, "true");
	let tmp_dir = local.path().join("tmp");
	std::fs::create_dir(&tmp_dir).unwrap();

	let (_auth, cli) = spawn_edit(
		&format!("{test_dir}/a.txt"),
		&editor,
		&tmp_dir,
		local.path(),
	)
	.await;
	let output = cli.wait_with_output().unwrap();
	let stdout = String::from_utf8_lossy(&output.stdout);

	assert!(
		output.status.success(),
		"stderr:\n{}",
		String::from_utf8_lossy(&output.stderr)
	);
	assert!(
		stdout.contains(&format!("No changes to {test_dir}/a.txt")),
		"stdout:\n{stdout}"
	);
	let Some(NonRootFileType::File(current)) = client
		.find_item_at_path(&format!("{test_dir}/a.txt"))
		.await
		.unwrap()
	else {
		panic!("Expected a file");
	};
	assert_eq!(current.uuid(), file.uuid());
	assert_eq!(files_under(&tmp_dir), Vec::<std::path::PathBuf>::new());
}

#[cfg(unix)]
#[shared_test_runtime]
async fn edit_of_a_file_changed_meanwhile_keeps_the_changes_locally() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	upload(client, &resources.dir, "a.txt", b"original\n").await;
	let local = assert_fs::TempDir::new().unwrap();
	let editor = local.path().join("editor.sh");
	// edits, then waits (at most 2 minutes) until the test changed the file in the drive
	write_script(
		&editor,
		"printf 'mine\\n' >> \"$1\"\n\
		 touch \"$MARKERS/started\"\n\
		 i=0\n\
		 while [ ! -f \"$MARKERS/go\" ] && [ $i -lt 1200 ]; do sleep 0.1; i=$((i+1)); done",
	);
	let tmp_dir = local.path().join("tmp");
	std::fs::create_dir(&tmp_dir).unwrap();

	let (_auth, mut cli) = spawn_edit(
		&format!("{test_dir}/a.txt"),
		&editor,
		&tmp_dir,
		local.path(),
	)
	.await;
	let deadline = Instant::now() + Duration::from_secs(120);
	while !local.path().join("started").exists() {
		assert!(
			Instant::now() < deadline && cli.try_wait().unwrap().is_none(),
			"the editor never started"
		);
		tokio::time::sleep(Duration::from_millis(100)).await;
	}
	upload(client, &resources.dir, "a.txt", b"theirs\n").await;
	std::fs::write(local.path().join("go"), b"").unwrap();
	let output = cli.wait_with_output().unwrap();
	let stderr = String::from_utf8_lossy(&output.stderr);

	assert_eq!(output.status.code(), Some(1), "stderr:\n{stderr}");
	assert!(
		stderr.contains("Your changes were not uploaded and are kept at ")
			&& stderr.contains(&format!(
				"{test_dir}/a.txt changed in the drive while you edited it"
			)),
		"stderr:\n{stderr}"
	);
	assert_eq!(
		file_content(client, &format!("{test_dir}/a.txt")).await,
		b"theirs\n"
	);
	let kept = files_under(&tmp_dir);
	assert_eq!(kept.len(), 1, "{kept:?}");
	assert_eq!(kept[0].file_name().unwrap(), "a.txt");
	assert_eq!(std::fs::read(&kept[0]).unwrap(), b"original\nmine\n");
}

/// Runs `search` with `args` in `test_dir`. The CLI has a config directory of its own, so its
/// cache starts empty and the search waits for a resync of the test directory.
async fn search_in(test_dir: &str, args: &[&str]) -> assert_cmd::assert::Assert {
	let mut cli_args = vec!["--working-path", test_dir, "search"];
	cli_args.extend_from_slice(args);
	run_authenticated_cli_with_args(&mut cargo_bin_cmd!("filen-cli"), &cli_args).await
}

#[shared_test_runtime]
async fn search_with_a_limit_below_the_matches_warns_how_many_it_shows() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	test_utils::create_remote_file_structure_outline(
		client,
		resources.dir.clone(),
		&["needle-a.txt", "sub/needle-b.txt", "other.txt"],
	)
	.await
	.unwrap();

	let assert = search_in(&test_dir, &["needle", "--limit", "1"])
		.await
		.success();

	let stdout = stdout_of(&assert);
	assert_eq!(stdout.lines().count(), 1, "stdout:\n{stdout}");
	let stderr = console::strip_ansi_codes(&stderr_of(&assert)).into_owned();
	assert!(
		stderr.contains("Showing 1 of 2 results. Use --limit to show more"),
		"stderr:\n{stderr}"
	);
	assert!(
		!stderr.contains("did not finish syncing"),
		"stderr:\n{stderr}"
	);
}

#[shared_test_runtime]
async fn search_prints_the_full_path_of_each_item_it_finds() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	test_utils::create_remote_file_structure_outline(
		client,
		resources.dir.clone(),
		&["Needle/", "sub/a-needle.txt", "other.txt"],
	)
	.await
	.unwrap();

	search_in(&test_dir, &["needle"])
		.await
		.success()
		.stdout(format!("{test_dir}/Needle\n{test_dir}/sub/a-needle.txt\n"));
}

#[shared_test_runtime]
async fn search_json_gives_each_items_path_type_size_and_uuid() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	let file = upload(client, &resources.dir, "needle.txt", b"content").await;

	let assert = search_in(&test_dir, &["--json", "needle"]).await.success();

	assert_eq!(
		printed_json(&assert),
		serde_json::json!({
			"results": [{
				"path": format!("{test_dir}/needle.txt"),
				"type": "file",
				"size": 7,
				"uuid": file.uuid().to_string(),
			}],
			"total": 1,
			"complete": true,
		})
	);
}

#[shared_test_runtime]
async fn search_of_type_dir_leaves_files_out() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	test_utils::create_remote_file_structure_outline(
		client,
		resources.dir.clone(),
		&["needle-dir/", "needle.txt"],
	)
	.await
	.unwrap();

	search_in(&test_dir, &["needle", "--type", "dir"])
		.await
		.success()
		.stdout(format!("{test_dir}/needle-dir\n"));
}

#[shared_test_runtime]
async fn search_with_no_recursive_leaves_out_items_in_subdirectories() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	test_utils::create_remote_file_structure_outline(
		client,
		resources.dir.clone(),
		&["needle-dir/", "needle.txt", "sub/needle-deep.txt"],
	)
	.await
	.unwrap();

	search_in(&test_dir, &["needle", "--no-recursive"])
		.await
		.success()
		.stdout(format!("{test_dir}/needle-dir\n{test_dir}/needle.txt\n"));
}

/// A command that took the drive lock releases it before the CLI exits, so a search right after
/// it does not wait for the lock to expire on the server, which outlasts the syncs that did not
/// converge a search waits for.
#[shared_test_runtime]
async fn search_right_after_a_command_that_took_the_drive_lock_is_complete() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	authenticated_cli_with_args!("mkdir", &format!("{test_dir}/needle")).success();
	let Some(NonRootFileType::Dir(created)) = resources
		.client
		.find_item_at_path(&format!("{test_dir}/needle"))
		.await
		.unwrap()
	else {
		panic!("Expected a directory");
	};

	let assert = search_in(&test_dir, &["--json", "needle"]).await.success();

	assert_eq!(
		printed_json(&assert),
		serde_json::json!({
			"results": [{
				"path": format!("{test_dir}/needle"),
				"type": "directory",
				"uuid": created.uuid().to_string(),
			}],
			"total": 1,
			"complete": true,
		})
	);
}

/// The printed `versions --json` of the file at `path`.
async fn versions_of(path: &str) -> serde_json::Value {
	printed_json(&authenticated_cli_with_args!("versions", path, "--json").success())
}

#[shared_test_runtime]
async fn versions_lists_restores_and_deletes_the_versions_of_a_file() {
	let resources = test_utils::RESOURCES.get_resources().await;
	// A same-name upload keeps the old file as a version (same stable id) only with versioning on.
	with_versioning(&resources.client, true, async {
		let client = &resources.client;
		let path = format!("/{}/a.txt", resources.dir.name().unwrap());
		let old = upload(client, &resources.dir, "a.txt", b"old").await;
		let new = upload(client, &resources.dir, "a.txt", b"newer").await;

		let versions = versions_of(&path).await;
		// the upload dates are the server's, so only their order is known
		assert!(versions[0]["timestamp"].as_str() >= versions[1]["timestamp"].as_str());
		let listed = versions
			.as_array()
			.unwrap()
			.iter()
			.map(|version| {
				(
					version["uuid"].clone(),
					version["size"].clone(),
					version["current"].clone(),
				)
			})
			.collect::<Vec<_>>();
		assert_eq!(
			listed,
			[
				(new.uuid().to_string().into(), 5.into(), true.into()),
				(old.uuid().to_string().into(), 3.into(), false.into()),
			]
		);

		authenticated_cli_with_args!("versions", &path, "--restore", &old.uuid().to_string())
			.success()
			.stdout(predicates::str::contains(format!(
				"Restored the version of {path} from "
			)));
		assert_eq!(file_content(client, &path).await, b"old");

		let versions = versions_of(&path).await;
		let versions = versions.as_array().unwrap();
		assert_eq!(versions.len(), 2, "{versions:?}");
		let current = versions
			.iter()
			.find(|version| version["current"] == true)
			.unwrap();
		let other = versions
			.iter()
			.find(|version| version["current"] == false)
			.unwrap();
		assert_eq!(current["size"], 3);
		assert_eq!(other["size"], 5);

		let current_uuid = current["uuid"].as_str().unwrap();
		authenticated_cli_with_args!("versions", &path, "--delete", current_uuid, "--yes")
			.failure()
			.stderr(predicates::str::contains(format!(
				"Cannot delete {current_uuid}, the current version of {path}"
			)));
		authenticated_cli_with_args!(
			"versions",
			&path,
			"--delete",
			other["uuid"].as_str().unwrap(),
			"--yes"
		)
		.success()
		.stdout(predicates::str::contains(format!(
			"Permanently deleted the version of {path} from "
		)));

		let versions = versions_of(&path).await;
		assert_eq!(versions.as_array().unwrap().len(), 1, "{versions}");
		assert_eq!(versions[0]["uuid"], current_uuid);
		assert_eq!(file_content(client, &path).await, b"old");
	})
	.await;
}

#[test]
fn versions_delete_without_yes_asks_for_it_before_logging_in() {
	let output = run_logged_out_without_a_terminal(&[
		"versions",
		"/a.txt",
		"--delete",
		"00000000-0000-0000-0000-000000000001",
	]);
	assert_eq!(output.status.code(), Some(2));
	assert!(
		String::from_utf8_lossy(&output.stderr)
			.contains("Cannot ask \"Permanently delete a version of /a.txt?\""),
		"{output:?}"
	);
}

#[shared_test_runtime]
async fn color_sets_a_directorys_color_which_stat_and_ls_show() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	let dir = client
		.create_dir(&(&resources.dir).into(), "docs")
		.await
		.unwrap();
	let path = format!("{test_dir}/docs");

	authenticated_cli_with_args!("color", &path, "red")
		.success()
		.stdout(format!("✔ Set the color of {path} to red\n"));
	let stat = printed_json(&authenticated_cli_with_args!("stat", &path, "--json").success());
	assert_eq!(stat["color"], "red");
	authenticated_cli_with_args!("stat", &path)
		.success()
		.stdout(predicates::str::contains(" Color red\n"));

	authenticated_cli_with_args!("color", &path, "#85bcff").success();
	let listing = printed_json(&authenticated_cli_with_args!("ls", &test_dir, "--json").success());
	assert_eq!(
		listed(&listing, &dir.uuid().to_string())["color"],
		"#85bcff"
	);
	let assert = authenticated_cli_with_args!("ls", "-l", &test_dir).success();
	let stdout = stdout_of(&assert);
	assert!(stdout.trim_end().ends_with("  docs [#85bcff]"), "{stdout}");
}

#[shared_test_runtime]
async fn color_refuses_a_color_the_apps_cannot_show() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let test_dir = format!("/{}", resources.dir.name().unwrap());

	authenticated_cli_with_args!("color", &test_dir, "pink")
		.code(2)
		.stderr(predicates::str::contains(
			"use one of default, blue, green, purple, red, gray, or a hex color like #85bcff",
		));
}

/// Fills `parent` with a small nested tree: `a.txt`, and `docs` holding `b.txt` and `old`, which
/// holds `file10.txt` and `file2.txt`. The files' sizes add up to 22 bytes, 15 of them in `docs`.
async fn nested_tree(client: &Client, parent: &RemoteDirectory) {
	let docs = client.create_dir(&parent.into(), "docs").await.unwrap();
	let old = client.create_dir(&(&docs).into(), "old").await.unwrap();
	upload(client, parent, "a.txt", b"content").await;
	upload(client, &docs, "b.txt", b"bbb").await;
	upload(client, &old, "file10.txt", b"0123456789").await;
	upload(client, &old, "file2.txt", b"22").await;
}

#[shared_test_runtime]
async fn ls_recursive_prints_every_path_below_the_directory() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	nested_tree(&resources.client, &resources.dir).await;

	authenticated_cli_with_args!("ls", "-R", &test_dir)
		.success()
		.stdout("docs\ndocs/old\ndocs/old/file2.txt\ndocs/old/file10.txt\ndocs/b.txt\na.txt\n");

	let listing =
		printed_json(&authenticated_cli_with_args!("ls", "-R", &test_dir, "--json").success());
	let paths = listing
		.as_array()
		.unwrap()
		.iter()
		.map(|item| item["path"].as_str().unwrap())
		.collect::<Vec<&str>>();
	assert_eq!(
		paths,
		[
			"docs",
			"docs/old",
			"docs/old/file2.txt",
			"docs/old/file10.txt",
			"docs/b.txt",
			"a.txt"
		]
	);
	assert_eq!(listing[3]["name"], "file10.txt");
	assert_eq!(listing[3]["type"], "file");
	assert_eq!(listing[3]["size"], 10);
}

#[shared_test_runtime]
async fn tree_draws_everything_below_the_directory() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	nested_tree(&resources.client, &resources.dir).await;

	authenticated_cli_with_args!("tree", &test_dir)
		.success()
		.stdout(format!(
			"{test_dir}\n├── docs\n│   ├── old\n│   │   ├── file2.txt\n│   │   └── file10.txt\n│   \
			 └── b.txt\n└── a.txt\n\n2 directories, 4 files\n"
		));
}

#[shared_test_runtime]
async fn du_sums_the_sizes_of_the_files_below_each_item() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	nested_tree(&resources.client, &resources.dir).await;

	authenticated_cli_with_args!("du", &test_dir)
		.success()
		.stdout(format!("15 B  docs\n 7 B  a.txt\n22 B  {test_dir}\n"));
	authenticated_cli_with_args!("du", "-s", &test_dir)
		.success()
		.stdout(format!("22 B  {test_dir}\n"));
	assert_eq!(
		printed_json(&authenticated_cli_with_args!("du", &test_dir, "--json").success()),
		serde_json::json!({
			"path": test_dir,
			"size": 22,
			"items": [
				{ "name": "docs", "type": "directory", "size": 15 },
				{ "name": "a.txt", "type": "file", "size": 7 },
			],
		})
	);
}

#[shared_test_runtime]
async fn commands_find_files_and_directories_named_by_uuid() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	let dir = client
		.create_dir(&(&resources.dir).into(), "docs")
		.await
		.unwrap();
	let file = upload(client, &dir, "a.txt", b"content").await;
	let dir_operand = format!("uuid:{}", dir.uuid());
	let file_operand = format!("uuid:{}", file.uuid());

	authenticated_cli_with_args!("cat", &file_operand)
		.success()
		.stdout("content");
	authenticated_cli_with_args!("ls", &dir_operand)
		.success()
		.stdout("a.txt\n");
	authenticated_cli_with_args!("cat", &dir_operand)
		.failure()
		.stderr(predicates::str::contains(format!(
			"Not a file: {dir_operand}"
		)));
	// the working path is the directory's path
	authenticated_cli_with_args!("--working-path", &dir_operand, "pwd")
		.success()
		.stdout(format!("{test_dir}/docs\n"));
	authenticated_cli_with_args!("rm", &file_operand)
		.success()
		.stdout(predicates::str::contains(format!(
			"Trashed file: {file_operand}"
		)));
	assert!(!exists(client, &format!("{test_dir}/docs/a.txt")).await);
}

#[shared_test_runtime]
async fn mv_moves_an_item_named_by_uuid_into_a_directory_named_by_uuid() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	let dir = client
		.create_dir(&(&resources.dir).into(), "docs")
		.await
		.unwrap();
	let file = upload(client, &resources.dir, "a.txt", b"content").await;

	authenticated_cli_with_args!(
		"mv",
		&format!("uuid:{}", file.uuid()),
		&format!("uuid:{}", dir.uuid())
	)
	.success()
	.stdout(predicates::str::contains(format!(
		"Moved {test_dir}/a.txt to {test_dir}/docs/a.txt"
	)));

	assert_eq!(
		file_content(client, &format!("{test_dir}/docs/a.txt")).await,
		b"content"
	);
}

#[shared_test_runtime]
async fn write_touch_and_mkdir_take_items_named_by_uuid() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	let dir = client
		.create_dir(&(&resources.dir).into(), "docs")
		.await
		.unwrap();
	let file = upload(client, &dir, "a.txt", b"content").await;
	let dir_operand = format!("uuid:{}", dir.uuid());
	let file_operand = format!("uuid:{}", file.uuid());

	authenticated_cli_with_args!("write", &file_operand, "new", "content")
		.success()
		.stdout(predicates::str::contains(format!(
			"Wrote to {test_dir}/docs/a.txt"
		)));
	assert_eq!(
		file_content(client, &format!("{test_dir}/docs/a.txt")).await,
		b"new content"
	);
	// writing made a new version, which has a UUID of its own
	let current = format!(
		"uuid:{}",
		client
			.find_item_at_path(&format!("{test_dir}/docs/a.txt"))
			.await
			.unwrap()
			.unwrap()
			.uuid()
	);
	authenticated_cli_with_args!("touch", &current)
		.success()
		.stdout(predicates::str::contains(format!(
			"Updated the modification date of {test_dir}/docs/a.txt"
		)));
	authenticated_cli_with_args!("write", &dir_operand, "x")
		.failure()
		.stderr(predicates::str::contains(format!(
			"Not a file: {dir_operand}"
		)));
	authenticated_cli_with_args!("mkdir", &dir_operand)
		.success()
		.stdout(predicates::str::contains(format!(
			"Directory already exists: {test_dir}/docs"
		)));
	authenticated_cli_with_args!("mkdir", &current)
		.failure()
		.stderr(predicates::str::contains(format!(
			"Not a directory: {test_dir}/docs/a.txt"
		)));
}

#[shared_test_runtime]
async fn a_uuid_no_item_has_is_not_found() {
	let uuid = "00000000-0000-4000-8000-0000000f5c33";

	authenticated_cli_with_args!("stat", &format!("uuid:{uuid}"))
		.failure()
		.stderr(predicates::str::contains(format!(
			"No item with UUID {uuid}"
		)));
}

#[shared_test_runtime]
async fn a_trashed_item_named_by_uuid_is_not_in_the_drive() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let _trash_lock = lock_trash(client).await;
	let file = trashed_file(client, &resources.dir, "a", "a.txt").await;
	let operand = format!("uuid:{}", file.uuid());

	authenticated_cli_with_args!("stat", &operand)
		.failure()
		.stderr(predicates::str::contains(format!(
			"{operand} is in the trash: restore it with trash-restore {operand}"
		)));

	client.delete_file_permanently(file).await.unwrap();
}

/// How long the server may go on reporting the items in a directory as not trashed after it
/// answered trashing the directory. It marks them only afterwards, usually within a fraction of a
/// second. An item still not marked after a minute is taken as one the server does not mark.
const TRASHED_CONTENTS_SETTLE: Duration = Duration::from_secs(60);

/// The longest pause between two looks at the items in [`wait_until_contents_trashed`], which
/// starts at 100 ms, to catch the usual lag, and doubles up to this.
const TRASHED_CONTENTS_MAX_POLL: Duration = Duration::from_secs(2);

/// Waits until the server reports both `dir` and `file`, which are in a directory that was
/// trashed, as trashed themselves, and fails when it does not within [`TRASHED_CONTENTS_SETTLE`].
async fn wait_until_contents_trashed(client: &Client, dir: &RemoteDirectory, file: &RemoteFile) {
	let start = tokio::time::Instant::now();
	let deadline = start + TRASHED_CONTENTS_SETTLE;
	let mut pause = Duration::from_millis(100);
	loop {
		let found_dir = client.get_dir(dir.uuid()).await.unwrap();
		let dir_trashed = matches!(found_dir.parent(), ParentUuid::Trash(_));
		let file_trashed = client.get_file_with_info(file.uuid()).await.unwrap().trash;
		if dir_trashed && file_trashed {
			eprintln!("trashed contents showed after {:.1?}", start.elapsed());
			return;
		}
		assert!(
			tokio::time::Instant::now() < deadline,
			"the contents of a trashed directory are still not trashed {:.1?} after it was \
			 (directory trashed: {dir_trashed}, file trashed: {file_trashed}, budget \
			 {TRASHED_CONTENTS_SETTLE:?})",
			start.elapsed()
		);
		tokio::time::sleep(pause).await;
		pause = (pause * 2).min(TRASHED_CONTENTS_MAX_POLL);
	}
}

#[shared_test_runtime]
async fn items_in_a_trashed_directory_named_by_uuid_are_not_in_the_drive() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let _trash_lock = lock_trash(client).await;
	let mut trashed = client
		.create_dir(&(&resources.dir).into(), "trashed")
		.await
		.unwrap();
	let sub = client.create_dir(&(&trashed).into(), "sub").await.unwrap();
	let file = upload(client, &sub, "a.txt", b"in the trash").await;
	client.trash_dir(&mut trashed).await.unwrap();
	// the server reports the items in a trashed directory as trashed themselves, at any depth, but
	// not yet when it answers the request
	wait_until_contents_trashed(client, &sub, &file).await;

	for (command, uuid) in [("ls", sub.uuid()), ("cat", file.uuid())] {
		let operand = format!("uuid:{uuid}");
		authenticated_cli_with_args!(command, &operand)
			.failure()
			.stderr(predicates::str::contains(format!(
				"{operand} is in the trash: restore it with trash-restore {operand}"
			)));
	}

	client.delete_dir_permanently(trashed).await.unwrap();
}

#[shared_test_runtime]
async fn an_earlier_version_named_by_uuid_is_not_in_the_drive() {
	let resources = test_utils::RESOURCES.get_resources().await;
	// A same-name upload keeps the old file as a version only with versioning on; with it off the
	// old file goes to the trash and the CLI names that instead.
	with_versioning(&resources.client, true, async {
		let client = &resources.client;
		let first = upload(client, &resources.dir, "a.txt", b"first").await;
		upload(client, &resources.dir, "a.txt", b"second").await;
		let operand = format!("uuid:{}", first.uuid());

		authenticated_cli_with_args!("cat", &operand)
			.failure()
			.stderr(predicates::str::contains(format!(
				"{operand} is an earlier version of a file, which `versions` lists"
			)));
	})
	.await;
}

#[shared_test_runtime]
async fn rm_deletes_every_item_it_is_given_and_every_item_a_glob_matches() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	test_utils::create_remote_file_structure_outline(
		client,
		resources.dir.clone(),
		&["a.txt", "b.txt", "c.md", "d.md", "docs/"],
	)
	.await
	.unwrap();

	authenticated_cli_with_args!(
		"rm",
		"-p",
		"--yes",
		&format!("{test_dir}/*.txt"),
		&format!("{test_dir}/c.md"),
		&format!("{test_dir}/docs")
	)
	.success()
	.stdout(format!(
		"✔ Permanently deleted file: {test_dir}/a.txt\n✔ Permanently deleted file: \
		 {test_dir}/b.txt\n✔ Permanently deleted file: {test_dir}/c.md\n✔ Permanently deleted \
		 directory: {test_dir}/docs\n"
	));

	for gone in ["a.txt", "b.txt", "c.md", "docs"] {
		assert!(
			!exists(client, &format!("{test_dir}/{gone}")).await,
			"{gone}"
		);
	}
	assert!(exists(client, &format!("{test_dir}/d.md")).await);
}

#[shared_test_runtime]
async fn rm_goes_on_past_an_item_it_cannot_find_and_fails_at_the_end() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	test_utils::create_remote_file_structure_outline(client, resources.dir.clone(), &["a.txt"])
		.await
		.unwrap();

	let assert = authenticated_cli_with_args!(
		"rm",
		"-p",
		"--yes",
		&format!("{test_dir}/missing.txt"),
		&format!("{test_dir}/*.zip"),
		&format!("{test_dir}/a.txt")
	)
	.failure();

	assert_eq!(assert.get_output().status.code(), Some(1));
	let stderr = console::strip_ansi_codes(&stderr_of(&assert)).into_owned();
	// in the order the CLI met them, among its log lines
	let failures = stderr
		.lines()
		.filter(|line| line.starts_with('✘'))
		.collect::<Vec<&str>>();
	assert_eq!(
		failures,
		[
			format!("✘ No such file or directory: {test_dir}/missing.txt"),
			format!("✘ No file or directory matches {test_dir}/*.zip"),
			"✘ 2 of 3 items could not be permanently deleted".to_owned(),
		],
		"{stderr}"
	);
	assert!(!exists(client, &format!("{test_dir}/a.txt")).await);
}

#[shared_test_runtime]
async fn an_item_named_like_a_glob_is_taken_as_it_is() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	// the glob a[1].txt matches a1.txt too, and names can hold no '*' or '?'
	upload(client, &resources.dir, "a[1].txt", b"literal").await;
	upload(client, &resources.dir, "a1.txt", b"matched").await;

	authenticated_cli_with_args!("cat", &format!("{test_dir}/a[1].txt"))
		.success()
		.stdout("literal");
	authenticated_cli_with_args!("cat", &format!("{test_dir}/a?.txt"))
		.success()
		.stdout("matched");
}

#[shared_test_runtime]
async fn cat_prints_several_files_one_after_the_other() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	upload(client, &resources.dir, "b.txt", b"second\n").await;
	upload(client, &resources.dir, "a.txt", b"first\n").await;

	authenticated_cli_with_args!(
		"cat",
		&format!("{test_dir}/b.txt"),
		&format!("{test_dir}/a.txt")
	)
	.success()
	.stdout("second\nfirst\n");
	// a glob's files in the order a listing has them
	authenticated_cli_with_args!("cat", &format!("{test_dir}/*.txt"))
		.success()
		.stdout("first\nsecond\n");
	let assert =
		authenticated_cli_with_args!("cat", &format!("{test_dir}/*.txt"), "--json").success();
	assert_eq!(
		printed_json(&assert),
		serde_json::json!({ "text": "first\nsecond\n" })
	);
}

#[shared_test_runtime]
async fn mv_moves_several_sources_into_a_directory() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	test_utils::create_remote_file_structure_outline(
		client,
		resources.dir.clone(),
		&["a.txt", "b.txt", "c.md", "docs/"],
	)
	.await
	.unwrap();

	authenticated_cli_with_args!(
		"mv",
		&format!("{test_dir}/*.txt"),
		&format!("{test_dir}/c.md"),
		&format!("{test_dir}/docs")
	)
	.success();

	for moved in ["a.txt", "b.txt", "c.md"] {
		assert!(
			exists(client, &format!("{test_dir}/docs/{moved}")).await,
			"{moved}"
		);
		assert!(
			!exists(client, &format!("{test_dir}/{moved}")).await,
			"{moved}"
		);
	}
}

#[shared_test_runtime]
async fn mv_of_several_sources_to_a_missing_directory_moves_nothing() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	test_utils::create_remote_file_structure_outline(
		client,
		resources.dir.clone(),
		&["a.txt", "b.txt"],
	)
	.await
	.unwrap();

	authenticated_cli_with_args!(
		"mv",
		&format!("{test_dir}/a.txt"),
		&format!("{test_dir}/b.txt"),
		&format!("{test_dir}/c")
	)
	.failure()
	.stderr(predicates::str::contains(format!(
		"No such destination directory: {test_dir}/c"
	)));

	assert!(exists(client, &format!("{test_dir}/a.txt")).await);
	assert!(exists(client, &format!("{test_dir}/b.txt")).await);
	assert!(!exists(client, &format!("{test_dir}/c")).await);
}

#[shared_test_runtime]
async fn cp_copies_every_file_a_glob_matches_into_a_directory() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	let dest = client
		.create_dir(&(&resources.dir).into(), "dest")
		.await
		.unwrap();
	upload(client, &resources.dir, "a.txt", b"a").await;
	upload(client, &resources.dir, "b.txt", b"b").await;
	upload(client, &resources.dir, "c.md", b"c").await;

	authenticated_cli_with_args!(
		"cp",
		&format!("{test_dir}/*.txt"),
		&format!("{test_dir}/dest")
	)
	.success();

	assert_eq!(
		file_content(client, &format!("{test_dir}/dest/a.txt")).await,
		b"a"
	);
	assert_eq!(
		file_content(client, &format!("{test_dir}/dest/b.txt")).await,
		b"b"
	);
	let (_, files) = client
		.list_dir(&(&dest).into(), None::<&fn(u64, Option<u64>)>)
		.await
		.unwrap();
	assert_eq!(files.len(), 2);
	assert!(exists(client, &format!("{test_dir}/a.txt")).await);
}

#[shared_test_runtime]
async fn favorite_favorites_every_item_it_is_given() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	let a = upload(client, &resources.dir, "a.txt", b"a").await;
	let b = upload(client, &resources.dir, "b.txt", b"b").await;

	authenticated_cli_with_args!("favorite", &format!("{test_dir}/*.txt"))
		.success()
		.stdout(format!(
			"✔ Favorited file: {test_dir}/a.txt\n✔ Favorited file: {test_dir}/b.txt\n"
		));
	let favorited = |uuid| async move { client.get_file(uuid).await.unwrap().favorited() };
	assert!(favorited(a.uuid()).await);
	assert!(favorited(b.uuid()).await);

	authenticated_cli_with_args!(
		"unfavorite",
		&format!("{test_dir}/a.txt"),
		&format!("{test_dir}/b.txt")
	)
	.success();
	assert!(!favorited(a.uuid()).await);
	assert!(!favorited(b.uuid()).await);
}

#[shared_test_runtime]
async fn list_favorites_prints_the_path_of_each_favorited_item() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	let mut file = upload(client, &resources.dir, "a.txt", b"content").await;
	client.set_file_favorite(&mut file, true).await.unwrap();

	let assert = authenticated_cli_with_args!("list-favorites").success();
	// the favorites are the whole account's, so the test looks at its own file only
	client.set_file_favorite(&mut file, false).await.unwrap();
	let stdout = stdout_of(&assert);
	assert!(
		stdout
			.lines()
			.any(|line| line == format!("{test_dir}/a.txt")),
		"{stdout}"
	);
}

#[shared_test_runtime]
async fn list_recents_prints_the_path_of_each_recent_item() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	upload(client, &resources.dir, "a.txt", b"content").await;

	let assert = authenticated_cli_with_args!("list-recents").success();
	let stdout = stdout_of(&assert);
	assert!(
		stdout
			.lines()
			.any(|line| line == format!("{test_dir}/a.txt")),
		"{stdout}"
	);
}

#[shared_test_runtime]
async fn stat_json_prints_a_files_and_a_directorys_keys() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	let dir = client
		.create_dir(&(&resources.dir).into(), "docs")
		.await
		.unwrap();
	let file = upload(client, &dir, "a.txt", b"content").await;

	let assert =
		authenticated_cli_with_args!("stat", &format!("{test_dir}/docs/a.txt"), "--json").success();
	assert_eq!(
		printed_json(&assert),
		serde_json::json!({
			"name": "a.txt",
			"type": "file",
			"size": 7,
			"modified": file.last_modified(),
			"created": file.created(),
			"uuid": file.uuid().to_string(),
		})
	);
	let assert =
		authenticated_cli_with_args!("stat", &format!("{test_dir}/docs"), "--json").success();
	let stat = printed_json(&assert);
	let mut keys = stat
		.as_object()
		.unwrap()
		.keys()
		.map(String::as_str)
		.collect::<Vec<&str>>();
	keys.sort_unstable();
	assert_eq!(
		keys,
		[
			"color",
			"created",
			"directories",
			"files",
			"name",
			"size",
			"type",
			"uuid"
		]
	);
	assert_eq!(stat["name"], "docs");
	assert_eq!(stat["type"], "directory");
	assert_eq!(stat["color"], "default");
	assert_eq!(stat["uuid"], dir.uuid().to_string());
}

#[shared_test_runtime]
async fn mv_refuses_to_move_a_directory_into_itself() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	test_utils::create_remote_file_structure_outline(
		client,
		resources.dir.clone(),
		&["docs/", "docs/sub/"],
	)
	.await
	.unwrap();

	authenticated_cli_with_args!(
		"mv",
		&format!("{test_dir}/docs"),
		&format!("{test_dir}/docs/sub")
	)
	.failure()
	.stderr(predicates::str::contains(format!(
		"Cannot move {test_dir}/docs into itself: {test_dir}/docs/sub/docs"
	)));

	assert!(exists(client, &format!("{test_dir}/docs/sub")).await);
	assert!(!exists(client, &format!("{test_dir}/docs/sub/docs")).await);
}

#[shared_test_runtime]
async fn rm_cp_and_mv_refuse_the_root_directory() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let test_dir = format!("/{}", resources.dir.name().unwrap());

	authenticated_cli_with_args!("rm", "/")
		.failure()
		.stderr(predicates::str::contains("Cannot delete root directory"));
	authenticated_cli_with_args!("rm", "-p", "--yes", "/")
		.failure()
		.stderr(predicates::str::contains("Cannot delete root directory"));
	authenticated_cli_with_args!("cp", "/", &test_dir)
		.failure()
		.stderr(predicates::str::contains("Cannot copy root directory"));
	authenticated_cli_with_args!("mv", "/", &test_dir)
		.failure()
		.stderr(predicates::str::contains("Cannot move root directory"));
}

/// A directory `sub` in a directory in `parent` whose name cannot be decrypted, so that no path
/// leads to `sub` or to anything in it. Returns that directory and `sub`.
async fn directory_without_a_path(
	client: &Client,
	parent: &RemoteDirectory,
) -> (RemoteDirectory, RemoteDirectory) {
	let hidden = client
		.create_malformed_dir(&parent.into(), "hidden", "not metadata")
		.await
		.unwrap();
	let hidden = client.get_dir(hidden).await.unwrap();
	let sub = client.create_dir(&(&hidden).into(), "sub").await.unwrap();
	(hidden, sub)
}

/// The names of the files in `dir`, sorted.
async fn file_names_in(client: &Client, dir: &RemoteDirectory) -> Vec<String> {
	let (_, files) = client
		.list_dir::<_, Normal>(&dir.into(), None::<&fn(u64, Option<u64>)>)
		.await
		.unwrap();
	let mut names = files
		.iter()
		.map(|file| file.name().unwrap().to_owned())
		.collect::<Vec<_>>();
	names.sort();
	names
}

#[shared_test_runtime]
async fn write_and_touch_replace_a_file_without_a_path_named_by_uuid() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let (_, sub) = directory_without_a_path(client, &resources.dir).await;
	let file = upload(client, &sub, "a.txt", b"original").await;
	let operand = format!("uuid:{}", file.uuid());

	authenticated_cli_with_args!("write", &operand, "new", "content")
		.success()
		.stdout(predicates::str::contains(format!("Wrote to {operand}")));

	let (_, files) = client
		.list_dir::<_, Normal>(&(&sub).into(), None::<&fn(u64, Option<u64>)>)
		.await
		.unwrap();
	let [written] = files.as_slice() else {
		panic!("Expected one file, got {}", files.len());
	};
	assert_eq!(written.name(), Some("a.txt"));
	assert_eq!(client.download_file(written).await.unwrap(), b"new content");
	// writing made a new version, which has a UUID of its own
	let written = format!("uuid:{}", written.uuid());
	authenticated_cli_with_args!("touch", &written)
		.success()
		.stdout(predicates::str::contains(format!(
			"Updated the modification date of {written}"
		)));
}

#[shared_test_runtime]
async fn a_working_path_without_a_path_is_refused() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let (_, sub) = directory_without_a_path(client, &resources.dir).await;
	let operand = format!("uuid:{}", sub.uuid());

	authenticated_cli_with_args!("ls", "--working-path", &operand)
		.failure()
		.stderr(predicates::str::contains(format!(
			"{operand} has no path, as its name or the name of a directory above it cannot be \
			 decrypted"
		)));
}

#[shared_test_runtime]
async fn view_of_an_item_without_a_path_gives_the_url_of_its_directory() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let (hidden, sub) = directory_without_a_path(client, &resources.dir).await;
	let file = upload(client, &sub, "a.txt", b"content").await;

	let assert = authenticated_cli_with_args!(
		"--json",
		"view",
		"--no-open",
		&format!("uuid:{}", file.uuid())
	)
	.success();

	assert_eq!(
		printed_json(&assert),
		serde_json::json!({
			"url": format!(
				"https://app.filen.io/#/drive/{}/{}/{}/{}",
				client.root().uuid(),
				resources.dir.uuid(),
				hidden.uuid(),
				sub.uuid()
			)
		})
	);
}

#[shared_test_runtime]
async fn mv_moves_an_item_into_a_directory_without_a_path() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	let (_, sub) = directory_without_a_path(client, &resources.dir).await;
	upload(client, &resources.dir, "a.txt", b"content").await;

	authenticated_cli_with_args!(
		"mv",
		&format!("{test_dir}/a.txt"),
		&format!("uuid:{}", sub.uuid())
	)
	.success()
	.stdout(predicates::str::contains(format!(
		"Moved {test_dir}/a.txt to a.txt in uuid:{}",
		sub.uuid()
	)));

	assert_eq!(file_names_in(client, &sub).await, ["a.txt"]);
	assert!(!exists(client, &format!("{test_dir}/a.txt")).await);
}

#[shared_test_runtime]
async fn cp_copies_an_item_into_a_directory_without_a_path() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	let (_, sub) = directory_without_a_path(client, &resources.dir).await;
	upload(client, &resources.dir, "a.txt", b"content").await;

	authenticated_cli_with_args!(
		"cp",
		&format!("{test_dir}/a.txt"),
		&format!("uuid:{}", sub.uuid())
	)
	.success()
	.stdout(predicates::str::contains(format!(
		"Copied {test_dir}/a.txt to a.txt in uuid:{}",
		sub.uuid()
	)));

	assert_eq!(file_names_in(client, &sub).await, ["a.txt"]);
	assert_eq!(
		file_content(client, &format!("{test_dir}/a.txt")).await,
		b"content"
	);
}

#[shared_test_runtime]
async fn mv_refuses_to_move_a_directory_into_a_directory_without_a_path_below_it() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let (hidden, sub) = directory_without_a_path(client, &resources.dir).await;
	let inner = client.create_dir(&(&sub).into(), "inner").await.unwrap();

	authenticated_cli_with_args!(
		"mv",
		&format!("uuid:{}", sub.uuid()),
		&format!("uuid:{}", inner.uuid())
	)
	.failure()
	.stderr(predicates::str::contains(format!(
		"Cannot move uuid:{} into itself: uuid:{}",
		sub.uuid(),
		inner.uuid()
	)));

	assert_eq!(
		*client.get_dir(sub.uuid()).await.unwrap().parent(),
		ParentUuid::Uuid(hidden.uuid())
	);
}

#[cfg(unix)]
#[shared_test_runtime]
async fn edit_uploads_the_changes_to_a_file_without_a_path() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let (_, sub) = directory_without_a_path(client, &resources.dir).await;
	let file = upload(client, &sub, "a.txt", b"original\n").await;
	let local = assert_fs::TempDir::new().unwrap();
	let editor = local.path().join("editor.sh");
	write_script(&editor, "printf 'appended\\n' >> \"$1\"");
	let tmp_dir = local.path().join("tmp");
	std::fs::create_dir(&tmp_dir).unwrap();
	let operand = format!("uuid:{}", file.uuid());

	let (_auth, cli) = spawn_edit(&operand, &editor, &tmp_dir, local.path()).await;
	let output = cli.wait_with_output().unwrap();
	let stdout = String::from_utf8_lossy(&output.stdout);

	assert!(
		output.status.success(),
		"stderr:\n{}",
		String::from_utf8_lossy(&output.stderr)
	);
	assert!(
		stdout.contains(&format!("Uploaded your changes to {operand}")),
		"stdout:\n{stdout}"
	);
	let (_, files) = client
		.list_dir::<_, Normal>(&(&sub).into(), None::<&fn(u64, Option<u64>)>)
		.await
		.unwrap();
	let [edited] = files.as_slice() else {
		panic!("Expected one file, got {}", files.len());
	};
	assert_eq!(edited.name(), Some("a.txt"));
	assert_eq!(
		client.download_file(edited).await.unwrap(),
		b"original\nappended\n"
	);
	assert_eq!(files_under(&tmp_dir), Vec::<std::path::PathBuf>::new());
}

#[cfg(unix)]
#[shared_test_runtime]
async fn cat_stops_when_its_reader_closes_stdout() {
	let resources = test_utils::RESOURCES.get_resources().await;
	let client = &resources.client;
	let test_dir = format!("/{}", resources.dir.name().unwrap());
	// several chunks, so that cat is still writing when the reader goes
	let content = (0..=255u8)
		.cycle()
		.take(3 * CHUNK_SIZE)
		.collect::<Vec<u8>>();
	upload(client, &resources.dir, "a.bin", &content).await;

	let (_auth_config_dir, auth_config) = test_utils::cli::prepare_cli_auth_config().await;
	let mut cli = Command::new(env!("CARGO_BIN_EXE_filen-cli"))
		.args([
			"--auth-config-path",
			auth_config.to_str().unwrap(),
			"--skip-update",
			"cat",
			&format!("{test_dir}/a.bin"),
		])
		.stdout(Stdio::piped())
		.stderr(Stdio::piped())
		.spawn()
		.unwrap();
	// read a little, as `head -c` would, then close the pipe
	let mut stdout = cli.stdout.take().unwrap();
	let mut first = [0u8; 1000];
	stdout.read_exact(&mut first).unwrap();
	drop(stdout);
	let output = cli.wait_with_output().unwrap();
	let stderr = String::from_utf8_lossy(&output.stderr);

	assert_eq!(first.as_slice(), content.get(..1000).unwrap());
	// the reader did not get the whole file
	assert_eq!(output.status.code(), Some(1), "stderr:\n{stderr}");
	assert_eq!(
		console::strip_ansi_codes(&stderr),
		"✘ Stdout was closed before the whole file was written to it\n"
	);
}
