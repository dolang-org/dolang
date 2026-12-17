import init, { Probe, run, type Host } from '../pkg/dolang_wasm.js';
import wasmUrl from '../pkg/dolang_wasm_bg.wasm?url';
import type { Geometry } from './geometry';
import type { PageCall, RunReply, RunRequest } from './protocol';

const reply = (message: RunReply) => self.postMessage(message);
const runs = new Map<number, { controller: AbortController; probe: Probe }>();
const calls = new Map<number, { resolve: () => void; reject: (error: Error) => void }>();
let nextCall = 0;
// The output pane's size, as the page last reported it
let geometry: Geometry | undefined;

// Forwards a host call to the page; the page answers with `return`.
function forward(id: number, call: PageCall, signal: AbortSignal): Promise<void> {
  const callId = ++nextCall;
  return new Promise((resolve, reject) => {
    calls.set(callId, { resolve, reject });
    signal.addEventListener('abort', () => {
      calls.delete(callId);
      reply({ type: 'abortCall', callId });
    }, { once: true });
    reply({ type: 'call', id, callId, ...call });
  });
}

// Capabilities available in the worker are implemented here directly;
// the rest are forwarded to the page.
const host = (id: number): Host => ({
  write: (stream, data, signal) => forward(id, { method: 'write', args: [stream, data] }, signal),
  geometry: () => geometry,
});

// Empties `/tmp` of what an earlier worker's runs left there. A missing
// `/tmp`, or a file another tab's run holds open, is no error.
async function clearTemp() {
  try {
    await (await navigator.storage.getDirectory()).removeEntry('tmp', { recursive: true });
  } catch {
    // Nothing to clear, or nothing that can be
  }
}

// Serialize runs even when one yields to the browser executor.
let pending = init({ module_or_path: wasmUrl }).then(clearTemp).then(() => reply({ type: 'ready' }));
pending.catch(error => reply({ type: 'failure', message: String(error) }));
self.onmessage = (event: MessageEvent<RunRequest>) => {
  const request = event.data;
  // Cancellation, snapshots, call results and sizes bypass the queue, since
  // the run they affect is still pending in it.
  if (request.type === 'resize') {
    geometry = request.geometry;
    return;
  }
  if (request.type === 'cancel') {
    runs.get(request.id)?.controller.abort();
    return;
  }
  if (request.type === 'strands') {
    const { id } = request;
    const probe = runs.get(id)?.probe;
    (probe ? probe.snapshot() : Promise.resolve(undefined))
      .then(strands => reply({ type: 'strands', id, strands }))
      .catch(error => reply({ type: 'failure', message: String(error) }));
    return;
  }
  if (request.type === 'return') {
    const call = calls.get(request.callId);
    calls.delete(request.callId);
    if (request.error === undefined) call?.resolve();
    else call?.reject(new Error(request.error));
    return;
  }
  const { id, version, source } = request;
  geometry = request.geometry ?? geometry;
  const controller = new AbortController();
  const probe = new Probe();
  runs.set(id, { controller, probe });
  pending = pending.then(async () => {
    try {
      const value = await run(source, host(id), controller.signal, probe);
      reply({ type: 'result', id, version, value });
    } finally {
      runs.delete(id);
      probe.free();
    }
  }).catch(error => reply({ type: 'failure', message: String(error) }));
};
