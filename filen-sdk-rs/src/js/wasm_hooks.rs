//! The panic and allocation-failure hooks every wasm build installs when its module starts.
//!
//! On wasm32 a failed allocation runs std's default allocation error hook, which writes to a
//! stderr that goes nowhere, and then traps: the page sees only `RuntimeError: unreachable`. The
//! hook installed here panics instead, so the panic hook prints which allocation failed to the
//! console before the module traps. Both hooks are process-wide, and every thread of the threaded
//! build shares the one module memory they live in, so installing them once on the main thread
//! covers the workers too.

use std::alloc::{Layout, set_alloc_error_hook};

/// The start function of the service-worker build; the threaded build's is `main_js`, which
/// also sets up logging.
#[cfg(all(feature = "service-worker", not(feature = "wasm-full")))]
#[wasm_bindgen::prelude::wasm_bindgen(start)]
pub fn start_service_worker() {
	install();
}

pub(crate) fn install() {
	console_error_panic_hook::set_once();
	set_alloc_error_hook(alloc_error_hook);
}

/// Formatting the panic message allocates too. After a large allocation fails there is normally
/// room for it; if there is not, the nested failure aborts without a message, as before.
fn alloc_error_hook(layout: Layout) {
	panic!(
		"memory allocation of {} bytes (align {}) failed",
		layout.size(),
		layout.align()
	);
}
