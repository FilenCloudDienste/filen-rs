pub use filen_types::api::v3::dir::download::shared::{ENDPOINT, Request};

use crate::{
	auth::http::{AuthClient, ProgressCallback, msgpack_stream::ListingSink},
	error::Error,
};

/// Lists the shared directory `request` names recursively into `sink`, a batch at a time.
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
