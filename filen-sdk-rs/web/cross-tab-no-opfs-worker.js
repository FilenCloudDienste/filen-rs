// filen-sdk-worker-thread.js in a context without OPFS, as some private windows are: the browser
// refuses it `navigator.storage.getDirectory()`. cross-tab-frame.ts spawns a frame's SDK workers
// on this script for cross-tab.test.ts, and so does every worker that runs it, so the cache
// worker has no OPFS wherever it is spawned from.

import "./filen-sdk-worker-thread.js"

StorageManager.prototype.getDirectory = () => Promise.reject(new DOMException("The operation is insecure.", "SecurityError"))

const SdkWorker = self.Worker

self.Worker = class extends SdkWorker {
	constructor(url, options) {
		super(String(url).endsWith("/filen-sdk-worker-thread.js") ? new URL("./cross-tab-no-opfs-worker.js", import.meta.url) : url, options)
	}
}
