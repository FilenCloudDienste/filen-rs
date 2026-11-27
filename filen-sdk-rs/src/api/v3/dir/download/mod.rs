pub use filen_types::api::v3::dir::download::{ENDPOINT, Request};

use crate::{
	auth::http::{AuthClient, ProgressCallback, msgpack_stream::ListingSink},
	error::Error,
};

pub(crate) mod link;
pub(crate) mod shared;

/// Lists the directory `request` names recursively into `sink`, a batch at a time.
pub(crate) async fn post_streamed<S: ListingSink>(
	client: &AuthClient,
	request: &Request,
	sink: &S,
	callback: Option<&ProgressCallback<'_>>,
) -> Result<(), Error> {
	client
		.post_streamed_large_response_auth(ENDPOINT.into(), request, sink, callback)
		.await
}
