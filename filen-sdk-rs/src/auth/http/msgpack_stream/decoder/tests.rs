use std::{fmt::Debug, num::NonZeroUsize};

use filen_types::api::{response::FilenResponse, v3::dir::download};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::{BatchLimits, ListingBatch, ListingDecoder};
use crate::{
	Error,
	auth::http::{deserialize::from_msgpack_slice, retry::RetryError},
};

#[derive(Serialize, Deserialize, Debug, PartialEq, Eq, Clone)]
struct Dir {
	uuid: u32,
	name: String,
	parent: Option<u32>,
}

/// An element whose last field is an `Option`.
#[derive(Serialize, Deserialize, Debug, PartialEq, Eq, Clone)]
struct Item {
	id: u32,
	tail: Option<u32>,
}

/// The buffered decode's view of a listing, for the reference.
#[derive(Deserialize, Debug, PartialEq, Eq)]
struct Listing {
	folders: Vec<Dir>,
	files: Vec<Item>,
}

fn mp<T: Serialize + ?Sized>(value: &T) -> Vec<u8> {
	let mut buf = Vec::new();
	value
		.serialize(
			&mut rmp_serde::Serializer::new(&mut buf)
				.with_struct_map()
				.with_human_readable(),
		)
		.unwrap();
	buf
}

/// A map of `entries` in that order, each value already encoded.
fn map(entries: &[(&str, Vec<u8>)]) -> Vec<u8> {
	let mut buf = vec![0x80 | u8::try_from(entries.len()).unwrap()];
	for (key, value) in entries {
		buf.extend(mp(key));
		buf.extend(value);
	}
	buf
}

fn dirs(n: u32) -> Vec<Dir> {
	(0..n)
		.map(|i| Dir {
			uuid: i,
			name: format!("dir {i}"),
			parent: i.checked_sub(1),
		})
		.collect()
}

fn items(n: u32) -> Vec<Item> {
	(0..n)
		.map(|i| Item {
			id: 100 + i,
			tail: (i % 2 == 0).then_some(i),
		})
		.collect()
}

fn data(folders: &[Dir], files: &[Item], folders_first: bool) -> Vec<u8> {
	let folders = ("folders", mp(folders));
	let files = ("files", mp(files));
	if folders_first {
		map(&[folders, files])
	} else {
		map(&[files, folders])
	}
}

fn envelope(data: Vec<u8>, data_first: bool) -> Vec<u8> {
	let data = ("data", data);
	let status = ("status", mp(&true));
	let message = ("message", mp(&"ok"));
	let code = ("code", mp(&"ok"));
	if data_first {
		map(&[data, status, message, code])
	} else {
		map(&[status, message, code, data])
	}
}

fn sample_body(data_first: bool) -> Vec<u8> {
	envelope(data(&dirs(5), &items(4), true), data_first)
}

fn limits(items: usize) -> BatchLimits {
	BatchLimits {
		items: NonZeroUsize::new(items).unwrap(),
		bytes: NonZeroUsize::MAX,
	}
}

struct Decoded<D, F> {
	dirs: Vec<D>,
	files: Vec<F>,
	batches: usize,
}

/// Feeds `chunks` to a decoder and collects every batch it hands on, then ends the body.
fn decode<'c, D, F>(
	chunks: impl IntoIterator<Item = &'c [u8]>,
	limits: BatchLimits,
) -> Result<Decoded<D, F>, RetryError<Error>>
where
	D: DeserializeOwned,
	F: DeserializeOwned,
{
	let mut decoder = ListingDecoder::new(limits);
	let mut decoded = Decoded {
		dirs: Vec::new(),
		files: Vec::new(),
		batches: 0,
	};
	for chunk in chunks {
		decoder.push(chunk)?;
		while let Some(batch) = decoder.next_batch()? {
			decoded.batches += 1;
			match batch {
				ListingBatch::Dirs(dirs) => decoded.dirs.extend(dirs),
				ListingBatch::Files(files) => decoded.files.extend(files),
			}
		}
	}
	decoder.finish()?;
	Ok(decoded)
}

fn decode_whole(body: &[u8]) -> Result<Decoded<Dir, Item>, RetryError<Error>> {
	decode([body], limits(2))
}

fn reference(body: &[u8]) -> Listing {
	from_msgpack_slice::<FilenResponse<Listing>>(body)
		.unwrap()
		.into_data()
		.unwrap()
}

fn assert_matches_reference(decoded: &Decoded<Dir, Item>, body: &[u8]) {
	let reference = reference(body);
	assert_eq!(decoded.dirs, reference.folders);
	assert_eq!(decoded.files, reference.files);
}

fn is_retried(e: &RetryError<Error>) -> bool {
	match e {
		RetryError::Retry(_)
		| RetryError::RetryIfReplaySafe(_)
		| RetryError::RetryAfterBackoff(_)
		| RetryError::RetryLostTransport(_) => true,
		RetryError::RetryIfTransfer(_) | RetryError::NoRetry(_) => false,
	}
}

#[test]
fn every_two_chunk_split_decodes_as_the_buffered_decoder_does() {
	for data_first in [true, false] {
		let body = sample_body(data_first);
		for split in 0..=body.len() {
			let (head, tail) = body.split_at(split);
			let decoded = decode([head, tail], limits(2)).unwrap();
			assert_matches_reference(&decoded, &body);
		}
	}
}

#[test]
fn random_chunking_decodes_as_the_buffered_decoder_does() {
	let body = sample_body(false);
	// a fixed-seed LCG, so a failure reproduces
	let mut state: u64 = 0x5eed;
	for _ in 0..200 {
		let mut chunks = Vec::new();
		let mut rest = body.as_slice();
		while !rest.is_empty() {
			state = state
				.wrapping_mul(6_364_136_223_846_793_005)
				.wrapping_add(1_442_695_040_888_963_407);
			let len = usize::try_from(state >> 61).unwrap() + 1;
			let (chunk, tail) = rest.split_at(len.min(rest.len()));
			chunks.push(chunk);
			rest = tail;
		}
		let decoded = decode(chunks, limits(3)).unwrap();
		assert_matches_reference(&decoded, &body);
	}
}

#[test]
fn dir_download_items_decode_at_every_split_as_the_buffered_decoder_does() {
	let dir = |uuid: &str, parent: &str| {
		serde_json::json!({
			"uuid": uuid,
			"name": "002encrypted-name",
			"parent": parent,
			"color": "blue",
			"timestamp": 1_700_000_000,
			"favorited": 0,
		})
	};
	let file = |uuid: &str| {
		serde_json::json!({
			"uuid": uuid,
			"stableUUID": "00000000-0000-0000-0000-0000000000f0",
			"metadata": "002encrypted-meta",
			"timestamp": 1_700_000_000_000_u64,
			"chunks": 3,
			"size": "002encrypted-size",
			"chunksSize": 3_145_728,
			"bucket": "filen-1",
			"region": "de-1",
			"parent": "00000000-0000-0000-0000-000000000001",
			"version": 2,
			"favorited": 1,
		})
	};
	let body = two_level_listing(dir, file);
	let reference = from_msgpack_slice::<FilenResponse<download::Response>>(&body)
		.unwrap()
		.into_data()
		.unwrap();
	assert_every_split_decodes_as::<download::Directory<'static>, download::File<'static>>(
		&body,
		&reference.dirs,
		&reference.files,
	);
}

/// Decodes `body` split in two at every offset, a batch per item, and checks the decoded dirs
/// and files against the buffered decoder's, compared by their `Debug` output since the wire
/// types have no `PartialEq`.
fn assert_every_split_decodes_as<D, F>(body: &[u8], reference_dirs: &[D], reference_files: &[F])
where
	D: DeserializeOwned + Debug,
	F: DeserializeOwned + Debug,
{
	for split in 0..=body.len() {
		let (head, tail) = body.split_at(split);
		let decoded = decode::<D, F>([head, tail], limits(1)).unwrap();
		assert_eq!(format!("{:?}", decoded.dirs), format!("{reference_dirs:?}"));
		assert_eq!(
			format!("{:?}", decoded.files),
			format!("{reference_files:?}")
		);
	}
}

/// A listing of a dir with one subdir and two files, rows built by `dir` and `file`.
fn two_level_listing(
	dir: impl Fn(&str, &str) -> serde_json::Value,
	file: impl Fn(&str) -> serde_json::Value,
) -> Vec<u8> {
	envelope(
		map(&[
			(
				"folders",
				mp(&[
					dir("00000000-0000-0000-0000-000000000001", "base"),
					dir(
						"00000000-0000-0000-0000-000000000002",
						"00000000-0000-0000-0000-000000000001",
					),
				]),
			),
			(
				"files",
				mp(&[
					file("00000000-0000-0000-0000-000000000010"),
					file("00000000-0000-0000-0000-000000000011"),
				]),
			),
		]),
		false,
	)
}

#[test]
fn shared_dir_download_items_decode_at_every_split_as_the_buffered_decoder_does() {
	// the sharer encrypted the names to the account's public key, as base64 RSA ciphertext
	let body = two_level_listing(
		|uuid, parent| {
			serde_json::json!({
				"uuid": uuid,
				"name": "cnNhLWVuY3J5cHRlZC1uYW1l",
				"parent": parent,
				"timestamp": 1_700_000_000,
			})
		},
		|uuid| {
			serde_json::json!({
				"uuid": uuid,
				"metadata": "cnNhLWVuY3J5cHRlZC1tZXRh",
				"timestamp": 1_700_000_000_000_u64,
				"chunks": "3",
				"chunksSize": 3_145_728,
				"bucket": "filen-1",
				"region": "de-1",
				"parent": "00000000-0000-0000-0000-000000000002",
				"version": 2,
			})
		},
	);
	let reference = from_msgpack_slice::<FilenResponse<download::shared::Response>>(&body)
		.unwrap()
		.into_data()
		.unwrap();
	assert_eq!(reference.dirs.len(), 2);
	assert_eq!(reference.files.len(), 2);
	assert_every_split_decodes_as::<
		download::shared::Directory<'static>,
		download::shared::File<'static>,
	>(&body, &reference.dirs, &reference.files);
}

#[test]
fn link_dir_download_items_decode_at_every_split_as_the_buffered_decoder_does() {
	// link rows carry no color, favorited, stableUUID or size
	let body = two_level_listing(
		|uuid, parent| {
			serde_json::json!({
				"uuid": uuid,
				"name": "002encrypted-name",
				"parent": parent,
				"timestamp": 1_700_000_000,
			})
		},
		|uuid| {
			serde_json::json!({
				"uuid": uuid,
				"metadata": "002encrypted-meta",
				"timestamp": 1_700_000_000_000_u64,
				"chunks": 3,
				"chunksSize": "3145728",
				"bucket": "filen-1",
				"region": "de-1",
				"parent": "00000000-0000-0000-0000-000000000002",
				"version": 2,
			})
		},
	);
	let reference = from_msgpack_slice::<FilenResponse<download::link::Response>>(&body)
		.unwrap()
		.into_data()
		.unwrap();
	assert_eq!(reference.dirs.len(), 2);
	assert_eq!(reference.dirs[0].parent, None);
	assert_eq!(reference.files.len(), 2);
	assert_every_split_decodes_as::<
		download::link::Directory<'static>,
		download::link::File<'static>,
	>(&body, &reference.dirs, &reference.files);
}

#[test]
fn envelope_and_data_keys_decode_in_any_order() {
	for data_first in [true, false] {
		for folders_first in [true, false] {
			let body = envelope(data(&dirs(3), &items(3), folders_first), data_first);
			let decoded = decode_whole(&body).unwrap();
			assert_eq!(decoded.dirs, dirs(3));
			assert_eq!(decoded.files, items(3));
		}
	}
}

#[test]
fn empty_lists_hand_on_no_batch() {
	let body = envelope(data(&[], &[], true), false);
	let decoded = decode_whole(&body).unwrap();
	assert_eq!(decoded.batches, 0);
	assert!(decoded.dirs.is_empty());
	assert!(decoded.files.is_empty());
}

#[test]
fn unknown_keys_are_skipped_whatever_they_hold() {
	let nested = mp(&serde_json::json!({"a": [1, "two", {"three": [null, 4.5]}], "b": true}));
	let listing = map(&[
		("extra", nested.clone()),
		("folders", mp(&dirs(2))),
		("other", mp(&[1u8, 2, 3])),
		("files", mp(&items(2))),
	]);
	let body = map(&[
		("unknown", nested),
		("status", mp(&true)),
		("data", listing),
		("timestamp", mp(&1_700_000_000_u64)),
	]);
	let decoded = decode_whole(&body).unwrap();
	assert_eq!(decoded.dirs, dirs(2));
	assert_eq!(decoded.files, items(2));
}

#[test]
fn array16_and_array32_headers_decode() {
	let elements: Vec<u8> = dirs(2).iter().flat_map(mp).collect();
	let mut array16 = vec![0xdc, 0x00, 0x02];
	array16.extend(&elements);
	let mut array32 = vec![0xdd, 0x00, 0x00, 0x00, 0x02];
	array32.extend(&elements);
	for folders in [array16, array32] {
		let body = envelope(
			map(&[("folders", folders), ("files", mp(&items(1)))]),
			false,
		);
		let decoded = decode_whole(&body).unwrap();
		assert_eq!(decoded.dirs, dirs(2));
		assert_eq!(decoded.files, items(1));
	}
}

#[test]
fn a_65536_element_array_decodes_in_full_batches() {
	let body = envelope(data(&[], &items(65_536), true), false);
	let decoded = decode::<Dir, Item>([body.as_slice()], limits(10_000)).unwrap();
	assert_eq!(decoded.files.len(), 65_536);
	assert_eq!(decoded.files, items(65_536));
	// six full batches and the rest
	assert_eq!(decoded.batches, 7);
}

#[test]
fn a_batch_closes_once_its_bytes_reach_the_limit() {
	let body = envelope(data(&dirs(4), &[], true), false);
	let one_dir = mp(&dirs(1)[0]).len();
	let decoded = decode::<Dir, Item>(
		[body.as_slice()],
		BatchLimits {
			items: NonZeroUsize::MAX,
			bytes: NonZeroUsize::new(one_dir).unwrap(),
		},
	)
	.unwrap();
	assert_eq!(decoded.batches, 4);
	assert_eq!(decoded.dirs, dirs(4));
}

#[test]
fn a_failed_envelope_with_internal_error_is_retried() {
	let body = map(&[
		("status", mp(&false)),
		("message", mp(&"Internal error")),
		("code", mp(&"internal_error")),
		("data", vec![0xc0]),
	]);
	let e = decode_whole(&body).err().unwrap();
	assert!(is_retried(&e));
}

#[test]
fn a_failed_envelope_with_another_code_is_not_retried() {
	let body = map(&[
		("status", mp(&false)),
		("message", mp(&"Folder not found")),
		("code", mp(&"folder_not_found")),
		("data", vec![0xc0]),
	]);
	let e = decode_whole(&body).err().unwrap();
	assert!(!is_retried(&e));
	assert_eq!(
		e.into_inner().server_code().as_deref(),
		Some("folder_not_found")
	);
}

#[test]
fn a_failed_status_after_the_lists_fails_after_handing_them_on() {
	let body = map(&[
		("data", data(&dirs(3), &[], true)),
		("status", mp(&false)),
		("code", mp(&"folder_not_found")),
	]);
	let mut decoder = ListingDecoder::<Dir, Item>::new(limits(2));
	decoder.push(&body).unwrap();
	let mut handed_on = 0;
	while let Some(batch) = decoder.next_batch().unwrap() {
		if let ListingBatch::Dirs(dirs) = batch {
			handed_on += dirs.len();
		}
	}
	assert_eq!(handed_on, 3);
	assert!(!is_retried(&decoder.finish().err().unwrap()));
}

#[test]
fn a_listing_without_a_status_is_not_retried() {
	let body = map(&[("data", data(&dirs(1), &[], true))]);
	assert!(!is_retried(&decode_whole(&body).err().unwrap()));
}

#[test]
fn truncation_at_every_offset_is_retried() {
	for data_first in [true, false] {
		let body = sample_body(data_first);
		for cut in 0..body.len() {
			let e = decode_whole(&body[..cut]).err().unwrap_or_else(|| {
				panic!("a body cut at {cut} of {} decoded", body.len());
			});
			assert!(is_retried(&e), "a body cut at {cut} was not retried: {e:?}");
		}
	}
}

#[test]
fn a_u32_max_array_header_reserves_nothing_and_ends_truncated() {
	let mut body = map(&[("status", mp(&true))]);
	// the root map says two entries; the second is a data map whose folders claim u32::MAX
	body[0] = 0x82;
	body.extend(mp("data"));
	body.extend([0x82]);
	body.extend(mp("folders"));
	body.extend([0xdd, 0xff, 0xff, 0xff, 0xff]);
	body.extend(mp(&dirs(1)[0]));
	let mut decoder = ListingDecoder::<Dir, Item>::new(limits(10_000));
	decoder.push(&body).unwrap();
	assert!(decoder.next_batch().unwrap().is_none());
	assert_eq!(decoder.dirs.len(), 1);
	assert!(decoder.dirs.capacity() < 16);
	assert!(decoder.window.capacity() < 1024);
	assert!(is_retried(&decoder.finish().err().unwrap()));
}

#[test]
fn a_u32_max_string_header_reserves_nothing_and_ends_truncated() {
	let mut body = vec![0x81];
	body.extend(mp("data"));
	body.extend([0x81, 0xdb, 0xff, 0xff, 0xff, 0xff]);
	body.extend(b"folders");
	let mut decoder = ListingDecoder::<Dir, Item>::new(limits(10_000));
	decoder.push(&body).unwrap();
	assert!(decoder.next_batch().unwrap().is_none());
	assert!(decoder.window.capacity() < 1024);
	assert!(is_retried(&decoder.finish().err().unwrap()));
}

#[test]
fn a_complete_malformed_element_is_not_retried() {
	let not_a_dir = mp(&serde_json::json!({"uuid": "not a number"}));
	let mut folders = vec![0x91];
	folders.extend(not_a_dir);
	let body = envelope(
		map(&[("folders", folders), ("files", mp(&items(0)))]),
		false,
	);
	let e = decode_whole(&body).err().unwrap();
	assert!(!is_retried(&e));
	let e = e.into_inner();
	assert!(
		e.to_string().contains(&format!(
			"Failed to deserialize msgpack response ({} bytes)",
			body.len()
		)),
		"{e}"
	);
}

#[test]
fn a_response_that_is_not_a_map_is_not_retried() {
	assert!(!is_retried(&decode_whole(&mp(&[1u8, 2])).err().unwrap()));
}

#[test]
fn a_duplicate_list_is_not_retried() {
	let body = envelope(
		map(&[
			("folders", mp(&dirs(1))),
			("files", mp(&items(1))),
			("folders", mp(&dirs(1))),
		]),
		false,
	);
	assert!(!is_retried(&decode_whole(&body).err().unwrap()));
}

#[test]
fn a_missing_list_is_not_retried() {
	let body = envelope(map(&[("folders", mp(&dirs(1)))]), false);
	assert!(!is_retried(&decode_whole(&body).err().unwrap()));
}

#[test]
fn a_consumed_prefix_is_dropped_from_the_window() {
	let body = envelope(data(&[], &items(5_000), true), false);
	let mut decoder = ListingDecoder::<Dir, Item>::new(limits(10_000));
	for chunk in body.chunks(64) {
		decoder.push(chunk).unwrap();
		while decoder.next_batch().unwrap().is_some() {}
		assert!(
			decoder.window.capacity() < 1024,
			"{}",
			decoder.window.capacity()
		);
	}
	decoder.finish().unwrap();
}

#[test]
fn bytes_after_the_envelope_are_counted_and_not_kept() {
	let body = sample_body(false);
	let mut decoder = ListingDecoder::<Dir, Item>::new(limits(10_000));
	decoder.push(&body).unwrap();
	while decoder.next_batch().unwrap().is_some() {}
	for _ in 0..1_000 {
		decoder.push(&[0xc0; 64]).unwrap();
		assert!(decoder.next_batch().unwrap().is_none());
		assert_eq!(decoder.window.capacity(), 0);
	}
	assert_eq!(decoder.received, body.len() + 64_000);
	decoder.finish().unwrap();
}
