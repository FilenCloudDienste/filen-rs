// filen-sdk-worker-thread.js in a context without OPFS, as some private windows are: the browser
// refuses it `navigator.storage.getDirectory()`, with the DOMException that the `rejection`
// query parameter names (Chromium and Firefox give a SecurityError, WebKit an UnknownError).
// cross-tab-frame.ts spawns a frame's SDK workers on this script for cross-tab.test.ts, and so
// does every worker that runs it, with the same query, so the cache worker has no OPFS wherever
// it is spawned from.

import "./filen-sdk-worker-thread.js"

const rejection = new URL(import.meta.url).searchParams.get("rejection")

if (!rejection) {
	throw new Error("cross-tab-no-opfs-worker.js needs a rejection")
}

StorageManager.prototype.getDirectory = () => Promise.reject(new DOMException("The operation is insecure.", rejection))

const SdkWorker = self.Worker

self.Worker = class extends SdkWorker {
	constructor(url, options) {
		super(String(url).endsWith("/filen-sdk-worker-thread.js") ? import.meta.url : url, options)
	}
}
