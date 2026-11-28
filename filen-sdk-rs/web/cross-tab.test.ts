// The cache shared across tabs (src/cache/tabs), in a real browser: two or more same-origin
// iframes of cross-tab-frame.html stand in for the tabs. Each runs its own wasm instance and cache
// worker, takes its own Web Locks and contends for the account's OPFS pool, as a tab does.
//
// The tests run on the share account, which main.test.ts never configures a cache for: the OPFS
// pool is the account's, so a cache of main.test.ts's account in a file running beside this one
// would hold the pool these tests elect an owner of. Every test configures its own DB path, so its
// DB is its own, and removes the pool once its tabs are gone: the pool has six file slots, and
// WebKit keeps OPFS from one run to the next. The owner lock, channels and peer locks are the
// account's, as the pool is, which is why each test removes its tabs before the next starts.
//
// Who owns the cache is read off the origin's lock manager: the owner holds the lock named after
// the scope (`filen-sdk-cache:<account>`), and each follower waits in its queue.

import init, { initThreadPool, UnauthClient, type Client, type Dir, type DirMeta, type FilenSdkError, type StringifiedClient } from "./sdk-rs.js"
import { afterAll, afterEach, beforeAll, describe, expect, test } from "vitest"
import type { CrossTabFrame, OpfsRejection } from "./cross-tab-frame.ts"

const TIMEOUT_MULT = Number(import.meta.env.VITE_TEST_TIMEOUT_MULT) || 1

function cap(ms: number): number {
	return ms * TIMEOUT_MULT
}

// How long the browser may take to release a gone tab's sync access handles. A new owner retries
// its install for 10 s while they are released (`POOL_BUDGET`, src/cache/tabs/role.rs); desktop
// Chromium, Firefox and WebKit release them within 20 ms, so a release slower than this, a fifth
// of that budget, is a regression long before a new owner would fail its install.
const RELEASE_BUDGET_MS = cap(2_000)

// How long a change may take to reach the new owner's search after a failover, well under the
// poll's own budget. The new owner connects its socket and checks for changes it missed,
// resyncing if there were any; Chromium took about 4.6 s, Firefox and WebKit 0.3 s.
const FAILOVER_CHANGE_BUDGET_MS = cap(30_000)

// A sync access handle exists only in a dedicated worker. This one answers whether the context
// has OPFS with sync access handles, and measures how long the browser takes to release the
// handles of a frame that is gone: it waits for the pool's `.lock`, which the owner's sahpool
// holds for as long as the pool is installed, to open, and closes it again at once.
const PROBE_WORKER = `
const now = () => performance.timeOrigin + performance.now()
let file
self.onmessage = async ({ data }) => {
	try {
		if (data.type === "supported") {
			await navigator.storage.getDirectory()
			postMessage(typeof FileSystemFileHandle !== "undefined" && "createSyncAccessHandle" in FileSystemFileHandle.prototype)
		} else if (data.type === "arm") {
			const root = await navigator.storage.getDirectory()
			file = await (await root.getDirectoryHandle(data.dir)).getFileHandle(".lock")
			try {
				;(await file.createSyncAccessHandle()).close()
				postMessage({ held: false })
			} catch (e) {
				postMessage({ held: true, error: e.name })
			}
		} else if (data.type === "go") {
			const errors = new Set()
			let attempts = 0
			for (;;) {
				attempts++
				try {
					;(await file.createSyncAccessHandle()).close()
					postMessage({ releasedAfterMs: now() - data.removedAt, attempts, errors: [...errors] })
					return
				} catch (e) {
					errors.add(e.name)
					if (now() - data.removedAt > data.budgetMs) {
						postMessage({ releasedAfterMs: undefined, attempts, errors: [...errors] })
						return
					}
					await new Promise(resolve => setTimeout(resolve, 5))
				}
			}
		}
	} catch (e) {
		postMessage(false)
	}
}
`

function probeWorker(): Worker {
	return new Worker(URL.createObjectURL(new Blob([PROBE_WORKER], { type: "text/javascript" })))
}

function ask<T>(worker: Worker, message: unknown): Promise<T> {
	return new Promise(resolve => {
		worker.onmessage = ({ data }: MessageEvent<T>) => resolve(data)
		worker.postMessage(message)
	})
}

async function hasOpfs(): Promise<boolean> {
	const worker = probeWorker()

	try {
		return await ask<boolean>(worker, { type: "supported" })
	} finally {
		worker.terminate()
	}
}

// The cache needs OPFS with sync access handles and Web Locks, and fails without them (by design:
// no in-memory fallback). A Playwright browser that lacks them here skips this file rather than
// fail it; vitest.config.ts gives WebKit the persistent context in which it has OPFS.
const supported = typeof navigator.locks?.query === "function" && (await hasOpfs())

if (!supported) {
	console.warn("cross-tab cache tests skipped: this browser context has no OPFS sync access handles or Web Locks")
}

const random = () => Array.from(crypto.getRandomValues(new Uint8Array(6)), b => b.toString(16).padStart(2, "0")).join("")
const testDirName = `wasm-xtab-${random()}`

let client: Client
let serialized: StringifiedClient
let testDir: Dir

function dirName(meta: DirMeta): string | undefined {
	return meta.type === "decoded" ? meta.data.name : undefined
}

/// One stand-in tab.
class Frame {
	readonly label: string
	readonly iframe: HTMLIFrameElement
	readonly api: CrossTabFrame

	private constructor(label: string, iframe: HTMLIFrameElement, api: CrossTabFrame) {
		this.label = label
		this.iframe = iframe
		this.api = api
	}

	/// Open `label`'s frame, with `withoutOpfs` to have its SDK workers see no OPFS, their
	/// `getDirectory()` rejecting with it (cross-tab-frame.ts).
	static async open(label: string, withoutOpfs?: OpfsRejection): Promise<Frame> {
		const iframe = document.createElement("iframe")
		const loaded = new Promise<void>((resolve, reject) => {
			iframe.onload = () => resolve()
			iframe.onerror = () => reject(new Error(`frame ${label} failed to load`))
		})

		iframe.src = "/cross-tab-frame.html"
		document.body.append(iframe)
		frames.push(iframe)
		await loaded

		const api = iframe.contentWindow?.crossTab

		if (!api) {
			throw new Error(`frame ${label} has no cross-tab API`)
		}

		// The SDK's thread pool needs SharedArrayBuffer, so the frame has to be cross-origin
		// isolated as the page is.
		expect(api.crossOriginIsolated(), `frame ${label} is not cross-origin isolated`).toBe(true)

		if (withoutOpfs) {
			api.withoutOpfs(withoutOpfs)
		}

		await api.boot(serialized)

		return new Frame(label, iframe, api)
	}

	/// Call into the frame, and bring the result over into this realm.
	async call<T>(f: (api: CrossTabFrame) => T | Promise<T>): Promise<T> {
		return structuredClone(await f(this.api))
	}

	remove() {
		this.iframe.remove()
	}
}

const frames: HTMLIFrameElement[] = []

async function poll(predicate: () => boolean | Promise<boolean>, timeoutMs: number): Promise<boolean> {
	const deadline = Date.now() + timeoutMs

	while (Date.now() < deadline) {
		if (await predicate()) {
			return true
		}

		await new Promise(resolve => setTimeout(resolve, 100))
	}

	return false
}

/// The names of the entries in the origin's OPFS root.
async function rootNames(): Promise<string[]> {
	const names: string[] = []

	for await (const name of (await navigator.storage.getDirectory()).keys()) {
		names.push(name)
	}

	return names
}

/// The account's purge marks, which a purge leaves beside the pool until a worker carries it out
/// (src/cache/tabs/storage.rs).
async function purgeMarks(): Promise<string[]> {
	const prefix = `.filen-sdk-cache-${client.root().uuid}.purge-`

	return (await rootNames()).filter(name => name.startsWith(prefix))
}

/// Hold the Web Lock `name` from this page, as a tab of its own, until the returned function is
/// called.
async function holdLock(name: string): Promise<() => void> {
	let release = () => {}
	const held = new Promise<void>(resolve => (release = resolve))

	await new Promise<void>(granted => {
		void navigator.locks.request(name, () => {
			granted()

			return held
		})
	})

	return release
}

/// Remove the account's cache pool and purge marks, once the browser has released the sync access
/// handles of the tabs that held the pool.
async function removePool() {
	const root = await navigator.storage.getDirectory()

	for (const mark of await purgeMarks()) {
		await root.removeEntry(mark)
	}
	const deadline = Date.now() + RELEASE_BUDGET_MS

	for (;;) {
		try {
			await root.removeEntry(`.filen-sdk-cache-${client.root().uuid}`, { recursive: true })

			return
		} catch (e) {
			if (e instanceof DOMException && e.name === "NotFoundError") {
				return
			}

			if (Date.now() > deadline) {
				throw new Error("the cache pool is still in use after its tabs went", { cause: e })
			}

			await new Promise(resolve => setTimeout(resolve, 50))
		}
	}
}

/// The size of sahpool's header, which opens every slot file: the name of the file the slot holds,
/// then that file's bytes. A slot it frees is truncated to its header.
const SLOT_HEADER = 4096

/// The slot files of the account's cache pool, which sahpool keeps in the pool's `.opaque`
/// directory, once the browser has released the sync access handles of the tabs that held them.
async function poolSlots(): Promise<Uint8Array[]> {
	const root = await navigator.storage.getDirectory()
	const deadline = Date.now() + RELEASE_BUDGET_MS

	for (;;) {
		try {
			const pool = await root.getDirectoryHandle(`.filen-sdk-cache-${client.root().uuid}`)
			const opaque = await pool.getDirectoryHandle(".opaque")
			const slots: Uint8Array[] = []

			for await (const entry of opaque.values()) {
				if (entry.kind === "file") {
					slots.push(new Uint8Array(await (await (entry as FileSystemFileHandle).getFile()).arrayBuffer()))
				}
			}

			return slots
		} catch (e) {
			if (Date.now() > deadline) {
				throw new Error("the cache pool is still in use after its tabs went", { cause: e })
			}

			await new Promise(resolve => setTimeout(resolve, 50))
		}
	}
}

/// How many slots hold `text` in the file they hold. The cache DB keeps item names in plain text;
/// latin1 decodes each byte to one char, so an ASCII name matches its bytes.
function slotsHolding(slots: Uint8Array[], text: string): number {
	const decoder = new TextDecoder("latin1")

	return slots.filter(slot => decoder.decode(slot.subarray(SLOT_HEADER)).includes(text)).length
}

/// The rejections of `getDirectory()` a context without OPFS gives, one per test of it.
const OPFS_REJECTIONS: OpfsRejection[] = ["SecurityError", "UnknownError"]

/// A test's own cache: its DB, and the account's owner lock.
function scope(label: string) {
	const path = `xtab-${label}-${random()}.db`
	const lock = `filen-sdk-cache:${client.root().uuid}`

	return {
		path,
		/// The owner lock's holder and its queue.
		async owner() {
			const snapshot = await navigator.locks.query()

			return {
				holders: (snapshot.held ?? []).filter(info => info.name === lock).map(info => info.clientId),
				waiting: (snapshot.pending ?? []).filter(info => info.name === lock).length
			}
		}
	}
}

/// A dir holding `count` files, to search.
async function searchDir(label: string, count: number): Promise<Dir> {
	const dir = await client.createDir(testDir, label)

	for (let i = 0; i < count; i++) {
		await client.uploadFile(new TextEncoder().encode(`${i}`), { parent: dir, name: `file-${i}.txt` })
	}

	return dir
}

/// Wait for each frame's search to count `total`. The first registration of a root resyncs it,
/// which takes the account's drive-write lock, hence the shared-account budget.
async function expectTotals(searches: [Frame, number][], total: bigint, timeoutMs = cap(90_000)) {
	for (const [frame, id] of searches) {
		const reached = await poll(async () => (await frame.call(api => api.total(id))) === total, timeoutMs)

		expect(reached, `${frame.label}'s search never counted ${total}, at ${await frame.call(api => api.total(id))}`).toBe(true)
		expect(await frame.call(api => api.isLive(id))).toBe(true)
	}
}

async function expectNoStatusErrors(...tabs: Frame[]) {
	for (const tab of tabs) {
		expect(await tab.call(api => api.statusErrors()), `${tab.label}'s cache status errors`).toStrictEqual([])
	}
}

/// Open `label`'s frame on `path` with a search of `root`.
async function tabWithSearch(label: string, path: string, root: Dir): Promise<[Frame, number]> {
	const tab = await Frame.open(label)

	await tab.call(api => api.configureCache(path))

	return [tab, await tab.call(api => api.openSearch(root.uuid))]
}

describe.runIf(supported)("cache shared across tabs", () => {
	beforeAll(async () => {
		if (!import.meta.env.VITE_TEST_SHARE_EMAIL || !import.meta.env.VITE_TEST_SHARE_PASSWORD) {
			throw new Error("VITE_TEST_SHARE_EMAIL and VITE_TEST_SHARE_PASSWORD must be set")
		}

		await init()
		await initThreadPool(2)
		client = await UnauthClient.from_config({}).login({
			email: import.meta.env.VITE_TEST_SHARE_EMAIL,
			password: import.meta.env.VITE_TEST_SHARE_PASSWORD
		})
		serialized = await client.toStringified()

		// A dead run's leftovers, by age as main.test.ts sweeps its own: a younger one may belong to
		// a run that is live right now.
		const cutoff = BigInt(Date.now() - 6 * 60 * 60 * 1000)
		const listing = await client.listDir(client.root())

		await Promise.all(
			listing.dirs
				.filter(dir => dir.meta.type === "decoded" && dir.meta.data.name.startsWith("wasm-xtab-") && (dir.meta.data.created ?? cutoff) < cutoff)
				.map(dir => client.deleteDirPermanently(dir).catch(e => console.warn("stale fixture sweep failed", dirName(dir.meta), e)))
		)
		testDir = await client.createDir(client.root(), testDirName)
		await removePool()
	})

	afterEach(async () => {
		for (const frame of frames.splice(0)) {
			frame.remove()
		}

		await removePool()
	})

	afterAll(async () => {
		if (testDir) {
			await client.deleteDirPermanently(testDir).catch(e => console.warn("fixture cleanup failed", e))
		}
	})

	test("a second tab follows the first, and a change through either reaches both", async () => {
		const cache = scope("follow")
		const root = await searchDir("follow", 2)
		const [a, searchA] = await tabWithSearch("A", cache.path, root)

		await expectTotals([[a, searchA]], 2n)

		const elected = await cache.owner()

		expect(elected.holders).toHaveLength(1)

		// B finds the lock held and follows: its registration and its reads go to A. Were it to open
		// the pool itself, A's sync access handles would fail its install.
		const [b, searchB] = await tabWithSearch("B", cache.path, root)

		await expectTotals([[b, searchB]], 2n)

		const followed = await cache.owner()

		expect(followed.holders).toStrictEqual(elected.holders)
		expect(followed.waiting).toBe(1)

		// A change through the follower's client reaches the owner's search, and one through a
		// client with no cache reaches both.
		await b.call(api => api.upload(root, "from-b.txt"))
		await expectTotals(
			[
				[a, searchA],
				[b, searchB]
			],
			3n
		)
		await client.uploadFile(new TextEncoder().encode("c"), { parent: root, name: "from-test.txt" })
		await expectTotals(
			[
				[a, searchA],
				[b, searchB]
			],
			4n
		)
		await expectNoStatusErrors(a, b)
	})

	// A tab without OPFS, as in a private window, fails its first search with the no-OPFS error at
	// once and leaves the election alone. Were it to follow whoever holds the owner lock, as a
	// second private tab would follow the first, it would see the cause only once promoted, or as
	// an owner that never answers. Whatever the browser rejects `getDirectory()` with, WebKit's
	// private contexts included, the error is the same.
	test.each(OPFS_REJECTIONS)("a tab without OPFS (%s) fails its search with the no-OPFS error instead of following", async rejection => {
		const cache = scope(`no-opfs-${rejection}`)
		const root = await searchDir(`no-opfs-${rejection}`, 1)
		const [a, searchA] = await tabWithSearch("A", cache.path, root)

		await expectTotals([[a, searchA]], 1n)

		const b = await Frame.open("B", rejection)

		await b.call(api => api.configureCache(cache.path))

		const failed = await b.call(api =>
			api.openSearch(root.uuid).then(
				() => undefined,
				(e: FilenSdkError) => ({ kind: e.kind, message: e.message })
			)
		)

		expect(failed?.kind).toBe("CacheStorageUnavailable")
		expect(failed?.message).toContain("persistent cache storage is unavailable in this browser context")
		expect((await cache.owner()).waiting, "B never queued for the owner lock").toBe(0)
		await expectNoStatusErrors(a)
	})

	test("the next tab takes over when the owner's is closed, and the cache outlives its tabs", { timeout: cap(300_000) }, async () => {
		const cache = scope("failover")
		const root = await searchDir("failover", 1)
		const probe = probeWorker()
		const pool = `.filen-sdk-cache-${client.root().uuid}`

		// Remove a lone owner's frame, and time how long the browser takes to release its sync access
		// handles, against the budget a new owner retries its install for. Nobody else wants the pool
		// meanwhile, so the probe is the first to open it.
		const releaseLag = async (owner: Frame) => {
			expect((await cache.owner()).waiting, "no tab waits for the lone owner").toBe(0)

			const armed = await ask<{ held: boolean }>(probe, { type: "arm", dir: pool })

			expect(armed.held, `${owner.label} holds the pool's .lock`).toBe(true)

			const released = ask<{ releasedAfterMs?: number; attempts: number; errors: string[] }>(probe, {
				type: "go",
				removedAt: performance.timeOrigin + performance.now(),
				budgetMs: RELEASE_BUDGET_MS
			})

			owner.remove()

			const lag = await released

			// The error names are what this browser reports for a handle held elsewhere, which the
			// install has to retry on.
			console.log(
				`cross-tab: ${owner.label}'s sync access handles released ${lag.releasedAfterMs?.toFixed(0)} ms after its frame went (${lag.attempts} attempts, ${lag.errors.join(", ")})`
			)
			expect(lag.releasedAfterMs, "the handles were released within the release budget").toBeDefined()
		}

		try {
			const [a, searchA] = await tabWithSearch("A", cache.path, root)

			await expectTotals([[a, searchA]], 1n)
			await releaseLag(a)

			// The next tab elected installs the pool A's frame released, and opens the DB on it.
			const [b, searchB] = await tabWithSearch("B", cache.path, root)
			let owner = b
			let total = 1n

			await expectTotals([[b, searchB]], total)

			// Twice, the owner's frame goes while another follows: the follower is granted the owner
			// lock, installs the pool once the handles are released, and reports a change.
			for (const label of ["C", "D"]) {
				const [next, nextSearch] = await tabWithSearch(label, cache.path, root)

				await expectTotals([[next, nextSearch]], total)

				const before = await cache.owner()

				expect(before.holders).toHaveLength(1)
				expect(before.waiting).toBe(1)

				const removedAt = Date.now()

				owner.remove()

				const promoted = await poll(async () => {
					const now = await cache.owner()

					return now.holders.length === 1 && now.holders[0] !== before.holders[0]
				}, cap(30_000))

				expect(promoted, `${label} never took the owner lock`).toBe(true)

				const lockAfterMs = Date.now() - removedAt

				total++
				await client.uploadFile(new TextEncoder().encode(label), { parent: root, name: `after-${label}.txt` })

				const changedAt = Date.now()

				await expectTotals([[next, nextSearch]], total)

				const changeAfterMs = Date.now() - changedAt

				console.log(
					`cross-tab: ${label} took the owner lock ${lockAfterMs} ms after ${owner.label}'s frame went; a change reached its search ${changeAfterMs} ms after its upload`
				)
				expect(changeAfterMs, `the change reached ${label}'s search within the failover budget`).toBeLessThan(FAILOVER_CHANGE_BUDGET_MS)
				await expectNoStatusErrors(next)
				owner = next
			}
			await releaseLag(owner)
		} finally {
			probe.terminate()
		}
	})

	test("a tab whose last search closed searches again beside a follower", async () => {
		const cache = scope("respawn")
		const root = await searchDir("respawn", 2)
		const [a, firstSearch] = await tabWithSearch("A", cache.path, root)

		await expectTotals([[a, firstSearch]], 2n)

		const [b, searchB] = await tabWithSearch("B", cache.path, root)

		await expectTotals([[b, searchB]], 2n)

		const elected = await cache.owner()

		// A's own handles are gone, but B still uses the cache through it: A's worker keeps owning it,
		// and A's next search spawns a worker that follows it.
		await a.call(api => api.closeSearch(firstSearch))

		const searchA = await a.call(api => api.openSearch(root.uuid))

		await expectTotals(
			[
				[a, searchA],
				[b, searchB]
			],
			2n
		)
		expect((await cache.owner()).holders).toStrictEqual(elected.holders)

		await client.uploadFile(new TextEncoder().encode("c"), { parent: root, name: "after-respawn.txt" })
		await expectTotals(
			[
				[a, searchA],
				[b, searchB]
			],
			3n
		)
		await expectNoStatusErrors(a, b)
	})

	// The owner keeps the cache for 30 s after taking it (`OWNER_HOLD`), then hands it over once
	// its page has been hidden for 5 s (`HIDDEN_YIELD_AFTER`), both in src/cache/tabs/mod.rs.
	test("a hidden owner hands the cache over, and its search keeps working through the next", { timeout: cap(300_000) }, async () => {
		const cache = scope("handover")
		const root = await searchDir("handover", 2)
		const [a, searchA] = await tabWithSearch("A", cache.path, root)

		await expectTotals([[a, searchA]], 2n)

		const [b, searchB] = await tabWithSearch("B", cache.path, root)

		await expectTotals([[b, searchB]], 2n)

		const elected = await cache.owner()

		expect(elected.holders).toHaveLength(1)

		const hiddenAt = Date.now()

		await a.call(api => api.setCachePageState("hidden"))

		const handed = await poll(async () => {
			const now = await cache.owner()

			return now.holders.length === 1 && now.holders[0] !== elected.holders[0]
		}, cap(60_000))

		expect(handed, "A never handed the cache over").toBe(true)
		console.log(`cross-tab handover: B took the cache ${Date.now() - hiddenAt} ms after A's page was hidden`)

		await client.uploadFile(new TextEncoder().encode("c"), { parent: root, name: "after-handover.txt" })
		await expectTotals(
			[
				[a, searchA],
				[b, searchB]
			],
			3n
		)
		await expectNoStatusErrors(a, b)
	})

	// From the back/forward cache the owner hands over at once, within the 30 s it otherwise keeps
	// the cache after taking it, and its tab, shown again, follows the owner it handed to.
	test("an owner in the back/forward cache hands the cache over at once", { timeout: cap(300_000) }, async () => {
		const cache = scope("bfcache")
		const root = await searchDir("bfcache", 2)
		const [a, searchA] = await tabWithSearch("A", cache.path, root)

		await expectTotals([[a, searchA]], 2n)

		const [b, searchB] = await tabWithSearch("B", cache.path, root)

		await expectTotals([[b, searchB]], 2n)

		const elected = await cache.owner()

		expect(elected.holders).toHaveLength(1)

		const cachedAt = Date.now()

		await a.call(api => api.setCachePageState("pagehidePersisted"))

		const handed = await poll(async () => {
			const now = await cache.owner()

			return now.holders.length === 1 && now.holders[0] !== elected.holders[0]
		}, cap(20_000))

		expect(handed, "A never handed the cache over").toBe(true)
		console.log(`cross-tab bfcache handover: B took the cache ${Date.now() - cachedAt} ms after A's pagehide`)

		const taken = await cache.owner()

		await client.uploadFile(new TextEncoder().encode("c"), { parent: root, name: "after-pagehide.txt" })
		await expectTotals([[b, searchB]], 3n)

		await a.call(api => api.setCachePageState("pageshow"))
		await client.uploadFile(new TextEncoder().encode("d"), { parent: root, name: "after-pageshow.txt" })
		await expectTotals(
			[
				[a, searchA],
				[b, searchB]
			],
			4n
		)
		expect((await cache.owner()).holders, "B keeps the cache once A is shown again").toStrictEqual(taken.holders)
		await expectNoStatusErrors(a, b)
	})

	// What a logout does: the follower asks, the owner deletes the DB and hands the cache over, and
	// both searches go on with an empty cache, which the next owner resyncs. A tab with no worker
	// running spawns one to purge, and leaves nothing of the account in the pool.
	test("a purge deletes the cache while the tabs search on, and leaves the pool empty", { timeout: cap(300_000) }, async () => {
		const cache = scope("purge")
		const root = await searchDir("purge", 2)
		const [a, searchA] = await tabWithSearch("A", cache.path, root)

		await expectTotals([[a, searchA]], 2n)

		// A root nobody searches once the purge is done, so only the DB from before it holds the
		// marker: a closed search leaves its root's rows in the DB, and the next owner resyncs only
		// the roots still searched.
		const marker = `purge-marker-${random()}.txt`
		const markerDir = await client.createDir(testDir, "purge-marker")

		await client.uploadFile(new TextEncoder().encode("m"), { parent: markerDir, name: marker })

		const markerSearch = await a.call(api => api.openSearch(markerDir.uuid))

		await expectTotals([[a, markerSearch]], 1n)
		await a.call(api => api.closeSearch(markerSearch))

		const [b, searchB] = await tabWithSearch("B", cache.path, root)

		await expectTotals([[b, searchB]], 2n)
		await b.call(api => api.purgeCache())
		await client.uploadFile(new TextEncoder().encode("c"), { parent: root, name: "after-purge.txt" })
		await expectTotals(
			[
				[a, searchA],
				[b, searchB]
			],
			3n
		)
		await expectNoStatusErrors(a, b)

		a.remove()
		b.remove()

		// The follower's purge reached the owner, which deleted the DB the marker was in; the DB the
		// next owner resynced holds the change made after it.
		const resynced = await poolSlots()

		expect(slotsHolding(resynced, "after-purge.txt"), "a slot holds the DB resynced after the purge").toBeGreaterThan(0)
		expect(slotsHolding(resynced, marker), "a slot still holds the DB from before the purge").toBe(0)

		const c = await Frame.open("C")

		await c.call(api => api.configureCache(cache.path))
		await c.call(api => api.purgeCache())
		c.remove()

		const purged = await poolSlots()

		expect(purged.length, "the pool keeps its slots").toBeGreaterThan(0)
		expect(purged.map(slot => slot.length).filter(size => size > SLOT_HEADER), "a slot still holds data").toStrictEqual([])
	})

	// A tab without OPFS fails a purge with the same error as a search: the purge records itself
	// in OPFS first, which such a tab cannot.
	test.each(OPFS_REJECTIONS)("a tab without OPFS (%s) fails its purge with the no-OPFS error", async rejection => {
		const b = await Frame.open("B", rejection)

		const failed = await b.call(api =>
			api.purgeCache().then(
				() => undefined,
				(e: FilenSdkError) => ({ kind: e.kind, message: e.message })
			)
		)

		expect(failed?.kind).toBe("CacheStorageUnavailable")
		expect(failed?.message).toContain("persistent cache storage is unavailable in this browser context")
	})

	// A purge asked for while the cache cannot be deleted (the owner lock is held elsewhere, as by a
	// tab whose worker is stuck) leaves a mark, and the tab that asked goes before anyone carries it
	// out. The next tab to open the account's cache deletes it before it opens it. The tab that asks
	// never configured the cache, as a logout path may not.
	test("a purge whose tab went before it was carried out deletes the cache before the next tab opens it", { timeout: cap(300_000) }, async () => {
		const cache = scope("purge-mark")
		const marker = `purge-mark-${random()}.txt`
		const markerDir = await client.createDir(testDir, "purge-mark")

		await client.uploadFile(new TextEncoder().encode("m"), { parent: markerDir, name: marker })

		const [a, searchA] = await tabWithSearch("A", cache.path, markerDir)

		await expectTotals([[a, searchA]], 1n)
		a.remove()
		expect(slotsHolding(await poolSlots(), marker), "a slot holds the DB A searched").toBeGreaterThan(0)

		const release = await holdLock(`filen-sdk-cache:${client.root().uuid}`)

		try {
			const b = await Frame.open("B")

			// Never settles: B goes first.
			void b.api.purgeCache().catch(() => {})
			expect(await poll(async () => (await purgeMarks()).length === 1, cap(10_000)), "B's purge left a mark").toBe(true)
			b.remove()
			// B's worker queued for the owner lock as a follower; only once its request is gone can
			// it no longer take the lock and carry the purge out after all.
			expect(await poll(async () => (await cache.owner()).waiting === 0, RELEASE_BUDGET_MS), "B's worker went with its frame").toBe(true)
		} finally {
			release()
		}
		expect(slotsHolding(await poolSlots(), marker), "the DB is still there once B went").toBeGreaterThan(0)

		// Another root, whose resync cannot put the marker back.
		const other = await searchDir("purge-mark-next", 1)
		const [c, searchC] = await tabWithSearch("C", cache.path, other)

		await expectTotals([[c, searchC]], 1n)
		expect(await purgeMarks(), "C carried the purge out").toStrictEqual([])
		c.remove()
		expect(slotsHolding(await poolSlots(), marker), "a slot still holds the DB from before the purge").toBe(0)
	})

	// Opening the cache deletes the pools other accounts left behind, as after a logout of a tab that
	// never purged, unless a tab of theirs holds a lock of their cache.
	test("opening the cache deletes other accounts' pools no tab uses", { timeout: cap(300_000) }, async () => {
		const opfs = await navigator.storage.getDirectory()
		const unused = `.filen-sdk-cache-${crypto.randomUUID()}`
		const unusedMark = `${unused}.purge-${crypto.randomUUID().replaceAll("-", "")}`
		const usedAccount = crypto.randomUUID()
		const used = `.filen-sdk-cache-${usedAccount}`

		await (await opfs.getDirectoryHandle(unused, { create: true })).getFileHandle("slot", { create: true })
		await opfs.getFileHandle(unusedMark, { create: true })
		await opfs.getDirectoryHandle(used, { create: true })

		const release = await holdLock(`filen-sdk-cache:${usedAccount}`)

		try {
			const cache = scope("sweep")
			const root = await searchDir("sweep", 1)
			const [a, searchA] = await tabWithSearch("A", cache.path, root)

			await expectTotals([[a, searchA]], 1n)

			const names = await rootNames()

			expect(names, "the unused account's pool is gone").not.toContain(unused)
			expect(names, "the unused account's purge mark is gone").not.toContain(unusedMark)
			expect(names, "the pool of an account a tab uses stays").toContain(used)
			await expectNoStatusErrors(a)
		} finally {
			release()
			await opfs.removeEntry(used, { recursive: true })
			await opfs.removeEntry(unused, { recursive: true }).catch(() => {})
			await opfs.removeEntry(unusedMark).catch(() => {})
		}
	})
})
