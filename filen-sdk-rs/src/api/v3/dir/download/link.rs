pub use filen_types::api::v3::dir::download::link::{ENDPOINT, Request};

use crate::{
	auth::{
		http::{ProgressCallback, msgpack_stream::ListingSink},
		unauth::UnauthClient,
	},
	error::Error,
};

/// Lists the linked directory `request` names recursively into `sink`, a batch at a time.
pub(crate) async fn post_streamed<S: ListingSink>(
	client: &UnauthClient,
	request: &Request<'_>,
	sink: &S,
	callback: Option<&ProgressCallback<'_>>,
) -> Result<(), Error> {
	client
		.post_streamed_large_response(ENDPOINT.into(), request, sink, callback)
		.await
}
