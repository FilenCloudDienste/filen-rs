// Counts, in every context the tests run the SDK in, the timers and clock reads it makes: the
// page, which main.test.ts instruments itself, and each worker script, through workerConsoleShim
// in vitest.config.ts. On wasm every SDK timer is a `setTimeout` of the calling thread, an
// `Instant::now()` is a `performance.now()`, the tracing layer marks and measures on `performance`,
// and a response body is read through a stream reader, so wrapping those globals sees them all.
//
// The counters run from the moment a context installs them. A test asks for them over a
// BroadcastChannel: `start` resets each context's peak of outstanding timers and has it post its
// counters, `report` has it post them again, and the test takes the difference per context. A
// context that cannot answer, because its thread never returns to its event loop (a rayon worker,
// parked in wasm) or it closed in the meantime (the SDK closes a task's worker when the task ends),
// posts on its own: once installed, at most twice a second from inside any call it counts, and as
// it closes; the test falls back to the last of those.

export const TIMER_STATS_CHANNEL = "filen-timer-stats"

export type TimerCounters = {
	setTimeout: number
	clearTimeout: number
	// clearTimeout calls that cancelled a timeout still pending
	timeoutsCancelled: number
	timeoutsFired: number
	setInterval: number
	clearInterval: number
	intervalsFired: number
	outstanding: number
	peakOutstanding: number
	performanceNow: number
	performanceMark: number
	performanceMeasure: number
	performanceEntries: number
	fetch: number
	workersSpawned: number
	reads: number
	readBytes: number
}

export type TimerStatsRequest = { type: "start" | "report"; seq: number }

export type TimerStatsReport = {
	type: "stats"
	where: string
	instance: string
	// the request this answers, or null when the context posted on its own
	seq: number | null
	counters: TimerCounters
}

const SELF_REPORT_INTERVAL_MS = 500

// A no-op on a second call, as the iframe loads workerHelpers.js as well as instrumenting itself.
export function installTimerStats(where: string) {
	const scope = globalThis as typeof globalThis & { __filenTimerStats?: boolean }

	if (scope.__filenTimerStats) {
		return
	}

	scope.__filenTimerStats = true

	const channel = new BroadcastChannel(TIMER_STATS_CHANNEL)
	const instance = crypto.randomUUID()
	const pending = new Set<unknown>()
	const counters: TimerCounters = {
		setTimeout: 0,
		clearTimeout: 0,
		timeoutsCancelled: 0,
		timeoutsFired: 0,
		setInterval: 0,
		clearInterval: 0,
		intervalsFired: 0,
		outstanding: 0,
		peakOutstanding: 0,
		performanceNow: 0,
		performanceMark: 0,
		performanceMeasure: 0,
		performanceEntries: 0,
		fetch: 0,
		workersSpawned: 0,
		reads: 0,
		readBytes: 0
	}

	const originalNow = performance.now.bind(performance)
	const originalGetEntries = performance.getEntries.bind(performance)
	let lastPost = originalNow()

	const post = (seq: number | null) => {
		counters.outstanding = pending.size
		counters.performanceEntries = originalGetEntries().length
		lastPost = originalNow()

		try {
			channel.postMessage({ type: "stats", where, instance, seq, counters } satisfies TimerStatsReport)
		} catch {
			// the test only misses this context's numbers
		}
	}

	const counted = () => {
		if (originalNow() - lastPost >= SELF_REPORT_INTERVAL_MS) {
			post(null)
		}
	}

	const armed = (id: unknown) => {
		pending.add(id)
		counters.peakOutstanding = Math.max(counters.peakOutstanding, pending.size)
	}

	// Every context's reports arrive here too.
	channel.onmessage = ({ data }: MessageEvent<TimerStatsRequest | TimerStatsReport>) => {
		if (data.type === "stats") {
			return
		}

		if (data.type === "start") {
			counters.peakOutstanding = pending.size
		}

		post(data.seq)
	}

	// Typed loosely: the DOM's and @types/node's timer signatures both apply to these globals.
	type SetTimer = (handler: unknown, timeout?: number, ...args: unknown[]) => unknown
	type ClearTimer = (id?: unknown) => void
	const scopeTimers = globalThis as unknown as Record<"setTimeout" | "setInterval", SetTimer> & Record<"clearTimeout" | "clearInterval", ClearTimer>

	const originalSetTimeout = scopeTimers.setTimeout
	const originalClearTimeout = scopeTimers.clearTimeout
	const originalSetInterval = scopeTimers.setInterval
	const originalClearInterval = scopeTimers.clearInterval

	scopeTimers.setTimeout = (handler, timeout, ...args) => {
		counters.setTimeout += 1
		counted()

		if (typeof handler !== "function") {
			return originalSetTimeout.call(globalThis, handler, timeout, ...args)
		}

		const id = originalSetTimeout.call(
			globalThis,
			(...callArgs: unknown[]) => {
				pending.delete(id)
				counters.timeoutsFired += 1
				handler(...callArgs)
			},
			timeout,
			...args
		)

		armed(id)

		return id
	}

	scopeTimers.clearTimeout = id => {
		counters.clearTimeout += 1
		counted()

		if (pending.delete(id)) {
			counters.timeoutsCancelled += 1
		}

		originalClearTimeout.call(globalThis, id)
	}

	scopeTimers.setInterval = (handler, timeout, ...args) => {
		counters.setInterval += 1
		counted()

		if (typeof handler !== "function") {
			return originalSetInterval.call(globalThis, handler, timeout, ...args)
		}

		const id = originalSetInterval.call(
			globalThis,
			(...callArgs: unknown[]) => {
				counters.intervalsFired += 1
				handler(...callArgs)
			},
			timeout,
			...args
		)

		armed(id)

		return id
	}

	scopeTimers.clearInterval = id => {
		counters.clearInterval += 1
		counted()
		pending.delete(id)
		originalClearInterval.call(globalThis, id)
	}

	// Own properties on `performance`, under the rebasing `now` filen-sdk-worker-thread.js puts on
	// top later, which calls whatever `now` it finds then.
	performance.now = () => {
		counters.performanceNow += 1
		counted()

		return originalNow()
	}

	const originalMark = performance.mark.bind(performance)
	const originalMeasure = performance.measure.bind(performance)

	performance.mark = ((...args: Parameters<Performance["mark"]>) => {
		counters.performanceMark += 1
		counted()

		return originalMark(...args)
	}) as Performance["mark"]

	performance.measure = ((...args: Parameters<Performance["measure"]>) => {
		counters.performanceMeasure += 1
		counted()

		return originalMeasure(...args)
	}) as Performance["measure"]

	const OriginalWorker = globalThis.Worker

	if (OriginalWorker) {
		globalThis.Worker = class extends OriginalWorker {
			constructor(...args: ConstructorParameters<typeof Worker>) {
				super(...args)
				counters.workersSpawned += 1
				counted()
			}
		}
	}

	const originalFetch = globalThis.fetch

	globalThis.fetch = ((...args: Parameters<typeof fetch>) => {
		counters.fetch += 1
		counted()

		return originalFetch.apply(globalThis, args)
	}) as typeof fetch

	const countRead = (result: ReadableStreamReadResult<unknown>) => {
		const value = result.value as { byteLength?: unknown } | undefined

		if (value && typeof value.byteLength === "number") {
			counters.readBytes += value.byteLength
		}

		return result
	}

	for (const reader of [globalThis.ReadableStreamDefaultReader, globalThis.ReadableStreamBYOBReader]) {
		if (!reader) {
			continue
		}

		const prototype = reader.prototype as { read: (...args: unknown[]) => Promise<ReadableStreamReadResult<unknown>> }
		const originalRead = prototype.read

		prototype.read = function (this: unknown, ...args: unknown[]) {
			counters.reads += 1
			counted()

			return originalRead.apply(this, args).then(countRead)
		}
	}

	const workerScope = globalThis as unknown as { close?: () => void }
	const originalClose = workerScope.close

	if (typeof WorkerGlobalScope !== "undefined" && globalThis instanceof WorkerGlobalScope && originalClose) {
		workerScope.close = () => {
			post(null)
			originalClose.call(globalThis)
		}
	}

	post(null)
}

// What the worker scripts call, through workerConsoleShim: a no-op outside a worker, since the
// iframe also loads workerHelpers.js, and the page instruments itself as "page".
export function installWorkerTimerStats() {
	if (typeof WorkerGlobalScope === "undefined" || !(globalThis instanceof WorkerGlobalScope)) {
		return
	}

	installTimerStats(globalThis.location.pathname.split("/").pop() || "worker")
}
