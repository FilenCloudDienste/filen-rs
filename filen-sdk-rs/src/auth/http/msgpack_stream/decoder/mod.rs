//! An incremental decoder for a msgpack listing envelope,
//! `{status, message, code, data: {folders: [..], files: [..]}}`, fed the body a chunk at a time.
//!
//! Only the envelope's and `data`'s maps and the two arrays are walked here; every other value,
//! one listing item included, is measured first (`Measure`) and decoded with serde only once all
//! of its bytes have arrived. Lengths in a value's header come from the server, so they are
//! compared with the bytes that arrived and never used to reserve memory: a header claiming
//! `u32::MAX` elements or bytes waits for bytes that never come, and the body ends truncated.

use std::{collections::TryReserveError, io, num::NonZeroUsize};

use filen_types::error::ResponseError;
use serde::de::{DeserializeOwned, Error as _};

use crate::{
	Error,
	auth::http::{
		deserialize::{from_msgpack_slice, msgpack_decode_error, response_error_into_retry},
		download_body::callback::body_alloc_error,
		retry::RetryError,
	},
};

#[cfg(test)]
mod tests;

/// One run of consecutive items from a listing's `folders` or `files` array, in the order the
/// server sent them.
#[derive(Debug)]
pub(crate) enum ListingBatch<D, F> {
	Dirs(Vec<D>),
	Files(Vec<F>),
}

/// When a batch is full and handed on: at `items` items, or once its items' encoded bytes reach
/// `bytes`, whichever comes first.
#[derive(Clone, Copy, Debug)]
pub(super) struct BatchLimits {
	pub(super) items: NonZeroUsize,
	pub(super) bytes: NonZeroUsize,
}

/// What the header of a msgpack value says about it.
#[derive(Clone, Copy)]
enum Kind {
	Map(u64),
	Array(u64),
	Nil,
	/// Anything without children: numbers, booleans, strings, binaries and extensions.
	Leaf,
}

#[derive(Clone, Copy)]
struct Header {
	/// The header's own bytes, its marker included.
	len: usize,
	/// The bytes of payload that follow the header (a string's, a binary's, a number's).
	payload: u64,
	kind: Kind,
}

impl Header {
	/// The values nested directly in this one: a map's keys and values, an array's elements.
	fn children(self) -> u64 {
		match self.kind {
			Kind::Map(entries) => entries.saturating_mul(2),
			Kind::Array(elements) => elements,
			Kind::Nil | Kind::Leaf => 0,
		}
	}
}

fn malformed(message: &'static str) -> rmp_serde::decode::Error {
	rmp_serde::decode::Error::custom(message)
}

/// The big-endian length of `width` bytes after the marker, or `None` while they have not
/// arrived.
fn length_after_marker(buf: &[u8], width: usize) -> Option<u64> {
	let bytes = buf.get(1..=width)?;
	Some(bytes.iter().fold(0, |n, &b| (n << 8) | u64::from(b)))
}

/// Parses the header of the msgpack value `buf` starts with, `Ok(None)` while some of the
/// header has not arrived.
fn header(buf: &[u8]) -> Result<Option<Header>, rmp_serde::decode::Error> {
	let Some(&marker) = buf.first() else {
		return Ok(None);
	};
	let fixed = |payload, kind| {
		Ok(Some(Header {
			len: 1,
			payload,
			kind,
		}))
	};
	// A length of `width` bytes after the marker, then `extra` bytes (an extension's type) and
	// the payload it counts.
	let sized = |width: usize, extra: u64| {
		Ok(length_after_marker(buf, width).map(|n| Header {
			len: 1 + width,
			payload: n.saturating_add(extra),
			kind: Kind::Leaf,
		}))
	};
	// A count of `width` bytes after the marker, then that many children.
	let counted = |width: usize, kind: fn(u64) -> Kind| {
		Ok(length_after_marker(buf, width).map(|n| Header {
			len: 1 + width,
			payload: 0,
			kind: kind(n),
		}))
	};
	match marker {
		0x00..=0x7f | 0xe0..=0xff | 0xc2 | 0xc3 => fixed(0, Kind::Leaf),
		0xc0 => fixed(0, Kind::Nil),
		0x80..=0x8f => fixed(0, Kind::Map(u64::from(marker & 0x0f))),
		0x90..=0x9f => fixed(0, Kind::Array(u64::from(marker & 0x0f))),
		0xa0..=0xbf => fixed(u64::from(marker & 0x1f), Kind::Leaf),
		0xc1 => Err(malformed("the reserved msgpack marker 0xc1")),
		0xc4 | 0xd9 => sized(1, 0),
		0xc5 | 0xda => sized(2, 0),
		0xc6 | 0xdb => sized(4, 0),
		0xc7 => sized(1, 1),
		0xc8 => sized(2, 1),
		0xc9 => sized(4, 1),
		0xcc | 0xd0 => fixed(1, Kind::Leaf),
		0xcd | 0xd1 => fixed(2, Kind::Leaf),
		0xca | 0xce | 0xd2 => fixed(4, Kind::Leaf),
		0xcb | 0xcf | 0xd3 => fixed(8, Kind::Leaf),
		0xd4 => fixed(2, Kind::Leaf),
		0xd5 => fixed(3, Kind::Leaf),
		0xd6 => fixed(5, Kind::Leaf),
		0xd7 => fixed(9, Kind::Leaf),
		0xd8 => fixed(17, Kind::Leaf),
		0xdc => counted(2, Kind::Array),
		0xdd => counted(4, Kind::Array),
		0xde => counted(2, Kind::Map),
		0xdf => counted(4, Kind::Map),
	}
}

/// How far measuring the value at the read position has got. It resumes where it stopped when
/// more bytes arrive, so a value spread over many chunks is walked once.
#[derive(Clone, Copy)]
struct Measure {
	/// The bytes of the value walked so far.
	pos: usize,
	/// The values still to walk: the value itself, then its children as their headers arrive.
	pending: u64,
}

impl Measure {
	const START: Self = Self { pos: 0, pending: 1 };

	/// Walks the value `buf` starts with, `Ok(Some(len))` once its `len` bytes have all
	/// arrived.
	fn advance(&mut self, buf: &[u8]) -> Result<Option<usize>, rmp_serde::decode::Error> {
		while self.pending > 0 {
			let Some(rest) = buf.get(self.pos..) else {
				return Ok(None);
			};
			let Some(header) = header(rest)? else {
				return Ok(None);
			};
			let after_header = rest.len().saturating_sub(header.len);
			// A length that does not fit in what arrived waits for more, whatever it claims.
			let Some(payload) = usize::try_from(header.payload)
				.ok()
				.filter(|&payload| payload <= after_header)
			else {
				return Ok(None);
			};
			self.pos += header.len + payload;
			self.pending = (self.pending - 1)
				.checked_add(header.children())
				.ok_or_else(|| malformed("msgpack containers nested past u64::MAX values"))?;
		}
		Ok(Some(self.pos))
	}
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum List {
	Dirs,
	Files,
}

#[derive(Clone, Copy)]
enum EnvelopeField {
	Status,
	Message,
	Code,
	Data,
	Unknown,
}

#[derive(Clone, Copy)]
enum DataField {
	List(List),
	Unknown,
}

/// Where in the envelope the read position is.
#[derive(Clone, Copy)]
enum State {
	/// Before the envelope's map header.
	Root,
	/// Before an envelope key, or after the last one.
	EnvelopeKey,
	EnvelopeValue(EnvelopeField),
	/// Before a key of `data`, or after its last one.
	DataKey,
	DataValue(DataField),
	/// Inside one of the two arrays, before an element or after the last one.
	Elements(List),
	/// The envelope's map has closed: every container is complete.
	Done,
}

/// An envelope field that may appear once, as serde's derive accepts it.
enum Slot<T> {
	Unset,
	Set(T),
}

impl<T> Slot<T> {
	fn set(&mut self, value: T) -> Result<(), rmp_serde::decode::Error> {
		match self {
			Self::Unset => {
				*self = Self::Set(value);
				Ok(())
			}
			Self::Set(_) => Err(malformed("a duplicate field in the response")),
		}
	}

	fn into_option(self) -> Option<T> {
		match self {
			Self::Unset => None,
			Self::Set(value) => Some(value),
		}
	}
}

/// What `data` held: `nil` (a failed response's), or the map the lists are in.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Data {
	Nil,
	Map,
}

/// The envelope's fields besides the lists, which are handed on as they arrive.
struct Envelope {
	status: Slot<Option<bool>>,
	message: Slot<Option<String>>,
	code: Slot<Option<String>>,
	data: Slot<Data>,
}

enum Failure {
	Malformed(rmp_serde::decode::Error),
	Memory(TryReserveError),
}

impl From<rmp_serde::decode::Error> for Failure {
	fn from(e: rmp_serde::decode::Error) -> Self {
		Self::Malformed(e)
	}
}

impl From<TryReserveError> for Failure {
	fn from(e: TryReserveError) -> Self {
		Self::Memory(e)
	}
}

enum Step<D, F> {
	/// The read position moved; step again.
	Progress,
	/// The value at the read position has not arrived whole.
	NeedMore,
	Batch(ListingBatch<D, F>),
}

/// Decodes a listing envelope fed to it a chunk at a time into batches of `D` (the `folders`
/// array's elements) and `F` (the `files` array's).
pub(super) struct ListingDecoder<D, F> {
	/// The bytes that arrived and are not consumed yet, after `read` consumed ones.
	window: Vec<u8>,
	read: usize,
	/// Every byte that arrived, for the error a failure is.
	received: usize,
	state: State,
	measure: Measure,
	envelope_left: u64,
	data_left: u64,
	elements_left: u64,
	envelope: Envelope,
	dirs_seen: bool,
	files_seen: bool,
	dirs: Vec<D>,
	files: Vec<F>,
	batch_bytes: usize,
	limits: BatchLimits,
}

impl<D, F> ListingDecoder<D, F>
where
	D: DeserializeOwned,
	F: DeserializeOwned,
{
	pub(super) fn new(limits: BatchLimits) -> Self {
		Self {
			window: Vec::new(),
			read: 0,
			received: 0,
			state: State::Root,
			measure: Measure::START,
			envelope_left: 0,
			data_left: 0,
			elements_left: 0,
			envelope: Envelope {
				status: Slot::Unset,
				message: Slot::Unset,
				code: Slot::Unset,
				data: Slot::Unset,
			},
			dirs_seen: false,
			files_seen: false,
			dirs: Vec::new(),
			files: Vec::new(),
			batch_bytes: 0,
			limits,
		}
	}

	/// Appends the next chunk of the body. A consumed prefix is dropped first once it is half the
	/// window, so the window holds about one value plus a chunk. Bytes after the envelope's map
	/// are only counted, as the buffered decode ignores them.
	pub(super) fn push(&mut self, chunk: &[u8]) -> Result<(), RetryError<Error>> {
		if matches!(self.state, State::Done) {
			self.window = Vec::new();
			self.read = 0;
			self.received = self.received.saturating_add(chunk.len());
			return Ok(());
		}
		if self.read > 0 && self.read >= self.window.capacity() / 2 {
			self.window.drain(..self.read);
			self.read = 0;
		}
		self.window
			.try_reserve(chunk.len())
			.map_err(body_alloc_error)?;
		self.window.extend_from_slice(chunk);
		self.received = self.received.saturating_add(chunk.len());
		Ok(())
	}

	/// The next full batch, the rest of a list once it closes, or `None` once the bytes that
	/// arrived are decoded as far as they go.
	pub(super) fn next_batch(&mut self) -> Result<Option<ListingBatch<D, F>>, RetryError<Error>> {
		loop {
			match self.step() {
				Ok(Step::Progress) => {}
				Ok(Step::NeedMore) => return Ok(None),
				Ok(Step::Batch(batch)) => return Ok(Some(batch)),
				Err(Failure::Malformed(e)) => {
					// complete but not a listing: a second download gets the same bytes
					return Err(RetryError::NoRetry(
						msgpack_decode_error(e, self.received).into_inner(),
					));
				}
				Err(Failure::Memory(e)) => return Err(body_alloc_error(e)),
			}
		}
	}

	/// Ends the body: an envelope that did not close is a truncated body, retried; one that did
	/// fails as the buffered decode would when its `status` is not `true` or it has no `data`.
	/// Every batch has been handed on by [`Self::next_batch`] by then, as each list's rest is
	/// when the list closes.
	pub(super) fn finish(self) -> Result<(), RetryError<Error>> {
		if !matches!(self.state, State::Done) {
			return Err(msgpack_decode_error(
				rmp_serde::decode::Error::InvalidMarkerRead(io::ErrorKind::UnexpectedEof.into()),
				self.received,
			));
		}
		let Envelope {
			status,
			message,
			code,
			data,
		} = self.envelope;
		match (status.into_option().flatten(), data.into_option()) {
			(Some(true), Some(Data::Map)) => Ok(()),
			_ => Err(response_error_into_retry(ResponseError::ApiError {
				message: message.into_option().flatten(),
				code: code.into_option().flatten(),
			})),
		}
	}

	fn consume(&mut self, len: usize) {
		self.read += len;
		self.measure = Measure::START;
	}

	/// The length of the value at the read position, once all of it arrived.
	fn measure_value(&mut self) -> Result<Option<usize>, rmp_serde::decode::Error> {
		let buf = self.window.get(self.read..).unwrap_or_default();
		self.measure.advance(buf)
	}

	/// The value at the read position, `len` bytes long.
	fn value(&self, len: usize) -> &[u8] {
		self.window
			.get(self.read..self.read + len)
			.expect("a measured value lies within the window (should be impossible)")
	}

	fn header(&self) -> Result<Option<Header>, rmp_serde::decode::Error> {
		header(self.window.get(self.read..).unwrap_or_default())
	}

	fn step(&mut self) -> Result<Step<D, F>, Failure> {
		match self.state {
			State::Root => {
				let Some(header) = self.header()? else {
					return Ok(Step::NeedMore);
				};
				let Kind::Map(entries) = header.kind else {
					return Err(malformed("the response is not a map").into());
				};
				self.envelope_left = entries;
				self.consume(header.len);
				self.state = State::EnvelopeKey;
			}
			State::EnvelopeKey => {
				if self.envelope_left == 0 {
					self.state = State::Done;
					return Ok(Step::NeedMore);
				}
				let Some(len) = self.measure_value()? else {
					return Ok(Step::NeedMore);
				};
				let field = match from_msgpack_slice::<&str>(self.value(len))? {
					"status" => EnvelopeField::Status,
					"message" => EnvelopeField::Message,
					"code" => EnvelopeField::Code,
					"data" => EnvelopeField::Data,
					_ => EnvelopeField::Unknown,
				};
				self.consume(len);
				self.envelope_left -= 1;
				self.state = State::EnvelopeValue(field);
			}
			State::EnvelopeValue(EnvelopeField::Data) => {
				let Some(header) = self.header()? else {
					return Ok(Step::NeedMore);
				};
				match header.kind {
					Kind::Nil => {
						self.envelope.data.set(Data::Nil)?;
						self.state = State::EnvelopeKey;
					}
					Kind::Map(entries) => {
						self.envelope.data.set(Data::Map)?;
						self.data_left = entries;
						self.state = State::DataKey;
					}
					Kind::Array(_) | Kind::Leaf => {
						return Err(malformed("the response's data is not a map").into());
					}
				}
				self.consume(header.len);
			}
			State::EnvelopeValue(field) => {
				let Some(len) = self.measure_value()? else {
					return Ok(Step::NeedMore);
				};
				let value = self.value(len);
				match field {
					EnvelopeField::Status => {
						let status = from_msgpack_slice(value)?;
						self.envelope.status.set(status)?;
					}
					EnvelopeField::Message => {
						let message = from_msgpack_slice(value)?;
						self.envelope.message.set(message)?;
					}
					EnvelopeField::Code => {
						let code = from_msgpack_slice(value)?;
						self.envelope.code.set(code)?;
					}
					EnvelopeField::Data | EnvelopeField::Unknown => {}
				}
				self.consume(len);
				self.state = State::EnvelopeKey;
			}
			State::DataKey => {
				if self.data_left == 0 {
					if !(self.dirs_seen && self.files_seen) {
						return Err(malformed("the response's data misses a list").into());
					}
					self.state = State::EnvelopeKey;
					return Ok(Step::Progress);
				}
				let Some(len) = self.measure_value()? else {
					return Ok(Step::NeedMore);
				};
				let field = match from_msgpack_slice::<&str>(self.value(len))? {
					"folders" => DataField::List(List::Dirs),
					"files" => DataField::List(List::Files),
					_ => DataField::Unknown,
				};
				self.consume(len);
				self.data_left -= 1;
				self.state = State::DataValue(field);
			}
			State::DataValue(DataField::List(list)) => {
				let Some(header) = self.header()? else {
					return Ok(Step::NeedMore);
				};
				let Kind::Array(elements) = header.kind else {
					return Err(malformed("a list in the response is not an array").into());
				};
				let seen = match list {
					List::Dirs => &mut self.dirs_seen,
					List::Files => &mut self.files_seen,
				};
				if std::mem::replace(seen, true) {
					return Err(malformed("a duplicate field in the response").into());
				}
				self.elements_left = elements;
				self.consume(header.len);
				self.state = State::Elements(list);
			}
			State::DataValue(DataField::Unknown) => {
				let Some(len) = self.measure_value()? else {
					return Ok(Step::NeedMore);
				};
				self.consume(len);
				self.state = State::DataKey;
			}
			State::Elements(list) => {
				if self.elements_left == 0 {
					self.state = State::DataKey;
					return Ok(self.take_batch().map_or(Step::Progress, Step::Batch));
				}
				let Some(len) = self.measure_value()? else {
					return Ok(Step::NeedMore);
				};
				match list {
					List::Dirs => {
						let dir = from_msgpack_slice::<D>(self.value(len))?;
						self.dirs.try_reserve(1)?;
						self.dirs.push(dir);
					}
					List::Files => {
						let file = from_msgpack_slice::<F>(self.value(len))?;
						self.files.try_reserve(1)?;
						self.files.push(file);
					}
				}
				self.consume(len);
				self.elements_left -= 1;
				self.batch_bytes = self.batch_bytes.saturating_add(len);
				let items = self.dirs.len().max(self.files.len());
				if items >= self.limits.items.get() || self.batch_bytes >= self.limits.bytes.get() {
					return Ok(self.take_batch().map_or(Step::Progress, Step::Batch));
				}
			}
			State::Done => return Ok(Step::NeedMore),
		}
		Ok(Step::Progress)
	}

	/// The batch collected so far, if it holds anything. Only one list is open at a time, so at
	/// most one of the two is not empty.
	fn take_batch(&mut self) -> Option<ListingBatch<D, F>> {
		self.batch_bytes = 0;
		if !self.dirs.is_empty() {
			Some(ListingBatch::Dirs(std::mem::take(&mut self.dirs)))
		} else if !self.files.is_empty() {
			Some(ListingBatch::Files(std::mem::take(&mut self.files)))
		} else {
			None
		}
	}
}
