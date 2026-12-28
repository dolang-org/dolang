use std::{
    future,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};

use futures::io::{AsyncReadExt, AsyncWriteExt};
use serde::{Deserialize, Serialize};
use tokio::sync::{Barrier, Notify, oneshot};

use crate::{
    Builder, Error, Protocol,
    client::Client,
    session::{Cite, Gift, OpaqueResource},
};

const APP_PROTOCOL: (&str, &[u16]) = ("bidi-test", &[1]);

fn builder() -> Builder {
    Builder::new(APP_PROTOCOL.0, APP_PROTOCOL.1)
}

async fn bounded<F: Future>(test: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(5), test)
        .await
        .expect("bidirectional test timed out")
}

struct CounterMarker;

struct Counter(AtomicU32);

impl OpaqueResource for Counter {
    type Marker = CounterMarker;
}

#[derive(Serialize, Deserialize)]
enum ForwardReq {
    UseCounter {
        gift: Gift<CounterMarker>,
        steps: u32,
    },
    BarrierAndCallback {
        value: u32,
    },
    BigPayload(Vec<u8>),
    HoldTrailerThenCallback,
    WaitOnReverse,
    HoldThenCallback,
    ShutdownNow,
    Ping(u32),
}

#[derive(Debug, Eq, PartialEq, Serialize, Deserialize)]
enum ForwardResp {
    Sum(u32),
    Value(u32),
    BigLen(usize),
    TrailerLens { forward: usize, reverse: usize },
    Done,
    Pong(u32),
}

#[derive(Serialize, Deserialize)]
enum ReverseReq {
    AddToCounter {
        cite: Cite<CounterMarker>,
        delta: u32,
    },
    UnregisterCounter {
        cite: Cite<CounterMarker>,
    },
    Echo(u32),
    BigPayload(Vec<u8>),
    EchoTrailer,
    BlockUntilCancelled,
    WaitGate,
    BlockForever,
}

#[derive(Debug, Eq, PartialEq, Serialize, Deserialize)]
enum ReverseResp {
    CounterValue(u32),
    Echo(u32),
    BigPayload(Vec<u8>),
    TrailerAck,
    Done,
}

struct Bidi;

impl Protocol for Bidi {
    type Request = ForwardReq;
    type Response = ForwardResp;
    type CallbackRequest = ReverseReq;
    type CallbackResponse = ReverseResp;
}

#[tokio::test]
async fn in_request_callbacks_with_opaque_correlation() {
    bounded(async {
        let (client_io, server_io) = crate::tests::duplex(16 * 1024);
        let server_task = tokio::spawn(async move {
            builder()
                .server(server_io)
                .await
                .unwrap()
                .bind::<Bidi>()
                .serve(async |context, request| match request {
                    ForwardReq::UseCounter { gift, steps } => {
                        let mut last = 0;
                        for step in 1..=steps {
                            let resp = context
                                .caller()
                                .call(ReverseReq::AddToCounter {
                                    cite: gift.cite(),
                                    delta: step,
                                })
                                .await
                                .unwrap()
                                .into_response();
                            match resp {
                                ReverseResp::CounterValue(v) => last = v,
                                other => panic!("unexpected reverse response: {other:?}"),
                            }
                        }
                        let final_val = context
                            .caller()
                            .call(ReverseReq::UnregisterCounter { cite: gift.cite() })
                            .await
                            .unwrap()
                            .into_response();
                        assert_eq!(final_val, ReverseResp::CounterValue(last));
                        context.respond(ForwardResp::Sum(last));
                    }
                    _ => unreachable!(),
                })
                .await
        });

        let client: Client<Bidi> = builder()
            .client(client_io)
            .await
            .unwrap()
            .bind_with_handler(|context, request| async move {
                match request {
                    ReverseReq::AddToCounter { cite, delta } => {
                        let guard = context.acquire::<Counter>(cite).unwrap();
                        let next = guard.0.fetch_add(delta, Ordering::SeqCst) + delta;
                        context.respond(ReverseResp::CounterValue(next));
                    }
                    ReverseReq::UnregisterCounter { cite } => {
                        let counter = context.unregister::<Counter>(cite).unwrap().unwrap();
                        context
                            .respond(ReverseResp::CounterValue(counter.0.load(Ordering::SeqCst)));
                    }
                    _ => unreachable!(),
                }
            });

        let gift = client.register(Counter(AtomicU32::new(10)));
        let resp = client
            .call(ForwardReq::UseCounter { gift, steps: 4 })
            .await
            .unwrap()
            .into_response();
        assert_eq!(resp, ForwardResp::Sum(20));

        client.close().await;
        assert!(matches!(
            server_task.await.unwrap(),
            Err(Error::ConnectionClosed)
        ));
    })
    .await;
}

#[tokio::test]
async fn out_of_band_reverse_calls_via_server_caller() {
    bounded(async {
        let (client_io, server_io) = crate::tests::duplex(16 * 1024);
        let (caller_tx, caller_rx) = oneshot::channel();
        let server_task = tokio::spawn(async move {
            let server = builder().server(server_io).await.unwrap().bind::<Bidi>();
            let server_caller = server.caller();
            caller_tx.send(server_caller.clone()).unwrap();
            server
                .serve(async move |context, request| match request {
                    ForwardReq::Ping(v) => {
                        assert!(server_caller.is_same_session(context.caller()));
                        context.respond(ForwardResp::Pong(v));
                    }
                    _ => unreachable!(),
                })
                .await
        });

        let client: Client<Bidi> = builder()
            .client(client_io)
            .await
            .unwrap()
            .bind_with_handler(|context, request| async move {
                match request {
                    ReverseReq::Echo(v) => context.respond(ReverseResp::Echo(v + 1)),
                    _ => unreachable!(),
                }
            });

        let server_caller = caller_rx.await.unwrap();
        // Issue a reverse call with no active forward request.
        let resp = server_caller
            .call(ReverseReq::Echo(41))
            .await
            .unwrap()
            .into_response();
        assert_eq!(resp, ReverseResp::Echo(42));

        // Verify forward calls still work and share the same session caller.
        let pong = client
            .call(ForwardReq::Ping(7))
            .await
            .unwrap()
            .into_response();
        assert_eq!(pong, ForwardResp::Pong(7));

        client.close().await;
        assert!(matches!(
            server_task.await.unwrap(),
            Err(Error::ConnectionClosed)
        ));
    })
    .await;
}

#[tokio::test]
async fn saturated_forward_concurrency_does_not_deadlock_reverse_callbacks() {
    bounded(async {
        let (client_io, server_io) = crate::tests::duplex(16 * 1024);
        let server_barrier = Arc::new(Barrier::new(2));
        let client_barrier = Arc::new(Barrier::new(2));

        let sb = server_barrier.clone();
        let server_task = tokio::spawn(async move {
            builder()
                .max_concurrent_calls(2)
                .reverse_max_concurrent_calls(2)
                .server(server_io)
                .await
                .unwrap()
                .bind::<Bidi>()
                .serve(async move |context, request| match request {
                    ForwardReq::BarrierAndCallback { value } => {
                        // Hold both forward call slots open simultaneously.
                        sb.wait().await;
                        let resp = context
                            .caller()
                            .call(ReverseReq::Echo(value))
                            .await
                            .unwrap()
                            .into_response();
                        match resp {
                            ReverseResp::Echo(v) => context.respond(ForwardResp::Value(v)),
                            other => panic!("unexpected reverse response: {other:?}"),
                        }
                    }
                    _ => unreachable!(),
                })
                .await
        });

        let cb = client_barrier.clone();
        let client: Client<Bidi> = builder()
            .max_concurrent_calls(2)
            .reverse_max_concurrent_calls(2)
            .client(client_io)
            .await
            .unwrap()
            .bind_with_handler(move |context, request| {
                let cb = cb.clone();
                async move {
                    match request {
                        ReverseReq::Echo(v) => {
                            cb.wait().await;
                            context.respond(ReverseResp::Echo(v * 2));
                        }
                        _ => unreachable!(),
                    }
                }
            });

        let c1 = client.call(ForwardReq::BarrierAndCallback { value: 3 });
        let c2 = client.call(ForwardReq::BarrierAndCallback { value: 5 });
        let (r1, r2) = tokio::try_join!(c1, c2).unwrap();
        assert_eq!(r1.into_response(), ForwardResp::Value(6));
        assert_eq!(r2.into_response(), ForwardResp::Value(10));

        client.close().await;
        assert!(matches!(
            server_task.await.unwrap(),
            Err(Error::ConnectionClosed)
        ));
    })
    .await;
}

#[tokio::test]
async fn saturated_forward_payload_quota_does_not_deadlock_reverse_callbacks() {
    bounded(async {
        let (client_io, server_io) = crate::tests::duplex(16 * 1024);
        let configure = |b: Builder| {
            b.max_fragment_size(512)
                .max_payload_size(1024)
                .max_outstanding_payload(1024)
                .reverse_max_outstanding_payload(1024)
        };

        let server_task = tokio::spawn(async move {
            configure(builder())
                .server(server_io)
                .await
                .unwrap()
                .bind::<Bidi>()
                .serve(async |context, request| match request {
                    ForwardReq::BigPayload(data) => {
                        // Do NOT release forward payload credit before issuing a
                        // large reverse call; reverse uses its own payload pool.
                        let resp = context
                            .caller()
                            .call(ReverseReq::BigPayload(vec![0xAB; 900]))
                            .await
                            .unwrap()
                            .into_response();
                        match resp {
                            ReverseResp::BigPayload(back) => {
                                assert_eq!(back.len(), 900);
                                context.respond(ForwardResp::BigLen(data.len() + back.len()));
                            }
                            other => panic!("unexpected reverse response: {other:?}"),
                        }
                    }
                    _ => unreachable!(),
                })
                .await
        });

        let client: Client<Bidi> = configure(builder())
            .client(client_io)
            .await
            .unwrap()
            .bind_with_handler(|context, request| async move {
                match request {
                    ReverseReq::BigPayload(data) => {
                        context.respond(ReverseResp::BigPayload(data));
                    }
                    _ => unreachable!(),
                }
            });

        let resp = client
            .call(ForwardReq::BigPayload(vec![0x55; 900]))
            .await
            .unwrap()
            .into_response();
        assert_eq!(resp, ForwardResp::BigLen(1800));

        client.close().await;
        assert!(matches!(
            server_task.await.unwrap(),
            Err(Error::ConnectionClosed)
        ));
    })
    .await;
}

#[tokio::test]
async fn saturated_forward_trailer_window_does_not_deadlock_reverse_callbacks() {
    bounded(async {
        let (client_io, server_io) = crate::tests::duplex(16 * 1024);
        let configure = |b: Builder| {
            b.max_fragment_size(256)
                .trailer_session_window(512)
                .reverse_trailer_session_window(512)
        };

        let server_task = tokio::spawn(async move {
            configure(builder())
                .server(server_io)
                .await
                .unwrap()
                .bind::<Bidi>()
                .serve(async |mut context, request| match request {
                    ForwardReq::HoldTrailerThenCallback => {
                        // Hold the forward trailer unread (saturating the forward
                        // trailer window) while running a reverse call with
                        // trailers in both directions.
                        let mut forward_trailer = context.trailer().unwrap();

                        let mut rev_send =
                            context.caller().call_with_trailer(ReverseReq::EchoTrailer);
                        let rev_payload = vec![0xCD; 2048];
                        rev_send.write_all(&rev_payload).await.unwrap();
                        let rev_call = rev_send.finish();
                        let (rev_resp, rev_recv) = rev_call.await.unwrap().into_response_trailer();
                        assert_eq!(rev_resp, ReverseResp::TrailerAck);
                        let mut echoed = Vec::new();
                        rev_recv.unwrap().read_to_end(&mut echoed).await.unwrap();
                        assert_eq!(echoed, rev_payload);

                        // Now drain the forward trailer.
                        let mut fwd_bytes = Vec::new();
                        forward_trailer.read_to_end(&mut fwd_bytes).await.unwrap();
                        context.respond(ForwardResp::TrailerLens {
                            forward: fwd_bytes.len(),
                            reverse: echoed.len(),
                        });
                    }
                    _ => unreachable!(),
                })
                .await
        });

        let client: Client<Bidi> = configure(builder())
            .client(client_io)
            .await
            .unwrap()
            .bind_with_handler(|mut context, request| async move {
                match request {
                    ReverseReq::EchoTrailer => {
                        let mut incoming = context.trailer().unwrap();
                        let mut data = Vec::new();
                        incoming.read_to_end(&mut data).await.unwrap();
                        let mut outgoing = context.respond_with_trailer(ReverseResp::TrailerAck);
                        outgoing.write_all(&data).await.unwrap();
                        outgoing.finish();
                    }
                    _ => unreachable!(),
                }
            });

        let mut fwd_send = client.call_with_trailer(ForwardReq::HoldTrailerThenCallback);
        let fwd_payload = vec![0xEF; 2048];
        // Write the forward trailer in a separate task because it exceeds the
        // 512-byte forward window and will park until the server finishes its
        // reverse callback and drains the forward trailer.
        let writer = tokio::spawn(async move {
            fwd_send.write_all(&fwd_payload).await.unwrap();
            fwd_send.finish().await.unwrap().into_response()
        });
        let resp = writer.await.unwrap();
        assert_eq!(
            resp,
            ForwardResp::TrailerLens {
                forward: 2048,
                reverse: 2048,
            }
        );

        client.close().await;
        assert!(matches!(
            server_task.await.unwrap(),
            Err(Error::ConnectionClosed)
        ));
    })
    .await;
}

#[tokio::test]
async fn cancelling_forward_call_propagates_cancel_to_in_flight_reverse_call() {
    bounded(async {
        let (client_io, server_io) = crate::tests::duplex(16 * 1024);
        let reverse_started = Arc::new(Notify::new());
        let reverse_cancelled = Arc::new(Notify::new());

        let server_task = tokio::spawn(async move {
            builder()
                .server(server_io)
                .await
                .unwrap()
                .bind::<Bidi>()
                .serve(async |context, request| match request {
                    ForwardReq::WaitOnReverse => {
                        let _ = context.caller().call(ReverseReq::BlockUntilCancelled).await;
                        context.respond(ForwardResp::Done);
                    }
                    ForwardReq::Ping(v) => context.respond(ForwardResp::Pong(v)),
                    _ => unreachable!(),
                })
                .await
        });

        let started = reverse_started.clone();
        let cancelled = reverse_cancelled.clone();
        let client: Client<Bidi> = builder()
            .client(client_io)
            .await
            .unwrap()
            .bind_with_handler(move |mut context, request| {
                let started = started.clone();
                let cancelled = cancelled.clone();
                async move {
                    match request {
                        ReverseReq::BlockUntilCancelled => {
                            let res = context
                                .cancel_guard(async |_| {
                                    started.notify_one();
                                    future::pending::<()>().await;
                                })
                                .await;
                            assert!(res.is_err());
                            cancelled.notify_one();
                        }
                        _ => unreachable!(),
                    }
                }
            });

        let forward_call = client.call(ForwardReq::WaitOnReverse);
        reverse_started.notified().await;
        drop(forward_call);
        reverse_cancelled.notified().await;

        // Session stays healthy after propagated cancellation.
        assert_eq!(
            client
                .call(ForwardReq::Ping(9))
                .await
                .unwrap()
                .into_response(),
            ForwardResp::Pong(9)
        );

        client.close().await;
        assert!(matches!(
            server_task.await.unwrap(),
            Err(Error::ConnectionClosed)
        ));
    })
    .await;
}

#[tokio::test]
async fn cancelling_reverse_call_does_not_affect_forward_calls() {
    bounded(async {
        let (client_io, server_io) = crate::tests::duplex(16 * 1024);
        let reverse_started = Arc::new(Notify::new());
        let reverse_cancelled = Arc::new(Notify::new());
        let (caller_tx, caller_rx) = oneshot::channel();

        let server_task = tokio::spawn(async move {
            let server = builder().server(server_io).await.unwrap().bind::<Bidi>();
            caller_tx.send(server.caller()).unwrap();
            server
                .serve(async |context, request| match request {
                    ForwardReq::Ping(v) => context.respond(ForwardResp::Pong(v)),
                    _ => unreachable!(),
                })
                .await
        });

        let started = reverse_started.clone();
        let cancelled = reverse_cancelled.clone();
        let client: Client<Bidi> = builder()
            .client(client_io)
            .await
            .unwrap()
            .bind_with_handler(move |mut context, request| {
                let started = started.clone();
                let cancelled = cancelled.clone();
                async move {
                    match request {
                        ReverseReq::BlockUntilCancelled => {
                            let res = context
                                .cancel_guard(async |_| {
                                    started.notify_one();
                                    future::pending::<()>().await;
                                })
                                .await;
                            assert!(res.is_err());
                            cancelled.notify_one();
                        }
                        _ => unreachable!(),
                    }
                }
            });

        let server_caller = caller_rx.await.unwrap();
        let mut rev = server_caller.call(ReverseReq::BlockUntilCancelled);
        reverse_started.notified().await;
        rev.cancel();
        assert!(matches!(rev.await, Err(Error::Cancelled)));
        reverse_cancelled.notified().await;

        assert_eq!(
            client
                .call(ForwardReq::Ping(11))
                .await
                .unwrap()
                .into_response(),
            ForwardResp::Pong(11)
        );

        client.close().await;
        assert!(matches!(
            server_task.await.unwrap(),
            Err(Error::ConnectionClosed)
        ));
    })
    .await;
}

#[tokio::test]
async fn server_shutdown_drains_in_flight_forward_and_reverse_calls_and_nacks_new_forward() {
    bounded(async {
        let (client_io, server_io) = crate::tests::duplex(16 * 1024);
        let hold_started = Arc::new(Notify::new());
        let hold_release = Arc::new(Notify::new());

        let started = hold_started.clone();
        let release = hold_release.clone();
        let server_task = tokio::spawn(async move {
            builder()
                .server(server_io)
                .await
                .unwrap()
                .bind::<Bidi>()
                .serve(async move |mut context, request| match request {
                    ForwardReq::HoldThenCallback => {
                        started.notify_one();
                        release.notified().await;
                        let rev = context
                            .caller()
                            .call(ReverseReq::Echo(50))
                            .await
                            .unwrap()
                            .into_response();
                        match rev {
                            ReverseResp::Echo(v) => context.respond(ForwardResp::Value(v)),
                            other => panic!("unexpected reverse response: {other:?}"),
                        }
                    }
                    ForwardReq::ShutdownNow => {
                        context.shutdown();
                        context.respond(ForwardResp::Done);
                    }
                    ForwardReq::Ping(v) => context.respond(ForwardResp::Pong(v)),
                    _ => unreachable!(),
                })
                .await
        });

        let client: Client<Bidi> = builder()
            .client(client_io)
            .await
            .unwrap()
            .bind_with_handler(|context, request| async move {
                match request {
                    ReverseReq::Echo(v) => context.respond(ReverseResp::Echo(v + 5)),
                    _ => unreachable!(),
                }
            });

        // Start call #1, which stays in flight across shutdown.
        let held = client.call(ForwardReq::HoldThenCallback);
        hold_started.notified().await;

        // Trigger server graceful shutdown via call #2.
        let sd = client
            .call(ForwardReq::ShutdownNow)
            .await
            .unwrap()
            .into_response();
        assert_eq!(sd, ForwardResp::Done);

        // Call #3 arrives while the server is draining and is NACKed with
        // ConnectionClosed (not Cancelled).
        let rejected = client.call(ForwardReq::Ping(1)).await;
        assert!(matches!(rejected, Err(Error::ConnectionClosed)));

        // Release call #1: it still completes its reverse callback and responds.
        hold_release.notify_one();
        assert_eq!(held.await.unwrap().into_response(), ForwardResp::Value(55));

        client.close().await;
        server_task.await.unwrap().unwrap();
    })
    .await;
}

#[tokio::test]
async fn client_close_drains_in_flight_reverse_handlers_and_nacks_new_reverse() {
    bounded(async {
        let (client_io, server_io) = crate::tests::duplex(16 * 1024);
        let reverse_started = Arc::new(Notify::new());
        let reverse_release = Arc::new(Notify::new());
        let (caller_tx, caller_rx) = oneshot::channel();

        let server_task = tokio::spawn(async move {
            let server = builder().server(server_io).await.unwrap().bind::<Bidi>();
            caller_tx.send(server.caller()).unwrap();
            server
                .serve(async |context, _request| {
                    context.respond(ForwardResp::Done);
                })
                .await
        });

        let started = reverse_started.clone();
        let release = reverse_release.clone();
        let client: Client<Bidi> = builder()
            .client(client_io)
            .await
            .unwrap()
            .bind_with_handler(move |context, request| {
                let started = started.clone();
                let release = release.clone();
                async move {
                    match request {
                        ReverseReq::WaitGate => {
                            started.notify_one();
                            release.notified().await;
                            context.respond(ReverseResp::Done);
                        }
                        ReverseReq::Echo(v) => context.respond(ReverseResp::Echo(v)),
                        _ => unreachable!(),
                    }
                }
            });

        let server_caller = caller_rx.await.unwrap();

        // Start reverse call #1 and wait until the client handler is running.
        let in_flight = server_caller.call(ReverseReq::WaitGate);
        reverse_started.notified().await;

        // Begin graceful client close while reverse call #1 is in flight.
        let close_task = tokio::spawn(client.close());
        // Yield once so close() posts its shutdown signal to the receive driver.
        tokio::task::yield_now().await;

        // A new reverse call arriving while the client is draining should be
        // NACKed with ConnectionClosed. Retry briefly in case close_task has not
        // yet run its shutdown select arm.
        let mut saw_nack = false;
        for _ in 0..50 {
            match server_caller.call(ReverseReq::Echo(1)).await {
                Err(Error::ConnectionClosed) => {
                    saw_nack = true;
                    break;
                }
                Ok(_) => tokio::time::sleep(Duration::from_millis(2)).await,
                Err(other) => panic!("unexpected error: {other:?}"),
            }
        }
        assert!(saw_nack, "expected client drain to NACK new reverse calls");

        // Release in-flight reverse call #1: it must still deliver its response.
        reverse_release.notify_one();
        assert_eq!(in_flight.await.unwrap().into_response(), ReverseResp::Done);

        close_task.await.unwrap();
        assert!(matches!(
            server_task.await.unwrap(),
            Err(Error::ConnectionClosed)
        ));
    })
    .await;
}

#[tokio::test]
async fn client_abort_does_not_hang_with_in_flight_reverse_handler() {
    bounded(async {
        let (client_io, server_io) = crate::tests::duplex(16 * 1024);
        let reverse_started = Arc::new(Notify::new());
        let (caller_tx, caller_rx) = oneshot::channel();

        let server_task = tokio::spawn(async move {
            let server = builder().server(server_io).await.unwrap().bind::<Bidi>();
            caller_tx.send(server.caller()).unwrap();
            server
                .serve(async |context, _request| {
                    context.respond(ForwardResp::Done);
                })
                .await
        });

        let started = reverse_started.clone();
        let client: Client<Bidi> = builder()
            .client(client_io)
            .await
            .unwrap()
            .bind_with_handler(move |_context, request| {
                let started = started.clone();
                async move {
                    match request {
                        ReverseReq::BlockForever => {
                            started.notify_one();
                            future::pending::<()>().await;
                        }
                        _ => unreachable!(),
                    }
                }
            });

        let server_caller = caller_rx.await.unwrap();
        let in_flight = server_caller.call(ReverseReq::BlockForever);
        reverse_started.notified().await;

        client.abort().await;
        assert!(matches!(
            in_flight.await,
            Err(Error::ConnectionClosed | Error::Cancelled)
        ));
        let _ = server_task.await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn one_way_client_refuses_server_initiated_callback() {
    bounded(async {
        let (client_io, server_io) = crate::tests::duplex(16 * 1024);
        let (caller_tx, caller_rx) = oneshot::channel();

        let server_task = tokio::spawn(async move {
            let server = builder().server(server_io).await.unwrap().bind::<Bidi>();
            caller_tx.send(server.caller()).unwrap();
            server
                .serve(async |context, _request| {
                    context.respond(ForwardResp::Done);
                })
                .await
        });

        // Bound with `bind` (not `bind_with_handler`), so server-initiated
        // requests are rejected by the client's header gate.
        let client: Client<Bidi> = builder().client(client_io).await.unwrap().bind();

        let server_caller = caller_rx.await.unwrap();
        let err = server_caller.call(ReverseReq::Echo(1)).await;
        assert!(err.is_err());

        client.abort().await;
        let _ = server_task.await.unwrap();
    })
    .await;
}

#[cfg(unix)]
mod unix_handles {
    use std::{
        io::{Read, Write},
        os::unix::net::UnixStream,
    };

    use serde::{Deserialize, Serialize};
    use tokio::sync::oneshot;

    use crate::{Error, Protocol, handle::OsHandle};

    use super::{bounded, builder};

    #[derive(Serialize, Deserialize)]
    struct ReverseHandleReq {
        handle: OsHandle,
    }

    #[derive(Serialize, Deserialize)]
    struct ReverseHandleResp {
        handle: OsHandle,
    }

    struct BidiHandles;

    impl Protocol for BidiHandles {
        type Request = ();
        type Response = ();
        type CallbackRequest = ReverseHandleReq;
        type CallbackResponse = ReverseHandleResp;
    }

    #[tokio::test]
    async fn transfers_os_handles_in_reverse_calls() {
        bounded(async {
            let (client_stream, server_stream) = UnixStream::pair().unwrap();
            let (caller_tx, caller_rx) = oneshot::channel();

            let server_task = tokio::spawn(async move {
                let server = builder()
                    .server_unix(server_stream)
                    .await
                    .unwrap()
                    .bind::<BidiHandles>();
                caller_tx.send(server.caller()).unwrap();
                server
                    .serve(async |context, ()| {
                        context.respond(());
                    })
                    .await
            });

            let client = builder()
                .client_unix(client_stream)
                .await
                .unwrap()
                .bind_with_handler::<BidiHandles, _, _>(|context, req| async move {
                    let mut sock = UnixStream::from(req.handle.into_inner());
                    let mut buf = [0u8; 5];
                    sock.read_exact(&mut buf).unwrap();
                    assert_eq!(&buf, b"hello");

                    let (mut tx, rx) = UnixStream::pair().unwrap();
                    tx.write_all(b"world").unwrap();
                    context.respond(ReverseHandleResp {
                        handle: OsHandle::new(rx.into()),
                    });
                });

            let server_caller = caller_rx.await.unwrap();
            let (mut tx, rx) = UnixStream::pair().unwrap();
            tx.write_all(b"hello").unwrap();
            let resp = server_caller
                .call(ReverseHandleReq {
                    handle: OsHandle::new(rx.into()),
                })
                .await
                .unwrap()
                .into_response();

            let mut back = UnixStream::from(resp.handle.into_inner());
            let mut buf = [0u8; 5];
            back.read_exact(&mut buf).unwrap();
            assert_eq!(&buf, b"world");

            client.close().await;
            assert!(matches!(
                server_task.await.unwrap(),
                Err(Error::ConnectionClosed)
            ));
        })
        .await;
    }

    #[tokio::test]
    async fn transfers_os_sockets_in_reverse_calls() {
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};

        use crate::handle::OsSocket;

        #[derive(Serialize, Deserialize)]
        struct ReverseSocketReq {
            socket: OsSocket<TcpStream>,
        }

        #[derive(Serialize, Deserialize)]
        struct ReverseSocketResp {
            socket: OsSocket<TcpStream>,
        }

        struct BidiSockets;

        impl Protocol for BidiSockets {
            type Request = ();
            type Response = ();
            type CallbackRequest = ReverseSocketReq;
            type CallbackResponse = ReverseSocketResp;
        }

        bounded(async {
            let (client_stream, server_stream) = UnixStream::pair().unwrap();
            let (caller_tx, caller_rx) = oneshot::channel();

            let server_task = tokio::spawn(async move {
                let server = builder()
                    .server_unix(server_stream)
                    .await
                    .unwrap()
                    .bind::<BidiSockets>();
                caller_tx.send(server.caller()).unwrap();
                server
                    .serve(async |context, ()| {
                        context.respond(());
                    })
                    .await
            });

            let client = builder()
                .client_unix(client_stream)
                .await
                .unwrap()
                .bind_with_handler::<BidiSockets, _, _>(|context, req| async move {
                    let mut received = req.socket.into_inner();
                    let mut buf = [0u8; 3];
                    received.read_exact(&mut buf).unwrap();
                    assert_eq!(&buf, b"req");

                    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                    let addr = listener.local_addr().unwrap();
                    let mut peer = TcpStream::connect(addr).unwrap();
                    let (accepted, _) = listener.accept().unwrap();
                    peer.write_all(b"rsp").unwrap();

                    context.respond(ReverseSocketResp {
                        socket: OsSocket::new(accepted),
                    });
                });

            let server_caller = caller_rx.await.unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let mut peer = TcpStream::connect(addr).unwrap();
            let (accepted, _) = listener.accept().unwrap();
            peer.write_all(b"req").unwrap();

            let resp = server_caller
                .call(ReverseSocketReq {
                    socket: OsSocket::new(accepted),
                })
                .await
                .unwrap()
                .into_response();

            let mut received = resp.socket.into_inner();
            let mut buf = [0u8; 3];
            received.read_exact(&mut buf).unwrap();
            assert_eq!(&buf, b"rsp");

            client.close().await;
            assert!(matches!(
                server_task.await.unwrap(),
                Err(Error::ConnectionClosed)
            ));
        })
        .await;
    }
}

#[cfg(windows)]
mod windows_handles {
    use std::{
        io::Read,
        os::windows::io::{AsHandle, FromRawHandle, OwnedHandle},
        sync::atomic::{AtomicU64, Ordering},
    };

    use serde::{Deserialize, Serialize};
    use tokio::{
        net::windows::named_pipe::{
            ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
        },
        sync::oneshot,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcessId, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    };

    use crate::{Error, Protocol, handle::OsHandle};

    use super::{bounded, builder};

    static NEXT_PIPE: AtomicU64 = AtomicU64::new(0);

    #[derive(Serialize, Deserialize)]
    struct ReverseHandleReq {
        handle: OsHandle,
    }

    #[derive(Serialize, Deserialize)]
    struct ReverseHandleResp {
        handle: OsHandle,
    }

    struct BidiHandles;

    impl Protocol for BidiHandles {
        type Request = ();
        type Response = ();
        type CallbackRequest = ReverseHandleReq;
        type CallbackResponse = ReverseHandleResp;
    }

    async fn pipe_pair() -> (NamedPipeServer, NamedPipeClient) {
        let id = NEXT_PIPE.fetch_add(1, Ordering::Relaxed);
        let name = format!(r"\\.\pipe\dolang-rpc-bidi-{}-{id}", std::process::id());
        let server = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&name)
            .unwrap();
        let client = ClientOptions::new().open(&name).unwrap();
        server.connect().await.unwrap();
        (server, client)
    }

    fn current_process_handle() -> OwnedHandle {
        let handle = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                0,
                GetCurrentProcessId(),
            )
        };
        assert!(!handle.is_null());
        unsafe { OwnedHandle::from_raw_handle(handle as _) }
    }

    #[tokio::test]
    async fn transfers_os_handles_in_reverse_calls() {
        bounded(async {
            let (client_pipe, server_pipe) = pipe_pair().await;
            let (caller_tx, caller_rx) = oneshot::channel();

            let server_task = tokio::spawn(async move {
                let server = builder()
                    .server_named_pipe_client(server_pipe)
                    .await
                    .unwrap()
                    .bind::<BidiHandles>();
                caller_tx.send(server.caller()).unwrap();
                server
                    .serve(async |context, ()| {
                        context.respond(());
                    })
                    .await
            });

            // SAFETY: this test owns and controls the connected server endpoint.
            let client = unsafe {
                builder().client_named_pipe_server(client_pipe, current_process_handle())
            }
            .await
            .unwrap()
            .bind_with_handler::<BidiHandles, _, _>(|context, req| async move {
                let mut received = std::fs::File::from(req.handle.into_inner());
                let mut byte = [0u8; 1];
                received.read_exact(&mut byte).unwrap();

                let file = std::fs::File::open(std::env::current_exe().unwrap()).unwrap();
                let _ = file.as_handle();
                context.respond(ReverseHandleResp {
                    handle: OsHandle::new(OwnedHandle::from(file)),
                });
            });

            let server_caller = caller_rx.await.unwrap();
            let file = std::fs::File::open(std::env::current_exe().unwrap()).unwrap();
            let _ = file.as_handle();
            let resp = server_caller
                .call(ReverseHandleReq {
                    handle: OsHandle::new(OwnedHandle::from(file)),
                })
                .await
                .unwrap()
                .into_response();

            let mut received = std::fs::File::from(resp.handle.into_inner());
            let mut byte = [0u8; 1];
            received.read_exact(&mut byte).unwrap();

            client.close().await;
            assert!(matches!(
                server_task.await.unwrap(),
                Err(Error::ConnectionClosed)
            ));
        })
        .await;
    }

    #[tokio::test]
    async fn transfers_os_sockets_in_reverse_calls() {
        use std::io::Write;
        use std::net::{TcpListener, TcpStream};

        use crate::handle::OsSocket;

        #[derive(Serialize, Deserialize)]
        struct ReverseSocketReq {
            socket: OsSocket<TcpStream>,
        }

        #[derive(Serialize, Deserialize)]
        struct ReverseSocketResp {
            socket: OsSocket<TcpStream>,
        }

        struct BidiSockets;

        impl Protocol for BidiSockets {
            type Request = ();
            type Response = ();
            type CallbackRequest = ReverseSocketReq;
            type CallbackResponse = ReverseSocketResp;
        }

        bounded(async {
            let (client_pipe, server_pipe) = pipe_pair().await;
            let (caller_tx, caller_rx) = oneshot::channel();

            let server_task = tokio::spawn(async move {
                let server = builder()
                    .server_named_pipe_client(server_pipe)
                    .await
                    .unwrap()
                    .bind::<BidiSockets>();
                caller_tx.send(server.caller()).unwrap();
                server
                    .serve(async |context, ()| {
                        context.respond(());
                    })
                    .await
            });

            // SAFETY: this test owns and controls the connected server endpoint.
            let client = unsafe {
                builder().client_named_pipe_server(client_pipe, current_process_handle())
            }
            .await
            .unwrap()
            .bind_with_handler::<BidiSockets, _, _>(|context, req| async move {
                let mut received = req.socket.into_inner();
                let mut buf = [0u8; 3];
                received.read_exact(&mut buf).unwrap();
                assert_eq!(&buf, b"req");

                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let addr = listener.local_addr().unwrap();
                let mut peer = TcpStream::connect(addr).unwrap();
                let (accepted, _) = listener.accept().unwrap();
                peer.write_all(b"rsp").unwrap();

                context.respond(ReverseSocketResp {
                    socket: OsSocket::new(accepted),
                });
            });

            let server_caller = caller_rx.await.unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let mut peer = TcpStream::connect(addr).unwrap();
            let (accepted, _) = listener.accept().unwrap();
            peer.write_all(b"req").unwrap();

            let resp = server_caller
                .call(ReverseSocketReq {
                    socket: OsSocket::new(accepted),
                })
                .await
                .unwrap()
                .into_response();

            let mut received = resp.socket.into_inner();
            let mut buf = [0u8; 3];
            received.read_exact(&mut buf).unwrap();
            assert_eq!(&buf, b"rsp");

            client.close().await;
            assert!(matches!(
                server_task.await.unwrap(),
                Err(Error::ConnectionClosed)
            ));
        })
        .await;
    }
}
