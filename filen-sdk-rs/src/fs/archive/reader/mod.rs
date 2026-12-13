//! A handle on one archive in the drive, which its calls share so each reads only what it needs:
//! an index read once is held for the calls after it, and so are the archive's chunks read last
//! (within [`ArchiveConfig::retained_budget`]). No job stays alive between two calls: each runs
//! a codec job of its own, for its own duration, and is handed what the reader holds.

#![warn(unreachable_pub, unused_qualifications)]

mod inflate;
mod nested;
mod raw;
mod sequential;
mod slice;

use std::sync::{
	Arc, Mutex, OnceLock, PoisonError, Weak,
	atomic::{AtomicBool, Ordering},
};

use filen_types::fs::Uuid;
use futures::AsyncWrite;
use tokio::sync::Semaphore;

use crate::schedule::{Budget, Lane, next_seq};
use crate::{
	Error, ErrorKind,
	auth::{Client, unauth::UnauthClient},
	fs::{
		HasName,
		archive::{
			ArchivePassword,
			config::ArchiveConfig,
			extract::{
				ArchiveEntryId, EntryDownloadCallback, EntryDownloadConfig, EntryDownloadError,
				EntryDownloadFailed, EntryDownloadPhase, EntryDownloadReport,
				EntryDownloadReporter, ListCallback, ListConfig, ListFailed, ListReport,
				codec::{HeldIndex, IndexUse, Task},
				reading::{ReadJob, download, list, open},
			},
			format::ArchiveFormat,
			input::{ArchiveBytes, DriveFile, UnauthFile},
			retained::{READER_SEEKS, Retained},
		},
		drive_job::backend::{ClientBackend, DriveBackend},
		file::enums::RemoteFileType,
	},
	job::{JobControl, report::JobFailed},
	network::TransferNet,
	thumbnail::EmbeddedPreview,
	util::{MaybeSend, SeededMap},
};

pub(crate) use inflate::{Seeks, StreamKey};
pub use sequential::{EntriesReadFailed, EntriesReadReport};
pub use slice::EntryByteAccess;
pub(crate) use slice::Resolved;

/// How [`ArchiveReader::download_entry`] reads its entry; the reader's settings (from
/// [`Client::open_archive_reader`]) give the rest.
#[derive(Debug, Clone)]
pub struct ReaderDownloadEntryConfig {
	/// As [`EntryDownloadConfig::max_solid_skip`]: `Some(0)` by default.
	pub max_solid_skip: Option<u64>,
}

impl Default for ReaderDownloadEntryConfig {
	fn default() -> Self {
		Self {
			max_solid_skip: EntryDownloadConfig::default().max_solid_skip,
		}
	}
}

/// An open archive: see [`Client::open_archive_reader`]. A clone is the same reader, which
/// [`close`](Self::close) closes for every clone.
#[derive(Clone)]
pub struct ArchiveReader {
	reader: Arc<Reader>,
}

impl Client {
	/// Opens `archive` for the calls of an [`ArchiveReader`], under `config`'s settings, which
	/// every call of the reader keeps.
	///
	/// A zip or 7z has its first chunk and its index read, and the index is held for the
	/// reader's later calls, which then start at their entries (a 7z's keys derived for it come
	/// with it). A tar or single compressed file has only its head read. Opening takes one of the
	/// [`ArchiveConfig::job_concurrency`] archive job slots for its own duration, reports its
	/// progress to `callback` (which gets no entries: [`ArchiveReader::list`] lists them) and can
	/// be paused and cancelled through `control`.
	///
	/// Fails as a listing does: a 7z whose index is encrypted needs the password here.
	pub async fn open_archive_reader(
		self: Arc<Self>,
		archive: RemoteFileType<'static>,
		config: ListConfig,
		callback: impl ListCallback,
		control: JobControl,
	) -> Result<ArchiveReader, ListFailed> {
		let config_of_client = self.archives().clone();
		let reader = Reader::new(
			Arc::new(ClientBackend::new(self)),
			archive,
			config_of_client,
			config,
		);
		reader.open(callback, control).await?;
		Ok(ArchiveReader {
			reader: Arc::new(reader),
		})
	}
}

impl UnauthClient {
	/// [`Client::open_archive_reader`] without a session: opens `archive`, a file a public link
	/// gives, reading its chunks through this client.
	pub async fn open_archive_reader(
		&self,
		archive: RemoteFileType<'static>,
		config: ListConfig,
		callback: impl ListCallback,
		control: JobControl,
	) -> Result<ArchiveReader, ListFailed> {
		let state = self.state();
		let name = archive.name().unwrap_or_default().to_owned();
		let reader = Reader::of(
			Budget::new(
				Arc::clone(state.memory_semaphore()),
				Lane::Interactive.priority(next_seq()),
			),
			UnauthFile::new(self.clone(), archive),
			name,
			state.archives().clone(),
			config,
		)
		.keeping();
		reader.open(callback, control).await?;
		Ok(ArchiveReader {
			reader: Arc::new(reader),
		})
	}
}

impl ArchiveReader {
	/// This reader's own id: a new one each time an archive is opened.
	pub fn id(&self) -> Uuid {
		self.reader.id
	}

	/// The id of its archive, which the [`ArchiveEntryId`]s of its entries carry: the file's
	/// uuid, so the ids [`Client::list_archive`] gives are this reader's too.
	pub fn archive_id(&self) -> Uuid {
		self.reader.source.id()
	}

	/// What the archive is; `None` only if opening could not tell, which fails the open.
	pub fn format(&self) -> Option<ArchiveFormat> {
		self.reader.format()
	}

	/// Whether the reader holds the archive's index right now. A held index can be given up
	/// for room another reader needs (see
	/// [`ArchiveConfig::retained_budget`](crate::fs::archive::ArchiveConfig::retained_budget)):
	/// the next call that needs it reads it again, and holds it again when it can.
	pub fn index_held(&self) -> bool {
		self.reader.index_held()
	}

	/// Gives up what the reader holds, and closes the readers of archives nested in it (see
	/// [`Self::open_nested`]). Every later call fails with [`ErrorKind::InvalidState`], and so
	/// does a range read already running, at its next chunk; a job already running (a listing,
	/// a download, a pass) runs to its end, keeping nothing for after it. Never waits on a lock,
	/// so a JS thread may call it.
	pub fn close(&self) {
		self.reader.close();
	}

	/// How `entry`'s bytes can be read (see [`EntryByteAccess`]): resolved from the index the
	/// reader holds (for a zip entry read by range, reading its local header too, through the
	/// chunks the reader keeps), then kept with the index. Fails as
	/// [`ArchiveReader::download_entry`] does, for an entry of another archive, one not in this
	/// one, a directory or link, or one an extraction would skip. A bare tar's file members are
	/// `Mapped` once a listing found where they lie (the reader lists the tar for it when it
	/// holds no listing), and a gzip tar's are `Seekable`; the members of a tar compressed
	/// otherwise and a single compressed file are `Sequential`.
	///
	/// When the reader gave up its index or its tar listing for room another reader needed, it
	/// reads it again: a job that takes one of the archive job slots, which `control` pauses and
	/// cancels. A listing read again is used for the call even when there is no room to keep it,
	/// so an entry's access never depends on that room.
	pub async fn entry_byte_access(
		&self,
		entry: ArchiveEntryId,
		control: JobControl,
	) -> Result<EntryByteAccess, Arc<Error>> {
		TransferNet::current_or_new()
			.in_lane(Lane::Interactive)
			.scope(self.reader.entry_byte_access(entry, &control))
			.await
	}

	/// Writes bytes `start..end` of `entry`, which has to be [`EntryByteAccess::Mapped`] or
	/// [`EntryByteAccess::Seekable`], to `writer`, then closes `writer`. A mapped entry's range
	/// reads only the archive's chunks it lies in, a few ahead while the client's file-IO budget
	/// has room for them, and those the reader keeps not at all. A seekable one is decoded from
	/// where the read of it before stopped, or from the nearest checkpoint before `start`, in
	/// steps of at most 1 MiB of output on the CPU pool, its output held to the reader's
	/// expansion limit; reads of one entry (of one member of a gzip tar) run one at a time, the
	/// reader decodes two steps at once at most (a read waiting on `writer` holds none), and it
	/// keeps the decoder state of the two streams read by range last, charging the checkpoints a
	/// read lays to its budget before laying them and giving that back however the read ends. The
	/// read takes no job slot unless the index or tar listing is read again (see
	/// [`Self::entry_byte_access`]), which `control` pauses; a cancel through it ends the read
	/// at once. The bytes are not checked against the entry's checksum, which covers it whole.
	/// Fails with [`ErrorKind::InvalidState`] for a range past the entry's end or an entry read
	/// only whole, and with
	/// [`ErrorKind::ArchiveWrongPassword`](crate::ErrorKind::ArchiveWrongPassword) when an
	/// encrypted entry's password check fails (ZipCrypto's lets 1 wrong password in 256 through,
	/// whose ranges then decode as damage or noise). Dropping the future stops the read.
	pub async fn read_entry_range<W>(
		&self,
		entry: ArchiveEntryId,
		start: u64,
		end: u64,
		writer: &mut W,
		control: JobControl,
	) -> Result<(), Arc<Error>>
	where
		W: AsyncWrite + Unpin + MaybeSend,
	{
		TransferNet::current_or_new()
			.in_lane(Lane::Interactive)
			.scope(
				self.reader
					.read_entry_range(entry, start, end, writer, &control),
			)
			.await
	}

	/// Reads `entries` in one ordered pass, in the archive's order whatever order they are given
	/// in: each is written to the writer `writer_for` resolves to, asked with its size when the
	/// archive states it as the pass reaches it (no writer: it is decoded and thrown away; an
	/// error ends the pass with it), and that writer is closed once the entry was checked
	/// against its checksum. The pass takes one of the
	/// [`ArchiveConfig::job_concurrency`] archive job slots and gives it back as soon as the last
	/// entry is written, the rest of the archive unread; a bare tar's members are read as ranges
	/// of it instead, with no slot. Ask for a window of entries, not the whole archive: each pass
	/// decodes a solid block from its start up to its first entry.
	///
	/// `max_solid_skip` bounds what the pass may decode and throw away to reach the entries, in
	/// all: in 7z solid blocks, solid RARs, and compressed tars. A pass over more fails with
	/// [`ErrorKind::ArchiveSolidSkipExceeded`](crate::ErrorKind::ArchiveSolidSkipExceeded):
	/// before any of it is read for a 7z, a RAR, and a compressed tar the reader holds a listing
	/// of; for a compressed tar it holds none of, as soon as what it threw away passes the bound.
	/// `None` allows any. Fails as
	/// [`ArchiveReader::download_entry`] does on an entry that is no file to read; progress goes
	/// to `callback`, and `control` pauses and cancels the pass, a wait for `writer_for` too. A
	/// writer that takes nothing for a minute, or a `writer_for` that does not answer for as long,
	/// fails the pass with [`ErrorKind::IO`], giving its job slot back.
	pub async fn read_entries<W, F, Fut>(
		&self,
		entries: &[ArchiveEntryId],
		writer_for: F,
		max_solid_skip: Option<u64>,
		callback: impl EntryDownloadCallback,
		control: JobControl,
	) -> Result<EntriesReadReport, EntriesReadFailed>
	where
		W: AsyncWrite + Unpin + MaybeSend,
		F: FnMut(ArchiveEntryId, Option<u64>) -> Fut + MaybeSend,
		Fut: Future<Output = Result<Option<W>, Error>> + MaybeSend,
	{
		self.reader
			.read_entries(entries, writer_for, max_solid_skip, callback, control)
			.await
	}

	/// Opens `entry`, an archive inside this one, as a reader of its own, which reads its bytes
	/// through this reader: an entry `Mapped` or `Seekable` (see [`ArchiveReader::entry_byte_access`])
	/// only, at most three archives deep. The nested reader has this one's settings but for
	/// `password`, and its entries carry an id derived from this archive's and the entry's, the
	/// same each time the entry is opened. The expansion limit counts what any archive of the
	/// chain decodes to against what the drive stores of the outermost one. Opening reads the
	/// nested archive's head and index, as [`Client::open_archive_reader`] does; a zip inside a
	/// deflated entry has its index at its end, so the entry is decoded once to there.
	///
	/// Fails with [`ErrorKind::ArchiveUnsupported`](crate::ErrorKind::ArchiveUnsupported) for an
	/// entry only read whole or front to back (extract it to open it), and past three levels.
	pub async fn open_nested(
		&self,
		entry: ArchiveEntryId,
		password: Option<ArchivePassword>,
		callback: impl ListCallback,
		control: JobControl,
	) -> Result<ArchiveReader, ListFailed> {
		let (bytes, name) = TransferNet::current_or_new()
			.in_lane(Lane::Interactive)
			.scope(self.reader.entry_bytes(entry, &control))
			.await
			.map_err(|error| JobFailed {
				report: ListReport::empty(),
				error,
			})?;
		let reader = Arc::new(Reader::nested(&self.reader, bytes, name, password));
		self.reader.adopt(&reader);
		reader.open(callback, control).await?;
		Ok(ArchiveReader { reader })
	}

	/// Writes the embedded preview of `entry`, a RAW photo (or another container microthumb
	/// walks), to `writer`, then closes `writer`: the JPEG its camera stored, byte for byte, but
	/// for a rotation only the container knows, spliced in as EXIF. `None`, `writer` closed
	/// empty, when it has none. Only an entry read by range (`Mapped` or `Seekable`, see
	/// [`ArchiveReader::entry_byte_access`]) is walked, through the few reads its container
	/// takes and never held whole; one read only whole or front to back fails with
	/// [`ErrorKind::ArchiveUnsupported`](crate::ErrorKind::ArchiveUnsupported).
	pub async fn write_entry_embedded_preview<W>(
		&self,
		entry: ArchiveEntryId,
		writer: &mut W,
		control: JobControl,
	) -> Result<Option<EmbeddedPreview>, Arc<Error>>
	where
		W: AsyncWrite + Unpin + MaybeSend,
	{
		TransferNet::current_or_new()
			.in_lane(Lane::Interactive)
			.scope(
				self.reader
					.write_entry_embedded_preview(entry, writer, &control),
			)
			.await
	}

	/// Lists the archive's entries, as [`Client::list_archive`] does with the reader's settings,
	/// a zip's or 7z's from the index the reader holds. A bare tar is walked by seeking past its
	/// members' data, so only the chunks its headers (and its PAX and GNU long-name records) lie
	/// in are read, and its hash is not checked; a compressed tar is read through. Where a tar's
	/// members lie is held as an index is, 16 bytes a member.
	pub async fn list(
		&self,
		callback: impl ListCallback,
		control: JobControl,
	) -> Result<ListReport, ListFailed> {
		self.reader.list(callback, control).await
	}

	/// Writes the data of `entry`, a file of the zip or 7z, to `writer`, then closes `writer`,
	/// as [`Client::download_archive_entry`] does with the reader's settings: checked against
	/// the CRC-32 or authentication code the archive has for it before `writer` is closed. Only
	/// the entry is read when the reader holds the index (and, for a 7z entry in a solid
	/// block, what the block stores before it). A bare tar's file member is read as a range of
	/// the archive, with no job slot, and `report.checked` is `false`: a tar has no checksum of
	/// its members. A compressed tar's or a single compressed file's fails with
	/// [`ErrorKind::ArchiveUnsupported`]: [`ArchiveReader::read_entries`] reads those.
	pub async fn download_entry<W>(
		&self,
		entry: ArchiveEntryId,
		writer: &mut W,
		config: ReaderDownloadEntryConfig,
		callback: impl EntryDownloadCallback,
		control: JobControl,
	) -> Result<EntryDownloadReport, EntryDownloadFailed>
	where
		W: AsyncWrite + Unpin + MaybeSend,
	{
		self.reader
			.download_entry(entry, writer, config.max_solid_skip, callback, control)
			.await
	}
}

/// What reads of a reader take turns on: a stream, and for the members of one stream read beside
/// each other, a member.
pub(crate) type FlightKey = (StreamKey, Option<u64>);

/// A listing's progress nobody hears of: a call that reads the index again for itself.
struct Unreported;

impl ListCallback for Unreported {
	fn on_entries_batch(&self, _: Vec<crate::fs::archive::extract::ArchiveEntry>) {}
	fn on_update(&self, _: crate::fs::archive::extract::ListUpdate) {}
}

/// What a reader holds and how it reads, over any drive backend.
pub(crate) struct Reader {
	/// The client's file-IO budget, which chunks in flight are drawn from.
	memory: Budget,
	/// The archive's bytes.
	source: Arc<dyn ArchiveBytes>,
	/// Its name, which tells some formats.
	name: String,
	id: Uuid,
	config: ArchiveConfig,
	settings: ListConfig,
	/// Read without a lock, which a JS thread never waits on.
	format: OnceLock<ArchiveFormat>,
	/// The readers of archives nested in this one, closed with it.
	nested: Mutex<Vec<Weak<Reader>>>,
	/// What it keeps between its calls; `None` for a reader of one call, which keeps nothing.
	retained: Option<Arc<Retained>>,
	/// How many archives it is nested in: 0 for an archive in the drive.
	depth: u8,
	/// See [`CodecLimits::expansion_base`](super::extract::codec::CodecLimits).
	expansion_base: Option<u64>,
	/// One lock per stream read by range, so its reads decode one at a time.
	/// Keyed by stream, and by member for the members of one stream read beside each other.
	flights: Mutex<SeededMap<FlightKey, Arc<tokio::sync::Mutex<()>>>>,
	/// Streams it decodes at once, at most [`READER_SEEKS`].
	seek_seats: Semaphore,
	closed: AtomicBool,
}

impl Reader {
	/// A reader of `archive` in the drive, under the client's `config` and the reader's
	/// `settings`.
	pub(crate) fn new<B: DriveBackend>(
		backend: Arc<B>,
		archive: RemoteFileType<'static>,
		config: ArchiveConfig,
		settings: ListConfig,
	) -> Self {
		Self::once(backend, archive, config, settings).keeping()
	}

	/// A reader for one call, which keeps nothing: what [`Client::list_archive`] and
	/// [`Client::download_archive_entry`] read through.
	pub(crate) fn once<B: DriveBackend>(
		backend: Arc<B>,
		archive: RemoteFileType<'static>,
		config: ArchiveConfig,
		settings: ListConfig,
	) -> Self {
		let name = archive.name().unwrap_or_default().to_owned();
		Self::of(
			// what an archive's reads take is waited on: a listing, an entry, a browse
			Budget::new(backend.memory(), Lane::Interactive.priority(next_seq())),
			DriveFile::new(backend, archive),
			name,
			config,
			settings,
		)
	}

	/// A reader for one call of `source`, named `name`, under the client's `memory` and
	/// `config` and the reader's `settings`.
	fn of(
		memory: Budget,
		source: Arc<dyn ArchiveBytes>,
		name: String,
		config: ArchiveConfig,
		settings: ListConfig,
	) -> Self {
		Self {
			memory,
			name,
			source,
			id: Uuid::new_v4(),
			config,
			settings,
			format: OnceLock::new(),
			nested: Mutex::default(),
			retained: None,
			depth: 0,
			expansion_base: None,
			flights: Mutex::default(),
			seek_seats: Semaphore::new(READER_SEEKS),
			closed: AtomicBool::new(false),
		}
	}

	/// This reader, keeping what its calls read for the calls after them.
	fn keeping(self) -> Self {
		Self {
			retained: Some(Retained::new(
				Arc::clone(&self.config.retained),
				self.config.retained_budget(),
			)),
			..self
		}
	}

	pub(crate) fn format(&self) -> Option<ArchiveFormat> {
		self.format.get().copied()
	}

	fn note_format(&self, format: Option<ArchiveFormat>) {
		if let Some(format) = format {
			// an archive's format does not change: the first one told stands
			let _ = self.format.set(format);
		}
	}

	pub(crate) fn index_held(&self) -> bool {
		self.retained
			.as_ref()
			.is_some_and(|retained| retained.holds_index())
	}

	/// Closes the reader, and the readers of archives nested in it with it. On the web it never
	/// waits on a lock (see [`Retained::close`]); elsewhere it waits the moment a call holds one,
	/// from any thread.
	pub(crate) fn close(self: &Arc<Self>) {
		if self.closed.swap(true, Ordering::SeqCst) {
			return;
		}
		if let Some(retained) = &self.retained {
			retained.close();
		}
		#[cfg(all(target_family = "wasm", target_os = "unknown"))]
		if !self.close_nested(false) {
			let reader = Arc::clone(self);
			drop(crate::runtime::spawn_task_maybe_send(async move {
				while !reader.close_nested(false) {
					crate::util::sleep(std::time::Duration::from_millis(1)).await;
				}
			}));
		}
		#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
		self.close_nested(true);
	}

	/// Closes the readers nested in this one, waiting for their list's lock when `wait`, else
	/// only when it is free; whether it did.
	fn close_nested(&self, wait: bool) -> bool {
		let mut nested = if wait {
			self.nested.lock().unwrap_or_else(PoisonError::into_inner)
		} else {
			match self.nested.try_lock() {
				Ok(nested) => nested,
				Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
				Err(std::sync::TryLockError::WouldBlock) => return false,
			}
		};
		let nested = std::mem::take(&mut *nested);
		for reader in nested.iter().filter_map(Weak::upgrade) {
			reader.close();
		}
		true
	}

	/// Takes `reader`, of an archive nested in this one, to close with this one; closed at once
	/// when this one is.
	fn adopt(&self, reader: &Arc<Self>) {
		let mut nested = self.nested.lock().unwrap_or_else(PoisonError::into_inner);
		nested.retain(|reader| reader.strong_count() > 0);
		nested.push(Arc::downgrade(reader));
		drop(nested);
		if self.closed.load(Ordering::SeqCst) {
			reader.close();
		}
	}

	/// The lock reads of `key` take, so they decode one at a time; one waiting goes on from
	/// where the one before it parked its cursor.
	pub(crate) fn flight(&self, key: FlightKey) -> Arc<tokio::sync::Mutex<()>> {
		let mut flights = self.flights.lock().unwrap_or_else(PoisonError::into_inner);
		// the locks no read holds or waits on go
		flights.retain(|_, flight| Arc::strong_count(flight) > 1);
		Arc::clone(flights.entry(key).or_default())
	}

	pub(crate) fn archive_uuid(&self) -> Uuid {
		self.source.id()
	}

	/// The error of a call on a closed reader.
	pub(crate) fn ensure_open(&self) -> Result<(), Error> {
		if self.closed.load(Ordering::SeqCst) {
			return Err(Error::custom(
				ErrorKind::InvalidState,
				"the archive reader is closed",
			));
		}
		Ok(())
	}

	/// Where the next job gets the index from: the one held, or read and handed back to be held.
	fn index_use(&self) -> IndexUse {
		match self.retained.as_ref().map(|retained| retained.index()) {
			Some(Some(index)) => IndexUse::Held(index),
			Some(None) => IndexUse::ReadAndReturn,
			None => IndexUse::Read,
		}
	}

	/// The archive's index: the one held, or else read again under `control`, which takes a job
	/// slot (and held again when it can be).
	pub(crate) async fn held_index(
		&self,
		control: &JobControl,
	) -> Result<Arc<HeldIndex>, Arc<Error>> {
		if let Some(index) = self.retained.as_ref().and_then(|retained| retained.index()) {
			return Ok(index);
		}
		let opened = open(self.read_job(control.clone()), Unreported)
			.await
			.map_err(|failed| failed.error)?;
		self.note_format(Some(opened.format));
		let index: Arc<HeldIndex> = Arc::from(opened.index.ok_or_else(|| {
			Arc::new(Error::custom(
				ErrorKind::InvalidState,
				"the archive has no index",
			))
		})?);
		self.hold_shared(Arc::clone(&index));
		Ok(index)
	}

	/// Holds `index` for the calls after this one, when there is room.
	pub(crate) fn hold_shared(&self, index: Arc<HeldIndex>) {
		if let Some(retained) = &self.retained
			&& !self.closed.load(Ordering::SeqCst)
		{
			retained.hold_index(index);
		}
	}

	/// Holds `index`, which a job read, for the calls after it.
	pub(crate) fn hold(&self, index: Option<Box<HeldIndex>>) {
		if let (Some(retained), Some(index)) = (&self.retained, index)
			&& !self.closed.load(Ordering::SeqCst)
		{
			retained.hold_index(Arc::from(index));
		}
	}

	pub(crate) async fn open(
		&self,
		callback: impl ListCallback,
		control: JobControl,
	) -> Result<(), ListFailed> {
		let opened = open(self.read_job(control), callback).await?;
		self.note_format(Some(opened.format));
		self.hold(opened.index);
		Ok(())
	}

	pub(crate) async fn list(
		&self,
		callback: impl ListCallback,
		control: JobControl,
	) -> Result<ListReport, ListFailed> {
		if let Err(error) = self.ensure_open() {
			return Err(JobFailed {
				report: ListReport::empty(),
				error: Arc::new(error),
			});
		}
		// a reader that keeps what it reads lists a bare tar by seeking past its members' data;
		// one for a single call reads it whole, as a listing always did, its hash checked
		let archive = self.source.id();
		let task = match self.retained {
			Some(_) => Task::ListSeeking { archive },
			None => Task::List { archive },
		};
		let listed = list(self.read_job(control), task, callback).await?;
		self.note_format(listed.report.format);
		self.hold(listed.index);
		Ok(listed.report)
	}

	pub(crate) async fn download_entry<W>(
		&self,
		entry: ArchiveEntryId,
		writer: &mut W,
		max_solid_skip: Option<u64>,
		callback: impl EntryDownloadCallback,
		control: JobControl,
	) -> Result<EntryDownloadReport, EntryDownloadFailed>
	where
		W: AsyncWrite + Unpin + MaybeSend,
	{
		if let Err(error) = self.ensure_open() {
			return Err(JobFailed {
				report: EntryDownloadReport::default(),
				error: Arc::new(error),
			});
		}
		if let Some(ArchiveFormat::Tar { codec: None }) = self.format()
			&& self.retained.is_some()
		{
			return self
				.download_member(entry, writer, callback, &control)
				.await;
		}
		let (downloaded, index) = download(
			self.read_job(control),
			entry,
			writer,
			max_solid_skip,
			callback,
		)
		.await;
		self.hold(index);
		downloaded
	}

	/// Downloads a bare tar's member, whose data lies in the archive as it is: as a range of the
	/// archive, which takes no job slot. A tar holds no checksum of its members.
	async fn download_member<W>(
		&self,
		entry: ArchiveEntryId,
		writer: &mut W,
		callback: impl EntryDownloadCallback,
		control: &JobControl,
	) -> Result<EntryDownloadReport, EntryDownloadFailed>
	where
		W: AsyncWrite + Unpin + MaybeSend,
	{
		let reporter = EntryDownloadReporter::new(callback, self.source.len());
		reporter.set_phase(EntryDownloadPhase::Reading);
		// the member's resolution and its read are the download's transfer
		let read = reporter
			.ops()
			.in_transfer(async {
				match self.resolve(entry, control).await {
					Ok(Resolved::Mapped { size, .. }) => {
						reporter.entry_found(Some(size));
						self.read_entry_range(entry, 0, size, writer, control)
							.await
							.map(|()| size)
					}
					Ok(
						Resolved::Seekable { .. }
						| Resolved::Whole { .. }
						| Resolved::Sequential { .. },
					) => Err(Arc::new(EntryDownloadError::NotIndexed.into())),
					Err(error) => Err(error),
				}
			})
			.await;
		match read {
			Ok(size) => {
				reporter.wrote(size);
				reporter.finish(EntryDownloadPhase::Done);
				Ok(EntryDownloadReport {
					bytes_written: size,
					bytes_read: size,
					checked: false,
				})
			}
			Err(error) => {
				reporter.finish(if error.kind() == ErrorKind::Cancelled {
					EntryDownloadPhase::Cancelled
				} else {
					EntryDownloadPhase::Failed
				});
				Err(JobFailed {
					report: EntryDownloadReport::default(),
					error,
				})
			}
		}
	}

	/// What a job of this reader reads, and how.
	pub(crate) fn read_job(&self, control: JobControl) -> ReadJob {
		ReadJob {
			memory: self.memory.clone(),
			source: Arc::clone(&self.source),
			name: self.name.clone(),
			expansion_base: self.expansion_base,
			config: self.config.clone(),
			settings: self.settings.clone(),
			index: self.index_use(),
			chunks: self.retained.clone(),
			control,
		}
	}
}

#[cfg(test)]
mod tests;
