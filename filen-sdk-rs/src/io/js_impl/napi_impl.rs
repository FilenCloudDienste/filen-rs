//! The file transfers' napi exports, which take callback objects or params the macros cannot
//! read: `JsClient.downloadFileToPath`, `JsClient.uploadFile`, `JsClient.downloadDirRecursively`
//! and `JsClient.uploadDirRecursively`, the upload from memory, `JsClient.uploadFileFromBytes`, and
//! the one from a stream, `JsClient.uploadFileFromReader` (which reads it through a
//! [`StreamReader`]).
//!
//! A call's callback object becomes one [`Listener`], read and bound on the JS thread when the call
//! is made; the SDK's progress reaches it from the commander runtime without waiting on JS. Every
//! call it makes before the SDK returns reaches JS before the call's promise settles (the call
//! awaits [`Listener::flushed`]), except after an abort: one through `asyncOpts_` drops the call at
//! once, and one through the managed future's `ManagedAbortSignal` rejects as soon as the transfer
//! is told to stop, while it may still make a call or two and remove its temp file just after. In
//! both cases calls already queued, or made while the transfer stops, may arrive after the
//! rejection.

use std::{path::PathBuf, sync::Arc};

use napi::{
	Env,
	bindgen_prelude::{
		BigInt, Either, FnArgs, FromNapiValue, Function, FunctionRef, JsObjectValue, Object,
		PromiseRaw, Undefined,
	},
};
use num_traits::ToPrimitive;

use super::{DownloadError, PathToStringExt, UploadError};
use crate::{
	Error, ErrorKind, auth,
	fs::categories::{Category, NonRootItemType, fs::CategoryFS},
	io::{DirDownloadCallback, DirUploadCallback, RemoteDirectory, RemoteFile},
	js::{
		AnyDirWithContext, AnyFile, Dir, DirWithPath, File, FileBuilderParams,
		FileBuilderParamsOptionalName, FileWithPath, ManagedFuture, NonRootDir, NonRootItem,
		napi::{
			FromWire, IntoWire, Listener, ListenerCall, OptionReturn, StreamReader, Wire,
			bound_method, bytes, optional_bound_method, read_managed_future, spawn_promise,
		},
	},
	network::{TransferNet, TransferNetListener, TransferNetState},
	util::MaybeSendCallback,
};

/// One call of a file download's or upload's callback: the bytes it moved since its last call, for
/// its `onUpdate`, or where it stands on the network, for its `onNetworkState`.
pub(crate) enum FileProgress {
	Update(BigInt),
	NetworkState(NetworkStateWire),
}

/// A [`TransferNetState`] in its wire form.
type NetworkStateWire = <TransferNetState as Wire>::Wire;

/// A file transfer callback's methods, bound to it. `onNetworkState` is bound when the callback has
/// one: a callback written before it existed still works, and hears no network states.
pub(crate) struct FileProgressMethods {
	on_update: FunctionRef<BigInt, ()>,
	on_network_state: Option<FunctionRef<NetworkStateWire, ()>>,
}

impl ListenerCall for FileProgress {
	type Methods = FileProgressMethods;

	fn bind(callback: &Object<'_>) -> napi::Result<Self::Methods> {
		Ok(FileProgressMethods {
			on_update: bound_method(callback, "onUpdate")?,
			on_network_state: optional_bound_method(callback, "onNetworkState")?,
		})
	}

	fn call(self, env: &Env, methods: &Self::Methods) -> napi::Result<()> {
		// `call`, not `apply`: it takes a throw out of the environment and returns it, where a
		// pending one would end the process as an uncaught exception.
		match self {
			Self::Update(bytes) => methods.on_update.borrow_back(env)?.call(bytes),
			Self::NetworkState(state) => match &methods.on_network_state {
				Some(on_network_state) => on_network_state.borrow_back(env)?.call(state),
				None => Ok(()),
			},
		}
	}
}

/// The SDK's progress callback for `listener`.
fn file_progress(listener: Listener<FileProgress>) -> MaybeSendCallback<'static, u64> {
	Arc::new(move |bytes: u64| listener.send(FileProgress::Update(bytes.into_wire())))
}

/// The transfer of a call, its network states sent to its callback's `onNetworkState` in order
/// with the rest of its calls, as `to_call` makes one of them.
fn reporting_transfer<C: ListenerCall>(
	listener: Option<Listener<C>>,
	to_call: fn(NetworkStateWire) -> C,
) -> TransferNet {
	TransferNet::new(listener.map(|listener| {
		Arc::new(move |state: TransferNetState| listener.send(to_call(state.into_wire())))
			as TransferNetListener
	}))
}

/// `downloadFileToPath`'s body, outside the module whose `#[napi] impl` needs the `unsafe_code`
/// allow. A callback without a callable `onUpdate` throws napi's own error synchronously; a file
/// or a managed future the SDK cannot read rejects.
// napi-derive registers the method calling this only outside `cfg(test)`.
#[cfg_attr(test, allow(dead_code))]
fn download_file_to_path<'env>(
	client: &auth::JsClient,
	env: &'env Env,
	file: <AnyFile as Wire>::Wire,
	file_path: String,
	callback: Option<Object<'env>>,
	managed_future: Object<'env>,
	async_opts: Option<Object<'env>>,
) -> napi::Result<PromiseRaw<'env, ()>> {
	let listener = callback
		.map(|callback| Listener::<FileProgress>::new(env, callback))
		.transpose()?;
	let managed_future = read_managed_future(&managed_future)?;
	// Read here, on the JS thread: no JS value enters the future.
	let file = AnyFile::from_wire(file);
	let client = client.inner();
	spawn_promise(env, async_opts, async move {
		let file = file?;
		let managed_future = managed_future?;
		let progress = listener.clone().map(file_progress);
		let net = reporting_transfer(listener.clone(), FileProgress::NetworkState)
			.in_lane(managed_future.download_lane());
		let downloaded = managed_future
			.into_js_managed_commander_future(move || {
				net.scope(super::download_file_to_path(
					client, file, file_path, progress,
				))
			})
			.await;
		if let Some(listener) = &listener {
			listener.flushed().await;
		}
		downloaded
	})
}

/// `uploadFile`'s body, as [`download_file_to_path`]'s: a callback without a callable `onUpdate`
/// throws napi's own error synchronously; params or a managed future the SDK cannot read reject.
// napi-derive registers the method calling this only outside `cfg(test)`.
#[cfg_attr(test, allow(dead_code))]
fn upload_file<'env>(
	client: &auth::JsClient,
	env: &'env Env,
	params: <FileBuilderParamsOptionalName as Wire>::Wire,
	file_path: String,
	callback: Option<Object<'env>>,
	managed_future: Object<'env>,
	async_opts: Option<Object<'env>>,
) -> napi::Result<PromiseRaw<'env, <File as Wire>::Wire>> {
	let listener = callback
		.map(|callback| Listener::<FileProgress>::new(env, callback))
		.transpose()?;
	let managed_future = read_managed_future(&managed_future)?;
	// Read here, on the JS thread: no JS value enters the future.
	let params = FileBuilderParamsOptionalName::from_wire(params);
	let client = client.inner();
	spawn_promise(env, async_opts, async move {
		let params = params?;
		let managed_future = managed_future?;
		let progress = listener.clone().map(file_progress);
		let net = reporting_transfer(listener.clone(), FileProgress::NetworkState);
		let uploaded = managed_future
			.into_js_managed_commander_future(move || {
				net.scope(super::upload_file(client, params, file_path, progress))
			})
			.await;
		if let Some(listener) = &listener {
			listener.flushed().await;
		}
		uploaded
	})
}

/// `uploadFileFromBytes`'s body, as uniffi's `upload_file_from_bytes`: `data` becomes a file as
/// `params.fileBuilderParams` describe it, zero bytes an empty one, under `params.managedFuture`.
/// No progress is reported, as on uniffi. A `params` without a `managedFuture` object throws napi's
/// own error synchronously; file params or a managed future the SDK cannot read reject.
// napi-derive registers the method calling this only outside `cfg(test)`.
#[cfg_attr(test, allow(dead_code))]
fn upload_file_from_bytes<'env>(
	client: &auth::JsClient,
	env: &'env Env,
	data: bytes::Bytes,
	params: Object<'env>,
	async_opts: Option<Object<'env>>,
) -> napi::Result<PromiseRaw<'env, <File as Wire>::Wire>> {
	// The one copy of the data, here on the JS thread: JS may change its buffer once this returns.
	let data = bytes::read(data);
	// Read as napi reads an argument of that type, which checks it is an object field by field.
	let file_builder_params = FileBuilderParams::from_wire(
		params.get_named_property_unchecked::<<FileBuilderParams as Wire>::Wire>(
			"fileBuilderParams",
		)?,
	);
	let managed_future =
		read_managed_future(&params.get_named_property::<Object>("managedFuture")?)?;
	let client = client.inner();
	spawn_promise(env, async_opts, async move {
		let file_builder_params = file_builder_params?;
		let managed_future = managed_future?;
		managed_future
			.into_js_managed_commander_future(move || async move {
				let builder = file_builder_params.into_file_builder(&client)?;
				client.upload_file(builder, &data).await.map(File::from)
			})
			.await
	})
}

/// The largest integer a JS number holds exactly, and every one below it: 2^53 - 1.
const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

/// A stream's `knownSize`: a bigint, or a number as the wasm build takes it, either way a
/// non-negative integer (a number no larger than `Number.MAX_SAFE_INTEGER`).
fn known_size(size: Either<BigInt, f64>) -> Result<u64, Error> {
	match size {
		Either::A(size) => u64::from_wire(size),
		Either::B(size) => (0.0..=MAX_SAFE_INTEGER)
			.contains(&size)
			.then(|| size.to_u64())
			.flatten()
			.filter(|whole| whole.to_f64() == Some(size))
			.ok_or_else(|| {
				Error::custom(
					ErrorKind::Conversion,
					format!("knownSize {size} is not a non-negative safe integer"),
				)
			}),
	}
}

/// `object` read as a `T`, the way napi reads an argument of that type. napi converts a JS value
/// safely only as an argument or a property, so it is read back as the property of a holder.
fn read_object_as<T>(env: &Env, object: Object<'_>) -> napi::Result<T>
where
	T: FromNapiValue,
{
	let mut holder = Object::new(env)?;
	holder.set_named_property("object", object)?;
	holder.get_named_property_unchecked("object")
}

/// `uploadFileFromReader`'s body: the bytes `params.reader` gives become a file as the
/// `FileBuilderParams` fields of `params` describe it, read a buffer at a time as the upload needs
/// them (see [`StreamReader`]). `params.knownSize`, when given, sizes the upload's reads and is
/// the file's exact size: a stream longer or shorter than that fails the upload, which leaves no
/// file. `params.progress` gets the bytes read from the stream so far after each read, a running
/// total as on wasm, every call before the promise settles unless the upload was aborted. Without
/// `params.managedFuture` the upload can still be aborted through `asyncOpts_`; either abort, or a
/// failed upload, cancels the stream.
///
/// A `params.reader` that is no object with a `getReader` method, or a mistyped field, throws
/// napi's own error synchronously; a stream that cannot be read (locked already), file params, a
/// size or a managed future the SDK cannot read reject.
// napi-derive registers the method calling this only outside `cfg(test)`.
#[cfg_attr(test, allow(dead_code))]
fn upload_file_from_reader<'env>(
	client: &auth::JsClient,
	env: &'env Env,
	params: Object<'env>,
	async_opts: Option<Object<'env>>,
) -> napi::Result<PromiseRaw<'env, <File as Wire>::Wire>> {
	// the file's fields sit in `params` itself, flattened as on wasm
	let file_builder_params = FileBuilderParams::from_wire(read_object_as::<
		<FileBuilderParams as Wire>::Wire,
	>(env, params)?);
	let stream: Object = params.get_named_property("reader")?;
	let known_size = params
		.get::<Either<BigInt, f64>>("knownSize")?
		.map(known_size)
		.transpose();
	let progress = params.get::<Function<BigInt, ()>>("progress")?;
	let managed_future = match params.get::<Object>("managedFuture")? {
		Some(managed_future) => read_managed_future(&managed_future)?,
		None => Ok(ManagedFuture {
			abort_signal: None,
			pause_signal: None,
			interactive: None,
		}),
	};
	// Last, once nothing else can throw: from here on the stream is locked to the upload, which
	// cancels it unless it reads it to the end.
	let reader = StreamReader::new(env, &stream, progress)?;
	let client = client.inner();
	spawn_promise(env, async_opts, async move {
		let mut reader = reader?;
		let file_builder_params = file_builder_params?;
		let known_size = known_size?;
		let managed_future = managed_future?;
		managed_future
			.into_js_managed_commander_future(move || async move {
				let builder = file_builder_params.into_file_builder(&client)?;
				client
					.upload_file_from_reader(builder, &mut reader, None, known_size)
					.await
					.map(File::from)
			})
			.await
	})
}

/// One call of a directory download's `JsDirDownloadCallback`, its arguments in their wire form.
pub(crate) enum DirDownloadCall {
	QueryProgress {
		known_bytes: BigInt,
		/// `undefined` while the total is unknown, as ubrn passes it, where napi writes `null`.
		total_bytes: Either<BigInt, Undefined>,
	},
	ScanProgress(BigInt, BigInt, BigInt),
	ScanErrors(Vec<<Arc<Error> as Wire>::Wire>),
	ScanComplete(BigInt, BigInt, BigInt),
	DownloadUpdate(
		Vec<<DirWithPath as Wire>::Wire>,
		Vec<<FileWithPath as Wire>::Wire>,
		BigInt,
	),
	DownloadErrors(Vec<<DownloadError as Wire>::Wire>),
	NetworkState(NetworkStateWire),
}

/// `onQueryDownloadProgress`'s arguments: the bytes listed so far and the total, if known.
type QueryProgressArgs = FnArgs<(BigInt, Either<BigInt, Undefined>)>;
/// The three counts `onScanProgress` and `onScanComplete` take.
type Counts = FnArgs<(BigInt, BigInt, BigInt)>;
/// `onDownloadUpdate`'s arguments: the directories and files downloaded, and the bytes.
type DownloadUpdateArgs = FnArgs<(
	Vec<<DirWithPath as Wire>::Wire>,
	Vec<<FileWithPath as Wire>::Wire>,
	BigInt,
)>;

/// A `JsDirDownloadCallback`'s methods, bound to it.
pub(crate) struct DirDownloadMethods {
	on_query_download_progress: FunctionRef<QueryProgressArgs, ()>,
	on_scan_progress: FunctionRef<Counts, ()>,
	on_scan_errors: FunctionRef<Vec<<Arc<Error> as Wire>::Wire>, ()>,
	on_scan_complete: FunctionRef<Counts, ()>,
	on_download_update: FunctionRef<DownloadUpdateArgs, ()>,
	on_download_errors: FunctionRef<Vec<<DownloadError as Wire>::Wire>, ()>,
	/// Bound when the callback has one (see [`FileProgressMethods`]).
	on_network_state: Option<FunctionRef<NetworkStateWire, ()>>,
}

impl ListenerCall for DirDownloadCall {
	type Methods = DirDownloadMethods;

	fn bind(callback: &Object<'_>) -> napi::Result<Self::Methods> {
		Ok(DirDownloadMethods {
			on_query_download_progress: bound_method(callback, "onQueryDownloadProgress")?,
			on_scan_progress: bound_method(callback, "onScanProgress")?,
			on_scan_errors: bound_method(callback, "onScanErrors")?,
			on_scan_complete: bound_method(callback, "onScanComplete")?,
			on_download_update: bound_method(callback, "onDownloadUpdate")?,
			on_download_errors: bound_method(callback, "onDownloadErrors")?,
			on_network_state: optional_bound_method(callback, "onNetworkState")?,
		})
	}

	fn call(self, env: &Env, methods: &Self::Methods) -> napi::Result<()> {
		// `call`, not `apply`, as in `FileProgress::call`.
		match self {
			Self::QueryProgress {
				known_bytes,
				total_bytes,
			} => methods
				.on_query_download_progress
				.borrow_back(env)?
				.call(FnArgs::from((known_bytes, total_bytes))),
			Self::ScanProgress(dirs, files, bytes) => methods
				.on_scan_progress
				.borrow_back(env)?
				.call(FnArgs::from((dirs, files, bytes))),
			Self::ScanErrors(errors) => methods.on_scan_errors.borrow_back(env)?.call(errors),
			Self::ScanComplete(dirs, files, bytes) => methods
				.on_scan_complete
				.borrow_back(env)?
				.call(FnArgs::from((dirs, files, bytes))),
			Self::DownloadUpdate(dirs, files, bytes) => methods
				.on_download_update
				.borrow_back(env)?
				.call(FnArgs::from((dirs, files, bytes))),
			Self::DownloadErrors(errors) => {
				methods.on_download_errors.borrow_back(env)?.call(errors)
			}
			Self::NetworkState(state) => match &methods.on_network_state {
				Some(on_network_state) => on_network_state.borrow_back(env)?.call(state),
				None => Ok(()),
			},
		}
	}
}

/// The SDK's directory download callback for a `JsDirDownloadCallback`. Skipped files count as
/// downloaded and resumed bytes go unreported, as on uniffi (the trait's defaults).
struct NapiDirDownloadCallback(Listener<DirDownloadCall>);

impl<Cat: CategoryFS> DirDownloadCallback<Cat> for NapiDirDownloadCallback
where
	Cat::File: Into<File>,
	Cat::Dir: Into<NonRootDir>,
	NonRootItemType<'static, Cat>: Into<NonRootItem>,
{
	fn on_query_download_progress(&self, known_bytes: u64, total_bytes: Option<u64>) {
		self.0.send(DirDownloadCall::QueryProgress {
			known_bytes: known_bytes.into_wire(),
			total_bytes: OptionReturn(total_bytes).into_wire(),
		});
	}

	fn on_scan_progress(&self, known_dirs: u64, known_files: u64, known_bytes: u64) {
		self.0.send(DirDownloadCall::ScanProgress(
			known_dirs.into_wire(),
			known_files.into_wire(),
			known_bytes.into_wire(),
		));
	}

	fn on_scan_errors(&self, errors: Vec<Error>) {
		self.0.send(DirDownloadCall::ScanErrors(
			errors
				.into_iter()
				.map(|e| Arc::new(e).into_wire())
				.collect(),
		));
	}

	fn on_scan_complete(&self, total_dirs: u64, total_files: u64, total_bytes: u64) {
		self.0.send(DirDownloadCall::ScanComplete(
			total_dirs.into_wire(),
			total_files.into_wire(),
			total_bytes.into_wire(),
		));
	}

	fn on_download_update(
		&self,
		downloaded_dirs: Vec<(<Cat as Category>::Dir, String)>,
		downloaded_files: Vec<(<Cat as Category>::File, String)>,
		downloaded_bytes: u64,
	) {
		self.0.send(DirDownloadCall::DownloadUpdate(
			downloaded_dirs
				.into_iter()
				.map(|(dir, path)| {
					DirWithPath {
						path,
						dir: dir.into(),
					}
					.into_wire()
				})
				.collect(),
			downloaded_files
				.into_iter()
				.map(|(file, path)| {
					FileWithPath {
						path,
						file: file.into(),
					}
					.into_wire()
				})
				.collect(),
			downloaded_bytes.into_wire(),
		));
	}

	fn on_download_errors(&self, errors: Vec<(Error, String, NonRootItemType<'static, Cat>)>) {
		self.0.send(DirDownloadCall::DownloadErrors(
			errors
				.into_iter()
				.map(|(error, path, item)| {
					DownloadError {
						error: Arc::new(error),
						path,
						item: item.into(),
					}
					.into_wire()
				})
				.collect(),
		));
	}
}

/// `downloadDirRecursively`'s body, as [`download_file_to_path`]'s: a callback without one of the
/// six methods throws napi's own error synchronously; a target or a managed future the SDK cannot
/// read rejects.
// napi-derive registers the method calling this only outside `cfg(test)`.
#[cfg_attr(test, allow(dead_code))]
fn download_dir_recursively<'env>(
	client: &auth::JsClient,
	env: &'env Env,
	dir_path: String,
	callback: Object<'env>,
	target: <AnyDirWithContext as Wire>::Wire,
	managed_future: Object<'env>,
	async_opts: Option<Object<'env>>,
) -> napi::Result<PromiseRaw<'env, ()>> {
	let listener = Listener::<DirDownloadCall>::new(env, callback)?;
	let managed_future = read_managed_future(&managed_future)?;
	// Read here, on the JS thread: no JS value enters the future.
	let target = AnyDirWithContext::from_wire(target);
	let client = client.inner();
	spawn_promise(env, async_opts, async move {
		let target = target?;
		let managed_future = managed_future?;
		let callback = NapiDirDownloadCallback(listener.clone());
		let net = reporting_transfer(Some(listener.clone()), DirDownloadCall::NetworkState);
		let downloaded = managed_future
			.into_js_managed_commander_future(move || async move {
				net.scope(super::download_dir(client, dir_path, target, &callback))
					.await
			})
			.await;
		listener.flushed().await;
		downloaded
	})
}

/// One call of a directory upload's `JsDirUploadCallback`, its arguments in their wire form.
pub(crate) enum DirUploadCall {
	ScanProgress(BigInt, BigInt, BigInt),
	ScanErrors(Vec<<Arc<Error> as Wire>::Wire>),
	ScanComplete(BigInt, BigInt, BigInt),
	UploadUpdate(Vec<<Dir as Wire>::Wire>, Vec<<File as Wire>::Wire>, BigInt),
	UploadErrors(Vec<<UploadError as Wire>::Wire>),
	NetworkState(NetworkStateWire),
}

/// `onUploadUpdate`'s arguments: the directories and files uploaded, and the bytes.
type UploadUpdateArgs = FnArgs<(Vec<<Dir as Wire>::Wire>, Vec<<File as Wire>::Wire>, BigInt)>;

/// A `JsDirUploadCallback`'s methods, bound to it.
pub(crate) struct DirUploadMethods {
	on_scan_progress: FunctionRef<Counts, ()>,
	on_scan_errors: FunctionRef<Vec<<Arc<Error> as Wire>::Wire>, ()>,
	on_scan_complete: FunctionRef<Counts, ()>,
	on_upload_update: FunctionRef<UploadUpdateArgs, ()>,
	on_upload_errors: FunctionRef<Vec<<UploadError as Wire>::Wire>, ()>,
	/// Bound when the callback has one (see [`FileProgressMethods`]).
	on_network_state: Option<FunctionRef<NetworkStateWire, ()>>,
}

impl ListenerCall for DirUploadCall {
	type Methods = DirUploadMethods;

	fn bind(callback: &Object<'_>) -> napi::Result<Self::Methods> {
		Ok(DirUploadMethods {
			on_scan_progress: bound_method(callback, "onScanProgress")?,
			on_scan_errors: bound_method(callback, "onScanErrors")?,
			on_scan_complete: bound_method(callback, "onScanComplete")?,
			on_upload_update: bound_method(callback, "onUploadUpdate")?,
			on_upload_errors: bound_method(callback, "onUploadErrors")?,
			on_network_state: optional_bound_method(callback, "onNetworkState")?,
		})
	}

	fn call(self, env: &Env, methods: &Self::Methods) -> napi::Result<()> {
		// `call`, not `apply`, as in `FileProgress::call`.
		match self {
			Self::ScanProgress(dirs, files, bytes) => methods
				.on_scan_progress
				.borrow_back(env)?
				.call(FnArgs::from((dirs, files, bytes))),
			Self::ScanErrors(errors) => methods.on_scan_errors.borrow_back(env)?.call(errors),
			Self::ScanComplete(dirs, files, bytes) => methods
				.on_scan_complete
				.borrow_back(env)?
				.call(FnArgs::from((dirs, files, bytes))),
			Self::UploadUpdate(dirs, files, bytes) => methods
				.on_upload_update
				.borrow_back(env)?
				.call(FnArgs::from((dirs, files, bytes))),
			Self::UploadErrors(errors) => methods.on_upload_errors.borrow_back(env)?.call(errors),
			Self::NetworkState(state) => match &methods.on_network_state {
				Some(on_network_state) => on_network_state.borrow_back(env)?.call(state),
				None => Ok(()),
			},
		}
	}
}

/// The SDK's directory upload callback for a `JsDirUploadCallback`. Skipped symlinks and files and
/// resumed bytes go unreported, as on uniffi (the trait's defaults).
struct NapiDirUploadCallback(Listener<DirUploadCall>);

impl DirUploadCallback for NapiDirUploadCallback {
	fn on_scan_progress(&self, known_dirs: u64, known_files: u64, known_bytes: u64) {
		self.0.send(DirUploadCall::ScanProgress(
			known_dirs.into_wire(),
			known_files.into_wire(),
			known_bytes.into_wire(),
		));
	}

	fn on_scan_errors(&self, errors: Vec<Error>) {
		self.0.send(DirUploadCall::ScanErrors(
			errors
				.into_iter()
				.map(|e| Arc::new(e).into_wire())
				.collect(),
		));
	}

	fn on_scan_complete(&self, total_dirs: u64, total_files: u64, total_bytes: u64) {
		self.0.send(DirUploadCall::ScanComplete(
			total_dirs.into_wire(),
			total_files.into_wire(),
			total_bytes.into_wire(),
		));
	}

	fn on_upload_update(
		&self,
		uploaded_dirs: Vec<RemoteDirectory>,
		uploaded_files: Vec<RemoteFile>,
		uploaded_bytes: u64,
	) {
		self.0.send(DirUploadCall::UploadUpdate(
			uploaded_dirs
				.into_iter()
				.map(|dir| Dir::from(dir).into_wire())
				.collect(),
			uploaded_files
				.into_iter()
				.map(|file| File::from(file).into_wire())
				.collect(),
			uploaded_bytes.into_wire(),
		));
	}

	fn on_upload_errors(&self, errors: Vec<(PathBuf, Error)>) {
		self.0.send(DirUploadCall::UploadErrors(
			errors
				.into_iter()
				.map(|(path, error)| {
					UploadError {
						path: path.into_string_lossy(),
						error: Arc::new(error),
					}
					.into_wire()
				})
				.collect(),
		));
	}
}

/// `uploadDirRecursively`'s body, as [`download_file_to_path`]'s: a callback without one of the
/// five methods throws napi's own error synchronously; a target or a managed future the SDK cannot
/// read rejects. Symlinks inside the directory are followed, as on uniffi (the SDK's default).
// napi-derive registers the method calling this only outside `cfg(test)`.
#[cfg_attr(test, allow(dead_code))]
fn upload_dir_recursively<'env>(
	client: &auth::JsClient,
	env: &'env Env,
	dir_path: String,
	callback: Object<'env>,
	target: <Dir as Wire>::Wire,
	managed_future: Object<'env>,
	async_opts: Option<Object<'env>>,
) -> napi::Result<PromiseRaw<'env, ()>> {
	let listener = Listener::<DirUploadCall>::new(env, callback)?;
	let managed_future = read_managed_future(&managed_future)?;
	// Read here, on the JS thread: no JS value enters the future.
	let target = Dir::from_wire(target);
	let client = client.inner();
	spawn_promise(env, async_opts, async move {
		let target = target?;
		let managed_future = managed_future?;
		let callback = NapiDirUploadCallback(listener.clone());
		let net = reporting_transfer(Some(listener.clone()), DirUploadCall::NetworkState);
		let uploaded = managed_future
			.into_js_managed_commander_future(move || async move {
				net.scope(super::upload_dir(client, dir_path, target, &callback))
					.await
			})
			.await;
		listener.flushed().await;
		uploaded
	})
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{fs::categories::Normal, js::napi::listener_test_support::recording};

	#[test]
	fn a_known_size_is_a_bigint_or_a_number_holding_a_safe_integer() {
		assert_eq!(known_size(Either::B(0.0)).unwrap(), 0);
		assert_eq!(known_size(Either::B(1024.0)).unwrap(), 1024);
		assert_eq!(
			known_size(Either::B(MAX_SAFE_INTEGER)).unwrap(),
			9_007_199_254_740_991
		);
		assert_eq!(
			known_size(Either::A(u64::MAX.into_wire())).unwrap(),
			u64::MAX
		);
	}

	#[test]
	fn a_known_size_that_is_no_non_negative_integer_is_a_conversion_error() {
		let negative = BigInt {
			sign_bit: true,
			words: vec![1],
		};
		for size in [
			Either::A(negative),
			Either::B(-1.0),
			Either::B(1.5),
			Either::B(MAX_SAFE_INTEGER + 2.0),
			Either::B(f64::NAN),
			Either::B(f64::INFINITY),
		] {
			assert_eq!(known_size(size).unwrap_err().kind(), ErrorKind::Conversion);
		}
	}

	#[test]
	fn a_dir_download_call_keeps_its_counts_on_the_wire() {
		let (listener, sent) = recording();
		let callback = NapiDirDownloadCallback(listener);

		DirDownloadCallback::<Normal>::on_scan_progress(&callback, 1, 2, u64::MAX);
		DirDownloadCallback::<Normal>::on_scan_complete(&callback, 3, 0, 5);
		DirDownloadCallback::<Normal>::on_download_update(&callback, Vec::new(), Vec::new(), 7);

		let counts =
			|a: BigInt, b: BigInt, c: BigInt| [a, b, c].map(|count| u64::from_wire(count).unwrap());
		let sent = std::mem::take(&mut *sent.lock().unwrap());
		let [
			DirDownloadCall::ScanProgress(a, b, c),
			DirDownloadCall::ScanComplete(d, e, f),
			DirDownloadCall::DownloadUpdate(dirs, files, bytes),
		] = <[DirDownloadCall; 3]>::try_from(sent).ok().unwrap()
		else {
			panic!("the calls were not sent as made");
		};
		assert_eq!(counts(a, b, c), [1, 2, u64::MAX]);
		assert_eq!(counts(d, e, f), [3, 0, 5]);
		assert!(dirs.is_empty() && files.is_empty());
		assert_eq!(u64::from_wire(bytes).unwrap(), 7);
	}

	#[test]
	fn an_unknown_total_is_written_as_undefined() {
		let (listener, sent) = recording();
		let callback = NapiDirDownloadCallback(listener);

		DirDownloadCallback::<Normal>::on_query_download_progress(&callback, 4, None);
		DirDownloadCallback::<Normal>::on_query_download_progress(&callback, 6, Some(9));

		let sent = std::mem::take(&mut *sent.lock().unwrap());
		let [
			DirDownloadCall::QueryProgress {
				known_bytes: unknown_known,
				total_bytes: Either::B(()),
			},
			DirDownloadCall::QueryProgress {
				known_bytes,
				total_bytes: Either::A(total_bytes),
			},
		] = <[DirDownloadCall; 2]>::try_from(sent).ok().unwrap()
		else {
			panic!("an unknown total was not undefined, or a known one not a bigint");
		};
		assert_eq!(u64::from_wire(unknown_known).unwrap(), 4);
		assert_eq!(u64::from_wire(known_bytes).unwrap(), 6);
		assert_eq!(u64::from_wire(total_bytes).unwrap(), 9);
	}

	#[test]
	fn a_dir_upload_call_keeps_its_counts_and_failed_paths_on_the_wire() {
		let (listener, sent) = recording();
		let callback = NapiDirUploadCallback(listener);

		callback.on_scan_progress(1, 2, u64::MAX);
		callback.on_scan_complete(3, 0, 5);
		callback.on_upload_update(Vec::new(), Vec::new(), 7);
		callback.on_upload_errors(vec![(
			PathBuf::from("a/b.txt"),
			Error::custom(ErrorKind::IO, "unreadable"),
		)]);

		let counts =
			|a: BigInt, b: BigInt, c: BigInt| [a, b, c].map(|count| u64::from_wire(count).unwrap());
		let sent = std::mem::take(&mut *sent.lock().unwrap());
		let [
			DirUploadCall::ScanProgress(a, b, c),
			DirUploadCall::ScanComplete(d, e, f),
			DirUploadCall::UploadUpdate(dirs, files, bytes),
			DirUploadCall::UploadErrors(errors),
		] = <[DirUploadCall; 4]>::try_from(sent).ok().unwrap()
		else {
			panic!("the calls were not sent as made");
		};
		assert_eq!(counts(a, b, c), [1, 2, u64::MAX]);
		assert_eq!(counts(d, e, f), [3, 0, 5]);
		assert!(dirs.is_empty() && files.is_empty());
		assert_eq!(u64::from_wire(bytes).unwrap(), 7);
		let [error] = <[_; 1]>::try_from(errors).ok().unwrap();
		assert_eq!(error.path, "a/b.txt");
		assert!(
			error.error.message().contains("unreadable"),
			"{}",
			error.error.message()
		);
	}
}

// napi-derive's generated FFI glue (the raw N-API calls of each item's callback) lands in this
// module, which holds nothing but the napi item forwarding to plain Rust.
#[allow(unsafe_code)]
mod class {
	use napi::{
		Env,
		bindgen_prelude::{Object, PromiseRaw},
	};
	use napi_derive::napi;

	use super::{
		download_dir_recursively, download_file_to_path, upload_dir_recursively, upload_file,
		upload_file_from_bytes, upload_file_from_reader,
	};
	use crate::js::{
		AnyDirWithContext, AnyFile, Dir, File, FileBuilderParamsOptionalName,
		napi::{JsClient, Wire, bytes},
	};

	#[napi]
	impl JsClient {
		/// Download `file` to `filePath`, through a temp file beside it renamed into place once
		/// every byte is written. `callback.onUpdate` gets the bytes downloaded since its last
		/// call (a delta, not a running total).
		#[napi(
			js_name = "downloadFileToPath",
			ts_args_type = "file: AnyFile, filePath: string, callback: JsFileDownloadCallback | undefined, managedFuture: ManagedFuture, asyncOpts_?: { signal: AbortSignal }",
			ts_return_type = "Promise<void>"
		)]
		pub fn __napi_download_file_to_path<'env>(
			&self,
			env: &'env Env,
			file: <AnyFile as Wire>::Wire,
			file_path: String,
			callback: Option<Object<'env>>,
			managed_future: Object<'env>,
			async_opts: Option<Object<'env>>,
		) -> napi::Result<PromiseRaw<'env, ()>> {
			download_file_to_path(
				&self.0,
				env,
				file,
				file_path,
				callback,
				managed_future,
				async_opts,
			)
		}

		/// Upload the local file at `filePath` as `params` describe it, named as the local file
		/// when `params` gives no name. `callback.onUpdate` gets the bytes uploaded since its last call (a delta,
		/// not a running total).
		#[napi(
			js_name = "uploadFile",
			ts_args_type = "params: FileBuilderParamsOptionalName, filePath: string, callback: JsFileUploadCallback | undefined, managedFuture: ManagedFuture, asyncOpts_?: { signal: AbortSignal }",
			ts_return_type = "Promise<File>"
		)]
		pub fn __napi_upload_file<'env>(
			&self,
			env: &'env Env,
			params: <FileBuilderParamsOptionalName as Wire>::Wire,
			file_path: String,
			callback: Option<Object<'env>>,
			managed_future: Object<'env>,
			async_opts: Option<Object<'env>>,
		) -> napi::Result<PromiseRaw<'env, <File as Wire>::Wire>> {
			upload_file(
				&self.0,
				env,
				params,
				file_path,
				callback,
				managed_future,
				async_opts,
			)
		}

		/// Upload `data` as a file `params.fileBuilderParams` describes; zero bytes make an empty
		/// file. The bytes are copied once, when the call is made.
		#[napi(
			js_name = "uploadFileFromBytes",
			ts_args_type = "data: Uint8Array, params: UploadFileParams, asyncOpts_?: { signal: AbortSignal }",
			ts_return_type = "Promise<File>"
		)]
		pub fn __napi_upload_file_from_bytes<'env>(
			&self,
			env: &'env Env,
			data: bytes::Bytes,
			params: Object<'env>,
			async_opts: Option<Object<'env>>,
		) -> napi::Result<PromiseRaw<'env, <File as Wire>::Wire>> {
			upload_file_from_bytes(&self.0, env, data, params, async_opts)
		}

		/// Upload the bytes `params.reader` gives as a file the rest of `params` describes, read a
		/// buffer at a time as the upload needs them. The wasm build's `uploadFileFromReader`, its
		/// `managedFuture` napi's plain object.
		#[napi(
			js_name = "uploadFileFromReader",
			ts_args_type = "params: UploadFileStreamParams, asyncOpts_?: { signal: AbortSignal }",
			ts_return_type = "Promise<File>"
		)]
		pub fn __napi_upload_file_from_reader<'env>(
			&self,
			env: &'env Env,
			params: Object<'env>,
			async_opts: Option<Object<'env>>,
		) -> napi::Result<PromiseRaw<'env, <File as Wire>::Wire>> {
			upload_file_from_reader(&self.0, env, params, async_opts)
		}

		/// Download `target` and everything below it into the local directory `dirPath`, each
		/// file through a temp file beside it renamed into place once every byte is written.
		/// `callback` gets the listing's, the scan's and the download's progress: counts and
		/// batches of what was downloaded or failed since its last call.
		#[napi(
			js_name = "downloadDirRecursively",
			ts_args_type = "dirPath: string, callback: JsDirDownloadCallback, target: AnyDirWithContext, managedFuture: ManagedFuture, asyncOpts_?: { signal: AbortSignal }",
			ts_return_type = "Promise<void>"
		)]
		pub fn __napi_download_dir_recursively<'env>(
			&self,
			env: &'env Env,
			dir_path: String,
			callback: Object<'env>,
			target: <AnyDirWithContext as Wire>::Wire,
			managed_future: Object<'env>,
			async_opts: Option<Object<'env>>,
		) -> napi::Result<PromiseRaw<'env, ()>> {
			download_dir_recursively(
				&self.0,
				env,
				dir_path,
				callback,
				target,
				managed_future,
				async_opts,
			)
		}

		/// Upload the contents of the local directory `dirPath` into `target`, following the
		/// symlinks inside it. `callback` gets the scan's and the upload's progress: counts and
		/// batches of what was uploaded or failed since its last call.
		#[napi(
			js_name = "uploadDirRecursively",
			ts_args_type = "dirPath: string, callback: JsDirUploadCallback, target: Dir, managedFuture: ManagedFuture, asyncOpts_?: { signal: AbortSignal }",
			ts_return_type = "Promise<void>"
		)]
		pub fn __napi_upload_dir_recursively<'env>(
			&self,
			env: &'env Env,
			dir_path: String,
			callback: Object<'env>,
			target: <Dir as Wire>::Wire,
			managed_future: Object<'env>,
			async_opts: Option<Object<'env>>,
		) -> napi::Result<PromiseRaw<'env, ()>> {
			upload_dir_recursively(
				&self.0,
				env,
				dir_path,
				callback,
				target,
				managed_future,
				async_opts,
			)
		}
	}
}
