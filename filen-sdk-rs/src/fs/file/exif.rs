use chrono::{DateTime, Utc};

#[derive(Debug, Clone, Copy)]
pub(crate) struct ExifTimes {
	pub created: Option<DateTime<Utc>>,
	pub modified: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExifMediaKind {
	Image,
	Track,
}

pub(crate) fn mime_to_exif_kind(mime: &str) -> Option<ExifMediaKind> {
	if mime.starts_with("image/") {
		Some(ExifMediaKind::Image)
	} else if mime.starts_with("video/") || mime.starts_with("audio/") {
		Some(ExifMediaKind::Track)
	} else {
		None
	}
}

pub(crate) use imp::ExifTeeState;

/// Resolve the final `(created, modified)` timestamps that will be encoded into
/// the uploaded file's metadata, given the caller-supplied builder values and
/// the EXIF parse result.
///
/// Override matrix per axis (created, modified handled independently):
/// - if `exif_value` is Some AND `override_user_times` is true → exif wins
/// - else if `user_value` is Some → user wins
/// - else if `exif_value` is Some → exif fills the gap
/// - else → fallback (caller's already-resolved BaseFile value)
pub(crate) fn resolve_final_times(
	user_created: Option<DateTime<Utc>>,
	user_modified: Option<DateTime<Utc>>,
	exif: ExifTimes,
	override_user_times: bool,
	fallback_time: DateTime<Utc>,
) -> (DateTime<Utc>, DateTime<Utc>) {
	let created = match (user_created, exif.created, override_user_times) {
		(_, Some(e), true) => e,
		(Some(u), _, _) => u,
		(None, Some(e), _) => e,
		(None, None, _) => fallback_time,
	};
	let modified = match (user_modified, exif.modified, override_user_times) {
		(_, Some(e), true) => e,
		(Some(u), _, _) => u,
		(None, Some(e), _) => e,
		(None, None, _) => fallback_time,
	};
	(created, modified)
}

mod imp {
	use std::io::{self, SeekFrom};
	use std::panic::AssertUnwindSafe;
	use std::pin::Pin;
	use std::task::{Context, Poll, ready};

	use bytes::{Buf, Bytes};
	use chrono::{DateTime, Local, LocalResult, NaiveDateTime, TimeDelta, TimeZone, Utc};
	use futures::FutureExt;
	use nom_exif::{AsyncMediaSource, EntryValue, Exif, ExifTag, MediaParser, TrackInfoTag};
	use tokio::io::{AsyncRead, AsyncSeek, ReadBuf};
	use tokio::sync::mpsc;
	use tokio_util::sync::PollSender;

	use crate::runtime::SpawnTaskHandle;
	use crate::util::MaybeSend;
	use crate::{Error, ErrorKind};

	use super::{ExifMediaKind, ExifTimes, resolve_final_times};
	use chrono::SubsecRound;

	/// The bytes the tee forwards, read in order. It seeks forward only, by discarding: nom-exif
	/// skips what it does not need (a video's media data ahead of a trailing `moov`, a PNG's image
	/// data) by seeking, and from a source it cannot seek it reads the skipped bytes into its parse
	/// buffer instead, up to 1 GiB at a time.
	pub(crate) struct ExifChannelReader {
		rx: mpsc::Receiver<Bytes>,
		leftover: Bytes,
		/// Bytes read or skipped so far, the position `poll_complete` reports.
		position: u64,
		/// Bytes the seek in progress has still to discard.
		to_skip: u64,
	}

	impl ExifChannelReader {
		pub(crate) fn new(rx: mpsc::Receiver<Bytes>) -> Self {
			Self {
				rx,
				leftover: Bytes::new(),
				position: 0,
				to_skip: 0,
			}
		}
	}

	impl AsyncRead for ExifChannelReader {
		fn poll_read(
			mut self: Pin<&mut Self>,
			cx: &mut Context<'_>,
			buf: &mut ReadBuf<'_>,
		) -> Poll<io::Result<()>> {
			// a read after a seek nobody completed starts where that seek lands
			ready!(self.as_mut().poll_complete(cx))?;
			if self.leftover.is_empty() {
				match self.rx.poll_recv(cx) {
					Poll::Ready(Some(chunk)) => self.leftover = chunk,
					Poll::Ready(None) => return Poll::Ready(Ok(())),
					Poll::Pending => return Poll::Pending,
				}
			}
			let take = self.leftover.len().min(buf.remaining());
			let bytes = self.leftover.split_to(take);
			buf.put_slice(&bytes);
			self.position += take as u64;
			Poll::Ready(Ok(()))
		}
	}

	impl AsyncSeek for ExifChannelReader {
		fn start_seek(mut self: Pin<&mut Self>, position: SeekFrom) -> io::Result<()> {
			let forward = match position {
				SeekFrom::Current(n) if self.to_skip == 0 => u64::try_from(n).ok(),
				_ => None,
			};
			self.to_skip = forward.ok_or_else(|| {
				io::Error::new(
					io::ErrorKind::Unsupported,
					"the EXIF stream seeks only forward, one seek at a time",
				)
			})?;
			Ok(())
		}

		fn poll_complete(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<u64>> {
			while self.to_skip > 0 {
				if self.leftover.is_empty() {
					match ready!(self.rx.poll_recv(cx)) {
						Some(chunk) => self.leftover = chunk,
						None => return Poll::Ready(Err(io::ErrorKind::UnexpectedEof.into())),
					}
				}
				let n = usize::try_from(self.to_skip).map_or(self.leftover.len(), |to_skip| {
					to_skip.min(self.leftover.len())
				});
				self.leftover.advance(n);
				self.to_skip -= n as u64;
				self.position += n as u64;
			}
			Poll::Ready(Ok(self.position))
		}
	}

	/// EXIF dates are wall-clock times whose UTC offset is a tag of its own, which many cameras and
	/// editors leave out. Without it the best guess is that the photo was taken in this device's
	/// time zone. Track dates always carry an offset.
	fn entry_value_to_utc(v: &EntryValue) -> Option<DateTime<Utc>> {
		match v {
			EntryValue::DateTime(dt) => Some(dt.with_timezone(&Utc)),
			EntryValue::NaiveDateTime(ndt) => {
				wall_clock_to_utc(*ndt, |time| Local.from_local_datetime(time))
			}
			_ => None,
		}
		.map(|time| time.round_subsecs(3))
	}

	/// The instant a clock in the zone `resolve` stands for showed `time`: the first of the two when
	/// the clocks were set back over it, and the one a clock not yet set forward showed when they
	/// skipped it.
	pub(super) fn wall_clock_to_utc<Tz: TimeZone>(
		time: NaiveDateTime,
		resolve: impl Fn(&NaiveDateTime) -> LocalResult<DateTime<Tz>>,
	) -> Option<DateTime<Utc>> {
		const SKIPPED: TimeDelta = TimeDelta::hours(3);

		let instant = resolve(&time).earliest().or_else(|| {
			let before = resolve(&time.checked_sub_signed(SKIPPED)?).latest()?;
			before.checked_add_signed(SKIPPED)
		})?;
		Some(instant.with_timezone(&Utc))
	}

	/// EXIF teeing state owned by `FileWriter` when EXIF parsing is enabled.
	///
	/// `poll_tee` is called by the writer's `poll_write` per chunk; it forwards
	/// bytes into the parser's mpsc channel with backpressure when the parser
	/// falls behind. `poll_finalize` is called from `poll_close` to drain any
	/// pending bytes, signal EOF, await the parser, and produce the final
	/// `(created, modified)` to bake into the file's encrypted metadata.
	pub(crate) struct ExifTeeState {
		tx: PollSender<Bytes>,
		parse_handle: SpawnTaskHandle<Result<ExifTimes, Error>>,
		pending: Option<Bytes>,
		override_with_exif: bool,
		user_created: Option<DateTime<Utc>>,
		user_modified: Option<DateTime<Utc>>,
		close_state: TeeCloseState,
		fallback_time: DateTime<Utc>,
	}

	#[derive(Debug, PartialEq, Eq)]
	enum TeeCloseState {
		Open,
		DrainPending,
		AwaitParser,
		Done,
	}

	impl ExifTeeState {
		pub(crate) fn new(
			kind: ExifMediaKind,
			override_with_exif: bool,
			user_created: Option<DateTime<Utc>>,
			user_modified: Option<DateTime<Utc>>,
			fallback_time: DateTime<Utc>,
		) -> Self {
			let (tx, rx) = mpsc::channel::<Bytes>(4);
			let parse_handle = spawn_parse_task(parse_exif_stream(rx, kind));
			Self {
				tx: PollSender::new(tx),
				parse_handle,
				pending: None,
				override_with_exif,
				user_created,
				user_modified,
				close_state: TeeCloseState::Open,
				fallback_time,
			}
		}

		/// Forward bytes to the parser channel. Returns `Pending` only if the
		/// parser channel is full AND we have nothing else to do — applying
		/// backpressure to the writer's read loop.
		pub(crate) fn poll_tee(&mut self, cx: &mut Context<'_>, buf: &[u8]) -> Poll<()> {
			// Drain any leftover pending chunk first.
			if let Some(pending) = self.pending.take() {
				match self.tx.poll_reserve(cx) {
					Poll::Ready(Ok(())) => {
						let _ = self.tx.send_item(pending);
					}
					Poll::Ready(Err(_)) => {
						// channel closed (parser finished/aborted)
						return Poll::Ready(());
					}
					Poll::Pending => {
						self.pending = Some(pending);
						return Poll::Pending;
					}
				}
			}
			if buf.is_empty() {
				return Poll::Ready(());
			}
			match self.tx.poll_reserve(cx) {
				Poll::Ready(Ok(())) => {
					let bytes = Bytes::copy_from_slice(buf);
					let _ = self.tx.send_item(bytes);
				}
				Poll::Ready(Err(_)) => {
					// parser is gone — drop bytes silently
				}
				Poll::Pending => {
					let bytes = Bytes::copy_from_slice(buf);
					self.pending = Some(bytes);
					return Poll::Pending;
				}
			}
			Poll::Ready(())
		}

		/// Drain pending, signal EOF to the parser, await it, and return the
		/// resolved `(created, modified)` to install into the writer's metadata.
		#[allow(clippy::type_complexity)]
		pub(crate) fn poll_finalize(
			&mut self,
			cx: &mut Context<'_>,
		) -> Poll<Result<(DateTime<Utc>, DateTime<Utc>), Error>> {
			loop {
				match self.close_state {
					TeeCloseState::Open => {
						self.close_state = TeeCloseState::DrainPending;
					}
					TeeCloseState::DrainPending => {
						if let Some(pending) = self.pending.take() {
							match self.tx.poll_reserve(cx) {
								Poll::Ready(Ok(())) => {
									let _ = self.tx.send_item(pending);
								}
								Poll::Ready(Err(_)) => {
									// closed — fall through
								}
								Poll::Pending => {
									self.pending = Some(pending);
									return Poll::Pending;
								}
							}
						}
						// All pending drained; drop the sender to signal EOF.
						self.tx.close();
						self.close_state = TeeCloseState::AwaitParser;
					}
					TeeCloseState::AwaitParser => match self.parse_handle.poll_unpin(cx) {
						Poll::Ready(exif) => {
							let exif = match exif {
								Ok(exif) => exif,
								Err(e) => {
									return Poll::Ready(Err(Error::custom_with_source(
										ErrorKind::Internal,
										e,
										Some("failed to parse EXIF from media stream"),
									)));
								}
							};

							let (c, m) = resolve_final_times(
								self.user_created,
								self.user_modified,
								exif,
								self.override_with_exif,
								self.fallback_time,
							);
							self.close_state = TeeCloseState::Done;
							return Poll::Ready(Ok((c, m)));
						}
						Poll::Pending => return Poll::Pending,
					},
					TeeCloseState::Done => {
						panic!("poll_finalize called after completion");
					}
				}
			}
		}
	}

	/// The single spawn seam for the EXIF parse task: both production
	/// (`ExifTeeState::new`) and the panic-containment test go through here, so
	/// the `catch_parse_panic` wrapper cannot be dropped from one without
	/// breaking the other. The returned handle is what `poll_finalize` polls.
	pub(crate) fn spawn_parse_task(
		fut: impl Future<Output = Result<ExifTimes, Error>> + MaybeSend + 'static,
	) -> SpawnTaskHandle<Result<ExifTimes, Error>> {
		crate::runtime::spawn_task_maybe_send(catch_parse_panic(fut))
	}

	/// nom_exif parses attacker-controlled media, so a panic inside it must
	/// surface as a parse failure for this one file — the spawned task's handle
	/// re-raises task panics on poll, which would tear down the whole process.
	/// This mapping only holds where unwinding exists (native/uniffi); on
	/// wasm32-unknown-unknown a parser panic traps the instance before
	/// `catch_unwind` can run.
	/// Unwind safety: on panic the parser future and everything it owns is
	/// dropped without being observed again; the byte channel's sender side
	/// just sees the channel close.
	async fn catch_parse_panic(
		fut: impl Future<Output = Result<ExifTimes, Error>>,
	) -> Result<ExifTimes, Error> {
		match AssertUnwindSafe(fut).catch_unwind().await {
			Ok(res) => res,
			Err(panic) => {
				let msg = panic
					.downcast_ref::<&str>()
					.copied()
					.map(str::to_owned)
					.or_else(|| panic.downcast_ref::<String>().cloned())
					.unwrap_or_else(|| "opaque panic payload".to_owned());
				Err(Error::custom(
					ErrorKind::Internal,
					format!("EXIF parser panicked: {msg}"),
				))
			}
		}
	}

	pub(crate) async fn parse_exif_stream(
		rx: mpsc::Receiver<Bytes>,
		kind: ExifMediaKind,
	) -> Result<ExifTimes, Error> {
		let reader = ExifChannelReader::new(rx);
		let ms = AsyncMediaSource::seekable(reader).await.map_err(|e| {
			Error::custom_with_source(
				ErrorKind::Internal,
				e,
				Some("failed to build AsyncMediaSource"),
			)
		})?;
		let mut parser = MediaParser::new();
		match kind {
			ExifMediaKind::Image => {
				let iter = parser.parse_exif_async(ms).await.map_err(|e| {
					Error::custom_with_source(
						ErrorKind::Internal,
						e,
						Some("failed to parse EXIF from image stream"),
					)
				})?;
				let exif: Exif = iter.into();
				Ok(ExifTimes {
					created: exif
						.get(ExifTag::DateTimeOriginal)
						.and_then(entry_value_to_utc)
						.or_else(|| exif.get(ExifTag::CreateDate).and_then(entry_value_to_utc)),
					modified: exif.get(ExifTag::ModifyDate).and_then(entry_value_to_utc),
				})
			}
			ExifMediaKind::Track => {
				let info = parser.parse_track_async(ms).await.map_err(|e| {
					Error::custom_with_source(
						ErrorKind::Internal,
						e,
						Some("failed to parse track info from media stream"),
					)
				})?;
				Ok(ExifTimes {
					created: info
						.get(TrackInfoTag::CreateDate)
						.and_then(entry_value_to_utc),
					modified: None,
				})
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use chrono::{FixedOffset, LocalResult, NaiveDate, NaiveDateTime, TimeZone};
	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	use {
		std::io::{ErrorKind, SeekFrom},
		std::pin::Pin,
		tokio::io::{AsyncReadExt, AsyncSeek, AsyncSeekExt},
	};

	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	#[tokio::test]
	async fn channel_reader_yields_bytes_then_eof() {
		use bytes::Bytes;
		use std::pin::Pin;
		use tokio::io::AsyncReadExt;
		use tokio::sync::mpsc;

		let (tx, rx) = mpsc::channel::<Bytes>(4);
		let mut reader = imp::ExifChannelReader::new(rx);

		// Feed two chunks then drop tx to signal EOF.
		tokio::spawn(async move {
			tx.send(Bytes::from_static(b"hello, ")).await.unwrap();
			tx.send(Bytes::from_static(b"world!")).await.unwrap();
			drop(tx);
		});

		let mut buf = Vec::new();
		Pin::new(&mut reader).read_to_end(&mut buf).await.unwrap();
		assert_eq!(buf, b"hello, world!");
	}

	/// A reader over `chunks`, whose stream ends after the last one.
	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	fn reader_over(chunks: &[&'static [u8]]) -> imp::ExifChannelReader {
		let (tx, rx) = tokio::sync::mpsc::channel(chunks.len());
		for chunk in chunks {
			tx.try_send(bytes::Bytes::from_static(chunk)).unwrap();
		}
		imp::ExifChannelReader::new(rx)
	}

	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	#[tokio::test]
	async fn channel_reader_skips_across_chunks_and_reads_on_from_inside_one() {
		let mut reader = reader_over(&[b"hello, ", b"world!"]);

		assert_eq!(reader.seek(SeekFrom::Current(9)).await.unwrap(), 9);
		let mut rest = Vec::new();
		reader.read_to_end(&mut rest).await.unwrap();
		assert_eq!(rest, b"rld!");
	}

	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	#[tokio::test]
	async fn channel_reader_refuses_any_seek_but_forward_from_the_current_position() {
		let mut reader = reader_over(&[b"hello"]);

		for refused in [SeekFrom::Current(-1), SeekFrom::Start(0), SeekFrom::End(0)] {
			let err = reader.seek(refused).await.unwrap_err();
			assert_eq!(err.kind(), ErrorKind::Unsupported, "{refused:?}");
		}
		// a second seek while the first is still in progress
		Pin::new(&mut reader)
			.start_seek(SeekFrom::Current(1))
			.unwrap();
		let err = Pin::new(&mut reader)
			.start_seek(SeekFrom::Current(1))
			.unwrap_err();
		assert_eq!(err.kind(), ErrorKind::Unsupported);
	}

	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	#[tokio::test]
	async fn channel_reader_fails_a_skip_past_the_end_of_the_stream() {
		let mut reader = reader_over(&[b"hello"]);

		let err = reader.seek(SeekFrom::Current(6)).await.unwrap_err();
		assert_eq!(err.kind(), ErrorKind::UnexpectedEof);
	}

	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	#[tokio::test]
	async fn channel_reader_finishes_a_started_seek_before_reading() {
		let mut reader = reader_over(&[b"hello, ", b"world!"]);

		Pin::new(&mut reader)
			.start_seek(SeekFrom::Current(3))
			.unwrap();
		let mut rest = Vec::new();
		reader.read_to_end(&mut rest).await.unwrap();
		assert_eq!(rest, b"lo, world!");
	}

	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	#[tokio::test]
	async fn parse_exif_stream_returns_err_on_garbage() {
		use bytes::Bytes;
		use tokio::sync::mpsc;

		let (tx, rx) = mpsc::channel::<Bytes>(4);
		tokio::spawn(async move {
			tx.send(Bytes::from_static(b"not a real image at all"))
				.await
				.ok();
			drop(tx);
		});
		imp::parse_exif_stream(rx, ExifMediaKind::Image)
			.await
			.unwrap_err();
	}

	/// A JPEG whose EXIF holds only its dates: `DateTimeOriginal`, the same `ModifyDate`, and
	/// `OffsetTimeOriginal` when `offset` is given.
	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	fn jpeg_taken_at(time: &str, offset: Option<&str>) -> Vec<u8> {
		const ASCII: u16 = 2;
		const LONG: u16 = 4;

		// One IFD at `start`, its strings right behind it.
		fn ifd(start: usize, entries: &[(u16, Result<&str, u32>)]) -> Vec<u8> {
			let mut strings = start + 2 + entries.len() * 12 + 4;
			let mut head = u16::try_from(entries.len()).unwrap().to_be_bytes().to_vec();
			let mut tail = Vec::new();
			for (tag, value) in entries {
				head.extend(tag.to_be_bytes());
				let (kind, count, value) = match value {
					Ok(text) => {
						let at = strings;
						tail.extend(text.as_bytes());
						tail.push(0);
						strings += text.len() + 1;
						(ASCII, text.len() + 1, u32::try_from(at).unwrap())
					}
					Err(long) => (LONG, 1, *long),
				};
				head.extend(kind.to_be_bytes());
				head.extend(u32::try_from(count).unwrap().to_be_bytes());
				head.extend(value.to_be_bytes());
			}
			head.extend([0; 4]);
			head.extend(tail);
			head
		}

		let mut tiff = b"MM\0\x2a\0\0\0\x08".to_vec();
		let first = |exif_at| ifd(8, &[(0x0132, Ok(time)), (0x8769, Err(exif_at))]);
		let exif_at = 8 + first(0).len();
		tiff.extend(first(u32::try_from(exif_at).unwrap()));
		let mut exif = vec![(0x9003, Ok(time))];
		exif.extend(offset.map(|offset| (0x9011, Ok(offset))));
		tiff.extend(ifd(exif_at, &exif));

		let mut jpeg = b"\xff\xd8\xff\xe1".to_vec();
		jpeg.extend(u16::try_from(tiff.len() + 8).unwrap().to_be_bytes());
		jpeg.extend(b"Exif\0\0");
		jpeg.extend(tiff);
		// Image data: the parser refuses a file too short to tell its format.
		jpeg.extend(b"\xff\xda\0\x02");
		jpeg.extend([0; 256]);
		jpeg.extend(b"\xff\xd9");
		jpeg
	}

	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	async fn image_times(jpeg: Vec<u8>) -> ExifTimes {
		let (tx, rx) = tokio::sync::mpsc::channel(1);
		tx.try_send(bytes::Bytes::from(jpeg)).unwrap();
		drop(tx);
		imp::parse_exif_stream(rx, ExifMediaKind::Image)
			.await
			.unwrap()
	}

	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	#[tokio::test]
	async fn a_photo_without_an_offset_was_taken_in_the_devices_time_zone() {
		let taken = chrono::Local
			.with_ymd_and_hms(2026, 12, 22, 17, 56, 51)
			.unwrap()
			.with_timezone(&Utc);

		let times = image_times(jpeg_taken_at("2026:12:22 17:56:51", None)).await;
		assert_eq!(times.created, Some(taken));
		assert_eq!(times.modified, Some(taken));
	}

	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	#[tokio::test]
	async fn a_photo_with_an_offset_keeps_it() {
		let times = image_times(jpeg_taken_at("2026:12:22 17:56:51", Some("+09:00"))).await;
		assert_eq!(
			times.created,
			Some(Utc.with_ymd_and_hms(2026, 12, 22, 8, 56, 51).unwrap())
		);
	}

	/// Central European time around the two clock changes of 2026.
	fn berlin(time: &NaiveDateTime) -> LocalResult<DateTime<FixedOffset>> {
		let at = |month, day, hour| {
			NaiveDate::from_ymd_opt(2026, month, day)
				.unwrap()
				.and_hms_opt(hour, 0, 0)
				.unwrap()
		};
		let with = |hours| {
			FixedOffset::east_opt(hours * 3600)
				.unwrap()
				.from_local_datetime(time)
				.unwrap()
		};
		let (winter, summer) = (with(1), with(2));
		if (at(3, 29, 2)..at(3, 29, 3)).contains(time) {
			LocalResult::None
		} else if (at(10, 25, 2)..at(10, 25, 3)).contains(time) {
			LocalResult::Ambiguous(summer, winter)
		} else if (at(3, 29, 3)..at(10, 25, 2)).contains(time) {
			LocalResult::Single(summer)
		} else {
			LocalResult::Single(winter)
		}
	}

	#[test]
	fn a_wall_clock_time_is_read_with_the_offset_of_its_own_date() {
		let utc = |month, day, hour, minute| {
			let time = NaiveDate::from_ymd_opt(2026, month, day)
				.unwrap()
				.and_hms_opt(hour, minute, 0)
				.unwrap();
			imp::wall_clock_to_utc(time, berlin)
		};
		let instant = |month, day, hour, minute| {
			Some(
				Utc.with_ymd_and_hms(2026, month, day, hour, minute, 0)
					.unwrap(),
			)
		};

		assert_eq!(utc(12, 22, 17, 56), instant(12, 22, 16, 56));
		assert_eq!(utc(7, 1, 17, 56), instant(7, 1, 15, 56));
		// Shown twice: the first one.
		assert_eq!(utc(10, 25, 2, 30), instant(10, 25, 0, 30));
		// Never shown: a clock still on winter time.
		assert_eq!(utc(3, 29, 2, 30), instant(3, 29, 1, 30));
	}

	/// An ISO-BMFF box: its 32-bit size, its type, then `body`.
	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	fn bmff_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
		let size = u32::try_from(8 + body.len()).expect("a test box fits a 32-bit size");
		[&size.to_be_bytes(), &kind[..], body].concat()
	}

	// Many cameras and phones write the `moov` (where the creation time is) after the media data.
	// The parser skips that data by seeking; were the stream not seekable, it would read all of it
	// into its buffer first.
	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	#[test]
	fn a_video_whose_moov_follows_its_media_data_is_parsed_without_buffering_the_media_data() {
		const CHUNK: usize = 64 * 1024;
		// 32 MiB of media data
		const MDAT_CHUNKS: usize = 512;
		static ZEROS: [u8; CHUNK] = [0; CHUNK];
		// 2024-02-03T07:05:38Z in seconds since 1904-01-01, the epoch `mvhd` counts from
		const CREATED: u32 = 3_789_788_738;

		let mvhd = [
			&[0; 4][..],            // version and flags
			&CREATED.to_be_bytes(), // creation time
			&CREATED.to_be_bytes(), // modification time
			&1000u32.to_be_bytes(), // time scale
			&0u32.to_be_bytes(),    // duration
			&[0; 76],               // rate, volume, matrix and the reserved fields
			&2u32.to_be_bytes(),    // next track id
		]
		.concat();
		let ftyp = bmff_box(b"ftyp", b"isom\0\0\x02\0isommp41");
		let mdat_size = u32::try_from(8 + CHUNK * MDAT_CHUNKS).expect("32 MiB fits a box size");
		let head = bytes::Bytes::from([&ftyp[..], &mdat_size.to_be_bytes(), b"mdat"].concat());
		let moov = bytes::Bytes::from(bmff_box(b"moov", &bmff_box(b"mvhd", &mvhd)));

		let runtime = tokio::runtime::Builder::new_current_thread()
			.build()
			.unwrap();
		let (times, peak) = crate::alloc_meter::peak_bytes(|| {
			runtime.block_on(async {
				// the bound the upload's tee uses
				let (tx, rx) = tokio::sync::mpsc::channel(4);
				let feed = async move {
					let chunks = std::iter::once(head)
						.chain(std::iter::repeat_n(
							bytes::Bytes::from_static(&ZEROS),
							MDAT_CHUNKS,
						))
						.chain(std::iter::once(moov));
					for chunk in chunks {
						if tx.send(chunk).await.is_err() {
							break;
						}
					}
				};
				tokio::join!(feed, imp::parse_exif_stream(rx, ExifMediaKind::Track)).1
			})
		});

		assert_eq!(
			times.unwrap().created,
			Some(Utc.with_ymd_and_hms(2024, 2, 3, 7, 5, 38).unwrap())
		);
		assert!(peak < 4 * 1024 * 1024, "the parse held {peak} bytes");
	}

	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	async fn panicking_parse() -> Result<ExifTimes, crate::Error> {
		panic!("boom")
	}

	// Formatted panics carry a String payload instead of &'static str.
	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	async fn panicking_parse_string_payload() -> Result<ExifTimes, crate::Error> {
		let detail = "formatted";
		panic!("boom {detail}")
	}

	// Drives the same spawn seam `ExifTeeState::new` uses; awaiting the handle
	// polls the same future `poll_finalize` polls, so an uncaught panic would
	// re-raise here exactly as it would in production.
	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	#[tokio::test]
	async fn spawned_parse_panic_surfaces_as_error_not_panic() {
		let err = imp::spawn_parse_task(panicking_parse()).await.unwrap_err();
		assert!(err.to_string().contains("boom"));
	}

	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	#[tokio::test]
	async fn spawned_parse_panic_preserves_string_payload_message() {
		let err = imp::spawn_parse_task(panicking_parse_string_payload())
			.await
			.unwrap_err();
		assert!(err.to_string().contains("boom formatted"));
	}

	#[test]
	fn resolve_user_wins_when_no_override() {
		let user_t = Utc.with_ymd_and_hms(2020, 1, 1, 0, 0, 0).unwrap();
		let exif_t = Utc.with_ymd_and_hms(2021, 6, 1, 12, 0, 0).unwrap();
		let exif = ExifTimes {
			created: Some(exif_t),
			modified: Some(exif_t),
		};
		let fb = Utc::now();
		let (c, m) = resolve_final_times(Some(user_t), Some(user_t), exif, false, fb);
		assert_eq!(c, user_t);
		assert_eq!(m, user_t);
	}

	#[test]
	fn resolve_exif_overrides_user_when_flag_set() {
		let user_t = Utc.with_ymd_and_hms(2020, 1, 1, 0, 0, 0).unwrap();
		let exif_t = Utc.with_ymd_and_hms(2021, 6, 1, 12, 0, 0).unwrap();
		let exif = ExifTimes {
			created: Some(exif_t),
			modified: Some(exif_t),
		};
		let (c, m) = resolve_final_times(Some(user_t), Some(user_t), exif, true, Utc::now());
		assert_eq!(c, exif_t);
		assert_eq!(m, exif_t);
	}

	#[test]
	fn resolve_exif_fills_unset_even_without_override() {
		let exif_t = Utc.with_ymd_and_hms(2021, 6, 1, 12, 0, 0).unwrap();
		let exif = ExifTimes {
			created: Some(exif_t),
			modified: None,
		};
		let fb = Utc::now();
		let (c, m) = resolve_final_times(None, None, exif, false, fb);
		assert_eq!(c, exif_t);
		assert_eq!(m, fb); // exif modified was None, falls back
	}

	#[test]
	fn resolve_independent_axes() {
		// created from exif (override), modified from user (no exif modified)
		let user_m = Utc.with_ymd_and_hms(2020, 1, 1, 0, 0, 0).unwrap();
		let exif_c = Utc.with_ymd_and_hms(2021, 6, 1, 12, 0, 0).unwrap();
		let exif = ExifTimes {
			created: Some(exif_c),
			modified: None,
		};

		let (c, m) = resolve_final_times(None, Some(user_m), exif, true, Utc::now());
		assert_eq!(c, exif_c);
		assert_eq!(m, user_m);
	}

	#[test]
	fn mime_image_is_image() {
		assert_eq!(mime_to_exif_kind("image/jpeg"), Some(ExifMediaKind::Image));
		assert_eq!(mime_to_exif_kind("image/heic"), Some(ExifMediaKind::Image));
		assert_eq!(mime_to_exif_kind("image/png"), Some(ExifMediaKind::Image));
	}

	#[test]
	fn mime_video_audio_is_track() {
		assert_eq!(mime_to_exif_kind("video/mp4"), Some(ExifMediaKind::Track));
		assert_eq!(
			mime_to_exif_kind("video/quicktime"),
			Some(ExifMediaKind::Track)
		);
		assert_eq!(mime_to_exif_kind("audio/mpeg"), Some(ExifMediaKind::Track));
	}

	#[test]
	fn mime_other_is_none() {
		assert_eq!(mime_to_exif_kind("text/plain"), None);
		assert_eq!(mime_to_exif_kind("application/pdf"), None);
		assert_eq!(mime_to_exif_kind("application/octet-stream"), None);
	}
}
