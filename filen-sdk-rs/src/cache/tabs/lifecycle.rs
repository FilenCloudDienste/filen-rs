//! The page lifecycle, as the tab's main thread reports it: a dedicated worker, where the cache
//! runs, sees no `visibilitychange`, `pagehide` or `pageshow`, so the page forwards them through
//! `Client.setCachePageState`. Without a report the page counts as visible for good, and an owner
//! never hands the cache over.

/// What the tab's page is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::cache) enum PageState {
	/// Shown, or never reported otherwise.
	Visible,
	/// In a background tab, or minimised, or being unloaded: the browser may throttle the page's
	/// workers, or suspend them (iOS does).
	Hidden,
	/// In the back/forward cache (a persisted `pagehide`): frozen until it is shown again.
	Cached,
}

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub(in crate::cache) use web::{report, subscribe};

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
mod web {
	use std::sync::LazyLock;

	use tokio::sync::watch;

	use super::PageState;

	/// The page's state, one per tab, whichever client reports it: every wasm thread of the tab
	/// shares this memory, and every cache worker of the tab reads it.
	static PAGE: LazyLock<watch::Sender<PageState>> =
		LazyLock::new(|| watch::Sender::new(PageState::Visible));

	/// Record what the page is doing now.
	pub(in crate::cache) fn report(state: PageState) {
		PAGE.send_if_modified(|current| {
			let changed = *current != state;
			*current = state;
			changed
		});
	}

	/// What the page is doing, and each change of it.
	pub(in crate::cache) fn subscribe() -> watch::Receiver<PageState> {
		PAGE.subscribe()
	}
}
