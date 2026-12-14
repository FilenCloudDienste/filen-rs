// Offline smoke test of the Node-API addon (`npm run build:napi` first), under plain node.
// It checks what the addon exports, that errors are thrown in the shape ubrn throws them, and
// that the `filen-desktop` export condition is opt-in: no other consumer's resolution moves.

import assert from "node:assert/strict"
import { spawnSync } from "node:child_process"
import { generateKeyPairSync, randomUUID } from "node:crypto"
import { once } from "node:events"
import { copyFileSync, existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, realpathSync, rmSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { dirname, join } from "node:path"
import { performance } from "node:perf_hooks"
import { DatabaseSync } from "node:sqlite"
import { after, before, describe, test } from "node:test"
import { fileURLToPath } from "node:url"
import { Worker } from "node:worker_threads"

import * as sdk from "../node/index.js"

const {
	AnyDirWithContext_Tags,
	AnyFile_Tags,
	AnyNormalDir_Tags,
	AnySharedDir_Tags,
	Backlog,
	CacheStatusMessage_Tags,
	ConflictReason,
	ConflictResolution,
	DeleteGuardState_Tags,
	DirColor_Tags,
	DirMeta_Tags,
	ErrorKind,
	FileEncryptionVersion,
	FileMeta_Tags,
	FileTurn,
	FilenSdkError,
	FuseProvider,
	FuseStatus_Tags,
	HaltReason,
	JsClient,
	JsRcloneDaemon,
	JsSyncEngine,
	JsSyncPairPreparation,
	JsSyncPlan,
	JsSyncWatch,
	ListenerHandle,
	LogLevel,
	ManagedAbortController,
	ManagedAbortSignal,
	ParentUuid_Tags,
	PauseMode,
	PauseSignal,
	PlannedNodeKind,
	RcloneRefusal_Tags,
	RefuseReason,
	ResyncProgressMessage_Tags,
	ServeProtocol,
	SharingRole_Tags,
	SyncMode,
	SyncPairActivity,
	SyncRefusal_Tags,
	SyncRemoteRootCheck_Tags,
	TransferDirection,
	UnauthJsClient,
	WatchState
} = sdk

const webDir = join(dirname(fileURLToPath(import.meta.url)), "..")
// A file URL, not a path: import() rejects an absolute Windows path (ERR_UNSUPPORTED_ESM_URL_SCHEME).
const addon = new URL("../node/index.js", import.meta.url).href

// The addon's typings with LF line endings: build:napi prefixes them with compat.d.ts as it is
// checked out, which is CRLF on a Windows clone with autocrlf, above napi's own LF output.
const readTypings = () => readFileSync(join(webDir, "node", "index.d.ts"), "utf8").replaceAll("\r\n", "\n")

// A record that passes napi's own conversion but no SDK check: the keys cannot be parsed.
const malformedStringified = {
	email: "smoke@example.com",
	userId: 1n,
	rootUuid: "not-a-uuid",
	authInfo: "not-a-master-key",
	privateKey: "not-a-private-key",
	apiKey: "not-an-api-key",
	authVersion: 2,
	maxParallelRequests: undefined,
	maxIoMemoryUsage: undefined
}

// A V2 client that parses offline, as `auth::test_support::offline_client_with_root` builds it.
// 1024-bit rather than the Rust tests' 512: OpenSSL 3 setups may refuse 512.
function synthStringified(rootUuid) {
	const privateKey = generateKeyPairSync("rsa", { modulusLength: 1024 })
		.privateKey.export({ type: "pkcs8", format: "der" })
		.toString("base64")
	return {
		email: "smoke@example.com",
		userId: 1n,
		rootUuid,
		authInfo: "0".repeat(64),
		privateKey,
		apiKey: "",
		authVersion: 2,
		maxParallelRequests: undefined,
		maxIoMemoryUsage: undefined
	}
}

// The engine stores `std::fs::canonicalize`: on Windows a verbatim `\\?\` path with 8.3 short
// names expanded, where `realpathSync.native` strips the prefix.
const canon = p => (process.platform === "win32" ? p.replace(/^\\\\\?\\/, "").toLowerCase() : p)

const tags = names => Object.fromEntries(names.map(name => [name, name]))

function assertThrownLikeUbrn(e) {
	assert.ok(e instanceof Error)
	assert.equal(e.name, "Error")
	assert.equal(FilenSdkError.hasInner(e), true)
	const inner = FilenSdkError.getInner(e)
	assert.ok(FilenSdkError.instanceOf(inner))
	assert.equal(e.message, "FilenSdkError: " + inner.toDebugString())
	assert.equal(String(e), "Error: " + e.message)
	return inner
}

describe("exports", () => {
	test("are the classes, enums and functions ubrn exposes for login, the cache, the managed futures, files and directories, the socket, chats and contacts, the sync engine and rclone", () => {
		// napi's loader also exports each enum and class under its Rust name where that differs
		// (the *Napi mirrors, *Tags), and the binding flavor it loaded.
		assert.deepEqual(Object.keys(sdk).sort(), [
			"AnyDirWithContextTags",
			"AnyDirWithContext_Tags",
			"AnyFileTags",
			"AnyFile_Tags",
			"AnyLinkedDirTags",
			"AnyLinkedDir_Tags",
			"AnyNormalDirTags",
			"AnyNormalDir_Tags",
			"AnySharedDirTags",
			"AnySharedDir_Tags",
			"Backlog",
			"BacklogNapi",
			"CacheStatusMessageTags",
			"CacheStatusMessage_Tags",
			"ChatEventTags",
			"ChatEvent_Tags",
			"ChatTypingType",
			"ChatTypingTypeNapi",
			"ConflictReason",
			"ConflictReasonNapi",
			"ConflictResolution",
			"ConflictResolutionNapi",
			"ContactEventTags",
			"ContactEvent_Tags",
			"DeleteGuardStateTags",
			"DeleteGuardState_Tags",
			"DirColorTags",
			"DirColor_Tags",
			"DirMetaTags",
			"DirMeta_Tags",
			"DriveEventTags",
			"DriveEvent_Tags",
			"ErrorKind",
			"ErrorKindNapi",
			"FileEncryptionVersion",
			"FileEncryptionVersionNapi",
			"FileMetaTags",
			"FileMeta_Tags",
			"FileTurn",
			"FilenSdkError",
			"FilenSdkErrorNapi",
			"FuseProvider",
			"FuseProviderNapi",
			"FuseStatusTags",
			"FuseStatus_Tags",
			"GeneralEventTags",
			"GeneralEvent_Tags",
			"HaltReason",
			"HaltReasonNapi",
			"IgnoreLevelTags",
			"IgnoreLevel_Tags",
			"JsClient",
			"JsRcloneDaemon",
			"JsSyncEngine",
			"JsSyncPairPreparation",
			"JsSyncPlan",
			"JsSyncWatch",
			"ListenerHandle",
			"LockAnnouncementEventTags",
			"LockAnnouncementEvent_Tags",
			"LogLevel",
			"LogLevelNapi",
			"ManagedAbortController",
			"ManagedAbortSignal",
			"MaybeEncryptedUniffiTags",
			"MaybeEncryptedUniffi_Tags",
			"NonRootDirTags",
			"NonRootDir_Tags",
			"NonRootItemTags",
			"NonRootItem_Tags",
			"NoteEventTags",
			"NoteEvent_Tags",
			"NoteType",
			"NoteTypeNapi",
			"ParentUuidTags",
			"ParentUuid_Tags",
			"PasswordStateTags",
			"PasswordState_Tags",
			"PauseMode",
			"PauseModeNapi",
			"PauseSignal",
			"PlannedActionKindTags",
			"PlannedActionKind_Tags",
			"PlannedNodeKind",
			"PlannedNodeKindNapi",
			"PlannedTransfer",
			"PlannedTransferNapi",
			"RcloneExitTags",
			"RcloneExit_Tags",
			"RcloneRefusalTags",
			"RcloneRefusal_Tags",
			"RefuseReason",
			"RefuseReasonNapi",
			"ResyncProgressMessageTags",
			"ResyncProgressMessage_Tags",
			"ServeAuthTags",
			"ServeAuth_Tags",
			"ServeProtocol",
			"ServeProtocolNapi",
			"SharingRoleTags",
			"SharingRole_Tags",
			"SocketEventTags",
			"SocketEvent_Tags",
			"SyncDeletionDecisionOutcomeTags",
			"SyncDeletionDecisionOutcome_Tags",
			"SyncEventMessageTags",
			"SyncEventMessage_Tags",
			"SyncFailureStep",
			"SyncFailureStepNapi",
			"SyncGuardReasonTags",
			"SyncGuardReason_Tags",
			"SyncMode",
			"SyncModeNapi",
			"SyncPairActivity",
			"SyncPairActivityNapi",
			"SyncProblemCause",
			"SyncProblemCauseNapi",
			"SyncProblemOutlook",
			"SyncProblemOutlookNapi",
			"SyncProblemRetry",
			"SyncProblemRetryNapi",
			"SyncProblemSubject",
			"SyncProblemSubjectNapi",
			"SyncRefusalTags",
			"SyncRefusal_Tags",
			"SyncRemoteRootCheckTags",
			"SyncRemoteRootCheck_Tags",
			"SyncRestoreRefusalTags",
			"SyncRestoreRefusal_Tags",
			"SyncScanGapCauseTags",
			"SyncScanGapCause_Tags",
			"SyncSide",
			"SyncSideNapi",
			"SyncUnverifiedHoldTags",
			"SyncUnverifiedHold_Tags",
			"TransferDirection",
			"TransferDirectionNapi",
			"TransferNetStateTags",
			"TransferNetState_Tags",
			"UnauthJsClient",
			"UnsyncableReasonTags",
			"UnsyncableReason_Tags",
			"UntrustedAbsence",
			"UntrustedAbsenceNapi",
			"WatchState",
			"WatchStateNapi",
			"__napiBindingTarget",
			"defaultSyncIgnorePatterns",
			"init",
			"rcloneAvailableDriveLetters",
			"rcloneClearCache",
			"rcloneForceUnmount",
			"rcloneFuseStatus",
			"rcloneRecoverStale",
			"rcloneStopUnder",
			"setLogLevel",
			"setNetworkOnline"
		])
		assert.equal(sdk.__napiBindingTarget, "native")
		for (const name of ["FilenSdkError", "JsClient", "UnauthJsClient", "init", "setLogLevel"]) {
			assert.equal(typeof sdk[name], "function", name)
		}
		assert.equal(typeof UnauthJsClient.fromConfig, "function")
		for (const name of ["instanceOf", "hasInner", "getInner"]) {
			assert.equal(typeof FilenSdkError[name], "function", name)
		}
	})

	test("number the flat enums from 0 in declaration order", () => {
		assert.deepEqual({ ...LogLevel }, { Off: 0, Error: 1, Warn: 2, Info: 3, Debug: 4, Trace: 5 })
		// Unlike a TS enum, napi's has no reverse mapping.
		assert.equal(LogLevel[0], undefined)
		// Numbered as in the react-native build, HeifError included although the addon has no
		// heif-decoder.
		assert.deepEqual(
			{ ...ErrorKind },
			{
				Server: 0,
				Unauthenticated: 1,
				Reqwest: 2,
				Response: 3,
				RetryFailed: 4,
				Conversion: 5,
				Io: 6,
				ChunkTooLarge: 7,
				InvalidState: 8,
				InvalidType: 9,
				InvalidName: 10,
				ImageError: 11,
				MetadataWasNotDecrypted: 12,
				Cancelled: 13,
				HeifError: 14,
				BadRecoveryKey: 15,
				Internal: 16,
				InsufficientMemory: 17,
				Walk: 18,
				FileChangedDuringSync: 19,
				FolderNotFound: 20,
				WrongPassword: 21,
				MaxStorageReached: 22,
				FileChunkNotFound: 23,
				FileNotFound: 24,
				EmailOrPasswordWrong: 25,
				Enter2fa: 26,
				Wrong2fa: 27,
				StaleState: 28,
				MissingStableUuid: 29,
				ArchiveCorrupt: 30,
				ArchiveUnsupported: 31,
				ArchiveTooLarge: 32,
				ArchiveWorkerDied: 33,
				ArchivePasswordRequired: 34,
				ArchiveWrongPassword: 35,
				ArchiveSolidSkipExceeded: 36,
				LockLost: 37,
				TlsVerification: 38,
				ContentHashMismatch: 39,
				CacheStorageUnavailable: 40
			}
		)
	})

	test("number the file encryption versions as the API does", () => {
		assert.deepEqual({ ...FileEncryptionVersion }, { V1: 1, V2: 2, V3: 3 })
	})

	test("name the data enums' tags as strings", () => {
		assert.deepEqual({ ...AnyFile_Tags }, tags(["Linked", "Shared", "File"]))
		assert.deepEqual({ ...ParentUuid_Tags }, tags(["Uuid", "Trash", "Recents", "Favorites", "Links"]))
		// Tagged with the Rust names, as uniffi tags them, under ubrn's keys.
		assert.deepEqual(
			{ ...FileMeta_Tags },
			{
				Decoded: "Decoded",
				DecryptedUtf8: "DecryptedUTF8",
				DecryptedRaw: "DecryptedRaw",
				Encrypted: "Encrypted",
				RsaEncrypted: "RSAEncrypted"
			}
		)
		assert.deepEqual({ ...DirColor_Tags }, tags(["Default", "Blue", "Green", "Purple", "Red", "Gray", "Custom"]))
		assert.deepEqual(
			{ ...CacheStatusMessage_Tags },
			{ Errors: "Errors", SyncRootsDeleted: "SyncRootsDeleted", ResyncProgress: "ResyncProgress" }
		)
		assert.deepEqual(
			{ ...ResyncProgressMessage_Tags },
			{ Started: "Started", Listing: "Listing", Applying: "Applying", Finished: "Finished" }
		)
	})

	test("number the sync engine's flat enums from 0 in declaration order", () => {
		assert.deepEqual({ ...SyncMode }, { LocalToRemote: 0, RemoteToLocal: 1, TwoWay: 2, LocalBackup: 3, RemoteBackup: 4 })
		assert.deepEqual({ ...Backlog }, { Propagate: 0, AdoptDestination: 1 })
		assert.deepEqual({ ...PauseMode }, { Suspend: 0, Cancel: 1 })
		assert.deepEqual({ ...ConflictResolution }, { KeepLocal: 0, KeepRemote: 1, KeepBoth: 2 })
		assert.deepEqual(
			{ ...ConflictReason },
			{ Diverged: 0, RemoteKeepsDir: 1, RemoteKeepsFile: 2, LocalKeepsDir: 3, LocalKeepsFile: 4 }
		)
		assert.deepEqual({ ...TransferDirection }, { Upload: 0, Download: 1 })
		assert.deepEqual({ ...RefuseReason }, { RemoteCollision: 0, LocalCollision: 1 })
		assert.deepEqual({ ...HaltReason }, { LocalStorageFull: 0, RemoteStorageFull: 1, RemoteUnavailable: 2, Unauthenticated: 3 })
		assert.deepEqual({ ...PlannedNodeKind }, { Dir: 0, File: 1 })
		assert.deepEqual({ ...sdk.PlannedTransfer }, { Create: 0, Replace: 1 })
		assert.deepEqual({ ...WatchState }, { Running: 0, Paused: 1, Stopped: 2, PairRemoved: 3 })
		assert.deepEqual({ ...SyncPairActivity }, { Idle: 0, Starting: 1, Watching: 2, Stopping: 3, SyncingOnce: 4 })
		assert.deepEqual(
			{ ...sdk.SyncProblemCause },
			{
				AccessDenied: 0,
				FileInUse: 1,
				WriteRefused: 2,
				ReadOnlyDisk: 3,
				FileChanging: 4,
				LinkUnusable: 5,
				OutsideLink: 6,
				NameNotAllowed: 7,
				NameCollision: 8,
				NameUnusableHere: 9,
				RemoteItemUnreadable: 10,
				ContentMismatch: 11,
				ServerError: 12,
				IgnoreLineInvalid: 13,
				IgnoreFileUnusable: 14,
				SyncFolderUnavailable: 15,
				CloudFolderMissing: 16,
				DeviceFull: 17,
				AccountFull: 18,
				ServerUnreachable: 19,
				CertificateRejected: 20,
				SignedOut: 21,
				DriveBusy: 22,
				CloudLoading: 23,
				Internal: 24,
				Unknown: 25
			}
		)
		assert.deepEqual(
			{ ...sdk.SyncProblemSubject },
			{ Pair: 0, File: 1, Directory: 2, Item: 3, IgnoreFile: 4, UserIgnore: 5 }
		)
		assert.deepEqual({ ...sdk.SyncSide }, { Local: 0, Remote: 1 })
		assert.deepEqual({ ...sdk.SyncProblemOutlook }, { KeepsTrying: 0, NeedsUser: 1, Unclear: 2 })
		assert.deepEqual({ ...sdk.SyncProblemRetry }, { Pointless: 0, AfterFix: 1, Useful: 2 })
	})

	test("name the sync engine's data enums' tags as strings", () => {
		assert.deepEqual({ ...DeleteGuardState_Tags }, tags(["Limited", "Unlimited"]))
		assert.deepEqual({ ...sdk.IgnoreLevel_Tags }, tags(["Default", "User", "File"]))
		assert.deepEqual(
			{ ...sdk.PlannedActionKind_Tags },
			tags([
				"UploadFile",
				"DownloadFile",
				"CreateRemoteDir",
				"CreateLocalDir",
				"MoveRemote",
				"MoveLocal",
				"TrashRemote",
				"DeleteLocal",
				"AdoptBaseline"
			])
		)
		assert.deepEqual(
			{ ...sdk.SyncEventMessage_Tags },
			tags([
				"PassStarted",
				"Planned",
				"Conflict",
				"DeletionsHeld",
				"Uploading",
				"Downloading",
				"Progress",
				"NetworkState",
				"CreatingRemoteDir",
				"CreatingLocalDir",
				"TrashingRemote",
				"DeletingLocal",
				"MovingRemote",
				"MovingLocal",
				"Quarantined",
				"ActionFailed",
				"Interrupted",
				"AdoptedBaseline",
				"PassCompleted",
				"PassFailed",
				"AwaitingRemote",
				"Scanning"
			])
		)
		assert.deepEqual(
			{ ...sdk.SyncScanGapCause_Tags },
			tags(["Unreadable", "ChangedDuringScan", "NonUtf8Name"])
		)
		assert.deepEqual(
			{ ...sdk.SyncGuardReason_Tags },
			tags([
				"ScanIncomplete",
				"FirstSyncWithDeletions",
				"RemoteUnconverged",
				"RemoteEmptied",
				"ExceededThreshold",
				"RestoreUnfinished"
			])
		)
		assert.deepEqual(
			{ ...sdk.SyncUnverifiedHold_Tags },
			tags(["ScanIncomplete", "RemoteUnconverged", "RemoteEmptied"])
		)
		assert.deepEqual(
			{ ...SyncRefusal_Tags },
			tags([
				"BaselineInUse",
				"BaselineSchemaMismatch",
				"LocalRootInUse",
				"LocalRootNested",
				"LocalRootContains",
				"RemoteRootInUse",
				"RemoteRootNested",
				"RemoteRootContains",
				"ResolutionRefused",
				"PreparationUnknown",
				"PreparationUsed",
				"PreparationSuperseded",
				"LocalRootUnresolvable",
				"LocalRootNotADirectory",
				"LocalRootNotUtf8",
				"LocalRootChanged",
				"RemoteRootMissing",
				"RemoteRootTrashed",
				"RegisteredWithMode"
			])
		)
		assert.deepEqual({ ...SyncRemoteRootCheck_Tags }, tags(["Exists", "Unverified"]))
		assert.deepEqual(
			{ ...sdk.UnsyncableReason_Tags },
			tags([
				"InvalidName",
				"RepeatedFailure",
				"RemoteUndecodable",
				"RemoteInvalidName",
				"RemoteNameNotStorable",
				"RemoteBrokenParent",
				"LocalAlias",
				"LocalNameCollision",
				"RemoteNameCollision",
				"RemoteContentHashMismatch"
			])
		)
	})

	test("the sync engine classes carry ubrn's methods", () => {
		const methods = cls => {
			assert.equal(typeof cls, "function")
			return Object.getOwnPropertyNames(cls.prototype)
				.filter(name => name !== "constructor")
				.sort()
		}
		assert.deepEqual(methods(JsSyncEngine), [
			"approveDeletions",
			"cancelPausedActions",
			"close",
			"confirmPair",
			"conflictResolutions",
			"getProblem",
			"importLegacyState",
			"lastReport",
			"listConflicts",
			"listPairs",
			"listProblems",
			"pausePair",
			"planPair",
			"preparePair",
			"recentEvents",
			"reconfigurePair",
			"removePair",
			"requestPass",
			"resolveConflict",
			"restoreDeletions",
			"resumePair",
			"retryAll",
			"retryPath",
			"setDeleteGuard",
			"setDeleteGuardUnlimited",
			"setUserIgnore",
			"stopWatch",
			"syncOnce",
			"userIgnore",
			"watchPair"
		])
		assert.deepEqual(methods(JsSyncWatch), ["pairId", "status", "stop"])
		assert.deepEqual(methods(JsSyncPlan), ["actions", "conflicts", "held", "ignored", "release", "summary", "unsyncable"])
		assert.deepEqual(methods(JsSyncPairPreparation), [
			"collisions",
			"invalidNames",
			"loops",
			"outsideDirs",
			"release",
			"summary",
			"unreadable"
		])
		assert.equal(typeof JsClient.prototype.openSyncEngine, "function")
	})

	test("number rclone's flat enums from 0 in declaration order", () => {
		assert.deepEqual({ ...FuseProvider }, { MacFuse: 0, NfsMount: 1, WinFsp: 2, Fuse3: 3 })
		assert.deepEqual({ ...ServeProtocol }, { Webdav: 0, S3: 1, Ftp: 2, Sftp: 3, Http: 4, Restic: 5, Nfs: 6 })
	})

	test("name rclone's data enums' tags as strings", () => {
		assert.deepEqual({ ...FuseStatus_Tags }, tags(["Ready", "Missing"]))
		assert.deepEqual({ ...sdk.RcloneExit_Tags }, tags(["Stopped", "Crashed"]))
		assert.deepEqual({ ...sdk.ServeAuth_Tags }, tags(["Basic", "S3", "Unauthenticated"]))
		assert.deepEqual(
			{ ...RcloneRefusal_Tags },
			tags([
				"BinaryMissing",
				"BinaryChecksum",
				"UnsupportedVersion",
				"WatchdogUnavailable",
				"FuseMissing",
				"MountPointInUse",
				"MountPointNotEmpty",
				"MountPointInvalid",
				"DriveLetterInUse",
				"PortInUse",
				"AddressNotLocal",
				"ImplicitAddress",
				"AuthRequired",
				"InvalidCredentials",
				"UnauthenticatedOffLoopback",
				"UnsupportedProtocol",
				"TlsUnsupported",
				"UploadsPending",
				"CacheInUse"
			])
		)
	})

	test("the rclone daemon class carries ubrn's methods", () => {
		assert.deepEqual(Object.getOwnPropertyNames(JsRcloneDaemon.prototype).filter(name => name !== "constructor").sort(), [
			"exited",
			"mount",
			"pid",
			"serveTypes",
			"startServe",
			"stats",
			"stop",
			"stopServe",
			"unmount"
		])
		assert.equal(typeof JsClient.prototype.startRcloneDaemon, "function")
	})

	test("the managed future classes carry ubrn's methods", () => {
		const methods = cls => {
			assert.equal(typeof cls, "function")
			return Object.getOwnPropertyNames(cls.prototype)
				.filter(name => name !== "constructor")
				.sort()
		}
		assert.deepEqual(methods(PauseSignal), ["isPaused", "pause", "resume"])
		assert.deepEqual(methods(ManagedAbortController), ["abort", "signal"])
		assert.deepEqual(methods(ManagedAbortSignal), ["aborted"])
	})

	test("defaultSyncIgnorePatterns lists the OS clutter", () => {
		const patterns = sdk.defaultSyncIgnorePatterns()
		assert.ok(Array.isArray(patterns) && patterns.length > 0)
		assert.ok(patterns.every(p => typeof p === "string"))
		assert.ok(patterns.includes(".DS_Store"))
		assert.ok(patterns.includes("Thumbs.db"))
	})

	test("init and setLogLevel run", () => {
		sdk.init()
		sdk.setLogLevel(LogLevel.Warn)
	})
})

describe("managed futures", () => {
	test("a PauseSignal reads back pause and resume", () => {
		const signal = new PauseSignal()
		assert.equal(signal.isPaused(), false)
		signal.pause()
		assert.equal(signal.isPaused(), true)
		signal.resume()
		assert.equal(signal.isPaused(), false)
	})

	test("a ManagedAbortController's signal reads aborted once aborted", () => {
		const controller = new ManagedAbortController()
		const taken = controller.signal()
		assert.ok(taken instanceof ManagedAbortSignal)
		assert.equal(taken.aborted(), false)
		controller.abort()
		assert.equal(taken.aborted(), true)
		assert.equal(controller.signal().aborted(), true)
	})
})

describe("UnauthJsClient", () => {
	test("fromConfig({}) builds a client", t => {
		const start = performance.now()
		const client = UnauthJsClient.fromConfig({})
		t.diagnostic(`fromConfig({}) took ${(performance.now() - start).toFixed(1)} ms`)
		assert.ok(client instanceof UnauthJsClient)
		assert.equal(typeof client.login, "function")
		assert.equal(typeof client.fromStringified, "function")
		assert.equal(typeof client.health, "function")
		assert.equal(typeof JsClient.prototype.health, "function")
		assert.equal(typeof JsClient.prototype.reconnectSocket, "function")
		for (const setter of [
			"setRequestRateLimit",
			"setBandwidthLimits",
			"setConcurrency",
			"setFileIoMemoryBudget",
			"setMaxConcurrentFiles"
		]) {
			assert.equal(typeof JsClient.prototype[setter], "function", setter)
		}
	})

	test("fromConfig throws a FilenSdkError the way ubrn throws it", () => {
		// Upload limits in 1..16 KB/s are rejected at construction.
		assert.throws(
			() => UnauthJsClient.fromConfig({ uploadBandwidthKilobytesPerSec: 5 }),
			e => {
				const inner = assertThrownLikeUbrn(e)
				assert.equal(inner.kind(), ErrorKind.InvalidState)
				// The sync-engine impl block lands on FilenSdkError too.
				assert.equal(typeof inner.syncRefusal, "function")
				assert.equal(inner.syncRefusal(), undefined)
				return true
			}
		)
	})

	test("fromStringified throws a FilenSdkError for keys it cannot parse", () => {
		const client = UnauthJsClient.fromConfig({})
		assert.throws(
			() => client.fromStringified(malformedStringified),
			e => {
				assert.equal(assertThrownLikeUbrn(e).kind(), ErrorKind.Conversion)
				return true
			}
		)
	})

	test("a number where a bigint belongs throws napi's own error, not a FilenSdkError", () => {
		const client = UnauthJsClient.fromConfig({})
		assert.throws(
			() => client.fromStringified({ ...malformedStringified, userId: 1 }),
			e => {
				assert.ok(e instanceof Error)
				assert.equal(e.code, "BigintExpected")
				assert.equal(FilenSdkError.hasInner(e), false)
				return true
			}
		)
	})

	test("a mistyped argument to an async method throws instead of rejecting", () => {
		// ubrn's async methods convert their arguments inside the promise and reject; napi
		// converts them before the method runs.
		const client = UnauthJsClient.fromConfig({})
		assert.throws(
			() => client.login({ email: 1, password: "not-a-password", twoFactorCode: undefined }),
			e => {
				assert.ok(e instanceof Error)
				assert.equal(e.code, "StringExpected")
				assert.equal(FilenSdkError.hasInner(e), false)
				return true
			}
		)
	})

	test("login with an already aborted signal rejects with an AbortError", async () => {
		const client = UnauthJsClient.fromConfig({})
		await assert.rejects(
			client.login(
				{ email: "smoke@example.com", password: "not-a-password", twoFactorCode: undefined },
				{ signal: AbortSignal.abort() }
			),
			e => {
				assert.equal(e.name, "AbortError")
				assert.equal(e.message, "A Rust future was aborted")
				assert.equal(FilenSdkError.hasInner(e), false)
				return true
			}
		)
	})

	test("health with an already aborted signal rejects with an AbortError", async () => {
		await assert.rejects(UnauthJsClient.fromConfig({}).health({ signal: AbortSignal.abort() }), e => {
			assert.equal(e.name, "AbortError")
			assert.equal(FilenSdkError.hasInner(e), false)
			return true
		})
	})

	test("hasInner is false for values ubrn would not have thrown", () => {
		for (const value of [undefined, null, 1, "FilenSdkError", new Error("plain"), { inner: {} }]) {
			assert.equal(FilenSdkError.hasInner(value), false)
		}
	})
})

test("a process that used the addon exits by itself", () => {
	const script = `
		const { UnauthJsClient } = await import(${JSON.stringify(addon)})
		const client = UnauthJsClient.fromConfig({})
		await client
			.login({ email: "a@example.com", password: "p", twoFactorCode: undefined }, { signal: AbortSignal.abort() })
			.catch(() => {})
	`
	const run = spawnSync(process.execPath, ["--input-type=module", "-e", script], { encoding: "utf8", timeout: 30_000 })
	assert.equal(run.error, undefined, "the process did not exit within 30 s")
	assert.equal(run.status, 0, run.stderr)
})

// Temp dirs for the sync engine tests; on Windows the baseline's SQLite files may still be held
// for a moment after `close`, whose teardown finishes on the commander runtime.
function tempDir(prefix) {
	return realpathSync.native(mkdtempSync(join(tmpdir(), prefix)))
}
const removeDir = dir => rmSync(dir, { recursive: true, force: true, maxRetries: 10 })

// A client of a synthesized V2 account, with no cache configured.
const synthClient = rootUuid => UnauthJsClient.fromConfig({}).fromStringified(synthStringified(rootUuid))

// A worker_thread that opens an engine on `dbPath`, registers a pair beside it against the drive
// root (which needs no request) and watches it, offline
// as above, then runs until it is terminated (an engine does not keep the event loop alive). It
// keeps the handles reachable, so only the end of its Node environment lets the engine go. It
// posts "watching" once the watch runs.
function watchInWorker(dbPath, rootUuid) {
	const source = `
		const { parentPort, workerData } = require("node:worker_threads")
		const { mkdirSync } = require("node:fs")
		setInterval(() => {}, 1 << 30)
		import(workerData.addon).then(async ({ UnauthJsClient }) => {
			const { dbPath, twoWay } = workerData
			const client = UnauthJsClient.fromConfig({}).fromStringified(workerData.stringified)
			globalThis.engine = await client.openSyncEngine(dbPath, { onEvents() {}, onWatchStatus() {} })
			const local = dbPath + ".local"
			mkdirSync(local)
			const params = { localRoot: local, remoteRoot: workerData.rootUuid, mode: twoWay }
			const prepared = await engine.preparePair(params, undefined, { abortSignal: undefined, pauseSignal: undefined })
			const id = await engine.confirmPair(prepared.summary().token)
			globalThis.watch = await engine.watchPair(id, undefined)
			parentPort.postMessage("watching")
		})
	`
	return new Worker(source, {
		eval: true,
		workerData: { addon, dbPath, rootUuid, twoWay: SyncMode.TwoWay, stringified: synthStringified(rootUuid) }
	})
}

// A ubrn `Dir` that converts, of a directory no request is made for.
const synthDir = () => ({
	uuid: randomUUID(),
	parent: { tag: ParentUuid_Tags.Uuid, inner: [randomUUID()] },
	color: { tag: DirColor_Tags.Default },
	timestamp: 0n,
	favorited: false,
	meta: { tag: DirMeta_Tags.Decoded, inner: [{ name: "target", created: undefined }] }
})

const receiver = { tag: SharingRole_Tags.Receiver, inner: [{ email: "a@example.com", id: 1n }] }

// A ubrn `AnySharedDir` of each variant, of a directory no request is made for.
const synthSharedDir = (uuid = randomUUID()) => ({ tag: AnySharedDir_Tags.Dir, inner: [{ inner: { ...synthDir(), uuid }, sharedTag: true }] })
const synthSharedRootDir = (uuid = randomUUID()) => {
	const { parent: _parent, favorited: _favorited, ...root } = synthDir()
	return { tag: AnySharedDir_Tags.Root, inner: [{ inner: { ...root, uuid }, sharingRole: receiver, writeAccess: false }] }
}

describe("files and directories, offline", () => {
	test("root() names the client's root", () => {
		const rootUuid = randomUUID()
		assert.deepEqual(synthClient(rootUuid).root(), { uuid: rootUuid })
	})

	test("getDir with an aborted signal rejects with an AbortError", async () => {
		await assert.rejects(synthClient(randomUUID()).getDir(randomUUID(), { signal: AbortSignal.abort() }), e => {
			assert.equal(e.name, "AbortError")
			assert.equal(FilenSdkError.hasInner(e), false)
			return true
		})
	})

	test("getDir with a uuid that is not one rejects with a conversion error", async () => {
		const pending = synthClient(randomUUID()).getDir("not-a-uuid")
		assert.ok(pending instanceof Promise)
		await assert.rejects(pending, e => {
			assert.equal(assertThrownLikeUbrn(e).kind(), ErrorKind.Conversion)
			return true
		})
	})

	test("listDir, getFileOptional, getFileByStableUuidOptional and getDirOptional with an aborted signal reject with an AbortError", async () => {
		const client = synthClient(randomUUID())
		const aborted = () => ({ signal: AbortSignal.abort() })
		const calls = {
			listDir: () => client.listDir({ tag: AnyNormalDir_Tags.Root, inner: [client.root()] }, aborted()),
			getFileOptional: () => client.getFileOptional(randomUUID(), aborted()),
			getFileByStableUuidOptional: () => client.getFileByStableUuidOptional(randomUUID(), aborted()),
			getDirOptional: () => client.getDirOptional(randomUUID(), aborted())
		}
		for (const [name, call] of Object.entries(calls)) {
			await assert.rejects(call(), e => {
				assert.equal(e.name, "AbortError", name)
				assert.equal(FilenSdkError.hasInner(e), false, name)
				return true
			})
		}
	})

	test("getFileOptional, getFileByStableUuidOptional and getDirOptional with a uuid that is not one reject with a conversion error, not undefined", async () => {
		const client = synthClient(randomUUID())
		for (const name of ["getFileOptional", "getFileByStableUuidOptional", "getDirOptional"]) {
			const pending = client[name]("not-a-uuid")
			assert.ok(pending instanceof Promise, name)
			await assert.rejects(pending, e => {
				assert.equal(assertThrownLikeUbrn(e).kind(), ErrorKind.Conversion, name)
				return true
			})
		}
	})

	test("listSharedDir and listInSharedRoot with an aborted signal reject with an AbortError", async () => {
		const client = synthClient(randomUUID())
		const aborted = () => ({ signal: AbortSignal.abort() })
		const calls = {
			listSharedDir: () => client.listSharedDir(synthSharedDir(), receiver, aborted()),
			listInSharedRoot: () => client.listInSharedRoot(aborted())
		}
		for (const [name, call] of Object.entries(calls)) {
			await assert.rejects(call(), e => {
				assert.equal(e.name, "AbortError", name)
				assert.equal(FilenSdkError.hasInner(e), false, name)
				return true
			})
		}
	})

	test("listSharedDir with a uuid that is not one rejects with a conversion error", async () => {
		const client = synthClient(randomUUID())
		for (const dir of [synthSharedDir("not-a-uuid"), synthSharedRootDir("not-a-uuid")]) {
			const pending = client.listSharedDir(dir, receiver)
			assert.ok(pending instanceof Promise, dir.tag)
			await assert.rejects(pending, e => {
				assert.equal(assertThrownLikeUbrn(e).kind(), ErrorKind.Conversion, dir.tag)
				return true
			})
		}
	})
})

// A ubrn `File` that converts, of a file no request is made for.
function synthFile(uuid = randomUUID()) {
	return {
		uuid,
		stableUuid: undefined,
		meta: {
			tag: FileMeta_Tags.Decoded,
			inner: [
				{
					name: "a.txt",
					mime: "text/plain",
					created: undefined,
					modified: 0n,
					hash: undefined,
					size: 1n,
					key: "0".repeat(32),
					version: FileEncryptionVersion.V2
				}
			]
		},
		parent: { tag: ParentUuid_Tags.Uuid, inner: [randomUUID()] },
		size: 1n,
		favorited: false,
		region: "de-1",
		bucket: "filen-1",
		timestamp: 0n,
		chunks: 1n,
		canMakeThumbnail: false
	}
}

const noSignals = { abortSignal: undefined, pauseSignal: undefined }

describe("transfers, offline", () => {
	let dir
	before(() => {
		dir = tempDir("filen-napi-transfers-")
	})
	after(() => removeDir(dir))

	const anyFile = file => ({ tag: AnyFile_Tags.File, inner: [file] })

	test("downloadFileToPath with an aborted asyncOpts signal rejects with an AbortError and writes nothing", async () => {
		const target = join(dir, "aborted")
		mkdirSync(target)
		await assert.rejects(
			synthClient(randomUUID()).downloadFileToPath(anyFile(synthFile()), join(target, "a.txt"), undefined, noSignals, {
				signal: AbortSignal.abort()
			}),
			e => {
				assert.equal(e.name, "AbortError")
				assert.equal(FilenSdkError.hasInner(e), false)
				return true
			}
		)
		assert.deepEqual(readdirSync(target), [])
	})

	test("downloadFileToPath with an aborted ManagedAbortSignal rejects as Cancelled", async () => {
		const controller = new ManagedAbortController()
		controller.abort()
		const updates = []
		await assert.rejects(
			synthClient(randomUUID()).downloadFileToPath(
				anyFile(synthFile()),
				join(dir, "cancelled.txt"),
				{ onUpdate: bytes => updates.push(bytes) },
				{ abortSignal: controller.signal(), pauseSignal: undefined }
			),
			e => {
				assert.equal(assertThrownLikeUbrn(e).kind(), ErrorKind.Cancelled)
				return true
			}
		)
		assert.deepEqual(updates, [])
	})

	test("a download callback without onUpdate throws napi's own error", () => {
		assert.throws(
			() => synthClient(randomUUID()).downloadFileToPath(anyFile(synthFile()), join(dir, "never.txt"), {}, noSignals),
			e => {
				assert.ok(e instanceof Error)
				assert.equal(e.code, "InvalidArg")
				assert.equal(FilenSdkError.hasInner(e), false)
				return true
			}
		)
	})

	test("downloadFileToPath with a file uuid that is not one rejects with a conversion error", async () => {
		const pending = synthClient(randomUUID()).downloadFileToPath(
			anyFile(synthFile("not-a-uuid")),
			join(dir, "never.txt"),
			undefined,
			noSignals
		)
		assert.ok(pending instanceof Promise)
		await assert.rejects(pending, e => {
			assert.equal(assertThrownLikeUbrn(e).kind(), ErrorKind.Conversion)
			return true
		})
	})

	for (const [name, managedFuture] of [
		["a null abortSignal", { abortSignal: null, pauseSignal: undefined }],
		["a null pauseSignal", { abortSignal: undefined, pauseSignal: null }],
		["a PauseSignal as its abortSignal", { abortSignal: new PauseSignal(), pauseSignal: undefined }],
		["a ManagedAbortSignal as its pauseSignal", { abortSignal: undefined, pauseSignal: new ManagedAbortController().signal() }],
		["a plain object as its abortSignal", { abortSignal: { aborted: () => true }, pauseSignal: undefined }]
	]) {
		test(`a managed future with ${name} rejects with a conversion error`, async () => {
			await assert.rejects(
				synthClient(randomUUID()).downloadFileToPath(anyFile(synthFile()), join(dir, "never.txt"), undefined, managedFuture),
				e => {
					assert.equal(assertThrownLikeUbrn(e).kind(), ErrorKind.Conversion)
					return true
				}
			)
		})
	}

	// Upload params into the root of a synthesized account. noExif and noExifOverride are left out:
	// they default to false, as uniffi defaults them.
	const uploadParams = (extra = {}) => ({
		parent: { tag: AnyNormalDir_Tags.Root, inner: [{ uuid: randomUUID() }] },
		...extra
	})

	test("FileBuilderParamsOptionalName's noExif and noExifOverride are optional, as uniffi defaults them", () => {
		const typings = readTypings()
		assert.match(
			typings,
			/^export interface FileBuilderParamsOptionalName \{\n(?: {2}.*\n)*? {2}noExif\?: boolean \| undefined\n {2}noExifOverride\?: boolean \| undefined\n\}$/m
		)
	})

	for (const [what, flags] of [
		["noExif and noExifOverride true", { noExif: true, noExifOverride: true }],
		["noExif and noExifOverride undefined", { noExif: undefined, noExifOverride: undefined }]
	]) {
		test(`uploadFile with ${what} gets past argument conversion`, async () => {
			const source = join(dir, "upload-flags.txt")
			writeFileSync(source, "a")
			await assert.rejects(
				synthClient(randomUUID()).uploadFile(uploadParams(flags), source, { onUpdate: () => {} }, noSignals, {
					signal: AbortSignal.abort()
				}),
				e => {
					assert.equal(e.name, "AbortError")
					return true
				}
			)
		})
	}

	// A defaulted key reads null as napi reads it for every optional key, an Option's too: as a
	// value of the wrong type.
	for (const [what, flags, code] of [
		["a noExif that is not a boolean", { noExif: "yes" }, "BooleanExpected"],
		["a null noExif", { noExif: null }, "BooleanExpected"],
		["a null noExifOverride", { noExifOverride: null }, "BooleanExpected"],
		["a null mime", { mime: null }, "StringExpected"]
	]) {
		test(`uploadFile with ${what} throws napi's own error`, () => {
			assert.throws(
				() => synthClient(randomUUID()).uploadFile(uploadParams(flags), join(dir, "never.txt"), { onUpdate: () => {} }, noSignals),
				e => {
					assert.ok(e instanceof Error)
					assert.equal(e.code, code)
					assert.equal(FilenSdkError.hasInner(e), false)
					return true
				}
			)
		})
	}

	test("uploadFile of a missing path rejects with an IO error before any request", async () => {
		const updates = []
		await assert.rejects(
			synthClient(randomUUID()).uploadFile(
				uploadParams(),
				join(dir, "missing.txt"),
				{ onUpdate: bytes => updates.push(bytes) },
				noSignals
			),
			e => {
				assert.equal(assertThrownLikeUbrn(e).kind(), ErrorKind.Io)
				return true
			}
		)
		assert.deepEqual(updates, [])
	})

	test("uploadFile with an aborted signal rejects and calls no callback", async () => {
		const source = join(dir, "upload.txt")
		writeFileSync(source, "a")
		const updates = []
		await assert.rejects(
			synthClient(randomUUID()).uploadFile(uploadParams(), source, { onUpdate: bytes => updates.push(bytes) }, noSignals, {
				signal: AbortSignal.abort()
			}),
			e => {
				assert.equal(e.name, "AbortError")
				assert.equal(FilenSdkError.hasInner(e), false)
				return true
			}
		)
		assert.deepEqual(updates, [])
	})

	// uploadFileFromBytes' params: a file into the root of a synthesized account, noExif and
	// noExifOverride left to their defaults.
	const bytesParams = (managedFuture = noSignals, name = "a.txt", flags = {}) => ({
		fileBuilderParams: {
			parent: { tag: AnyNormalDir_Tags.Root, inner: [{ uuid: randomUUID() }] },
			name,
			...flags
		},
		managedFuture
	})

	test("uploadFileFromBytes is a JsClient method typed as ubrn's, its bytes a Uint8Array", () => {
		assert.equal(typeof JsClient.prototype.uploadFileFromBytes, "function")
		const typings = readTypings()
		assert.ok(
			typings.includes(
				"  uploadFileFromBytes(data: Uint8Array, params: UploadFileParams, asyncOpts_?: { signal: AbortSignal }): Promise<File>\n"
			),
			"uploadFileFromBytes' typing"
		)
		assert.match(typings, /^export type UploadFileParams = \{\n\tfileBuilderParams: FileBuilderParams\n\tmanagedFuture: ManagedFuture\n\}$/m)
		assert.match(
			typings,
			/^export interface FileBuilderParams \{\n(?: {2}.*\n)*? {2}noExif\?: boolean \| undefined\n(?: {2}.*\n)*? {2}noExifOverride\?: boolean \| undefined\n\}$/m
		)
	})

	test("uploadFileFromBytes with noExif and noExifOverride set gets past argument conversion", async () => {
		await assert.rejects(
			synthClient(randomUUID()).uploadFileFromBytes(new Uint8Array(1), bytesParams(noSignals, "a.txt", { noExif: true, noExifOverride: true }), {
				signal: AbortSignal.abort()
			}),
			e => {
				assert.equal(e.name, "AbortError")
				return true
			}
		)
	})

	for (const [what, data] of [
		["an empty Uint8Array", new Uint8Array(0)],
		["a Buffer", Buffer.from("abc")]
	]) {
		test(`uploadFileFromBytes of ${what} with an aborted signal rejects with an AbortError`, async () => {
			await assert.rejects(
				synthClient(randomUUID()).uploadFileFromBytes(data, bytesParams(), { signal: AbortSignal.abort() }),
				e => {
					assert.equal(e.name, "AbortError")
					assert.equal(FilenSdkError.hasInner(e), false)
					return true
				}
			)
		})
	}

	test("uploadFileFromBytes with an aborted ManagedAbortSignal rejects as Cancelled", async () => {
		const controller = new ManagedAbortController()
		controller.abort()
		await assert.rejects(
			synthClient(randomUUID()).uploadFileFromBytes(
				new Uint8Array([1, 2, 3]),
				bytesParams({ abortSignal: controller.signal(), pauseSignal: undefined })
			),
			e => {
				assert.equal(assertThrownLikeUbrn(e).kind(), ErrorKind.Cancelled)
				return true
			}
		)
	})

	test("uploadFileFromBytes with a parent uuid that is not one rejects with a conversion error", async () => {
		const params = bytesParams()
		params.fileBuilderParams.parent.inner[0].uuid = "not-a-uuid"
		const pending = synthClient(randomUUID()).uploadFileFromBytes(new Uint8Array(1), params)
		assert.ok(pending instanceof Promise)
		await assert.rejects(pending, e => {
			assert.equal(assertThrownLikeUbrn(e).kind(), ErrorKind.Conversion)
			return true
		})
	})

	test("uploadFileFromBytes with a null abortSignal rejects with a conversion error", async () => {
		await assert.rejects(
			synthClient(randomUUID()).uploadFileFromBytes(new Uint8Array(1), bytesParams({ abortSignal: null, pauseSignal: undefined })),
			e => {
				assert.equal(assertThrownLikeUbrn(e).kind(), ErrorKind.Conversion)
				return true
			}
		)
	})

	for (const [what, call] of [
		["params without a managedFuture", client => client.uploadFileFromBytes(new Uint8Array(1), { fileBuilderParams: bytesParams().fileBuilderParams })],
		["an ArrayBuffer for its data", client => client.uploadFileFromBytes(new ArrayBuffer(1), bytesParams())]
	]) {
		test(`uploadFileFromBytes with ${what} throws napi's own error`, () => {
			assert.throws(
				() => call(synthClient(randomUUID())),
				e => {
					assert.ok(e instanceof Error)
					assert.equal(FilenSdkError.hasInner(e), false)
					return true
				}
			)
		})
	}

	// uploadFileFromReader's params: a file into the root of a synthesized account, from `reader`,
	// with what the wasm build needs at least: noExif and noExifOverride default to false.
	const streamParams = (reader, extra = {}) => ({
		parent: { tag: AnyNormalDir_Tags.Root, inner: [{ uuid: randomUUID() }] },
		name: "a.txt",
		reader,
		...extra
	})

	// A ReadableStream of `chunks`, then of `end` (undefined: the end of the stream, an Error: that
	// error, "open": nothing more, for good), and a promise resolving once the stream is cancelled.
	function streamOf(chunks, end) {
		let onCancel
		const cancelled = new Promise(resolve => (onCancel = resolve))
		const queue = [...chunks]
		const stream = new ReadableStream({
			pull(controller) {
				if (queue.length) {
					controller.enqueue(queue.shift())
				} else if (end instanceof Error) {
					controller.error(end)
				} else if (end !== "open") {
					controller.close()
				}
			},
			cancel: () => onCancel(true)
		})
		return { stream, cancelled }
	}

	// For the tests that wait on a stream's cancel: a cancel that never comes fails the test at
	// this deadline instead of hanging the run.
	const awaitsCancel = { timeout: 30_000 }

	test("uploadFileFromReader is a JsClient method typed as the wasm build's", () => {
		assert.equal(typeof JsClient.prototype.uploadFileFromReader, "function")
		const typings = readTypings()
		assert.ok(
			typings.includes("  uploadFileFromReader(params: UploadFileStreamParams, asyncOpts_?: { signal: AbortSignal }): Promise<File>\n"),
			"uploadFileFromReader's typing"
		)
		assert.match(typings, /^export type UploadFileStreamParams = FileBuilderParams & \{$/m)
	})

	// The streams in the pre-aborted tests below stay open: with a ManagedAbortSignal the upload may
	// still read a chunk before it sees the abort, and a stream the source has closed by then would
	// take the cancel without calling its cancel hook. An AbortSignal rejects before the upload
	// reads; those tests use the same stream for symmetry.
	test("uploadFileFromReader with an aborted signal rejects with an AbortError and cancels the stream", awaitsCancel, async () => {
		const { stream, cancelled } = streamOf([new Uint8Array([1])], "open")
		await assert.rejects(synthClient(randomUUID()).uploadFileFromReader(streamParams(stream), { signal: AbortSignal.abort() }), e => {
			assert.equal(e.name, "AbortError")
			assert.equal(FilenSdkError.hasInner(e), false)
			return true
		})
		assert.equal(await cancelled, true)
	})

	test("uploadFileFromReader with noExif and noExifOverride set gets past argument conversion", awaitsCancel, async () => {
		const { stream, cancelled } = streamOf([new Uint8Array([1])], "open")
		await assert.rejects(
			synthClient(randomUUID()).uploadFileFromReader(streamParams(stream, { noExif: true, noExifOverride: true }), {
				signal: AbortSignal.abort()
			}),
			e => {
				assert.equal(e.name, "AbortError")
				return true
			}
		)
		assert.equal(await cancelled, true)
	})

	test("uploadFileFromReader with an aborted ManagedAbortSignal rejects as Cancelled and cancels the stream", awaitsCancel, async () => {
		const controller = new ManagedAbortController()
		controller.abort()
		const { stream, cancelled } = streamOf([new Uint8Array([1])], "open")
		await assert.rejects(
			synthClient(randomUUID()).uploadFileFromReader(
				streamParams(stream, { managedFuture: { abortSignal: controller.signal(), pauseSignal: undefined } })
			),
			e => {
				assert.equal(assertThrownLikeUbrn(e).kind(), ErrorKind.Cancelled)
				return true
			}
		)
		assert.equal(await cancelled, true)
	})

	test("a managed call whose interactive is no boolean rejects as a conversion error", async () => {
		const { stream } = streamOf([new Uint8Array([1])], "open")
		await assert.rejects(
			synthClient(randomUUID()).uploadFileFromReader(
				streamParams(stream, { managedFuture: { abortSignal: undefined, pauseSignal: undefined, interactive: "yes" } })
			),
			e => {
				assert.equal(assertThrownLikeUbrn(e).kind(), ErrorKind.Conversion)
				return true
			}
		)
	})

	test("uploadFileFromReader of a stream that errors midway rejects with an IO error after its progress", async () => {
		const progress = []
		const { stream } = streamOf([new Uint8Array([1, 2, 3])], new Error("the source failed"))
		let settled = false
		await assert.rejects(
			synthClient(randomUUID())
				.uploadFileFromReader(streamParams(stream, { progress: bytes => progress.push([bytes, settled]) }))
				.finally(() => (settled = true)),
			e => {
				const error = assertThrownLikeUbrn(e)
				assert.equal(error.kind(), ErrorKind.Io)
				assert.match(error.message(), /error reading from stream: .*the source failed/)
				return true
			}
		)
		assert.deepEqual(progress, [[3n, false]])
	})

	test("uploadFileFromReader of a stream whose chunk is not a Uint8Array rejects with an IO error and cancels it", awaitsCancel, async () => {
		const { stream, cancelled } = streamOf([new Uint8Array([1]), "not bytes"], "open")
		await assert.rejects(synthClient(randomUUID()).uploadFileFromReader(streamParams(stream)), e => {
			const error = assertThrownLikeUbrn(e)
			assert.equal(error.kind(), ErrorKind.Io)
			assert.match(error.message(), /a stream chunk is not a Uint8Array \(String\)/)
			return true
		})
		assert.equal(await cancelled, true)
	})

	test("uploadFileFromReader of a locked stream rejects with a conversion error", async () => {
		const { stream } = streamOf([new Uint8Array([1])])
		stream.getReader()
		await assert.rejects(synthClient(randomUUID()).uploadFileFromReader(streamParams(stream)), e => {
			assert.equal(assertThrownLikeUbrn(e).kind(), ErrorKind.Conversion)
			return true
		})
	})

	for (const knownSize of [-1, 1.5, Number.MAX_SAFE_INTEGER + 2, -1n]) {
		test(`uploadFileFromReader with knownSize ${knownSize} rejects with a conversion error and cancels the stream`, awaitsCancel, async () => {
			const { stream, cancelled } = streamOf([new Uint8Array([1])])
			await assert.rejects(synthClient(randomUUID()).uploadFileFromReader(streamParams(stream, { knownSize })), e => {
				assert.equal(assertThrownLikeUbrn(e).kind(), ErrorKind.Conversion)
				return true
			})
			assert.equal(await cancelled, true)
		})
	}

	for (const [what, reader] of [
		["no reader", undefined],
		["a reader without getReader", {}]
	]) {
		test(`uploadFileFromReader with ${what} throws napi's own error`, () => {
			assert.throws(
				() => synthClient(randomUUID()).uploadFileFromReader(streamParams(reader)),
				e => {
					assert.ok(e instanceof Error)
					assert.equal(FilenSdkError.hasInner(e), false)
					return true
				}
			)
		})
	}

	// A JsDirDownloadCallback recording its calls by method name, without the methods `without`.
	function dirDownloadCallback(calls, without = []) {
		const methods = ["onQueryDownloadProgress", "onScanProgress", "onScanErrors", "onScanComplete", "onDownloadUpdate", "onDownloadErrors"]
		return Object.fromEntries(
			methods.filter(name => !without.includes(name)).map(name => [name, (...args) => calls.push([name, ...args])])
		)
	}

	// The root of a synthesized account, as an AnyDirWithContext.
	const rootTarget = () => ({
		tag: AnyDirWithContext_Tags.Normal,
		inner: [{ tag: AnyNormalDir_Tags.Root, inner: [{ uuid: randomUUID() }] }]
	})

	test("a dir download callback missing onDownloadErrors throws napi's own error", () => {
		const calls = []
		assert.throws(
			() =>
				synthClient(randomUUID()).downloadDirRecursively(
					join(dir, "never"),
					dirDownloadCallback(calls, ["onDownloadErrors"]),
					rootTarget(),
					noSignals
				),
			e => {
				assert.ok(e instanceof Error)
				assert.equal(e.code, "InvalidArg")
				assert.equal(FilenSdkError.hasInner(e), false)
				return true
			}
		)
		assert.deepEqual(calls, [])
	})

	test("downloadDirRecursively with an aborted signal rejects with an AbortError and creates nothing", async () => {
		const target = join(dir, "tree")
		const calls = []
		await assert.rejects(
			synthClient(randomUUID()).downloadDirRecursively(target, dirDownloadCallback(calls), rootTarget(), noSignals, {
				signal: AbortSignal.abort()
			}),
			e => {
				assert.equal(e.name, "AbortError")
				assert.equal(FilenSdkError.hasInner(e), false)
				return true
			}
		)
		assert.equal(existsSync(target), false)
		assert.deepEqual(calls, [])
	})

	// A JsDirUploadCallback recording its calls by method name.
	function dirUploadCallback(calls) {
		const methods = ["onScanProgress", "onScanErrors", "onScanComplete", "onUploadUpdate", "onUploadErrors"]
		return Object.fromEntries(methods.map(name => [name, (...args) => calls.push([name, ...args])]))
	}

	test("uploadDirRecursively of a missing directory rejects with a FilenSdkError and reports no scan", async () => {
		const calls = []
		await assert.rejects(
			synthClient(randomUUID()).uploadDirRecursively(join(dir, "missing"), dirUploadCallback(calls), synthDir(), noSignals),
			e => {
				assert.equal(assertThrownLikeUbrn(e).kind(), ErrorKind.Io)
				return true
			}
		)
		assert.deepEqual(calls, [])
	})

	test("listDirRecursiveWithPaths with an aborted signal rejects with an AbortError", async () => {
		const calls = []
		await assert.rejects(
			synthClient(randomUUID()).listDirRecursiveWithPaths(
				rootTarget(),
				{ onProgress: (...args) => calls.push(["onProgress", ...args]) },
				{ onErrors: errors => calls.push(["onErrors", errors]) },
				{ signal: AbortSignal.abort() }
			),
			e => {
				assert.equal(e.name, "AbortError")
				assert.equal(FilenSdkError.hasInner(e), false)
				return true
			}
		)
		assert.deepEqual(calls, [])
	})

	test("a listing error callback without onErrors throws napi's own error", () => {
		assert.throws(
			() => synthClient(randomUUID()).listDirRecursiveWithPaths(rootTarget(), undefined, {}),
			e => {
				assert.ok(e instanceof Error)
				assert.equal(e.code, "InvalidArg")
				assert.equal(FilenSdkError.hasInner(e), false)
				return true
			}
		)
	})
})

describe("file turns, offline", () => {
	test("takeFileTurn holds one of the client's files-at-once slots until it is released, once", async () => {
		const client = synthClient(randomUUID())
		await client.setMaxConcurrentFiles(1)
		const first = await client.takeFileTurn(noSignals)
		assert.ok(first instanceof FileTurn)
		const second = client.takeFileTurn(noSignals)
		first.release()
		first.release()
		const turn = await second
		assert.ok(turn instanceof FileTurn)
		turn.release()
	})

	test("an abort of a waiting turn's managed future rejects it as Cancelled, and the line moves on", async () => {
		const client = synthClient(randomUUID())
		await client.setMaxConcurrentFiles(1)
		const first = await client.takeFileTurn(noSignals)
		const controller = new ManagedAbortController()
		const aborted = client.takeFileTurn({ abortSignal: controller.signal(), pauseSignal: undefined })
		const next = client.takeFileTurn(noSignals)
		controller.abort()
		await assert.rejects(aborted, e => {
			assert.equal(assertThrownLikeUbrn(e).kind(), ErrorKind.Cancelled)
			return true
		})
		first.release()
		;(await next).release()
	})

	test("a pause of a held turn's managed future gives its slot to the next", async () => {
		const client = synthClient(randomUUID())
		await client.setMaxConcurrentFiles(1)
		const pauseSignal = new PauseSignal()
		const paused = await client.takeFileTurn({ abortSignal: undefined, pauseSignal })
		const next = client.takeFileTurn(noSignals)
		pauseSignal.pause()
		const turn = await next
		pauseSignal.resume()
		turn.release()
		paused.release()
	})

	test("takeFileTurn with an aborted asyncOpts signal rejects with an AbortError", async () => {
		await assert.rejects(synthClient(randomUUID()).takeFileTurn(noSignals, { signal: AbortSignal.abort() }), e => {
			assert.equal(e.name, "AbortError")
			assert.equal(FilenSdkError.hasInner(e), false)
			return true
		})
	})

	test("takeFileTurn with a null abortSignal rejects with a conversion error", async () => {
		await assert.rejects(synthClient(randomUUID()).takeFileTurn({ abortSignal: null, pauseSignal: undefined }), e => {
			assert.equal(assertThrownLikeUbrn(e).kind(), ErrorKind.Conversion)
			return true
		})
	})
})

describe("socket, offline", () => {
	test("a fresh client's socket is not connected", () => {
		assert.equal(synthClient(randomUUID()).isSocketConnected(), false)
	})

	test("ListenerHandle carries ubrn's methods", () => {
		assert.equal(typeof ListenerHandle, "function")
		assert.deepEqual(
			Object.getOwnPropertyNames(ListenerHandle.prototype)
				.filter(name => name !== "constructor")
				.sort(),
			["uniffiDestroy"]
		)
	})

	test("a socket listener without onEvent throws napi's own error", () => {
		assert.throws(
			() => synthClient(randomUUID()).addEventListener({}, undefined),
			e => {
				assert.ok(e instanceof Error)
				assert.equal(e.code, "InvalidArg")
				assert.equal(FilenSdkError.hasInner(e), false)
				return true
			}
		)
	})

	test("addEventListener with an aborted signal rejects with an AbortError and opens no socket", async () => {
		const client = synthClient(randomUUID())
		const events = []
		await assert.rejects(
			client.addEventListener({ onEvent: event => events.push(event) }, ["chat"], { signal: AbortSignal.abort() }),
			e => {
				assert.equal(e.name, "AbortError")
				assert.equal(FilenSdkError.hasInner(e), false)
				return true
			}
		)
		assert.equal(client.isSocketConnected(), false)
		assert.deepEqual(events, [])
	})

	test("getLastEventIds is a JsClient method", () => {
		assert.equal(typeof JsClient.prototype.getLastEventIds, "function")
	})

	test("getLastEventIds with an aborted signal rejects with an AbortError", async () => {
		await assert.rejects(synthClient(randomUUID()).getLastEventIds({ signal: AbortSignal.abort() }), e => {
			assert.equal(e.name, "AbortError")
			assert.equal(FilenSdkError.hasInner(e), false)
			return true
		})
	})
})

describe("rclone, offline", () => {
	let dir

	before(() => {
		dir = tempDir("filen-sdk-rs-rclone-")
	})

	after(() => removeDir(dir))

	test("rcloneFuseStatus names this system's mount backend", async () => {
		const status = await sdk.rcloneFuseStatus()
		if (process.platform === "darwin") {
			// macOS always has one: macFUSE when installed, rclone's nfsmount otherwise.
			assert.equal(status.tag, FuseStatus_Tags.Ready)
			assert.ok([FuseProvider.MacFuse, FuseProvider.NfsMount].includes(status.inner.provider), `${status.inner.provider}`)
		} else {
			assert.ok([FuseStatus_Tags.Ready, FuseStatus_Tags.Missing].includes(status.tag), status.tag)
		}
	})

	test("rcloneAvailableDriveLetters lists free letters on Windows only", async () => {
		const letters = await sdk.rcloneAvailableDriveLetters()
		if (process.platform === "win32") {
			assert.ok(letters.every(letter => /^[D-Z]$/.test(letter)), `${letters}`)
		} else {
			assert.deepEqual(letters, [])
		}
	})

	test("rcloneRecoverStale on a fresh state directory recovers nothing", async () => {
		assert.deepEqual(await sdk.rcloneRecoverStale(join(dir, "state")), { stopped: false, unmounted: [] })
	})

	test("rcloneStopUnder a missing directory stops nothing", async () => {
		assert.equal(await sdk.rcloneStopUnder(join(dir, "missing"), 1000), 0)
	})

	test("a cache with an upload pending is refused with an rclone refusal", async () => {
		const meta = join(dir, "cache", "vfsMeta", "Filen")
		mkdirSync(meta, { recursive: true })
		writeFileSync(join(meta, "file.txt"), JSON.stringify({ Size: 7, Dirty: true }))
		await assert.rejects(sdk.rcloneClearCache(join(dir, "state"), join(dir, "cache")), e => {
			const inner = assertThrownLikeUbrn(e)
			assert.equal(inner.kind(), ErrorKind.Io)
			assert.deepEqual(inner.rcloneRefusal(), { tag: RcloneRefusal_Tags.UploadsPending, inner: { count: 1 } })
			assert.equal(inner.syncRefusal(), undefined)
			return true
		})
	})

	test("a daemon whose binary is missing is refused with BinaryMissing", async () => {
		const client = synthClient(randomUUID())
		await assert.rejects(
			client.startRcloneDaemon({
				binaryPath: join(dir, "rclone"),
				binarySha256: undefined,
				stateDir: join(dir, "state"),
				cacheDir: join(dir, "cache"),
				logFile: undefined,
				userAgent: "filen-sdk-rs-smoke",
				vfs: { cacheMaxSize: 1n << 30n, cacheMinFreeSpace: 1n << 30n, cacheMaxAgeSecs: 3600n, dirCacheTimeSecs: 15 }
			}),
			e => {
				assert.deepEqual(assertThrownLikeUbrn(e).rcloneRefusal(), { tag: RcloneRefusal_Tags.BinaryMissing })
				return true
			}
		)
	})

	test("a binary checksum that is not 64 hex digits rejects as a conversion error", async () => {
		const client = synthClient(randomUUID())
		await assert.rejects(
			client.startRcloneDaemon({
				binaryPath: join(dir, "rclone"),
				binarySha256: "not-hex",
				stateDir: join(dir, "state"),
				cacheDir: join(dir, "cache"),
				logFile: undefined,
				userAgent: "filen-sdk-rs-smoke",
				vfs: { cacheMaxSize: 0n, cacheMinFreeSpace: 0n, cacheMaxAgeSecs: 0n, dirCacheTimeSecs: 0 }
			}),
			e => {
				const inner = assertThrownLikeUbrn(e)
				assert.equal(inner.kind(), ErrorKind.Conversion)
				assert.equal(inner.rcloneRefusal(), undefined)
				return true
			}
		)
	})
})

// A real rclone (FILEN_TEST_RCLONE, as rclone_daemon_tests take it) under a client whose keys no
// server knows: starting, reading stats and stopping never reach the account, as rclone's Filen
// remote logs in only once a mount or serve first reads it.
const rclone = process.env.FILEN_TEST_RCLONE

const daemonOptions = dir => ({
	binaryPath: rclone,
	binarySha256: undefined,
	stateDir: join(dir, "state"),
	cacheDir: join(dir, "cache"),
	logFile: join(dir, "rclone.log"),
	userAgent: "filen-sdk-rs-smoke",
	vfs: { cacheMaxSize: 1n << 30n, cacheMinFreeSpace: 1n << 30n, cacheMaxAgeSecs: 3600n, dirCacheTimeSecs: 15 }
})

/** Whether a process with `pid` runs. */
function isRunning(pid) {
	try {
		process.kill(pid, 0)
		return true
	} catch (e) {
		return e.code === "EPERM"
	}
}

describe("rclone daemon, offline", { skip: rclone ? false : "FILEN_TEST_RCLONE is unset" }, () => {
	let dir

	before(() => {
		dir = tempDir("filen-sdk-rs-rclone-daemon-")
	})

	after(() => removeDir(dir))

	test("a daemon starts, refuses a serve without credentials, and stops", async () => {
		const daemon = await synthClient(randomUUID()).startRcloneDaemon(daemonOptions(join(dir, "stopped")))
		assert.ok(daemon instanceof JsRcloneDaemon)
		const pid = daemon.pid()
		assert.ok(isRunning(pid))
		const stats = await daemon.stats()
		assert.deepEqual(
			[stats.uploadsInProgress, stats.uploadsQueued, stats.transfers, stats.mounts, stats.serves],
			[0, 0, [], [], []]
		)
		assert.ok((await daemon.serveTypes()).includes(ServeProtocol.Webdav))
		await assert.rejects(
			daemon.startServe({
				protocol: ServeProtocol.Webdav,
				host: "127.0.0.1",
				port: 1900,
				auth: { tag: sdk.ServeAuth_Tags.Unauthenticated },
				tls: undefined,
				readOnly: false
			}),
			e => {
				assert.deepEqual(assertThrownLikeUbrn(e).rcloneRefusal(), { tag: RcloneRefusal_Tags.AuthRequired })
				return true
			}
		)

		assert.deepEqual(await daemon.stop({ drainTimeoutMs: undefined, graceMs: 10_000 }), { pendingUploads: 0, forced: false })
		assert.deepEqual(await daemon.exited(), { tag: sdk.RcloneExit_Tags.Stopped })
		assert.equal(isRunning(pid), false)
	})

	test("a daemon left running stops with its process", () => {
		const script = `
			import { generateKeyPairSync } from "node:crypto"
			import { join } from "node:path"
			const { UnauthJsClient } = await import(${JSON.stringify(addon)})
			${synthStringified.toString()}
			const rclone = process.env.FILEN_TEST_RCLONE
			const dir = process.argv.at(-1)
			const daemonOptions = ${daemonOptions.toString()}
			const client = UnauthJsClient.fromConfig({}).fromStringified(synthStringified(crypto.randomUUID()))
			const daemon = await client.startRcloneDaemon(daemonOptions(dir))
			console.log(daemon.pid())
		`
		const run = spawnSync(process.execPath, ["--input-type=module", "-e", script, join(dir, "left")], {
			encoding: "utf8",
			timeout: 30_000
		})
		assert.equal(run.error, undefined, "the process did not exit within 30 s")
		assert.equal(run.status, 0, run.stderr)
		const pid = Number(run.stdout.trim())
		assert.ok(pid > 0, run.stdout)
		assert.equal(isRunning(pid), false)
	})
})

describe("sync engine, offline", () => {
	const listener = { onEvents() {}, onWatchStatus() {} }
	const rootUuid = randomUUID()
	let dir, local, dbPath, client, engine, attached, id

	before(() => {
		dir = tempDir("filen-sdk-rs-sync-")
		local = join(dir, "local")
		dbPath = join(dir, "baseline.db")
		// No cache, as on the Rust tests' offline client: `confirmPair` then degrades the pair's remote
		// notifications on the spot, where a configured cache would validate the remote root over the
		// network first.
		client = synthClient(rootUuid)
	})

	after(() => removeDir(dir))

	test("openSyncEngine opens an engine with nothing in it", async () => {
		engine = await client.openSyncEngine(dbPath, listener)
		assert.ok(engine instanceof JsSyncEngine)
		assert.deepEqual(await engine.listPairs(), [])
		assert.deepEqual(await engine.recentEvents(), [])
		assert.equal(await engine.userIgnore(), "")
	})

	// The drive root as the remote root: a prepare asks the server for no other folder.
	const params = () => ({ localRoot: local, remoteRoot: rootUuid, mode: SyncMode.TwoWay })
	const refusalOf = e => assertThrownLikeUbrn(e).syncRefusal()

	test("preparePair surveys the local root and registers nothing", async () => {
		mkdirSync(join(local, "a", "b"), { recursive: true })
		writeFileSync(join(local, "one.txt"), "1")
		writeFileSync(join(local, "a", "two.txt"), "22")
		writeFileSync(join(local, "a", "b", "three.txt"), "333")
		// A walk this short reports no progress; what onProgress gets, and that every call reaches JS
		// before the promise settles, is tested in Rust.
		const prepared = await engine.preparePair(params(), { onProgress() {} }, noSignals)
		assert.ok(prepared instanceof JsSyncPairPreparation)
		const summary = prepared.summary()
		assert.equal(canon(summary.localRoot), canon(realpathSync.native(local)))
		assert.equal(summary.remoteRoot, rootUuid)
		assert.equal(summary.mode, SyncMode.TwoWay)
		assert.deepEqual(summary.remoteRootCheck, { tag: SyncRemoteRootCheck_Tags.Exists })
		assert.equal(typeof summary.token, "string")
		assert.equal(summary.complete, true)
		assert.deepEqual([summary.dirs, summary.files, summary.bytes], [2n, 3n, 6n])
		for (const key of ["existingPairId", "refusal"]) {
			assert.equal(summary[key], undefined, key)
		}
		assert.deepEqual(prepared.loops(0n, 10n), [])
		assert.deepEqual(prepared.unreadable(0n, 10n), [])
		prepared.release()
		assert.deepEqual(prepared.summary(), summary)
		assert.deepEqual(await engine.listPairs(), [])
	})

	test("a later preparePair of the same roots supersedes the token of an earlier one", async () => {
		const first = (await engine.preparePair(params(), undefined, noSignals)).summary().token
		await engine.preparePair(params(), undefined, noSignals)
		await assert.rejects(engine.confirmPair(first), e => {
			assert.deepEqual(refusalOf(e), { tag: SyncRefusal_Tags.PreparationSuperseded })
			return true
		})
		await assert.rejects(engine.confirmPair("00"), e => {
			assert.equal(assertThrownLikeUbrn(e).kind(), ErrorKind.InvalidState)
			assert.deepEqual(refusalOf(e), { tag: SyncRefusal_Tags.PreparationUnknown })
			return true
		})
		assert.deepEqual(await engine.listPairs(), [])
		const prepared = await engine.preparePair(params(), undefined, noSignals)
		id = await engine.confirmPair(prepared.summary().token)
		assert.equal(typeof id, "bigint")
		await assert.rejects(engine.confirmPair(prepared.summary().token), e => {
			assert.deepEqual(refusalOf(e), { tag: SyncRefusal_Tags.PreparationUsed, inner: { pair: id } })
			return true
		})
	})

	test("confirmPair stores the pair with its defaults", async () => {
		const pairs = await engine.listPairs()
		assert.equal(pairs.length, 1)
		const [pair] = pairs
		assert.equal(pair.id, id)
		assert.equal(canon(pair.localRoot), canon(realpathSync.native(local)))
		assert.equal(pair.remoteRoot, rootUuid)
		assert.equal(pair.mode, SyncMode.TwoWay)
		assert.deepEqual(pair.deleteGuard, { tag: DeleteGuardState_Tags.Limited, inner: { floor: 10n, ratio: 0.5 } })
		assert.equal(pair.paused, false)
		assert.equal(pair.firstPassCompleted, false)
		assert.equal(pair.activity, SyncPairActivity.Idle)
		// napi leaves an absent Option's key out; read the value, as ubrn's caller would.
		for (const key of [
			"watchStatus",
			"passInFlight",
			"lastPassCompletedAtMs",
			"lastPassFailure",
			"pausedAtMs",
			"pauseOptions"
		]) {
			assert.equal(pair[key], undefined, key)
		}
	})

	test("a prepare of registered roots names the pair, and one in another mode is refused", async () => {
		const same = (await engine.preparePair(params(), undefined, noSignals)).summary()
		assert.equal(same.existingPairId, id)
		assert.equal(await engine.confirmPair(same.token), id)
		const other = (await engine.preparePair({ ...params(), mode: SyncMode.LocalBackup }, undefined, noSignals)).summary()
		assert.equal(other.token, undefined)
		assert.deepEqual(other.refusal, {
			tag: SyncRefusal_Tags.RegisteredWithMode,
			inner: { pair: id, mode: SyncMode.TwoWay, requested: SyncMode.LocalBackup }
		})
	})

	test("a prepare of a file as the local root is refused and walks nothing", async () => {
		const file = join(dir, "a-file")
		writeFileSync(file, "x")
		const summary = (await engine.preparePair({ ...params(), localRoot: file }, undefined, noSignals)).summary()
		assert.equal(summary.token, undefined)
		assert.equal(summary.remoteRootCheck, undefined)
		assert.deepEqual(summary.refusal, { tag: SyncRefusal_Tags.LocalRootNotADirectory, inner: { path: realpathSync.native(file) } })
		assert.equal(summary.files, 0n)
	})

	test("a prepare with an aborted ManagedAbortSignal rejects as Cancelled", async () => {
		const controller = new ManagedAbortController()
		controller.abort()
		const progress = []
		await assert.rejects(
			engine.preparePair(params(), { onProgress: p => progress.push(p) }, { abortSignal: controller.signal(), pauseSignal: undefined }),
			e => {
				assert.equal(assertThrownLikeUbrn(e).kind(), ErrorKind.Cancelled)
				return true
			}
		)
		assert.deepEqual(progress, [])
	})

	test("a prepare callback without onProgress throws napi's own error", () => {
		assert.throws(
			() => engine.preparePair(params(), {}, noSignals),
			e => {
				assert.ok(e instanceof Error)
				assert.equal(e.code, "InvalidArg")
				assert.equal(FilenSdkError.hasInner(e), false)
				return true
			}
		)
	})

	test("the delete guard reads back as set", async () => {
		await engine.setDeleteGuard(id, 3n, 0.25)
		assert.deepEqual((await engine.listPairs())[0].deleteGuard, {
			tag: DeleteGuardState_Tags.Limited,
			inner: { floor: 3n, ratio: 0.25 }
		})
		await engine.setDeleteGuardUnlimited(id)
		const guard = (await engine.listPairs())[0].deleteGuard
		assert.deepEqual(guard, { tag: DeleteGuardState_Tags.Unlimited })
		assert.equal("inner" in guard, false)
	})

	test("pause, cancel and resume read back", async () => {
		const pair = async () => (await engine.listPairs())[0]
		await engine.pausePair(id, { mode: PauseMode.Suspend, cancelAfterMs: 60_000n })
		let paused = await pair()
		assert.equal(paused.paused, true)
		assert.equal(typeof paused.pausedAtMs, "bigint")
		assert.deepEqual(paused.pauseOptions, { mode: PauseMode.Suspend, cancelAfterMs: 60_000n })
		await engine.cancelPausedActions(id)
		assert.deepEqual((await pair()).pauseOptions, { mode: PauseMode.Cancel, cancelAfterMs: 60_000n })
		await engine.resumePair(id)
		let resumed = await pair()
		assert.equal(resumed.paused, false)
		assert.equal(resumed.pausedAtMs, undefined)
		assert.equal(resumed.pauseOptions, undefined)

		await engine.pausePair(id, undefined)
		paused = await pair()
		assert.deepEqual(paused.pauseOptions, { mode: PauseMode.Suspend, cancelAfterMs: 300_000n })
		await engine.resumePair(id)
		resumed = await pair()
		assert.equal(resumed.paused, false)
		assert.equal(resumed.pauseOptions, undefined)
	})

	test("list the resolutions that can clear a conflict held for each reason", () => {
		assert.deepEqual(engine.conflictResolutions(ConflictReason.Diverged), [
			ConflictResolution.KeepLocal,
			ConflictResolution.KeepRemote,
			ConflictResolution.KeepBoth
		])
		assert.deepEqual(engine.conflictResolutions(ConflictReason.RemoteKeepsDir), [
			ConflictResolution.KeepRemote,
			ConflictResolution.KeepBoth
		])
		assert.deepEqual(engine.conflictResolutions(ConflictReason.LocalKeepsDir), [ConflictResolution.KeepBoth])
	})

	test("conflicts and the last report start empty", async () => {
		assert.deepEqual(await engine.listConflicts(id, 0n, 0n), { conflicts: [], total: 0n })
		assert.equal(await engine.lastReport(id), undefined)
		// The wrapper reads its params inside the promise, so an out-of-range u64 rejects.
		await assert.rejects(engine.listConflicts(id, -1n, 0n), e => {
			assert.equal(assertThrownLikeUbrn(e).kind(), ErrorKind.Conversion)
			return true
		})
	})

	test("problems start empty, and not checked", async () => {
		for (const cause of [undefined, sdk.SyncProblemCause.AccessDenied]) {
			const { revision, ...page } = await engine.listProblems(id, cause, 0n, 10n)
			assert.equal(typeof revision, "bigint")
			assert.deepEqual(page, { problems: [], total: 0n, more: false, groups: [], deletionsOnHold: false })
		}
		assert.equal(await engine.getProblem(id, "at:a.txt"), undefined)
		for (const [offset, limit] of [
			[-1n, 10n],
			[0n, 1n << 64n]
		]) {
			await assert.rejects(engine.listProblems(id, undefined, offset, limit), e => {
				assert.equal(assertThrownLikeUbrn(e).kind(), ErrorKind.Conversion)
				return true
			})
		}
		await assert.rejects(engine.listProblems(id + 1n, undefined, 0n, 10n), e => {
			assert.equal(assertThrownLikeUbrn(e).kind(), ErrorKind.InvalidState)
			return true
		})
	})

	test("importLegacyState reads a filen-sync state directory", async () => {
		const state = join(dir, "filen-sync-state")
		mkdirSync(state)
		assert.deepEqual(await engine.importLegacyState(id, state), { imported: 0n, skipped: 0n })
		writeFileSync(
			join(state, "previousLocalTree"),
			`${JSON.stringify({ prop: "/a.txt", data: { type: "file", size: 5, lastModified: 1700000000123 } })}\nnot json\n`
		)
		writeFileSync(
			join(state, "previousRemoteTree"),
			`${JSON.stringify({ prop: "/a.txt", data: { type: "file", uuid: randomUUID(), size: 5, lastModified: 1700000000000 } })}\n`
		)
		assert.deepEqual(await engine.importLegacyState(id, state), { imported: 1n, skipped: 1n })
		await assert.rejects(engine.importLegacyState(id, join(dir, "missing-state")), e => {
			assert.equal(assertThrownLikeUbrn(e).kind(), ErrorKind.Io)
			return true
		})
	})

	test("a second open of the same baseline by the same account attaches", async () => {
		const sameAccount = synthClient(rootUuid)
		attached = await sameAccount.openSyncEngine(dbPath, listener)
		assert.ok(attached instanceof JsSyncEngine)
		assert.deepEqual(
			(await attached.listPairs()).map(pair => pair.id),
			[id]
		)
	})

	test("another account's open of the same baseline is refused", async () => {
		const otherAccount = synthClient(randomUUID())
		await assert.rejects(otherAccount.openSyncEngine(dbPath, listener), e => {
			const inner = assertThrownLikeUbrn(e)
			assert.equal(inner.kind(), ErrorKind.Io)
			assert.deepEqual(inner.syncRefusal(), { tag: SyncRefusal_Tags.BaselineInUse, inner: { path: dbPath } })
			return true
		})
	})

	test("a listener without onWatchStatus throws napi's own error", () => {
		assert.throws(
			() => client.openSyncEngine(join(dir, "never-opened.db"), { onEvents() {} }),
			e => {
				assert.ok(e instanceof Error)
				assert.equal(e.code, "InvalidArg")
				assert.equal(FilenSdkError.hasInner(e), false)
				return true
			}
		)
	})

	test("an open with an already aborted signal rejects and leaves the baseline free", async () => {
		const abortedPath = join(dir, "aborted.db")
		await assert.rejects(client.openSyncEngine(abortedPath, listener, { signal: AbortSignal.abort() }), e => {
			assert.ok(e instanceof Error)
			assert.equal(e.name, "AbortError")
			assert.equal(e.message, "A Rust future was aborted")
			assert.equal(FilenSdkError.hasInner(e), false)
			return true
		})
		const reopened = await client.openSyncEngine(abortedPath, listener)
		await reopened.close()
	})

	test("an open in a missing directory rejects with a FilenSdkError", async () => {
		await assert.rejects(client.openSyncEngine(join(dir, "missing", "baseline.db"), listener), e => {
			assert.equal(assertThrownLikeUbrn(e).kind(), ErrorKind.Io)
			return true
		})
	})

	test("an open of a baseline at another schema version is refused and leaves it as it was", async () => {
		const userVersion = path => {
			const db = new DatabaseSync(path, { readOnly: true })
			try {
				return db.prepare("PRAGMA user_version").get().user_version
			} finally {
				db.close()
			}
		}
		// The version this build stamps, read off the baseline the suite's engine created.
		const expected = userVersion(dbPath)
		const foreignPath = join(dir, "foreign.db")
		const foreign = new DatabaseSync(foreignPath)
		foreign.exec("CREATE TABLE something (id INTEGER PRIMARY KEY); PRAGMA user_version = 1000;")
		foreign.close()

		await assert.rejects(client.openSyncEngine(foreignPath, listener), e => {
			const inner = assertThrownLikeUbrn(e)
			assert.equal(inner.kind(), ErrorKind.InvalidState)
			assert.deepEqual(inner.syncRefusal(), {
				tag: SyncRefusal_Tags.BaselineSchemaMismatch,
				inner: { path: foreignPath, found: 1000n, expected: BigInt(expected) }
			})
			return true
		})
		assert.equal(userVersion(foreignPath), 1000)
	})

	test("close is idempotent and ends every handle", async () => {
		await engine.close()
		await engine.close()
		for (const handle of [engine, attached]) {
			for (const call of [
				() => handle.listPairs(),
				() => handle.listProblems(id, undefined, 0n, 10n),
				() => handle.getProblem(id, "at:a.txt")
			]) {
				await assert.rejects(call, e => {
					const inner = assertThrownLikeUbrn(e)
					assert.equal(inner.kind(), ErrorKind.InvalidState)
					assert.match(inner.toDebugString(), /the sync engine is closed/)
					return true
				})
			}
		}
	})

	test("problems an earlier engine met are listed again", async () => {
		// What a pass that could not read a directory leaves in the baseline; this suite can run none.
		const db = new DatabaseSync(dbPath)
		db.prepare(
			`INSERT INTO known_problems
			 (pair_id, name, kind, rel_path, first_seen_at, cause, subject, side, line, retry, ignorable, effect, detail)
			 VALUES (?, 'at:docs', 'unread', 'docs', 1700000000123, 'access_denied', 'directory', 'local', NULL, 'after_fix', 1, NULL, 'no')`
		).run(id)
		db.close()
		engine = await client.openSyncEngine(dbPath, listener)
		const known = {
			key: "at:docs",
			problem: {
				cause: sdk.SyncProblemCause.AccessDenied,
				subject: sdk.SyncProblemSubject.Directory,
				relPath: "docs",
				side: sdk.SyncSide.Local,
				outlook: sdk.SyncProblemOutlook.NeedsUser,
				retry: sdk.SyncProblemRetry.AfterFix,
				ignorable: true,
				holdsDeletions: true,
				detail: "no"
			},
			firstSeenMs: 1700000000123n,
			attempts: 0,
			retryPending: false
		}
		const { revision, ...page } = await engine.listProblems(id, sdk.SyncProblemCause.AccessDenied, 0n, 10n)
		assert.equal(typeof revision, "bigint")
		assert.deepEqual(page, {
			problems: [known],
			total: 1n,
			more: false,
			groups: [{ cause: sdk.SyncProblemCause.AccessDenied, count: 1n }],
			deletionsOnHold: false
		})
		assert.deepEqual(await engine.getProblem(id, "at:docs"), known)
		const other = await engine.listProblems(id, sdk.SyncProblemCause.FileInUse, 0n, 10n)
		assert.deepEqual([other.problems, other.total, other.groups], [[], 0n, page.groups])
		await engine.retryPath(id, "docs")
		assert.equal((await engine.getProblem(id, "at:docs")).retryPending, true)
		await engine.close()
	})
})

describe("a sync engine closes with its Node environment", () => {
	const listener = { onEvents() {}, onWatchStatus() {} }
	let dir

	before(() => {
		dir = tempDir("filen-sdk-rs-sync-env-")
	})

	after(() => removeDir(dir))

	// The worker's JS handles are finalized as its environment goes, and dropping an engine lets
	// its baseline go too, but in the background, after stopping its watches: without the close the
	// teardown waits for, the baseline is usually still held right after the worker has exited.
	// Usually: the first worker of a process often wins that race, hence three rounds.
	test("one a worker leaves watching is another environment's, and free once the worker has exited", { timeout: 60_000 }, async () => {
		for (const round of [1, 2, 3]) {
			const dbPath = join(dir, `baseline-${round}.db`)
			const rootUuid = randomUUID()
			const worker = watchInWorker(dbPath, rootUuid)
			assert.deepEqual(await once(worker, "message"), ["watching"])

			// The same account, but not the environment that opened it: refused, not attached.
			await assert.rejects(synthClient(rootUuid).openSyncEngine(dbPath, listener), e => {
				assert.deepEqual(assertThrownLikeUbrn(e).syncRefusal(), { tag: SyncRefusal_Tags.BaselineInUse, inner: { path: dbPath } })
				return true
			})
			// Another account, so its open succeeds only once the worker's engine has let the
			// baseline go. Made first: its key generation would give a background release time.
			const otherAccount = synthClient(randomUUID())
			await worker.terminate()
			const engine = await otherAccount.openSyncEngine(dbPath, listener)
			await engine.close()
		}
	})
})

describe("a process with a sync engine exits by itself", () => {
	// One failed open first, so a failed open's dropped listener is shown not to hold the process.
	const script = `
		import { generateKeyPairSync } from "node:crypto"
		import { join } from "node:path"
		const { UnauthJsClient } = await import(${JSON.stringify(addon)})
		${synthStringified.toString()}
		const [dir, variant] = process.argv.slice(-2)
		const client = UnauthJsClient.fromConfig({}).fromStringified(synthStringified(crypto.randomUUID()))
		const listener = { onEvents() {}, onWatchStatus() {} }
		await client.openSyncEngine(join(dir, "missing", "baseline.db"), listener).catch(() => {})
		const engine = await client.openSyncEngine(join(dir, "baseline.db"), listener)
		if (variant === "closed") await engine.close()
	`

	for (const variant of ["unclosed", "closed"]) {
		test(variant, () => {
			const dir = tempDir("filen-sdk-rs-sync-exit-")
			try {
				const run = spawnSync(process.execPath, ["--input-type=module", "-e", script, dir, variant], {
					encoding: "utf8",
					timeout: 30_000
				})
				assert.equal(run.error, undefined, "the process did not exit within 30 s")
				assert.equal(run.status, 0, run.stderr)
			} finally {
				removeDir(dir)
			}
		})
	}
})

describe("package resolution", () => {
	// The resolver checks that a target exists, and the wasm and react-native outputs are not
	// built here, so resolve in a copy of package.json beside empty placeholder targets.
	let dir

	before(() => {
		dir = realpathSync(mkdtempSync(join(tmpdir(), "filen-sdk-rs-exports-")))
		copyFileSync(join(webDir, "package.json"), join(dir, "package.json"))
		for (const target of ["sdk-rs.js", "sdk-rs.d.ts", "node/index.js", "node/index.d.ts", "src/index.tsx"]) {
			mkdirSync(dirname(join(dir, target)), { recursive: true })
			writeFileSync(join(dir, target), "")
		}
	})

	after(() => rmSync(dir, { recursive: true, force: true }))

	function resolve(conditions) {
		const run = spawnSync(
			process.execPath,
			[...conditions.map(c => `--conditions=${c}`), "--input-type=module", "-e", 'console.log(import.meta.resolve("@filen/sdk-rs"))'],
			{ cwd: dir, encoding: "utf8" }
		)
		assert.equal(run.status, 0, run.stderr)
		return fileURLToPath(run.stdout.trim())
	}

	test("default conditions resolve to the wasm build", () => {
		assert.equal(resolve([]), join(dir, "sdk-rs.js"))
	})

	test("the filen-desktop condition resolves to the addon's loader", () => {
		assert.equal(resolve(["filen-desktop"]), join(dir, "node", "index.js"))
	})

	test("the filen-desktop condition wins over browser and react-native", () => {
		assert.equal(resolve(["filen-desktop", "browser", "react-native"]), join(dir, "node", "index.js"))
	})

	test("browser resolves to the wasm build", () => {
		assert.equal(resolve(["browser"]), join(dir, "sdk-rs.js"))
	})

	test("react-native resolves to the react-native sources", () => {
		assert.equal(resolve(["react-native"]), join(dir, "src", "index.tsx"))
	})
})
