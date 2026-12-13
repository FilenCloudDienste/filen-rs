//! The network state and a transfer's waits on the web's clock and timers.

use std::{cell::RefCell, rc::Rc, time::Duration};

use wasm_bindgen::JsValue;
use wasm_bindgen_test::wasm_bindgen_test;
use web_sys::js_sys::{Function, Reflect, global};

use super::*;

/// A transfer and the states its observer heard.
fn observed() -> (TransferNet, Rc<RefCell<Vec<TransferNetState>>>) {
	let heard = Rc::new(RefCell::new(Vec::new()));
	let sink = Rc::clone(&heard);
	let net = TransferNet::new(Some(Rc::new(move |state| sink.borrow_mut().push(state))));
	(net, heard)
}

fn shared() -> std::sync::Arc<Mutex<OutageClock>> {
	std::sync::Arc::new(Mutex::new(OutageClock::default()))
}

#[wasm_bindgen_test]
fn an_answer_brings_the_network_back_without_ending_requests_in_flight() {
	let before = state();
	set_online(false);
	note_answered();
	assert!(state().online);
	assert_eq!(state().epoch, before.epoch);
}

#[wasm_bindgen_test]
async fn a_scoped_future_sees_its_transfer_across_awaits() {
	let net = TransferNet::new(None);
	let seen = net
		.clone()
		.scope(async {
			sleep(Duration::from_millis(1)).await;
			TransferNet::current()
		})
		.await
		.expect("the scope reaches past the await");
	assert!(seen.is(&net));
	assert!(TransferNet::current().is_none());
}

#[wasm_bindgen_test]
async fn a_wait_offline_ends_as_the_network_returns_and_says_so() {
	let (net, heard) = observed();
	set_online(false);
	let clock = shared();
	let pause = clock
		.lock()
		.unwrap()
		.after_failure(&net, ErrorKind::Reqwest)
		.expect("offline spends no budget");
	assert_eq!(pause.delay, Duration::ZERO);
	let returning = async {
		sleep(Duration::from_millis(20)).await;
		set_online(true);
	};
	let started = Instant::now();
	futures::join!(wait_out(net.clone(), pause), returning);
	assert!(started.elapsed() < OFFLINE_PROBE_INTERVAL);
	let heard = heard.borrow();
	assert_eq!(heard[0], TransferNetState::WaitingForNetwork);
	assert!(matches!(
		heard[1],
		TransferNetState::Retrying { next_in_ms: 0, .. }
	));
}

#[wasm_bindgen_test]
async fn a_pause_online_is_waited_out_on_the_web_timer() {
	let net = TransferNet::new(None);
	let started = Instant::now();
	wait_out(
		net,
		Pause {
			delay: Duration::from_millis(30),
			report: None,
			attempt: 1,
			kind: ErrorKind::Reqwest,
		},
	)
	.await;
	assert!(started.elapsed() >= Duration::from_millis(25));
}

#[wasm_bindgen_test]
fn the_pauses_double_up_to_their_cap() {
	let net = TransferNet::new(None);
	let mut clock = OutageClock::default();
	let mut last = Duration::ZERO;
	for _ in 0..8 {
		let pause = clock
			.after_failure(&net, ErrorKind::Reqwest)
			.expect("within the budget");
		assert!(pause.delay <= MAX_BACKOFF);
		last = pause.delay;
	}
	assert!(last >= MAX_BACKOFF / 2);
}

/// A JS listener hears a state as an object with camel-cased fields.
#[wasm_bindgen_test]
fn a_js_listener_hears_camel_cased_fields() {
	let listener = Function::new_with_args("state", "globalThis.__networkState = state");
	call_js_listener(
		&listener,
		&TransferNetState::Retrying {
			attempt: 2,
			next_in_ms: 1500,
			error_kind: ErrorKind::Reqwest,
		},
	);
	let state = Reflect::get(&global(), &JsValue::from_str("__networkState")).unwrap();
	let next = Reflect::get(&state, &JsValue::from_str("nextInMs")).unwrap();
	assert_eq!(next, JsValue::bigint_from_str("1500"));
	assert!(
		Reflect::get(&state, &JsValue::from_str("errorKind"))
			.unwrap()
			.is_truthy()
	);
}

#[wasm_bindgen_test]
fn a_retry_goes_to_another_host_of_the_same_kind() {
	let next = rotated_host("egest.filen.io").expect("an egest host");
	assert_ne!(next, "egest.filen.io");
	assert!(next.starts_with("egest."));
	assert_eq!(rotated_host("gateway.filen.io"), None);
}

/// On the web too, chunk places and memory go to the oldest transfer, interactive reads first.
#[wasm_bindgen_test]
async fn free_permits_go_to_the_oldest_transfer_first_on_the_web() {
	use crate::schedule::{Lane, PrioritySemaphore};

	let semaphore = PrioritySemaphore::new(1);
	let held = semaphore
		.try_acquire(1, Lane::File.priority(0))
		.expect("free");
	let older = TransferNet::new(None);
	let newer = TransferNet::new(None);
	let read = TransferNet::new(None).in_lane(Lane::Interactive);
	// asked for newest first: served oldest first, the read ahead of both
	let order = Rc::new(RefCell::new(Vec::new()));
	let waiter = |net: TransferNet, name: &'static str| {
		let (semaphore, order) = (&semaphore, Rc::clone(&order));
		async move {
			let permit = semaphore.acquire(1, net.priority()).await;
			order.borrow_mut().push(name);
			sleep(Duration::from_millis(1)).await;
			drop(permit);
		}
	};
	let all = futures::future::join3(
		waiter(older, "older"),
		waiter(newer, "newer"),
		waiter(read, "read"),
	);
	let release = async {
		sleep(Duration::from_millis(1)).await;
		drop(held);
	};
	futures::future::join(all, release).await;
	assert_eq!(*order.borrow(), ["read", "older", "newer"]);
}
