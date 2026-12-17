// The module the playground ships, loaded in Node for specs without a page.
import { readFileSync } from 'node:fs';
import { Analyzed, initSync, Probe, run, type Host } from '../pkg/dolang_wasm.js';
import type { Diagnostic, Hover, Occurrence, RunResult, TokenRange } from '../src/protocol';
import type { Geometry } from '../src/geometry';

initSync({ module: readFileSync(new URL('../pkg/dolang_wasm_bg.wasm', import.meta.url)) });

/** A host recording what it's written, each stream but the console's labeled with its name */
export interface Recording extends Host {
  chunks: string[];
  /** What `geometry` answers */
  size?: Geometry;
}

export function recordingHost(): Recording {
  const decoders = new Map<string, TextDecoder>();
  return {
    chunks: [],
    write(stream, data) {
      let decoder = decoders.get(stream);
      if (!decoder) decoders.set(stream, decoder = new TextDecoder());
      const text = decoder.decode(data, { stream: true });
      this.chunks.push(stream === 'console' ? text : `${stream}: ${text}`);
    },
    geometry() {
      return this.size;
    },
  };
}

/** Runs `source`, returning its result and the output `host` recorded */
export async function runSource(
  source: string,
  host: Host & { chunks: string[] } = recordingHost(),
  signal = new AbortController().signal,
  probe = new Probe(),
): Promise<{ result: RunResult; output: string }> {
  const result: RunResult = await run(source, host, signal, probe);
  return { result, output: host.chunks.join('') };
}

/** A signal that aborts after `ms` */
export function abortAfter(ms: number): AbortSignal {
  const controller = new AbortController();
  setTimeout(() => controller.abort(), ms);
  return controller.signal;
}

/** A source analyzed as the analysis worker does, typed as the page reads it */
export class Analysis {
  readonly #analyzed: Analyzed;

  constructor(source: string) {
    this.#analyzed = new Analyzed(source);
  }

  tokens(): TokenRange[] {
    return this.#analyzed.tokens();
  }

  diagnostics(): Diagnostic[] {
    return this.#analyzed.diagnostics();
  }

  check(): Diagnostic[] {
    return this.#analyzed.check();
  }

  occurrences(pos: number): Occurrence[] {
    return this.#analyzed.occurrences(pos);
  }

  hover(from: number, to = from): Hover | undefined {
    return this.#analyzed.hover(from, to);
  }
}

/** `source`, analyzed and checked */
export function checked(source: string): Analysis {
  const analysis = new Analysis(source);
  analysis.check();
  return analysis;
}
