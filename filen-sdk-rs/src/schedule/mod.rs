//! The order transfers are served in: chunk places and file-IO memory go to the oldest transfer
//! first, with what the user waits on ahead of everything else, and at most so many files move at
//! once ([`FileSlots`]).

use std::{
	sync::atomic::{AtomicU64, Ordering},
	task::Waker,
};

mod files;
mod semaphore;

pub(crate) use files::{FileSlot, FileSlots, SlotHandle};
pub(crate) use semaphore::{Acquire, Budget, OwnedPermit, Permit, PrioritySemaphore};

/// What kind of transfer a request or a reservation belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Lane {
	/// A read the user waits on: a stream, a preview, a thumbnail, a file opened in an app. Served
	/// ahead of the rest and never held back by the files-at-once limit.
	Interactive,
	/// A drive job or a zip download: served in its turn, with no file slot of its own.
	Job,
	/// A file uploaded or downloaded on its own or as part of a directory: served in its turn,
	/// and one of the files the files-at-once limit counts.
	File,
}

impl Lane {
	pub(crate) fn priority(self, seq: u64) -> Priority {
		Priority {
			class: match self {
				Lane::Interactive => Class::Interactive,
				Lane::Job | Lane::File => Class::Bulk,
			},
			seq,
		}
	}
}

/// Where a transfer stands in line: interactive ahead of bulk, then the older (smaller `seq`)
/// first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Priority {
	class: Class,
	seq: u64,
}

impl Priority {
	/// Behind every transfer: for a request that belongs to none.
	pub(crate) const LAST: Self = Self {
		class: Class::Bulk,
		seq: u64::MAX,
	};
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Class {
	Interactive,
	Bulk,
}

/// The next transfer's place in line, in the order transfers start.
pub(crate) fn next_seq() -> u64 {
	static NEXT: AtomicU64 = AtomicU64::new(0);
	NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Wakers collected under a lock and woken once it is let go. One needs no allocation.
#[derive(Default)]
struct Wakers {
	first: Option<Waker>,
	rest: Vec<Waker>,
}

impl Wakers {
	fn push(&mut self, waker: Waker) {
		match self.first {
			None => self.first = Some(waker),
			Some(_) => self.rest.push(waker),
		}
	}

	fn wake(self) {
		self.first
			.into_iter()
			.chain(self.rest)
			.for_each(Waker::wake);
	}
}

// Native-only: they run on tokio's test runtime.
#[cfg(all(test, not(all(target_family = "wasm", target_os = "unknown"))))]
mod tests;
