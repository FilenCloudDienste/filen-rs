//! The archive as a reading codec gets it, for an extraction, a listing and a compression's
//! read-back alike: fetched chunk by chunk as the codec asks, a few chunks ahead when the
//! client's memory has room right now, and hashed as it is read; and the driver of a job that
//! only reads its archive (a listing, an entry's download), which serves it, takes its events and
//! its result, and gives it up when it stops moving.

use std::{collections::VecDeque, sync::Arc, time::Duration};

use filen_types::{crypto::Blake3Hash, fs::Uuid};
use futures::{AsyncWrite, AsyncWriteExt, StreamExt, stream::FuturesOrdered};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};

use crate::{
	Error, ErrorKind,
	auth::unauth::UnauthClient,
	clock::LoopTimer,
	consts::{CALLBACK_INTERVAL, CHUNK_SIZE_U64, FULL_CHUNK_BYTES},
	error::ContentHashMismatchError,
	fs::{
		HasUUID,
		archive::{
			config::ArchiveConfig,
			extract::report::ReadsArchive,
			retained::Retained,
			worker::{StallWatch, WorkerEvent, WorkerLink, codec_failed, worker_died},
		},
		drive_job::{Fatal, backend::DriveBackend, cancelled},
		file::{
			enums::RemoteFileType,
			read::{check_chunks_consistent, chunk_plaintext_len, fetch_decrypted_chunk_data},
			traits::{HasFileInfo, HasRemoteFileInfo},
		},
	},
	job::{
		JobControl, Stopped,
		report::{JobPhase, JobState, OpGuard, Ops, Reporter},
	},
	util::{MaybeArc, MaybeParallelHasher, MaybeSend, MaybeSendBoxFuture},
};

/// Longest a job that only reads its archive waits on where its entries go before it fails and
/// gives back its job slot: since the writer last took a byte, or for a close or a writer asked
/// for. A stream nobody drains never keeps every other archive job waiting on the slot (the one
/// of a whole page, on the web); one that drains, however slowly, is waited for.
#[cfg(not(test))]
pub(crate) const SINK_STALL_TIMEOUT: Duration = super::worker::ARCHIVE_STALL_TIMEOUT;
#[cfg(test)]
pub(crate) const SINK_STALL_TIMEOUT: Duration = Duration::from_millis(500);

/// Most of an entry's data handed to its writer at once, so taking any of it counts as progress.
const PROGRESS_SLICE: usize = 64 << 10;

/// Writes `data` to `writer`, failed once the writer took nothing for [`SINK_STALL_TIMEOUT`]:
/// the wait starts again with every slice of it the writer takes.
pub(crate) async fn write_unstalled<W: AsyncWrite + Unpin>(
	writer: &mut W,
	data: &[u8],
) -> Result<(), Error> {
	// One timer for every slice, where a timer per slice would set a timer for each 64 KiB the
	// writer does not take at once.
	let mut stall = LoopTimer::default();
	let mut at = 0;
	while at < data.len() {
		let slice = &data[at..data.len().min(at + PROGRESS_SLICE)];
		let taken = unstalled_on(&mut stall, writer.write(slice)).await??;
		if taken == 0 {
			return Err(std::io::Error::from(std::io::ErrorKind::WriteZero).into());
		}
		at += taken;
	}
	Ok(())
}

/// `work` on where a job's entries go, failed once it made no progress for
/// [`SINK_STALL_TIMEOUT`].
pub(crate) async fn unstalled<T>(work: impl Future<Output = T>) -> Result<T, Error> {
	unstalled_on(&mut LoopTimer::default(), work).await
}

/// [`unstalled`], waiting on `stall`.
async fn unstalled_on<T>(stall: &mut LoopTimer, work: impl Future<Output = T>) -> Result<T, Error> {
	tokio::select! {
		biased;
		done = work => Ok(done),
		() = stall.after(SINK_STALL_TIMEOUT) => Err(Error::custom(
			ErrorKind::IO,
			format!("where the entry goes took nothing for {SINK_STALL_TIMEOUT:?}"),
		)),
	}
}

/// Chunks fetched ahead of a codec, memory permitting: of the archive it reads, or of the
/// sources a compression reads.
pub(crate) const PREFETCH_CHUNKS: usize = 4;

/// A fetched chunk under the key it was fetched for (by default its index in the file), with
/// the memory it holds and the operation in flight it counts as.
pub(crate) type FetchedChunk<K = u64> = (K, Result<Vec<u8>, Error>, OwnedSemaphorePermit, OpGuard);

/// Memory for one chunk: `slot` (the job's floor of one input or one output chunk) when free,
/// else the client's `memory` if it has room now, else nothing.
pub(crate) fn take_memory(
	slot: &Arc<Semaphore>,
	memory: &Arc<Semaphore>,
) -> Option<OwnedSemaphorePermit> {
	Arc::clone(slot).try_acquire_owned().ok().or_else(|| {
		Arc::clone(memory)
			.try_acquire_many_owned(
				u32::try_from(FULL_CHUNK_BYTES).expect(
					"a full chunk is about 1 MiB, far below u32::MAX (should be impossible)",
				),
			)
			.ok()
	})
}

/// Moves the chunk the codec is reading, `reading`, onto the job's `slot` when it took the
/// client's memory instead: once a pause dropped everything fetched ahead, nothing else holds
/// the slot, and so a paused job holds none of the client's budget.
pub(crate) fn hold_on_slot(reading: &mut Option<OwnedSemaphorePermit>, slot: &Arc<Semaphore>) {
	if reading.is_some()
		&& let Ok(permit) = Arc::clone(slot).try_acquire_owned()
	{
		*reading = Some(permit);
	}
}

/// `data`, fetched as chunk `index` of `file`, when it holds as much as that chunk does: a
/// short one would shift everything after it.
pub(crate) fn whole_chunk(
	file: &RemoteFileType<'static>,
	index: u64,
	data: Vec<u8>,
) -> Result<Vec<u8>, Error> {
	let expected = chunk_plaintext_len(file.size(), index);
	if data.len() as u64 == expected {
		return Ok(data);
	}
	Err(Error::custom(
		ErrorKind::Response,
		format!(
			"chunk {index} of {} holds {} bytes instead of {expected}",
			file.uuid(),
			data.len()
		),
	))
}

/// What a reading codec reads: the plaintext of a file in the drive, or of an entry of an
/// archive another reader opened. `Send` and `Sync` on wasm too, so that a reader holding one
/// moves to the commander thread its calls run on.
pub(crate) trait ArchiveBytes: Send + Sync + 'static {
	/// Its length in bytes.
	fn len(&self) -> u64;
	/// What it is known by: a drive file's uuid, a nested archive's derived id.
	fn id(&self) -> Uuid;
	/// The BLAKE3 hash its metadata declares, which a whole read is checked against.
	fn hash(&self) -> Option<Blake3Hash>;
	/// Whether its chunks can be read as it states them; checked before a job starts.
	fn check(&self) -> Result<(), Error> {
		Ok(())
	}
	/// Plaintext chunk `index`, of [`CHUNK_SIZE`](crate::consts::CHUNK_SIZE) bytes but for the
	/// last one, checked to be whole.
	fn chunk(&self, index: u64) -> MaybeSendBoxFuture<'_, Result<Vec<u8>, Error>>;
}

/// A file in the drive, read through `backend`.
pub(crate) struct DriveFile<B> {
	backend: Arc<B>,
	file: RemoteFileType<'static>,
}

impl<B: DriveBackend> DriveFile<B> {
	pub(crate) fn new(backend: Arc<B>, file: RemoteFileType<'static>) -> Arc<Self> {
		Arc::new(Self { backend, file })
	}
}

impl<B: DriveBackend> ArchiveBytes for DriveFile<B> {
	fn len(&self) -> u64 {
		self.file.size()
	}

	fn id(&self) -> Uuid {
		self.file.uuid()
	}

	fn hash(&self) -> Option<Blake3Hash> {
		self.file.hash()
	}

	fn check(&self) -> Result<(), Error> {
		check_chunks_consistent(self.file.chunks(), self.file.size())
	}

	fn chunk(&self, index: u64) -> MaybeSendBoxFuture<'_, Result<Vec<u8>, Error>> {
		Box::pin(async move {
			let data = self.backend.fetch_chunk(&self.file, index).await?;
			whole_chunk(&self.file, index, data)
		})
	}
}

/// A file read without a session, as a public link gives it: through `client`.
pub(crate) struct UnauthFile {
	client: UnauthClient,
	file: RemoteFileType<'static>,
}

impl UnauthFile {
	pub(crate) fn new(client: UnauthClient, file: RemoteFileType<'static>) -> Arc<Self> {
		Arc::new(Self { client, file })
	}
}

impl ArchiveBytes for UnauthFile {
	fn len(&self) -> u64 {
		self.file.size()
	}

	fn id(&self) -> Uuid {
		self.file.uuid()
	}

	fn hash(&self) -> Option<Blake3Hash> {
		self.file.hash()
	}

	fn check(&self) -> Result<(), Error> {
		check_chunks_consistent(self.file.chunks(), self.file.size())
	}

	fn chunk(&self, index: u64) -> MaybeSendBoxFuture<'_, Result<Vec<u8>, Error>> {
		Box::pin(async move {
			let data = fetch_decrypted_chunk_data(&self.client, &self.file, index, None).await?;
			whole_chunk(&self.file, index, data)
		})
	}
}

struct ArchiveInput {
	source: Arc<dyn ArchiveBytes>,
	chunks: u64,
	/// Chunks past this one are fetched only when the codec asks for them: none of what the
	/// job reads lies there.
	ahead_end: u64,
	next_fetch: u64,
	fetches: FuturesOrdered<MaybeSendBoxFuture<'static, FetchedChunk>>,
	/// Fetched chunks the codec has not asked for yet; held only while the feed counts as
	/// running, which counts them in flight.
	ready: VecDeque<(u64, Vec<u8>, OwnedSemaphorePermit)>,
	/// The chunk the codec is reading, released when it asks for the next.
	reading: Option<OwnedSemaphorePermit>,
	/// The chunk the codec reads next.
	served: u64,
	/// Chunks served one after another since the codec last jumped.
	run: u64,
	/// The archive's plaintext as the codec read it, in order.
	hasher: blake3::Hasher,
	/// The codec read the archive front to back, once: `hasher` covers it all.
	sequential: bool,
	ask: Option<(u64, oneshot::Sender<Arc<Vec<u8>>>)>,
	/// The job's floor of input: one chunk it can always take, outside the client's budget, so
	/// it never waits on memory a transfer or another job holds.
	slot: Arc<Semaphore>,
	/// The client's file-IO budget, for what goes beyond the floor.
	memory: Arc<Semaphore>,
	/// Where the reader whose job this is keeps the chunks read last, for its later jobs: one
	/// asked for that is kept is served from there.
	kept: Option<Arc<Retained>>,
}

impl ArchiveInput {
	fn new(
		memory: Arc<Semaphore>,
		source: Arc<dyn ArchiveBytes>,
		kept: Option<Arc<Retained>>,
		read_end: Option<u64>,
	) -> Self {
		let chunks = source.len().div_ceil(CHUNK_SIZE_U64);
		Self {
			chunks,
			ahead_end: read_end.map_or(chunks, |end| end.div_ceil(CHUNK_SIZE_U64).min(chunks)),
			memory,
			source,
			next_fetch: 0,
			fetches: FuturesOrdered::new(),
			ready: VecDeque::new(),
			reading: None,
			served: 0,
			run: 0,
			hasher: blake3::Hasher::new(),
			sequential: true,
			ask: None,
			slot: Arc::new(Semaphore::new(1)),
			kept,
		}
	}

	fn source(&self) -> &Arc<dyn ArchiveBytes> {
		&self.source
	}

	/// The codec asks for chunk `index`, which means it is done with the one before; answered
	/// by [`Self::advance`] once the chunk is in.
	fn ask(&mut self, index: u64, reply: oneshot::Sender<Arc<Vec<u8>>>) {
		self.reading = None;
		if index != self.served {
			// a jump (a zip is read from its end): what was fetched ahead is of no use
			self.sequential = false;
			self.fetches = FuturesOrdered::new();
			self.ready.clear();
			self.next_fetch = index;
			self.served = index;
			self.run = 0;
		}
		// one not fetched yet, and kept by the reader, needs no fetch
		if index >= self.next_fetch
			&& let Some(data) = self.kept.as_ref().and_then(|kept| kept.chunk(index))
		{
			self.next_fetch = index + 1;
			self.served = index + 1;
			self.run += 1;
			self.hasher.update_maybe_par(&data);
			let _ = reply.send(data);
			return;
		}
		self.ask = Some((index, reply));
		self.serve_ask();
	}

	/// The codec ended: it holds no chunk any more.
	fn codec_done(&mut self) {
		self.reading = None;
	}

	/// Whether the codec waits on a chunk.
	fn owes_codec(&self) -> bool {
		self.ask.is_some()
	}

	fn fetching(&self) -> bool {
		!self.fetches.is_empty()
	}

	/// The next chunk fetched, in the order they were asked for.
	async fn fetched(&mut self) -> Option<FetchedChunk> {
		self.fetches.next().await
	}

	/// Answers the codec when its chunk is in, and fetches ahead while memory is free right
	/// now; `ops` counts the fetches in flight.
	fn advance(&mut self, ops: &Ops) {
		self.serve_ask();
		// Nothing is fetched ahead of what the codec asks for until it has read two chunks one
		// after the other, since it started or last jumped: a zip or 7z reads its head, then its
		// index at the end, then entries anywhere, and chunks fetched ahead of a read that jumps
		// go unread (all of them, when only the index is listed).
		let ahead = if self.run >= 2 { PREFETCH_CHUNKS } else { 1 };
		while self.fetches.len() + self.ready.len() < ahead
			&& self.next_fetch < self.chunks
			// short of a run, or past where the job's data ends, only the chunk the codec waits
			// for
			&& (ahead > 1 && self.next_fetch < self.ahead_end
				|| self.ask.is_some() && self.next_fetch <= self.served)
		{
			let Some(permit) = take_memory(&self.slot, &self.memory) else {
				break;
			};
			let index = self.next_fetch;
			self.next_fetch += 1;
			let source = Arc::clone(&self.source);
			let op = ops.op();
			self.fetches.push_back(Box::pin(ops.in_transfer(async move {
				let result = source.chunk(index).await;
				(index, result, permit, op)
			})) as MaybeSendBoxFuture<'static, _>);
		}
	}

	/// Takes in a fetched chunk; the error that ends the job when it failed or came back short.
	fn fetch_finished(&mut self, (index, result, permit, _op): FetchedChunk) -> Result<(), Error> {
		self.ready.push_back((index, result?, permit));
		self.serve_ask();
		Ok(())
	}

	fn serve_ask(&mut self) {
		let Some((index, _)) = &self.ask else {
			return;
		};
		if self.ready.front().is_none_or(|(ready, ..)| ready != index) {
			return;
		}
		let (index, data, permit) = self.ready.pop_front().expect("just checked");
		let (_, reply) = self.ask.take().expect("just checked");
		self.reading = Some(permit);
		self.served += 1;
		self.run += 1;
		self.hasher.update_maybe_par(&data);
		let data = Arc::new(data);
		if let Some(kept) = &self.kept {
			kept.keep_chunk(index, Arc::clone(&data));
		}
		let _ = reply.send(data);
	}

	fn drop_prefetched(&mut self) {
		self.fetches = FuturesOrdered::new();
		self.ready.clear();
		// the codec reads in order, so fetching starts again at the chunk it needs next
		self.next_fetch = self.served;
	}

	/// Drops every fetch and what was fetched, and the codec's ask: the job is stopping.
	fn drop_all(&mut self) {
		self.drop_prefetched();
		self.ask = None;
	}

	/// Gives back everything, once the codec is done with the archive (a zip's or 7z's index
	/// chunks may have been fetched again for their entries).
	fn release(&mut self) {
		self.drop_all();
		self.reading = None;
	}

	/// Waits out a pause holding nothing but the chunk the codec is reading: prefetched chunks
	/// are given back, and so is `running`, taken again once the pause is over.
	async fn wait_out_pause<S: JobState>(
		&mut self,
		running: &mut Option<OpGuard>,
		reporter: &MaybeArc<Reporter<S>>,
		control: &JobControl,
	) -> Result<(), Stopped> {
		self.drop_prefetched();
		// the chunk the codec is reading stays with it, part of its state
		hold_on_slot(&mut self.reading, &self.slot);
		// last, so the job counts as paused only now
		*running = None;
		reporter.checkpoint(control).await?;
		*running = Some(reporter.op());
		Ok(())
	}

	/// The hash of the whole archive, when the codec read it front to back, once.
	fn read_whole(&self) -> Option<Blake3Hash> {
		(self.sequential && self.served == self.chunks)
			.then(|| Blake3Hash::from(self.hasher.finalize()))
	}
}

/// A reading codec and the archive it reads, as the drivers of an extraction, a listing and a
/// compression's read-back all serve it: its asks answered from the archive, its events and its
/// result taken, and the codec given up on once it stops moving.
pub(crate) struct CodecFeed<T> {
	input: ArchiveInput,
	link: WorkerLink<Result<T, Error>>,
	/// Counts the feed as an operation in flight while the codec reads, so the job is only
	/// reported paused once the feed gave back everything it held on top of the codec's chunk.
	running: Option<OpGuard>,
	stall: StallWatch,
	stage: Stage,
}

/// How far the feed has taken what the codec sends.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
	/// Its events still come.
	Events,
	/// Its events ended: its result comes next.
	Result,
	/// Its result was taken, or the codec given up on.
	Done,
}

/// What [`CodecFeed::next`] took.
pub(crate) enum Fed<T> {
	/// A chunk fetched came in; `Err` with the error that ends the job when it failed or came
	/// back short.
	Fetched(Result<(), Error>),
	/// The codec asked for a chunk, handed over once it is in (at once, when it already was).
	Asked,
	Event(WorkerEvent),
	/// The codec sends no more events.
	EventsClosed,
	/// The codec returned: how, or [`worker_died`] when it went without saying.
	Finished(Result<T, Error>),
}

impl<T> CodecFeed<T> {
	/// A feed of `source` to the codec at the other end of `link`, counted as `running`, the
	/// chunks it reads kept in `chunks` when it is a reader's job, and nothing past `read_end`
	/// fetched ahead; what goes beyond the job's floor of one chunk draws on the client's
	/// `memory`.
	pub(crate) fn new(
		memory: Arc<Semaphore>,
		source: Arc<dyn ArchiveBytes>,
		link: WorkerLink<Result<T, Error>>,
		running: OpGuard,
		chunks: Option<Arc<Retained>>,
		read_end: Option<u64>,
	) -> Self {
		Self {
			input: ArchiveInput::new(memory, source, chunks, read_end),
			link,
			running: Some(running),
			stall: StallWatch::default(),
			stage: Stage::Events,
		}
	}

	/// The next of: a fetch finishing, the codec's next event when `take_events`, and its result
	/// once its events ended, when `take_result`. Cancel-safe, as a branch of the driver's own
	/// `select!`: nothing is taken until it is returned.
	pub(crate) async fn next(&mut self, take_events: bool, take_result: bool) -> Fed<T> {
		let take_events = take_events && self.stage == Stage::Events;
		let take_result = take_result && self.stage == Stage::Result;
		tokio::select! {
			biased;
			Some(fetched) = self.input.fetched(), if self.input.fetching() => {
				Fed::Fetched(self.input.fetch_finished(fetched))
			}
			event = self.link.events.recv(), if take_events => match event {
				Some(WorkerEvent::Ask {
					source: _,
					index,
					reply,
				}) => {
					self.input.ask(index, reply);
					Fed::Asked
				}
				Some(event) => Fed::Event(event),
				None => {
					self.stage = Stage::Result;
					Fed::EventsClosed
				}
			},
			result = &mut self.link.done, if take_result => {
				self.stage = Stage::Done;
				self.input.codec_done();
				Fed::Finished(result.unwrap_or_else(|_| Err(worker_died())))
			}
			else => std::future::pending().await,
		}
	}

	/// Answers the codec when its chunk is in, and fetches ahead while memory is free right now;
	/// `ops` counts the fetches in flight.
	pub(crate) fn advance(&mut self, ops: &Ops) {
		self.input.advance(ops);
	}

	pub(crate) fn fetching(&self) -> bool {
		self.input.fetching()
	}

	/// Whether the codec waits on a chunk.
	pub(crate) fn owes_codec(&self) -> bool {
		self.input.owes_codec()
	}

	pub(crate) fn source(&self) -> &Arc<dyn ArchiveBytes> {
		self.input.source()
	}

	pub(crate) fn events_closed(&self) -> bool {
		self.stage != Stage::Events
	}

	/// Bytes of the archive the codec has read, each counted once.
	pub(crate) fn bytes_read(&self) -> u64 {
		self.link.shared.input_bytes()
	}

	/// The hash of the whole archive, when the codec read it front to back, once.
	pub(crate) fn read_whole(&self) -> Option<Blake3Hash> {
		self.input.read_whole()
	}

	/// How the archive fails its hash: when the codec read it whole, front to back and once, and
	/// what it read is not what the archive's metadata declares. `None` when it matches, or
	/// cannot be checked: read only in part or out of order, or with no hash in its metadata.
	pub(crate) fn hash_mismatch(&self) -> Option<ContentHashMismatchError> {
		let source = self.source();
		let (expected, actual) = (source.hash()?, self.read_whole()?);
		ContentHashMismatchError::check(source.id(), expected, actual).err()
	}

	/// Drops every fetch and what was fetched, and the codec's ask: the job is stopping.
	pub(crate) fn drop_all(&mut self) {
		self.input.drop_all();
	}

	/// Gives back what only the codec needed, once it is done: chunks prefetched past its last
	/// read (a zip's or 7z's index chunks, fetched again for its entries). What follows holds
	/// nothing while it waits out a pause.
	pub(crate) fn release(&mut self) {
		self.input.release();
		self.running = None;
	}

	/// Waits out a pause holding nothing but the chunk the codec is reading (see
	/// [`ArchiveInput::wait_out_pause`]).
	pub(crate) async fn wait_out_pause<S: JobState>(
		&mut self,
		reporter: &MaybeArc<Reporter<S>>,
		control: &JobControl,
	) -> Result<(), Stopped> {
		self.input
			.wait_out_pause(&mut self.running, reporter, control)
			.await
	}

	/// One tick, every [`CALLBACK_INTERVAL`](crate::consts::CALLBACK_INTERVAL): whether the
	/// codec was given up on, having made no progress while the driver `owed` it nothing (a
	/// chunk it waits on counts as owed, and so does anything once it returned).
	pub(crate) fn give_up_if_stalled(&mut self, owed: bool) -> bool {
		let owed = owed || self.input.owes_codec() || self.stage == Stage::Done;
		let archive = self.input.source().id();
		if !self.stall.give_up_if_stalled(&self.link, owed, archive) {
			return false;
		}
		self.stage = Stage::Done;
		true
	}
}

/// The parts of a job that reads an archive which [`start_reading`] borrows for its one call.
pub(crate) struct ReadingJob<'a, S: JobState> {
	pub(crate) config: &'a ArchiveConfig,
	pub(crate) control: &'a JobControl,
	pub(crate) reporter: &'a MaybeArc<Reporter<S>>,
	/// The phase the job reports once the codec starts.
	pub(crate) reading: S::Phase,
	/// What the job's report calls it.
	pub(crate) name: &'a str,
	/// Where a reader whose job this is keeps the chunks read last.
	pub(crate) chunks: Option<Arc<Retained>>,
	/// Where in the archive the data the job reads ends, when known: nothing past it is
	/// fetched ahead.
	pub(crate) read_end: Option<u64>,
}

/// Starts a job that reads `archive` through a codec: checks its chunks, waits for a job slot
/// (holding nothing meanwhile, see [`ArchiveConfig::admit`]), enters the job's `reading` phase
/// and starts the codec. The slot, held until dropped, and the codec's feed; `Err` with the
/// phase the job ends in and why.
pub(crate) async fn start_reading<S: JobState, T>(
	memory: Arc<Semaphore>,
	source: Arc<dyn ArchiveBytes>,
	job: ReadingJob<'_, S>,
	start: impl FnOnce() -> Result<WorkerLink<Result<T, Error>>, Error>,
) -> Result<(OwnedSemaphorePermit, CodecFeed<T>), (S::Phase, Arc<Error>)> {
	let ReadingJob {
		config,
		control,
		reporter,
		reading,
		name,
		chunks,
		read_end,
	} = job;
	if let Err(error) = source.check() {
		return Err((S::Phase::FAILED, Arc::new(error)));
	}
	// leased before the codec starts, so a waiting job holds nothing
	let Ok(lease) = config.admit(control, &reporter.ops()).await else {
		reporter.wind_down(control);
		return Err((S::Phase::CANCELLED, cancelled(name)));
	};
	reporter.set_phase(reading);
	let link = start().map_err(|error| (S::Phase::FAILED, Arc::new(error)))?;
	Ok((
		lease,
		CodecFeed::new(memory, source, link, reporter.op(), chunks, read_end),
	))
}

/// Takes a read-only job's codec events, one at a time, in archive order.
pub(crate) trait FeedSink {
	/// Takes `event`; `Err` ends the job with that error.
	fn take(&mut self, event: WorkerEvent) -> impl Future<Output = Result<(), Error>> + MaybeSend;
}

/// The driver of a job that only reads its archive (a listing, an entry's download): it creates
/// nothing in the drive.
pub(crate) struct ReadingDriver<'j, S: JobState, T> {
	feed: CodecFeed<T>,
	control: &'j JobControl,
	reporter: &'j MaybeArc<Reporter<S>>,
	/// How the archive ended, once the codec returned it.
	pub(crate) end: Option<T>,
	pub(crate) fatal: Fatal,
}

impl<'j, S: ReadsArchive, T> ReadingDriver<'j, S, T> {
	pub(crate) fn new(
		feed: CodecFeed<T>,
		control: &'j JobControl,
		reporter: &'j MaybeArc<Reporter<S>>,
	) -> Self {
		Self {
			feed,
			control,
			reporter,
			end: None,
			fatal: Fatal::default(),
		}
	}

	/// Serves the codec until it has returned, handing its events to `sink`; `Err` when stopped.
	pub(crate) async fn run(&mut self, sink: &mut impl FeedSink) -> Result<(), Stopped> {
		// Restarted every turn: it ticks once nothing else happened for an interval.
		let mut tick = LoopTimer::default();
		loop {
			let pause_requested = self.control.is_pause_requested();
			self.reporter.set_pause_requested(pause_requested);
			if self.control.is_stopping() {
				// nothing a job that only reads has to finish
				self.feed.drop_all();
				self.reporter.wind_down(self.control);
				return Err(Stopped);
			}
			if self.feed.events_closed() && (self.end.is_some() || self.fatal.error().is_some()) {
				self.feed.release();
				return Ok(());
			}
			if pause_requested {
				if !self.feed.fetching() {
					self.feed
						.wait_out_pause(self.reporter, self.control)
						.await?;
					continue;
				}
			} else {
				self.feed.advance(&self.reporter.ops());
				self.report_bytes_read();
			}
			tokio::select! {
				biased;
				() = self.control.stopping() => {},
				() = self.control.pause_changed(pause_requested) => {},
				fed = self.feed.next(!pause_requested, true) => match fed {
					Fed::Fetched(result) => {
						if let Err(error) = result {
							self.fatal.stop(Arc::new(error), self.control, &**self.reporter);
						}
						self.report_bytes_read();
					}
					Fed::Asked => self.report_bytes_read(),
					Fed::Event(event) => {
						if let Err(error) = sink.take(event).await {
							self.fatal.stop(Arc::new(error), self.control, &**self.reporter);
						}
					}
					Fed::EventsClosed => {}
					Fed::Finished(result) => self.codec_finished(result),
				},
				() = tick.after(CALLBACK_INTERVAL) => self.tick(pause_requested),
			}
		}
	}

	/// Takes the codec's result. An archive it read whole that does not match its hash fails the
	/// job, as it fails an extraction (see [`CodecFeed::hash_mismatch`]): a listing's entries,
	/// or an entry's data written, came from data that is not the file's.
	fn codec_finished(&mut self, result: Result<T, Error>) {
		match result {
			Ok(end) => {
				self.end = Some(end);
				if let Some(mismatch) = self.feed.hash_mismatch() {
					self.fatal.record(Arc::new(mismatch.into()));
				}
			}
			Err(error) => {
				// an error the driver caused (it failed a fetch) is already the job's
				let archive = self.feed.source().id();
				if codec_failed(archive, &error, self.fatal.error().is_some()) {
					// an archive read whole that does not match its hash fails as such, whatever
					// its codec made of the data that is not the file's
					let error = self.feed.hash_mismatch().map_or(error, Error::from);
					self.fatal.record(Arc::new(error));
				}
			}
		}
	}

	/// Bytes of the archive the codec has read, each counted once.
	pub(crate) fn bytes_read(&self) -> u64 {
		self.feed.bytes_read()
	}

	/// Reports the bytes of the archive the codec has read.
	fn report_bytes_read(&self) {
		self.reporter.set_bytes_read(self.bytes_read());
	}

	fn tick(&mut self, pause_requested: bool) {
		self.report_bytes_read();
		self.reporter.tick();
		if self.feed.give_up_if_stalled(pause_requested) {
			self.fatal
				.stop(Arc::new(worker_died()), self.control, &**self.reporter);
		}
	}
}

#[cfg(test)]
mod tests {
	use filen_types::fs::Uuid;

	use super::*;
	use crate::{
		consts::CHUNK_SIZE,
		fs::{
			archive::{
				extract::{
					ExtractCallback, ExtractUpdate, ExtractedTopLevel,
					report::Reporter as ExtractReporter,
				},
				test_support::pattern,
			},
			drive_job::test_support::{FakeBackend, remote_file},
		},
	};

	struct Ignore;

	impl ExtractCallback for Ignore {
		fn on_top_level_batch(&self, _: Vec<ExtractedTopLevel>) {}
		fn on_update(&self, _: ExtractUpdate) {}
	}

	/// Answers the codec asking for chunk `index`, then lets `input` fetch ahead; the chunk it
	/// fetches next.
	async fn read(input: &mut ArchiveInput, ops: &Ops, index: u64) -> u64 {
		let (reply, answer) = oneshot::channel();
		input.ask(index, reply);
		while input.owes_codec() {
			input.advance(ops);
			let fetched = input
				.fetched()
				.await
				.expect("the chunk asked for is fetched");
			input.fetch_finished(fetched).unwrap();
		}
		answer.await.unwrap();
		input.advance(ops);
		input.next_fetch
	}

	#[tokio::test]
	async fn chunks_are_fetched_ahead_only_after_two_read_one_after_the_other() {
		let bytes = pattern(20 * CHUNK_SIZE, 1);
		let archive = remote_file(
			Uuid::from_u128(1),
			Uuid::from_u128(2),
			"a.zip",
			&bytes,
			None,
		);
		let mut backend = FakeBackend::new(Uuid::from_u128(3)).with_memory(8);
		backend.contents.insert(archive.uuid(), bytes);
		let memory = backend.memory();
		let source = DriveFile::new(Arc::new(backend), archive);
		let mut input = ArchiveInput::new(memory, source, None, None);
		let reporter = ExtractReporter::new(Ignore, 0);
		let ops = reporter.ops();
		// a zip's head, then its index at the end: nothing fetched ahead of either
		assert_eq!(read(&mut input, &ops, 0).await, 1);
		assert_eq!(read(&mut input, &ops, 18).await, 19);
		// two in a row: four ahead
		assert_eq!(read(&mut input, &ops, 19).await, 20);
		assert_eq!(read(&mut input, &ops, 3).await, 4);
		assert_eq!(read(&mut input, &ops, 4).await, 9);
	}

	#[tokio::test]
	async fn nothing_is_fetched_ahead_past_where_the_jobs_data_ends() {
		let bytes = pattern(20 * CHUNK_SIZE, 2);
		let archive = remote_file(
			Uuid::from_u128(1),
			Uuid::from_u128(2),
			"a.zip",
			&bytes,
			None,
		);
		let mut backend = FakeBackend::new(Uuid::from_u128(3)).with_memory(8);
		backend.contents.insert(archive.uuid(), bytes);
		let memory = backend.memory();
		let source = DriveFile::new(Arc::new(backend), archive);
		// the data ends one byte into chunk 6
		let mut input = ArchiveInput::new(memory, source, None, Some(6 * CHUNK_SIZE_U64 + 1));
		let reporter = ExtractReporter::new(Ignore, 0);
		let ops = reporter.ops();
		assert_eq!(read(&mut input, &ops, 3).await, 4);
		assert_eq!(read(&mut input, &ops, 4).await, 7);
		assert_eq!(read(&mut input, &ops, 5).await, 7);
		assert_eq!(read(&mut input, &ops, 6).await, 7);
		// asked for all the same, a chunk past it is fetched, and only that one
		assert_eq!(read(&mut input, &ops, 7).await, 8);
	}
}
