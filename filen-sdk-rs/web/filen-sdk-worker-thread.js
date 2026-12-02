import init from "./sdk-rs.js"

self.onmessage = async event => {
	const data = event.data
	// Rebase this worker's clock onto the spawning page's time domain: `performance.now()` is
	// relative to each context's OWN timeOrigin, but the SDK shares rate-limiter state (governor's
	// limiter) across threads through shared wasm memory. Mixed clock domains skew those readings
	// by the page-to-worker startup gap, which stalls rate limits for exactly that long. Workers
	// spawned by wasm-bindgen-rayon do not run this script and stay unpatched — rayon jobs are
	// pure CPU work. The SDK's clock reads `__filenMainTimeOrigin` to tell a patched worker apart.
	if (typeof data.mainTimeOrigin === "number") {
		const delta = performance.timeOrigin - data.mainTimeOrigin
		if (delta !== 0) {
			const originalNow = performance.now.bind(performance)
			performance.now = () => originalNow() + delta
		}
		globalThis.__filenMainTimeOrigin = data.mainTimeOrigin
	}
	// The spawning thread hands over its compiled module, as wasm-bindgen-rayon does for its
	// workers, so this one only instantiates it on the shared memory. The URL is a fallback for a
	// spawner that sent none.
	const module_or_path = data.module instanceof WebAssembly.Module ? data.module : "./sdk-rs_bg.wasm"
	const { worker_entry_point } = await init({ module_or_path, memory: data.memory })
	worker_entry_point(data.closurePtr, data.worker)
}
