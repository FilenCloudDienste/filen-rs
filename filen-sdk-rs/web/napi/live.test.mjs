// Live test of the Node-API addon (`npm run build:napi` first): it logs in to the test account and
// drives a real sync between a temp folder and a fresh remote directory, through the addon only,
// the way the desktop app does, moves files and a directory tree up and down through the addon's
// transfers (each suite logs in once), then serves the account over webdav from a real rclone
// (FILEN_TEST_RCLONE, as rclone_daemon_tests take it; that part is skipped without it). Needs TEST_EMAIL / TEST_PASSWORD, from the environment or from the
// nearest dotenv file up from this package, as the Rust tests read them; skipped without them.
//
// Each suite's test directory comes from test-utils' `remote-test-dir` (built by `cargo run` here),
// not from the addon's createDir, so its deletion does not depend on the addon: it prints the
// directory's uuid and deletes the directory when its stdin closes, which happens when this process
// ends however it ends. Every pass the engine runs and every directory upload takes the account's
// drive-write lock itself, as do the directory's creation and deletion; run this alone on the
// account, like the Rust live suites.

import assert from "node:assert/strict"
import { spawn } from "node:child_process"
import { createHash, randomBytes, randomUUID } from "node:crypto"
import { once } from "node:events"
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, realpathSync, rmSync, statSync, writeFileSync } from "node:fs"
import { createServer } from "node:net"
import { tmpdir } from "node:os"
import { basename, dirname, join } from "node:path"
import { performance } from "node:perf_hooks"
import { createInterface } from "node:readline"
import { Readable } from "node:stream"
import { after, before, describe, test } from "node:test"
import { setTimeout as sleep } from "node:timers/promises"
import { fileURLToPath } from "node:url"

import {
	AnyDirWithContext_Tags,
	AnyFile_Tags,
	AnyNormalDir_Tags,
	AnySharedDir_Tags,
	DriveEvent_Tags,
	ErrorKind,
	FileMeta_Tags,
	FilenSdkError,
	IgnoreLevel_Tags,
	ManagedAbortController,
	PauseSignal,
	PlannedActionKind_Tags,
	ServeAuth_Tags,
	ServeProtocol,
	SyncEventMessage_Tags,
	SocketEvent_Tags,
	SyncFailureStep,
	SyncMode,
	SyncProblemCause,
	SyncRemoteRootCheck_Tags,
	UnauthJsClient,
	WatchState
} from "../node/index.js"

const webDir = join(dirname(fileURLToPath(import.meta.url)), "..")

if (!process.env.TEST_EMAIL) {
	for (let dir = webDir; ; dir = dirname(dir)) {
		const file = join(dir, ".env")
		if (existsSync(file)) {
			process.loadEnvFile(file)
			break
		}
		if (dirname(dir) === dir) {
			break
		}
	}
}
const { TEST_EMAIL: email, TEST_PASSWORD: password } = process.env

// How long a pass, or the cache's resync, may wait for the drive-write lock: the Rust tests'
// CACHE_CONVERGE_TIMEOUT.
const CONVERGE_TIMEOUT_MS = 240_000

/** Poll `probe` until it returns something truthy, and return that. */
async function until(what, probe, timeoutMs = CONVERGE_TIMEOUT_MS) {
	const deadline = performance.now() + timeoutMs
	for (;;) {
		const found = probe()
		if (found) {
			return found
		}
		assert.ok(performance.now() < deadline, `${what}: not within ${timeoutMs / 1000} s`)
		await sleep(50)
	}
}

/**
 * Start `remote-test-dir`. It is returned before it lends anything, so whatever happens next can end
 * it; `uuid` resolves to the directory it prints, or to undefined if it exits first.
 */
function lendRemoteDir() {
	const helper = spawn(
		"cargo",
		["run", "--quiet", "--manifest-path", join(webDir, "..", "..", "test-utils", "Cargo.toml"), "--bin", "remote-test-dir"],
		{ stdio: ["pipe", "pipe", "inherit"], env: { ...process.env, FILEN_TEST_LOG_STDERR: "1", RUST_LOG: "warn" } }
	)
	const exited = once(helper, "exit")
	// readline keeps reading after the first line, so the helper never blocks on a full pipe.
	const firstLine = once(createInterface({ input: helper.stdout }), "line").then(([line]) => line)
	return { helper, exited, uuid: Promise.race([firstLine, exited.then(() => undefined)]) }
}

const kind = e => FilenSdkError.getInner(e).kind()

describe("the addon against the server", { skip: email && password ? false : "TEST_EMAIL / TEST_PASSWORD are unset" }, () => {
	const cacheMessages = []
	const events = []
	const statuses = []
	// Every call must come bound to the listener, and the first status throws: the addon logs it
	// and keeps delivering, and nothing reaches the process as an uncaught exception.
	const unbound = []
	const uncaught = []
	const collect = e => uncaught.push(e)
	let threw = false
	const listener = {
		onEvents(batch) {
			if (this !== listener) {
				unbound.push("onEvents")
			}
			events.push(...batch)
		},
		onWatchStatus(pairId, status) {
			if (this !== listener) {
				unbound.push("onWatchStatus")
			}
			statuses.push({ pairId, status })
			if (!threw) {
				threw = true
				throw new Error("listener boom")
			}
		}
	}
	let lent, remoteRoot, dir, local, client, engine, pair

	const write = (relPath, text) => {
		const path = join(local, relPath)
		mkdirSync(dirname(path), { recursive: true })
		writeFileSync(path, text)
	}

	/** Pass `passId`'s events, in delivery order. */
	const pass = passId => events.filter(event => event.passId === passId)

	/** The first PassCompleted delivered at index `from` or later whose report `accept` takes. */
	const completed = (from, accept = () => true) =>
		until("a matching pass completed", () =>
			events.slice(from).find(event => event.event.tag === SyncEventMessage_Tags.PassCompleted && accept(event.event.inner.report))
		)

	before(
		async () => {
			process.on("uncaughtException", collect)
			lent = lendRemoteDir()
			remoteRoot = await lent.uuid
			assert.ok(remoteRoot, "remote-test-dir exited before lending a directory")
			dir = realpathSync.native(mkdtempSync(join(tmpdir(), "filen-sdk-rs-live-")))
			local = join(dir, "local")
			mkdirSync(local)
			client = await UnauthJsClient.fromConfig({}).login({ email, password, twoFactorCode: undefined })
			await client.configureCache(join(dir, "cache.db"), {
				onMessages(messages) {
					cacheMessages.push(...messages)
				}
			})
			engine = await client.openSyncEngine(join(dir, "baseline.db"), listener)
			// The lent directory is a real one, which the prepare asks the server for.
			const prepared = await engine.preparePair(
				{ localRoot: local, remoteRoot, mode: SyncMode.TwoWay },
				{ onProgress() {} },
				{ abortSignal: undefined, pauseSignal: undefined }
			)
			const summary = prepared.summary()
			assert.deepEqual(summary.remoteRootCheck, { tag: SyncRemoteRootCheck_Tags.Exists })
			assert.equal(typeof summary.token, "string")
			pair = await engine.confirmPair(summary.token)
			// The first pass plans against the cache: wait for a resync of the new directory to
			// converge, as the Rust tests do. Resyncs run one at a time, so the Finished after a
			// Started is that resync's.
			await until("the cache converged on the test directory", () => {
				let coversRoot = false
				for (const message of cacheMessages) {
					if (message.tag !== "ResyncProgress") {
						continue
					}
					const { progress } = message.inner
					if (progress.tag === "Started") {
						coversRoot = progress.inner.roots.includes(remoteRoot)
					} else if (progress.tag === "Finished" && progress.inner.converged && coversRoot) {
						return true
					}
				}
				return false
			})
		},
		// The first `cargo run` builds the helper.
		{ timeout: 30 * 60_000 }
	)

	// Each step runs whatever the one before it did. The helper's pipes keep this process alive, so
	// it must be ended however the rest went: `close`, which waits out a transfer in flight (up to
	// the 300 s read timeout), is given up on well inside the hook's timeout.
	after(
		async () => {
			process.off("uncaughtException", collect)
			try {
				const gaveUp = sleep(6 * 60_000, undefined, { ref: false }).then(() => assert.fail("close took over 6 minutes"))
				await Promise.race([engine?.close(), gaveUp])
			} finally {
				try {
					if (dir) {
						// The baseline's SQLite files may be held for a moment after `close` on Windows.
						rmSync(dir, { recursive: true, force: true, maxRetries: 10 })
					}
				} finally {
					if (lent) {
						lent.helper.stdin.end()
						const [code] = await lent.exited
						assert.equal(code, 0, "remote-test-dir failed; see its output above")
					}
				}
			}
		},
		{ timeout: 10 * 60_000 }
	)

	test("a dry run is read a page at a time, names what the user ignores and releases", async () => {
		write("a.txt", "alpha")
		write("docs/b.txt", "bravo!")
		write("skip.tmp", "scratch")
		await engine.setUserIgnore("*.tmp")
		assert.equal(await engine.userIgnore(), "*.tmp")

		const plan = await engine.planPair(pair)
		const summary = plan.summary()
		assert.equal(summary.actionsTotal, 3n)
		assert.equal(summary.uploadBytes, 5n + 6n)
		assert.deepEqual([summary.ignoredTotal, summary.conflictsTotal, summary.heldTotal], [1n, 0n, 0n])
		const first = plan.actions(0n, 2n)
		const rest = plan.actions(2n, 2n)
		assert.deepEqual([first.length, rest.length], [2, 1])
		assert.deepEqual(plan.actions(3n, 2n), [], "a page past the end")
		assert.deepEqual(
			[...first, ...rest].map(action => `${action.kind.tag} ${action.relPath}`).sort(),
			[
				`${PlannedActionKind_Tags.CreateRemoteDir} docs`,
				`${PlannedActionKind_Tags.UploadFile} a.txt`,
				`${PlannedActionKind_Tags.UploadFile} docs/b.txt`
			].sort()
		)
		const ignored = plan.ignored(0n, 10n)
		assert.deepEqual(
			ignored.map(path => [path.relPath, path.level.tag, path.pattern]),
			[["skip.tmp", IgnoreLevel_Tags.User, "*.tmp"]]
		)
		plan.release()
		assert.deepEqual(plan.actions(0n, 10n), [], "a released plan keeps a list")
		assert.deepEqual(plan.summary(), summary, "release changed the summary")
	})

	test("a one-shot pass is announced in order under one pass id and reported", async () => {
		const from = events.length
		const report = await engine.syncOnce(pair)
		assert.deepEqual(
			[report.uploaded, report.remoteDirsCreated, report.ignoredTotal, report.unsyncableTotal, report.unsyncableLocalAliasTotal],
			[2n, 1n, 1n, 0n, 0n]
		)
		assert.deepEqual(report.failures, [])
		assert.equal(report.passFailure, undefined)

		const done = await completed(from)
		const passEvents = pass(done.passId)
		assert.ok(
			passEvents.every(event => event.pairId === pair),
			"an event of another pair"
		)
		assert.deepEqual(passEvents[0].event, { tag: SyncEventMessage_Tags.PassStarted, inner: { mode: SyncMode.TwoWay } })
		assert.deepEqual(passEvents.at(-1).event, { tag: SyncEventMessage_Tags.PassCompleted, inner: { report } })
		const tags = passEvents.map(event => event.event.tag)
		const planned = passEvents.findIndex(event => event.event.tag === SyncEventMessage_Tags.Planned)
		assert.equal(passEvents[planned]?.event.inner.actions, 3n, "the pass never said what it planned")
		assert.ok(planned < tags.indexOf(SyncEventMessage_Tags.Uploading), tags.join(", "))
		const paths = tag =>
			passEvents
				.filter(event => event.event.tag === tag)
				.map(event => event.event.inner.relPath)
				.sort()
		assert.deepEqual(paths(SyncEventMessage_Tags.Uploading), ["a.txt", "docs/b.txt"])
		assert.deepEqual(paths(SyncEventMessage_Tags.CreatingRemoteDir), ["docs"])

		// What a screen mounted after the pass reads back.
		assert.deepEqual(await engine.lastReport(pair), report)
		const recent = await engine.recentEvents()
		assert.ok(recent.some(event => event.passId === done.passId && event.event.tag === SyncEventMessage_Tags.PassStarted))
		const [info] = await engine.listPairs()
		assert.deepEqual([info.id, info.remoteRoot, info.paused, info.passInFlight], [pair, remoteRoot, false, undefined])
		assert.equal(info.firstPassCompleted, true)
		assert.equal(typeof info.lastPassCompletedAtMs, "bigint")
	})

	test("a watch syncs a local change and a requested pass, then reports Stopped", async () => {
		const uploadsOne = report => report.uploaded === 1n
		write("first.txt", "first")
		let from = events.length
		const watch = await engine.watchPair(pair, undefined)
		assert.equal(watch.pairId(), pair)
		await completed(from, uploadsOne)

		// While watched, the pair takes no one-shot pass.
		await assert.rejects(engine.syncOnce(pair), e => kind(e) === ErrorKind.InvalidState)

		// A file written into the local root is picked up by the watcher, with no call.
		from = events.length
		write("second.txt", "second")
		await completed(from, uploadsOne)

		// A requested pass reads both sides whole, and ends the first pass at or after the id the
		// request returns. Events from before the call returns count: the pass can be that quick.
		from = events.length
		const after = await engine.requestPass(pair)
		assert.equal(typeof after, "bigint")
		const requested = await until("a pass at or after the request ended", () =>
			events
				.slice(from)
				.find(
					event =>
						event.passId >= after &&
						(event.event.tag === SyncEventMessage_Tags.PassCompleted || event.event.tag === SyncEventMessage_Tags.PassFailed)
				)
		)
		assert.equal(
			requested.event.tag,
			SyncEventMessage_Tags.PassCompleted,
			JSON.stringify(requested, (_, value) =>
				typeof value === "bigint"
					? `${value}`
					: typeof value === "object" && value !== null && FilenSdkError.instanceOf(value)
						? value.message()
						: value
			)
		)
		assert.equal(requested.event.inner.report.fullPassReason, "a caller asked for a pass")
		assert.deepEqual([requested.event.inner.report.failures, requested.event.inner.report.uploaded], [[], 0n])

		assert.ok(
			events.every(event => event.pairId === pair),
			"an event of another pair"
		)
		const started = events.filter(event => event.event.tag === SyncEventMessage_Tags.PassStarted).map(event => event.passId)
		assert.ok(started.length >= 4, `${started}`)
		assert.ok(
			started.every((id, i) => i === 0 || started[i - 1] < id),
			`pass ids must increase: ${started}`
		)

		await watch.stop()
		assert.equal(watch.status().state, WatchState.Stopped)
		await until("the listener heard the watch stop", () => statuses.at(-1)?.status.state === WatchState.Stopped)
		assert.ok(
			statuses.every(({ pairId }) => pairId === pair),
			"a status of another pair"
		)
		assert.equal(statuses[0].status.state, WatchState.Running)
		assert.ok(threw)
		assert.deepEqual(uncaught, [])
		assert.deepEqual(unbound, [])
		assert.equal((await engine.listPairs())[0].watchStatus, undefined, "a stopped watch still shows on its pair")
	})

	// A download into a local directory the process may not write to fails on that one item. An
	// unreadable local file would not do: the scan reads a new file to hash it, so it fails there,
	// as a scan error with no action and no ActionFailed. Root writes into such a directory anyway.
	test(
		"a pass that fails on one item reports the failure as an object, with the error itself, and announces it",
		{ skip: process.platform === "win32" || process.getuid?.() === 0 ? "needs a directory its owner cannot write to (unix, not root)" : false },
		async () => {
			const locked = join(local, "locked")
			mkdirSync(locked)
			const created = await engine.syncOnce(pair)
			assert.deepEqual([created.remoteDirsCreated, created.failures], [1n, []])
			const remoteDir = await client.getDir(remoteRoot)
			const { dirs } = await client.listDir({ tag: AnyNormalDir_Tags.Dir, inner: [remoteDir] })
			const lockedRemote = dirs.find(listed => listed.meta.inner[0]?.name === "locked")
			assert.ok(lockedRemote, "the pass did not create locked/ on the remote")
			chmodSync(locked, 0o555)
			try {
				await client.uploadFileFromBytes(randomBytes(16), {
					fileBuilderParams: { parent: { tag: AnyNormalDir_Tags.Dir, inner: [lockedRemote] }, name: "remote.bin" },
					managedFuture: { abortSignal: undefined, pauseSignal: undefined }
				})
				// The pass plans against the cache, which hears of the upload from the socket.
				const from = events.length
				const deadline = performance.now() + CONVERGE_TIMEOUT_MS
				let report = await engine.syncOnce(pair)
				while (report.failures.length === 0) {
					assert.ok(performance.now() < deadline, "no pass met the remote file")
					await sleep(1_000)
					report = await engine.syncOnce(pair)
				}
				assert.equal(report.failuresTotal, 1n)
				const [failure] = report.failures
				assert.deepEqual(
					[failure.relPath, failure.step, failure.cause],
					["locked/remote.bin", SyncFailureStep.Download, SyncProblemCause.AccessDenied]
				)
				assert.ok(FilenSdkError.instanceOf(failure.error), "the failure's error is not a FilenSdkError")
				assert.equal(failure.error.kind(), ErrorKind.Io)
				assert.match(failure.error.message(), /denied/i)

				const done = await completed(from, completedReport => completedReport.failures.length > 0)
				const announced = pass(done.passId).filter(event => event.event.tag === SyncEventMessage_Tags.ActionFailed)
				assert.equal(announced.length, 1)
				const { failure: event } = announced[0].event.inner
				assert.deepEqual(
					[event.relPath, event.step, event.cause, event.error.kind(), event.error.message()],
					[failure.relPath, failure.step, failure.cause, failure.error.kind(), failure.error.message()]
				)
				assert.ok(FilenSdkError.instanceOf(event.error), "the event's error is not a FilenSdkError")
			} finally {
				chmodSync(locked, 0o755)
			}
		}
	)

	test("close ends the engine", async () => {
		await engine.close()
		await assert.rejects(engine.listPairs(), e => {
			assert.equal(kind(e), ErrorKind.InvalidState)
			assert.match(FilenSdkError.getInner(e).toDebugString(), /the sync engine is closed/)
			return true
		})
	})
})

/** The hex SHA-256 of the file at `path`. */
const sha256 = path => createHash("sha256").update(readFileSync(path)).digest("hex")

describe("transfers against the server", { skip: email && password ? false : "TEST_EMAIL / TEST_PASSWORD are unset" }, () => {
	const noSignals = { abortSignal: undefined, pauseSignal: undefined }
	let lent, dir, client, remote
	// The file the first test uploads, and its local source, which the pause test downloads again.
	let small, smallSource

	const asAnyFile = file => ({ tag: AnyFile_Tags.File, inner: [file] })
	const asNormalDir = remoteDir => ({ tag: AnyNormalDir_Tags.Dir, inner: [remoteDir] })
	const asTarget = remoteDir => ({ tag: AnyDirWithContext_Tags.Normal, inner: [asNormalDir(remoteDir)] })

	/** A new local directory `name` in the temp directory. */
	const localDir = name => {
		const path = join(dir, name)
		mkdirSync(path)
		return path
	}

	/** Writes `size` random bytes to `name` in the temp directory, and returns its path. */
	const randomFile = (name, size) => {
		const path = join(dir, name)
		writeFileSync(path, randomBytes(size))
		return path
	}

	/**
	 * A file transfer callback summing its deltas, and whether one came after `settled()` (every
	 * call made before a transfer settles must run before its promise does).
	 */
	const fileProgress = settled => {
		const progress = {
			sum: 0n,
			late: 0,
			onUpdate(bytes) {
				progress.sum += bytes
				if (settled()) {
					progress.late++
				}
			}
		}
		return progress
	}

	/** A callback with the methods `methods` recording their calls, each as its argument list. */
	const recorder = methods => {
		const calls = Object.fromEntries(methods.map(name => [name, []]))
		const callback = Object.fromEntries(methods.map(name => [name, (...args) => calls[name].push(args)]))
		return { calls, callback }
	}

	before(
		async () => {
			lent = lendRemoteDir()
			const uuid = await lent.uuid
			assert.ok(uuid, "remote-test-dir exited before lending a directory")
			dir = realpathSync.native(mkdtempSync(join(tmpdir(), "filen-sdk-rs-live-transfers-")))
			client = await UnauthJsClient.fromConfig({}).login({ email, password, twoFactorCode: undefined })
			remote = await client.getDir(uuid)
		},
		// The first `cargo run` builds the helper.
		{ timeout: 30 * 60_000 }
	)

	after(
		async () => {
			try {
				if (dir) {
					rmSync(dir, { recursive: true, force: true, maxRetries: 10 })
				}
			} finally {
				if (lent) {
					lent.helper.stdin.end()
					const [code] = await lent.exited
					assert.equal(code, 0, "remote-test-dir failed; see its output above")
				}
			}
		},
		{ timeout: 10 * 60_000 }
	)

	test("a file uploaded from a path downloads to another path with the same bytes", async () => {
		const size = 5 * 512 * 1024
		smallSource = randomFile("small.bin", size)

		let uploadSettled = false
		const up = fileProgress(() => uploadSettled)
		const file = await client
			.uploadFile({ parent: asNormalDir(remote) }, smallSource, up, noSignals)
			.then(uploaded => {
				uploadSettled = true
				return uploaded
			})
		assert.equal(up.sum, BigInt(size))
		assert.equal(up.late, 0, "an upload call ran after its promise settled")
		assert.equal(file.size, BigInt(size))
		assert.equal(file.meta.tag, FileMeta_Tags.Decoded)
		assert.equal(file.meta.inner[0].name, basename(smallSource))
		small = file

		const target = localDir("small-download")
		const path = join(target, "copy.bin")
		let downloadSettled = false
		const down = fileProgress(() => downloadSettled)
		await client.downloadFileToPath(asAnyFile(file), path, down, noSignals).then(() => {
			downloadSettled = true
		})
		assert.equal(down.sum, BigInt(size))
		assert.equal(down.late, 0, "a download call ran after its promise settled")
		assert.equal(sha256(path), sha256(smallSource))
		assert.deepEqual(readdirSync(target), ["copy.bin"], "a temp file was left beside the download")
	})

	/** Downloads `file` to a new local directory `name` and returns the bytes it holds. */
	const downloadBack = async (file, name) => {
		const path = join(localDir(name), "copy.bin")
		await client.downloadFileToPath(asAnyFile(file), path, undefined, noSignals)
		return readFileSync(path)
	}

	const digest = bytes => createHash("sha256").update(bytes).digest("hex")

	for (const [what, size] of [
		["zero bytes make an empty file", 0],
		["bytes larger than one chunk", 3 * 1024 * 1024 + 17]
	]) {
		test(`a file uploaded from memory: ${what}, which downloads back the same`, async () => {
			const data = randomBytes(size)
			const name = `from-bytes-${size}.bin`
			const file = await client.uploadFileFromBytes(data, {
				fileBuilderParams: { parent: asNormalDir(remote), name },
				managedFuture: noSignals
			})
			assert.equal(file.size, BigInt(size))
			assert.equal(file.meta.tag, FileMeta_Tags.Decoded)
			assert.equal(file.meta.inner[0].name, name)
			assert.equal(digest(await downloadBack(file, `from-bytes-${size}`)), digest(data))
		})
	}

	test("a socket listener gets the drive event of an upload, in ubrn's shape, until its handle is destroyed", async () => {
		const events = []
		const handle = await client.addEventListener({ onEvent: event => events.push(event) }, ["fileNew"])
		assert.equal(client.isSocketConnected(), true)
		const file = await client.uploadFileFromBytes(randomBytes(16), {
			fileBuilderParams: { parent: asNormalDir(remote), name: "socket-event.bin" },
			managedFuture: noSignals
		})
		const isFileNew = event =>
			event.tag === SocketEvent_Tags.Drive &&
			event.inner[0].inner.tag === DriveEvent_Tags.FileNew &&
			event.inner[0].inner.inner[0].file.uuid === file.uuid
		const event = await until("the upload's fileNew event", () => events.find(isFileNew), 60_000)
		assert.equal(typeof event.inner[0].driveMessageId, "bigint")
		assert.ok(events.every(event => event.tag === SocketEvent_Tags.Drive), "only the event type asked for")
		// A removed listener's last event is Unsubscribed.
		handle.uniffiDestroy()
		handle.uniffiDestroy()
		await until("Unsubscribed", () => events.some(event => event.tag === SocketEvent_Tags.Unsubscribed), 60_000)
		const seen = events.length
		await client.uploadFileFromBytes(randomBytes(16), {
			fileBuilderParams: { parent: asNormalDir(remote), name: "socket-event-after.bin" },
			managedFuture: noSignals
		})
		await sleep(3_000)
		assert.equal(events.length, seen, "no event after Unsubscribed")
	})

	test("getLastEventIds returns six bigint counters and drive does not go back after an upload", async () => {
		const keys = ["general", "chat", "contact", "note", "drive", "lock"]
		const first = await client.getLastEventIds()
		assert.deepEqual(Object.keys(first).sort(), [...keys].sort())
		for (const key of keys) {
			assert.equal(typeof first[key], "bigint", key)
			assert.ok(first[key] >= 0n, key)
		}
		await client.uploadFileFromBytes(randomBytes(16), {
			fileBuilderParams: { parent: asNormalDir(remote), name: "last-event-ids.bin" },
			managedFuture: noSignals
		})
		const second = await client.getLastEventIds()
		assert.ok(second.drive >= first.drive, `drive went from ${first.drive} back to ${second.drive}`)
	})

	test("listDir lists an uploaded file, and the optional lookups find it or resolve undefined", async t => {
		const parent = await client.createDir(asNormalDir(remote), "optional-lookups")
		const file = await client.uploadFileFromBytes(randomBytes(16), {
			fileBuilderParams: { parent: asNormalDir(parent), name: "lookup.bin" },
			managedFuture: noSignals
		})
		const listing = await client.listDir(asNormalDir(parent))
		assert.ok(listing.files.some(listed => listed.uuid === file.uuid), "listDir has the uploaded file")
		assert.equal((await client.getFileOptional(file.uuid))?.uuid, file.uuid)
		if (file.stableUuid === undefined) {
			t.diagnostic("the upload returned no stableUuid, so getFileByStableUuidOptional is not checked against it")
		} else {
			assert.equal((await client.getFileByStableUuidOptional(file.stableUuid))?.stableUuid, file.stableUuid)
		}
		assert.equal((await client.getDirOptional(parent.uuid))?.uuid, parent.uuid)
		assert.equal(await client.getFileOptional(randomUUID()), undefined)
		assert.equal(await client.getFileByStableUuidOptional(randomUUID()), undefined)
		assert.equal(await client.getDirOptional(randomUUID()), undefined)
	})

	test("listInSharedRoot lists what is shared with the account, and listSharedDir lists its first shared directory", async t => {
		const { dirs, files } = await client.listInSharedRoot()
		assert.ok(Array.isArray(dirs), "listInSharedRoot dirs")
		assert.ok(Array.isArray(files), "listInSharedRoot files")
		if (dirs.length === 0) {
			t.skip("nothing is shared with the test account")
			return
		}
		const listing = await client.listSharedDir({ tag: AnySharedDir_Tags.Root, inner: [dirs[0]] }, dirs[0].sharingRole)
		assert.ok(Array.isArray(listing.dirs), "listSharedDir dirs")
		assert.ok(Array.isArray(listing.files), "listSharedDir files")
	})

	test("chats, contacts and blocked contacts list, and the signed-in user's id is known", async () => {
		const { userId } = await client.toStringified()
		assert.ok(userId > 0n)
		for (const chat of await client.listChats()) {
			assert.equal(typeof chat.muted, "boolean")
			assert.ok(Array.isArray(chat.participants))
		}
		assert.ok(Array.isArray(await client.getContacts()))
		assert.ok(Array.isArray(await client.getBlockedContacts()))
	})

	/** The names of the files directly in `remoteDir`. */
	const fileNames = async remoteDir => {
		const listing = await client.listDirRecursiveWithPaths(asTarget(remoteDir), undefined, { onErrors() {} })
		return listing.files.filter(({ path }) => !path.includes("/")).map(({ file }) => file.meta.inner[0].name)
	}

	/**
	 * A ReadableStream pulling `size` random bytes `chunkSize` at a time, failing with `failWith`
	 * instead of its last chunk when given. `produced()` is how many bytes it has enqueued so far,
	 * `cancelled` resolves once the stream is cancelled, and `bytes` is everything it holds.
	 */
	const pulledStream = (size, chunkSize, failWith) => {
		const bytes = randomBytes(size)
		let produced = 0
		let onCancel
		const cancelled = new Promise(resolve => (onCancel = resolve))
		const stream = new ReadableStream({
			pull(controller) {
				const end = Math.min(produced + chunkSize, size)
				if (failWith && end === size) {
					controller.error(failWith)
				} else if (produced === size) {
					controller.close()
				} else {
					controller.enqueue(new Uint8Array(bytes.subarray(produced, end)))
					produced = end
				}
			},
			cancel: () => onCancel(true)
		})
		return { stream, bytes, produced: () => produced, cancelled }
	}

	test("a file uploaded from a small stream with a known size downloads back the same", async () => {
		const { stream, bytes } = pulledStream(1000, 1000)
		let progress = 0n
		const name = "from-small-stream.bin"
		const file = await client.uploadFileFromReader({
			parent: asNormalDir(remote),
			name,
			noExif: false,
			noExifOverride: false,
			reader: stream,
			knownSize: bytes.length,
			progress: total => (progress = total)
		})
		assert.equal(progress, 1000n)
		assert.equal(file.size, 1000n)
		assert.equal(file.meta.inner[0].name, name)
		assert.equal(digest(await downloadBack(file, "from-small-stream")), digest(bytes))
	})

	test("a file uploaded from a Node Readable of many chunks, larger than one SDK chunk, is pulled as it is read", async () => {
		const chunkSize = 64 * 1024
		const { stream: source, bytes, produced } = pulledStream(3 * 1024 * 1024 + 17, chunkSize)
		// through a Node Readable and back, as the desktop app's own streams come
		const reader = Readable.toWeb(Readable.fromWeb(source, { objectMode: true, highWaterMark: 1 }))
		const ahead = []
		const totals = []
		const name = "from-readable.bin"
		const file = await client.uploadFileFromReader({
			parent: asNormalDir(remote),
			name,
			noExif: false,
			noExifOverride: false,
			reader,
			knownSize: undefined,
			progress: total => {
				totals.push(total)
				ahead.push(produced() - Number(total))
			}
		})
		assert.equal(file.size, BigInt(bytes.length))
		assert.ok(totals.length > 1, "the stream was read in one go")
		assert.ok(
			totals.every((total, i) => i === 0 || total > totals[i - 1]),
			"progress is not a growing running total"
		)
		assert.equal(totals.at(-1), BigInt(bytes.length))
		assert.equal(digest(await downloadBack(file, "from-readable")), digest(bytes))
		// What the source had produced beyond what the upload had read, after each read: what the
		// queues between them hold, a chunk or so each, never the rest of the file.
		assert.ok(Math.max(...ahead) <= 4 * chunkSize, `up to ${Math.max(...ahead)} bytes produced ahead of the upload`)
	})

	test("a file uploaded from an empty stream of unknown size is an empty file", async () => {
		const { stream } = pulledStream(0, 1)
		const progress = []
		const name = "from-empty-stream.bin"
		const file = await client.uploadFileFromReader({
			parent: asNormalDir(remote),
			name,
			noExif: false,
			noExifOverride: false,
			reader: stream,
			progress: total => progress.push(total)
		})
		assert.deepEqual(progress, [])
		assert.equal(file.size, 0n)
		assert.equal(file.meta.inner[0].name, name)
		assert.equal((await downloadBack(file, "from-empty-stream")).length, 0)
	})

	test("an upload from a stream that errors past its first chunk rejects with an IO error and leaves no file", async () => {
		const name = "from-failing-stream.bin"
		const { stream } = pulledStream(3 * 1024 * 1024, 256 * 1024, new Error("the source failed"))
		await assert.rejects(
			client.uploadFileFromReader({ parent: asNormalDir(remote), name, reader: stream }),
			e => {
				assert.equal(kind(e), ErrorKind.Io)
				assert.match(FilenSdkError.getInner(e).message(), /the source failed/)
				return true
			}
		)
		assert.equal((await fileNames(remote)).includes(name), false)
	})

	test("an upload from a stream aborted mid-way rejects as Cancelled, cancels the stream and leaves no file", async () => {
		const name = "from-aborted-stream.bin"
		const { stream, cancelled, produced } = pulledStream(16 * 1024 * 1024, 64 * 1024)
		const controller = new ManagedAbortController()
		let read = 0n
		await assert.rejects(
			client.uploadFileFromReader({
				parent: asNormalDir(remote),
				name,
				noExif: false,
				noExifOverride: false,
				reader: stream,
				// past the first SDK chunk, whose upload has started by then
				progress: total => {
					read = total
					if (total > 2n * 1024n * 1024n && !controller.signal().aborted()) {
						controller.abort()
					}
				},
				managedFuture: { abortSignal: controller.signal(), pauseSignal: undefined }
			}),
			e => {
				assert.equal(kind(e), ErrorKind.Cancelled)
				return true
			}
		)
		assert.equal(await cancelled, true)
		assert.ok(produced() < 16 * 1024 * 1024, `the whole stream was produced (${read} bytes read)`)
		assert.equal((await fileNames(remote)).includes(name), false)
	})

	test("an upload from a stream aborted mid-way through asyncOpts_ rejects with an AbortError, cancels the stream and leaves no file", async () => {
		const name = "from-signal-aborted-stream.bin"
		const { stream, cancelled, produced } = pulledStream(16 * 1024 * 1024, 64 * 1024)
		const controller = new AbortController()
		let read = 0n
		await assert.rejects(
			client.uploadFileFromReader(
				{
					parent: asNormalDir(remote),
					name,
					noExif: false,
					noExifOverride: false,
					reader: stream,
					// past the first SDK chunk, whose upload has started by then
					progress: total => {
						read = total
						if (total > 2n * 1024n * 1024n) {
							controller.abort()
						}
					}
				},
				{ signal: controller.signal }
			),
			e => {
				assert.equal(e.name, "AbortError")
				assert.equal(FilenSdkError.hasInner(e), false)
				return true
			}
		)
		assert.equal(await cancelled, true)
		assert.ok(produced() < 16 * 1024 * 1024, `the whole stream was produced (${read} bytes read)`)
		assert.equal((await fileNames(remote)).includes(name), false)
	})

	test("a download paused before it starts makes no progress until resumed", async () => {
		assert.ok(small, "the upload test did not run")
		const target = localDir("paused")
		const path = join(target, "copy.bin")
		const pauseSignal = new PauseSignal()
		pauseSignal.pause()
		const progress = fileProgress(() => false)
		const pending = client.downloadFileToPath(asAnyFile(small), path, progress, { abortSignal: undefined, pauseSignal })
		let settled = false
		const settledOnce = pending.then(
			() => (settled = true),
			() => (settled = true)
		)

		await sleep(2_000)
		assert.equal(settled, false, "a paused download settled")
		assert.equal(progress.sum, 0n, "a paused download made progress")
		assert.deepEqual(readdirSync(target), [], "a paused download wrote a file")

		pauseSignal.resume()
		await pending
		await settledOnce
		assert.equal(progress.sum, small.size)
		assert.equal(sha256(path), sha256(smallSource))
	})

	test("a ManagedAbortController abort mid-download rejects as Cancelled and leaves no partial file", async () => {
		// Large enough that the download is still running when its first progress call arrives:
		// progress is reported every 200 ms.
		const size = 64 * 1024 * 1024
		const source = randomFile("large.bin", size)
		const large = await client.uploadFile(
			{ parent: asNormalDir(remote), noExif: false, noExifOverride: false },
			source,
			undefined,
			noSignals
		)
		rmSync(source)

		const target = localDir("aborted")
		const controller = new ManagedAbortController()
		let downloaded = 0n
		const callback = {
			onUpdate(bytes) {
				downloaded += bytes
				if (!controller.signal().aborted()) {
					controller.abort()
				}
			}
		}
		await assert.rejects(
			client.downloadFileToPath(asAnyFile(large), join(target, "large.bin"), callback, {
				abortSignal: controller.signal(),
				pauseSignal: undefined
			}),
			e => {
				assert.equal(kind(e), ErrorKind.Cancelled)
				return true
			}
		)
		// The temp file's guard is dropped on the SDK's own thread after the rejection.
		await until("the aborted download's temp file was removed", () => readdirSync(target).length === 0, 5_000)
		assert.ok(downloaded > 0n && downloaded < BigInt(size), `${downloaded} of ${size} bytes downloaded before the abort`)
	})

	test("a directory uploads recursively and downloads back as the same tree", async () => {
		const contents = { "a/b.txt": randomBytes(1000), "c.txt": randomBytes(3000) }
		const totalBytes = BigInt(contents["a/b.txt"].length + contents["c.txt"].length)
		const local = localDir("tree-up")
		mkdirSync(join(local, "a"))
		mkdirSync(join(local, "d"))
		for (const [relPath, bytes] of Object.entries(contents)) {
			writeFileSync(join(local, relPath), bytes)
		}
		const remoteTree = await client.createDir(asNormalDir(remote), "tree")

		const up = recorder(["onScanProgress", "onScanErrors", "onScanComplete", "onUploadUpdate", "onUploadErrors"])
		await client.uploadDirRecursively(local, up.callback, remoteTree, noSignals)
		assert.deepEqual(up.calls.onScanErrors, [])
		assert.deepEqual(up.calls.onUploadErrors, [])
		// The walk does not count the root it starts from: `a` and `d`.
		assert.deepEqual(up.calls.onScanComplete, [[2n, 2n, totalBytes]])
		const uploadedFiles = up.calls.onUploadUpdate.flatMap(([, files]) => files)
		assert.deepEqual(uploadedFiles.map(file => file.meta.inner[0].name).sort(), ["b.txt", "c.txt"])
		assert.equal(
			up.calls.onUploadUpdate.reduce((sum, [, , bytes]) => sum + bytes, 0n),
			totalBytes
		)

		const listErrors = []
		const listing = await client.listDirRecursiveWithPaths(asTarget(remoteTree), undefined, {
			onErrors: errors => listErrors.push(...errors)
		})
		assert.deepEqual(listErrors, [])
		assert.deepEqual(listing.files.map(({ path }) => path).sort(), ["a/b.txt", "c.txt"])
		assert.deepEqual(listing.dirs.map(({ path }) => path).sort(), ["a", "d"])
		for (const { path, file } of listing.files) {
			assert.equal(file.size, BigInt(contents[path].length), path)
		}

		const back = join(dir, "tree-down")
		const down = recorder([
			"onQueryDownloadProgress",
			"onScanProgress",
			"onScanErrors",
			"onScanComplete",
			"onDownloadUpdate",
			"onDownloadErrors"
		])
		await client.downloadDirRecursively(back, down.callback, asTarget(remoteTree), noSignals)
		assert.deepEqual(down.calls.onScanErrors, [])
		assert.deepEqual(down.calls.onDownloadErrors, [])
		assert.equal(
			down.calls.onDownloadUpdate.reduce((sum, [, , bytes]) => sum + bytes, 0n),
			totalBytes
		)
		assert.deepEqual(readdirSync(back).sort(), ["a", "c.txt", "d"])
		for (const [relPath, bytes] of Object.entries(contents)) {
			assert.ok(readFileSync(join(back, relPath)).equals(bytes), relPath)
		}
		assert.ok(statSync(join(back, "d")).isDirectory())
		assert.deepEqual(readdirSync(join(back, "d")), [])
	})
})

/** A loopback port no one listens on now. */
async function freePort() {
	const server = createServer()
	server.listen(0, "127.0.0.1")
	await once(server, "listening")
	const { port } = server.address()
	server.close()
	await once(server, "close")
	return port
}

describe(
	"the rclone daemon against the server",
	{
		skip: !(email && password)
			? "TEST_EMAIL / TEST_PASSWORD are unset"
			: process.env.FILEN_TEST_RCLONE
				? false
				: "FILEN_TEST_RCLONE is unset"
	},
	() => {
		let dir, daemon

		before(async () => {
			dir = realpathSync.native(mkdtempSync(join(tmpdir(), "filen-sdk-rs-live-rclone-")))
			const client = await UnauthJsClient.fromConfig({}).login({ email, password, twoFactorCode: undefined })
			daemon = await client.startRcloneDaemon({
				binaryPath: process.env.FILEN_TEST_RCLONE,
				binarySha256: undefined,
				stateDir: join(dir, "state"),
				cacheDir: join(dir, "cache"),
				logFile: join(dir, "rclone.log"),
				userAgent: "filen-sdk-rs-live",
				vfs: { cacheMaxSize: 1n << 30n, cacheMinFreeSpace: 1n << 30n, cacheMaxAgeSecs: 3600n, dirCacheTimeSecs: 15 }
			})
		})

		after(
			async () => {
				try {
					await daemon?.stop({ drainTimeoutMs: 60_000, graceMs: 10_000 })
				} finally {
					if (dir) {
						rmSync(dir, { recursive: true, force: true, maxRetries: 10 })
					}
				}
			},
			{ timeout: 2 * 60_000 }
		)

		test("a loopback webdav serve with random credentials round-trips a file and refuses a request without them", async () => {
			const user = `filen-${randomBytes(4).toString("hex")}`
			const pass = randomBytes(32).toString("base64url")
			const serve = await daemon.startServe({
				protocol: ServeProtocol.Webdav,
				host: "127.0.0.1",
				port: await freePort(),
				auth: { tag: ServeAuth_Tags.Basic, inner: { user, password: pass } },
				tls: undefined,
				readOnly: false
			})
			const base = `http://${serve.addr}/filen-sdk-rs-napi-rclone-${randomUUID()}`
			const authorization = `Basic ${Buffer.from(`${user}:${pass}`).toString("base64")}`
			const request = (path, init = {}) => fetch(`${base}${path}`, { ...init, headers: { authorization, ...init.headers } })

			assert.equal((await fetch(`http://${serve.addr}/`)).status, 401)
			assert.equal((await request("", { method: "MKCOL" })).status, 201)
			try {
				assert.equal((await request("/file.txt", { method: "PUT", body: "round trip" })).status, 201)
				// Uploaded once the VFS cache's write-back delay (5 s) has passed.
				const deadline = performance.now() + 120_000
				for (;;) {
					const stats = await daemon.stats()
					if (stats.uploadsInProgress + stats.uploadsQueued === 0) {
						break
					}
					assert.ok(performance.now() < deadline, "the file was not uploaded within 120 s")
					await sleep(500)
				}
				const read = await request("/file.txt")
				assert.equal(read.status, 200)
				assert.equal(await read.text(), "round trip")
				assert.deepEqual(
					(await daemon.stats()).serves.map(({ id, protocol }) => [id, protocol]),
					[[serve.id, ServeProtocol.Webdav]]
				)
			} finally {
				assert.equal((await request("", { method: "DELETE" })).status, 204)
				await daemon.stopServe(serve.id)
			}
		})
	}
)
