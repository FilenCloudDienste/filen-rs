use tokio::net::TcpListener;

use super::{ClientConfig, is_pre_send_connect_failure, retry, tag_failed_attempt};

/// A connect that fails before any byte is sent must reach the retry layer as the backoff
/// class. Modelled by a refused connect rather than the failed DNS lookup that motivated the
/// class (2026-09-17 nightly, three tests panicked on `EAI_NONAME`): both produce a
/// connect-kind error with no timeout, but only this one is deterministic offline — a test
/// that depends on a name failing to resolve depends on whatever resolver CI happens to have.
#[tokio::test]
async fn refused_connect_is_classified_as_pre_send_connect() {
	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let addr = listener.local_addr().unwrap();
	// Free the port again: nothing is listening, so the connect is refused immediately.
	drop(listener);

	let client = ClientConfig::default().build_reqwest_client().unwrap();
	let err = client
		.get(format!("http://{addr}/"))
		.send()
		.await
		.expect_err("a connect to a closed port must fail");

	assert!(err.is_connect(), "expected a connect error, got {err:?}");
	assert!(!err.is_timeout(), "it is refused, not stalled");
	assert!(is_pre_send_connect_failure(&err));
	assert!(
		matches!(
			tag_failed_attempt(
				err.status(),
				err.is_builder(),
				err.is_request(),
				crate::Error::from(err),
			),
			retry::RetryError::NoRetry(_)
		),
		"the general classifier still refuses it — which is exactly why this class exists"
	);

	match super::execute_request(
		client.get(format!("http://{addr}/")),
		std::sync::Arc::default(),
		super::transfer::Timing::Standard,
	)
	.await
	{
		Err(retry::RetryError::RetryAfterBackoff(_)) => {}
		Err(other) => panic!("must classify as RetryAfterBackoff, got {other:?}"),
		Ok(_) => panic!("a connect to a closed port must not succeed"),
	}
}

/// A certificate the verifier rejected is rejected again, so the attempt is not retried, and it
/// reads as `TlsVerification`.
#[cfg(platform_net)]
#[tokio::test(flavor = "multi_thread")]
async fn a_rejected_certificate_is_not_retried() {
	let port = crate::platform_net::test_support::untrusted_tls_server(1);
	let client = ClientConfig::default().build_reqwest_client().unwrap();
	match super::execute_request(
		client.get(format!("https://127.0.0.1:{port}/")),
		std::sync::Arc::default(),
		super::transfer::Timing::Standard,
	)
	.await
	{
		// final for any request but a chunk of a transfer, which waits out a captive portal
		Err(retry::RetryError::RetryIfTransfer(error)) => {
			assert_eq!(error.kind(), crate::ErrorKind::TlsVerification, "{error}");
		}
		Err(other) => panic!("a rejected certificate must not be retried, got {other:?}"),
		Ok(_) => panic!("an unverified server must not be reached"),
	}
}
