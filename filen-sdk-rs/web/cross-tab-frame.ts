// One "tab" of cross-tab.test.ts, loaded in a same-origin iframe (cross-tab-frame.html). Each
// frame runs its own wasm instance, so its own cache worker, and holds its Web Locks as a client
// of its own, as a second tab of the origin would. The test drives it through `window.crossTab`.
//
// Values cross the realm boundary through structuredClone, both ways: a Uint8Array or an Array
// from the test's realm fails the instanceof checks of this realm's bindings, and the test's
// matchers compare constructors.

import init, {
	initThreadPool,
	UnauthClient,
	type CachePageState,
	type CacheSearch,
	type CacheStatusMessage,
	type Client,
	type Dir,
	type StringifiedClient
} from "./sdk-rs.js"

/// The DOMException a context without OPFS rejects `navigator.storage.getDirectory()` with:
/// Chromium and Firefox give a SecurityError, WebKit's private and ephemeral contexts an
/// UnknownError.
export type OpfsRejection = "SecurityError" | "UnknownError"

const SEARCH_CONFIG = { name: undefined, itemType: undefined, recursive: true, caseSensitive: false }

let client: Client | undefined
const searches = new Map<number, CacheSearch>()
let nextSearch = 0
const statusErrors: string[] = []

function booted(): Client {
	if (!client) {
		throw new Error("the frame has not booted")
	}

	return client
}

function search(id: number): CacheSearch {
	const found = searches.get(id)

	if (!found) {
		throw new Error(`no search ${id} in this frame`)
	}

	return found
}

const api = {
	crossOriginIsolated: () => self.crossOriginIsolated,

	/// Run every SDK worker this frame spawns from now on without OPFS, as a private window may be
	/// (cross-tab-no-opfs-worker.js), `getDirectory()` rejecting with `rejection`. Before `boot`,
	/// which spawns the first of them.
	withoutOpfs(rejection: OpfsRejection) {
		const SdkWorker = window.Worker
		const worker = new URL("./cross-tab-no-opfs-worker.js", document.baseURI)

		worker.searchParams.set("rejection", rejection)

		window.Worker = class extends SdkWorker {
			constructor(url: string | URL, options?: WorkerOptions) {
				super(String(url).endsWith("/filen-sdk-worker-thread.js") ? worker : url, options)
			}
		}
	},

	/// Start the SDK, with a small thread pool (three of these run beside the test's own), on the
	/// test's logged-in client.
	async boot(serialized: StringifiedClient) {
		await init()
		await initThreadPool(2)
		client = UnauthClient.from_config({}).fromStringified(structuredClone(serialized))
	},

	async configureCache(path: string) {
		await booted().configureCache(path, (messages: CacheStatusMessage[]) => {
			for (const message of messages) {
				if (message.type === "errors") {
					statusErrors.push(...message.errors)
				}
			}
		})
	},

	/// A recursive search of everything under `root`; resolves to the frame's id for it.
	async openSearch(root: string): Promise<number> {
		const opened = await booted().createSearch(root, SEARCH_CONFIG)
		const id = nextSearch++

		searches.set(id, opened)

		return id
	},

	total: (id: number): Promise<bigint> => search(id).total(),

	isLive: (id: number): Promise<boolean> => search(id).isLive(),

	async closeSearch(id: number) {
		const closing = search(id)

		searches.delete(id)
		await closing.close()
		closing.free()
	},

	async upload(parent: Dir, name: string) {
		await booted().uploadFile(new TextEncoder().encode(name), { parent: structuredClone(parent), name })
	},

	setCachePageState(state: CachePageState) {
		booted().setCachePageState(state)
	},

	async purgeCache() {
		await booted().purgeCache()
	},

	/// The error messages the cache status listener received, mirrored ones among them.
	statusErrors: (): string[] => [...statusErrors]
}

export type CrossTabFrame = typeof api

declare global {
	interface Window {
		crossTab: CrossTabFrame
	}
}

window.crossTab = api
