use std::{
    future::Future,
    io,
    pin::Pin,
    task::{Context, Poll, ready},
};

use js_sys::{Function, Object as JsObject, Promise, Reflect, Uint8Array};
use tokio::io::AsyncWrite;
use wasm_bindgen::{JsCast, prelude::*};
use wasm_bindgen_futures::JsFuture;

#[wasm_bindgen(typescript_custom_section)]
const HOST: &str = r#"
/**
 * Capabilities supplied to a run. Methods may return a `Promise`. `signal`
 * aborts when the VM abandons the call before it settles.
 */
export interface Host {
  /**
   * Receives output for `stream`. The console's is UTF-8 with ANSI SGR
   * styling; `shell.stdout` and `shell.stderr` carry whatever bytes the script
   * writes. A write may end partway through a character or escape sequence,
   * which the next write to the same stream continues.
   */
  write(stream: Stream, data: Uint8Array, signal: AbortSignal): void | Promise<void>;
  /**
   * The console's size in character cells, or `undefined` if it has none.
   * Called whenever a script asks, so it should answer from what it already
   * knows.
   */
  geometry(): { rows: number; cols: number } | undefined;
}

/** An output stream: the console, `shell.stdout` or `shell.stderr`. */
export type Stream = 'console' | 'stdout' | 'stderr';
"#;

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(typescript_type = "Host")]
    pub type Host;

    #[wasm_bindgen(method, catch)]
    fn write(
        this: &Host,
        stream: &str,
        data: &Uint8Array,
        signal: &AbortSignal,
    ) -> std::result::Result<JsValue, JsValue>;

    #[wasm_bindgen(method, catch, js_name = geometry)]
    fn geometry_value(this: &Host) -> std::result::Result<JsValue, JsValue>;

    #[wasm_bindgen(typescript_type = "AbortSignal")]
    pub type AbortSignal;

    #[wasm_bindgen(method, getter)]
    fn aborted(this: &AbortSignal) -> bool;

    #[wasm_bindgen(method, js_name = addEventListener)]
    fn add_event_listener(this: &AbortSignal, kind: &str, listener: &Function, options: &JsObject);

    type AbortController;

    #[wasm_bindgen(constructor)]
    fn new() -> AbortController;

    #[wasm_bindgen(method, getter)]
    fn signal(this: &AbortController) -> AbortSignal;

    #[wasm_bindgen(method)]
    fn abort(this: &AbortController);

    type MessageChannel;

    #[wasm_bindgen(constructor)]
    fn new() -> MessageChannel;

    #[wasm_bindgen(method, getter)]
    fn port1(this: &MessageChannel) -> MessagePort;

    #[wasm_bindgen(method, getter)]
    fn port2(this: &MessageChannel) -> MessagePort;

    type MessagePort;

    #[wasm_bindgen(method, setter)]
    fn set_onmessage(this: &MessagePort, handler: &Function);

    #[wasm_bindgen(method, js_name = postMessage)]
    fn post_message(this: &MessagePort, message: &JsValue);

    /// `performance.now()`: milliseconds since the worker started.
    #[wasm_bindgen(js_namespace = performance, js_name = now)]
    pub(crate) fn now() -> f64;
}

/// Aborts an upcall's signal unless the call settled first.
struct AbortOnDrop(Option<AbortController>);

impl AbortOnDrop {
    fn disarm(mut self) {
        self.0 = None;
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(controller) = self.0.take() {
            controller.abort();
        }
    }
}

impl Host {
    /// The console's `(rows, cols)`, or `None` if the host gives no size or
    /// one that isn't a positive count of cells.
    pub(crate) fn geometry(&self) -> Option<(u16, u16)> {
        let size = self.geometry_value().ok()?;
        if !size.is_object() {
            return None;
        }
        let cells = |key: &str| {
            let n = Reflect::get(&size, &key.into()).ok()?.as_f64()?;
            (n >= 1.0).then(|| n.min(f64::from(u16::MAX)) as u16)
        };
        Some((cells("rows")?, cells("cols")?))
    }
}

fn js_error(error: JsValue) -> io::Error {
    let message = match error.dyn_ref::<js_sys::Error>() {
        Some(error) => String::from(error.message()),
        None => error.as_string().unwrap_or_else(|| format!("{error:?}")),
    };
    io::Error::other(message)
}

/// An output stream as the host's `write` names it.
#[derive(Clone, Copy)]
pub(crate) enum Stream {
    Console,
    Stdout,
    Stderr,
}

impl Stream {
    fn name(self) -> &'static str {
        match self {
            Self::Console => "console",
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
        }
    }
}

/// One of the shell's output streams: its output goes to the host's `write`,
/// which renders it on the page.
///
/// A write completes, taking all of its bytes, once the host's call settles.
/// A write abandoned before then leaves its call in flight: the next write
/// continues it if it offers the same bytes, as a retried write does, and
/// otherwise aborts it and starts its own. Dropping the writer aborts any call
/// still in flight.
pub(crate) struct HostWriter {
    host: Host,
    stream: Stream,
    pending: Option<Pending>,
}

#[cfg(target_feature = "atomics")]
compile_error!("`HostWriter` assumes single-threaded WebAssembly");

// SAFETY: `shell.stdout` and `shell.stderr` need `Send` writers, which
// JavaScript values are not, because they belong to the thread that made them.
// Without `atomics` (enforced above) WebAssembly has one thread, so nothing
// can cross one; on other targets wasm-bindgen's imports panic, so no
// JavaScript value is ever live.
unsafe impl Send for HostWriter {}

struct Pending {
    data: Vec<u8>,
    call: JsFuture,
    guard: AbortOnDrop,
}

impl HostWriter {
    pub(crate) fn new(host: Host, stream: Stream) -> Self {
        Self {
            host,
            stream,
            pending: None,
        }
    }

    fn poll_pending(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let Some(pending) = &mut self.pending else {
            return Poll::Ready(Ok(()));
        };
        let result = ready!(Pin::new(&mut pending.call).poll(cx));
        let pending = self.pending.take().unwrap();
        pending.guard.disarm();
        Poll::Ready(result.map(drop).map_err(js_error))
    }
}

impl AsyncWrite for HostWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if this
            .pending
            .as_ref()
            .is_some_and(|pending| pending.data != buf)
        {
            // Its write was abandoned.
            this.pending = None;
        }
        if this.pending.is_none() {
            let controller = AbortController::new();
            let signal = controller.signal();
            let guard = AbortOnDrop(Some(controller));
            // A copy, not a view of Wasm memory, which the host may keep past
            // the call.
            let call = match this
                .host
                .write(this.stream.name(), &Uint8Array::from(buf), &signal)
            {
                Ok(value) => JsFuture::from(Promise::resolve(&value)),
                Err(error) => {
                    guard.disarm();
                    return Poll::Ready(Err(js_error(error)));
                }
            };
            this.pending = Some(Pending {
                data: buf.to_vec(),
                call,
                guard,
            });
        }
        this.poll_pending(cx).map_ok(|()| buf.len())
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.get_mut().poll_pending(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.get_mut().poll_pending(cx)
    }
}

/// Resolves in a later macrotask, once the event loop has run the tasks queued
/// before it, such as a worker's incoming messages. A `MessageChannel` round-trip
/// does this without the clamping of nested zero-delay timers.
pub(crate) fn macrotask() -> JsFuture {
    JsFuture::from(Promise::new(&mut |resolve, _| {
        let channel = MessageChannel::new();
        channel.port1().set_onmessage(&resolve);
        channel.port2().post_message(&JsValue::UNDEFINED);
    }))
}

/// Resolves once `signal` aborts.
pub(crate) fn aborted(signal: &AbortSignal) -> JsFuture {
    JsFuture::from(Promise::new(&mut |resolve, _| {
        if signal.aborted() {
            let _ = resolve.call0(&JsValue::UNDEFINED);
        } else {
            let options = JsObject::new();
            let _ = Reflect::set(&options, &"once".into(), &JsValue::TRUE);
            signal.add_event_listener("abort", &resolve, &options);
        }
    }))
}
