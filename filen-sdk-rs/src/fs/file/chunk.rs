use std::{io::Write, mem::ManuallyDrop, num::NonZeroU32};

use tracing::trace;

#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
use crate::auth::http::PaidAhead;
use crate::{
	auth::http::SharedClientState,
	consts::FILE_CHUNK_SIZE_EXTRA_USIZE,
	network::TransferNet,
	schedule::{FileSlot, Permit, Priority, PrioritySemaphore},
};

/// Which way a chunk goes: what the bandwidth limit it is paced by is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Way {
	Up,
	Down,
}

/// Bytes of the client's file-IO memory budget.
pub(crate) type MemoryPermit<'a> = Permit<&'a PrioritySemaphore>;

pub(crate) struct Chunk<'a> {
	data: Vec<u8>,
	permits: MemoryPermit<'a>,
	/// What the bandwidth limit took ahead for the chunk's next use: by [`Chunk::reserve`], before
	/// its memory was taken, and settled by that use (see [`Chunk::take_paid`]); given back if the
	/// chunk is dropped unused. A chunk taken otherwise, or used again, is paced whole as it is
	/// used.
	#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
	paid: Option<PaidAhead<'a>>,
}

impl AsRef<[u8]> for Chunk<'_> {
	fn as_ref(&self) -> &[u8] {
		&self.data
	}
}

impl AsMut<[u8]> for Chunk<'_> {
	fn as_mut(&mut self) -> &mut [u8] {
		&mut self.data
	}
}

impl AsMut<Vec<u8>> for Chunk<'_> {
	fn as_mut(&mut self) -> &mut Vec<u8> {
		&mut self.data
	}
}

// into_parts moves the fields out past Chunk's Drop, and the constructors skip a u32 to usize
// check that cannot fail on any supported target.
#[allow(unsafe_code)]
impl<'a> Chunk<'a> {
	/// Memory for a chunk of `chunk_size` bytes, if it can be had now at `priority`.
	pub fn try_acquire(
		chunk_size: NonZeroU32,
		state: &'a SharedClientState,
		priority: Priority,
	) -> Option<Chunk<'a>> {
		state
			.memory_semaphore()
			.try_acquire(chunk_bytes(chunk_size), priority)
			.map(|permits| {
				trace!(
					"try_acquire: Acquired chunk with {} permits",
					permits.num_permits()
				);
				Chunk {
					// SAFETY: this can only fail if usize < u32, which is not the case in any of our targets.
					data: Vec::with_capacity(unsafe {
						chunk_size.get().try_into().unwrap_unchecked()
					}),
					permits,
					#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
					paid: None,
				}
			})
	}

	/// Waits for memory for a chunk of `chunk_size` bytes at `priority`, for a test that takes it
	/// outside any transfer (see [`Chunk::reserve`]).
	#[cfg(test)]
	pub async fn acquire(
		chunk_size: NonZeroU32,
		state: &'a SharedClientState,
		priority: Priority,
	) -> Chunk<'a> {
		let permits = state
			.memory_semaphore()
			.acquire(chunk_bytes(chunk_size), priority)
			.await;
		trace!(
			"acquire: Acquired chunk with {} permits",
			permits.num_permits()
		);
		Chunk {
			// SAFETY: this can only fail if usize < u32, which is not the case in any of our targets.
			data: Vec::with_capacity(unsafe { chunk_size.get().try_into().unwrap_unchecked() }),
			permits,
			#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
			paid: None,
		}
	}

	/// Memory for a chunk of `chunk_size` bytes going `way` of a file of `net`, at its priority,
	/// once the file has its `slot` when it takes one. On the web a file's chunk waits for the
	/// bandwidth limit first, holding no memory while it is paced. The waits count as the
	/// transfer's (see [`TransferNet::wait_turn`]), and none goes on while the file is paused (see
	/// [`TransferNet::unless_paused`]).
	pub(crate) async fn reserve(
		chunk_size: NonZeroU32,
		state: &'a SharedClientState,
		slot: Option<FileSlot>,
		net: TransferNet,
		way: Way,
	) -> Chunk<'a> {
		net.unless_paused(|| Self::reserve_in_turn(chunk_size, state, slot.as_ref(), &net, way))
			.await
	}

	/// [`Chunk::reserve`], whether or not the file is paused.
	async fn reserve_in_turn(
		chunk_size: NonZeroU32,
		state: &'a SharedClientState,
		slot: Option<&FileSlot>,
		net: &TransferNet,
		way: Way,
	) -> Chunk<'a> {
		if let Some(slot) = slot {
			slot.admitted(net).await;
		}
		#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
		// given back if the reservation is dropped before its chunk is used
		let paid = if net.paced_whole() {
			state.pace_chunk(way, u64::from(chunk_size.get())).await
		} else {
			None
		};
		#[cfg(not(any(all(target_family = "wasm", target_os = "unknown"), test)))]
		let _ = way;
		let chunk = Self::wait_for_memory(chunk_size, state, net).await;
		#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
		let chunk = chunk.with_paid(paid);
		chunk
	}

	/// [`Chunk::reserve`] for a file that has its slot, waiting for no bandwidth limit: nothing is
	/// paid ahead, and the chunk is paced as it is used, by what it then holds.
	pub(crate) async fn wait_for_memory(
		chunk_size: NonZeroU32,
		state: &'a SharedClientState,
		net: &TransferNet,
	) -> Chunk<'a> {
		let bytes = chunk_bytes(chunk_size);
		let permits = net
			.wait_turn(state.memory_semaphore().acquire(bytes, net.priority()))
			.await;
		Chunk::from_parts(Vec::with_capacity(bytes), permits)
	}

	/// The chunk, with `paid` taken ahead for its next use.
	#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
	fn with_paid(mut self, paid: Option<PaidAhead<'a>>) -> Self {
		self.paid = paid;
		self
	}

	/// The chunk, what was paid ahead for it and not settled given back.
	#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
	fn without_paid(mut self) -> Self {
		drop(self.take_paid());
		self
	}

	/// What the bandwidth limit took ahead for the chunk's use now, to settle with what the use
	/// costs (see [`SharedClientState::settle_chunk`]). Once per use: it is taken.
	#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
	pub(crate) fn take_paid(&mut self) -> Option<PaidAhead<'a>> {
		self.paid.take()
	}

	pub fn capacity(&self) -> usize {
		self.data.capacity() - FILE_CHUNK_SIZE_EXTRA_USIZE
	}

	pub fn len(&self) -> usize {
		self.data.len()
	}

	pub fn from_parts(data: Vec<u8>, permit: MemoryPermit<'a>) -> Chunk<'a> {
		Chunk {
			data,
			permits: permit,
			#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
			paid: None,
		}
	}

	/// The chunk's buffer and memory, which start their next use owing its pace in full. What was
	/// paid ahead and not yet settled by a use (see [`Chunk::take_paid`]) is given back, so a
	/// chunk taken apart and put together again is charged once.
	pub fn into_parts(self) -> (Vec<u8>, MemoryPermit<'a>) {
		#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
		let this = self.without_paid();
		#[cfg(not(any(all(target_family = "wasm", target_os = "unknown"), test)))]
		let this = self;
		let manual = ManuallyDrop::new(this);

		unsafe {
			let data = std::ptr::read(&manual.data);
			let permits = std::ptr::read(&manual.permits);
			(data, permits)
		}
	}
}

/// A chunk's bytes as permits of the memory budget: a `u32` always fits a `usize` on the
/// supported targets.
fn chunk_bytes(chunk_size: NonZeroU32) -> usize {
	usize::try_from(chunk_size.get()).unwrap_or(usize::MAX)
}

impl Write for Chunk<'_> {
	fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
		let max_write = self
			.capacity()
			.saturating_sub(self.data.len())
			.min(buf.len());
		self.data.write(&buf[..max_write])
	}

	fn write_all(&mut self, buf: &[u8]) -> std::io::Result<()> {
		let written = self.write(buf)?;
		if written < buf.len() {
			return Err(std::io::Error::new(
				std::io::ErrorKind::WriteZero,
				"Not enough space in chunk",
			));
		}
		Ok(())
	}

	fn flush(&mut self) -> std::io::Result<()> {
		self.data.flush()
	}
}

impl Drop for Chunk<'_> {
	fn drop(&mut self) {
		// note, this not getting printed doesn't mean the permits aren't released
		// they might have been dropped after being moved out with into_parts
		trace!(
			"Releasing chunk with {} permits",
			self.permits.num_permits()
		);
	}
}
