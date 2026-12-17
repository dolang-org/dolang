import { Compartment, EditorState, StateEffect, StateField } from '@codemirror/state';
import {
  Decoration, EditorView, highlightActiveLine, highlightActiveLineGutter, hoverTooltip, keymap, lineNumbers, WidgetType,
  type DecorationSet, type Tooltip,
} from '@codemirror/view';
import { defaultKeymap, history, historyKeymap, indentWithTab, isolateHistory } from '@codemirror/commands';
import { bracketMatching } from '@codemirror/language';
import { closeBrackets, closeBracketsKeymap } from '@codemirror/autocomplete';
import { highlightSelectionMatches, search, searchKeymap } from '@codemirror/search';
import { AnsiUp } from 'ansi_up';
import type {
  AnalysisReply, AnalysisRequest, Diagnostic, HoverTip, InlayHint, PageCall, RunReply, RunRequest, Occurrence, Stream,
  TokenRange,
} from './protocol';
import { exampleGroups, examples, exampleSlugs, exampleTitles } from './examples';
import { decodeSource, encodeSource } from './share';
import { loadDraft, saveDraft, store, stored } from './drafts';
import { doIndentation } from './indent';
import { layout, tabs } from './layout';
import { problems } from './problems';
import { files } from './files';
import { strands } from './strands';
import { help } from './help';
import { picker } from './picker';
import { backtrace } from './trace';
import { measure, watch, type Geometry } from './geometry';
import './style.css';

const element = <T extends HTMLElement>(id: string) => document.getElementById(id) as T;
const runButton = element<HTMLButtonElement>('run');
const shareButton = element<HTMLButtonElement>('share');
const copyButton = element<HTMLButtonElement>('copy-output');
const summary = element('run-summary');
const showResults = layout(element('workspace'), element('divider'), element<HTMLButtonElement>('toggle-output'));
// The Files tab lists the file system only once it's first shown.
const fileTree = files({
  tree: element('files'), error: element('files-error'), note: element('files-note'), status: element('files-status'),
  input: element<HTMLInputElement>('files-input'), upload: element<HTMLButtonElement>('files-upload'),
  newFolder: element<HTMLButtonElement>('files-new-folder'), download: element<HTMLButtonElement>('files-download'),
  remove: element<HTMLButtonElement>('files-delete'), refresh: element<HTMLButtonElement>('files-refresh'),
});
const selectTab = tabs(element('execution').querySelector('[role=tablist]')!, id => {
  element('output-actions').hidden = id !== 'output-tab';
  element('files-actions').hidden = id !== 'files-tab';
  if (id === 'files-tab') void fileTree.refresh();
  pollStrands();
});
const problemList = problems(element('problems'), element('problems-count'), new URL('../api/', document.baseURI));
const trace = backtrace(element('backtrace'));
const strandTree = strands(element('strands'), element('strands-note'), trace);
const tokenEffect = StateEffect.define<TokenRange[]>();
const highlights = StateField.define<DecorationSet>({
  create: () => Decoration.none,
  update(value, transaction) {
    value = value.map(transaction.changes);
    for (const effect of transaction.effects) {
      if (effect.is(tokenEffect)) {
        value = Decoration.set(effect.value.map(token =>
          Decoration.mark({ class: `token-${token.kind}` }).range(token.from, token.to)), true);
      }
    }
    return value;
  },
  provide: field => EditorView.decorations.from(field),
});

// The names of the declaration under the cursor
const occurrenceEffect = StateEffect.define<Occurrence[]>();
const occurrenceMark = Decoration.mark({ class: 'cm-occurrence' });
const writeMark = Decoration.mark({ class: 'cm-occurrence cm-occurrence-write' });
const occurrences = StateField.define<DecorationSet>({
  create: () => Decoration.none,
  update(value, transaction) {
    if (transaction.docChanged) value = Decoration.none;
    for (const effect of transaction.effects) {
      if (effect.is(occurrenceEffect)) {
        value = Decoration.set(effect.value.map(span => (span.write ? writeMark : occurrenceMark).range(span.from, span.to)), true);
      }
    }
    return value;
  },
  provide: field => EditorView.decorations.from(field),
});
// The checked types of the latest check's unannotated bindings, after their
// names. Clicking one that can be written inserts it as the annotation.
class HintWidget extends WidgetType {
  constructor(readonly hint: InlayHint) { super(); }
  override eq(other: HintWidget) {
    const [a, b] = [this.hint, other.hint];
    return a.at === b.at && a.label === b.label && a.edit === b.edit && a.tooltip === b.tooltip;
  }
  override toDOM(view: EditorView) {
    const { at, label, tooltip, edit } = this.hint;
    const dom = document.createElement('span');
    dom.className = edit === undefined ? 'cm-inlay-hint' : 'cm-inlay-hint cm-inlay-hint-edit';
    dom.textContent = label;
    const type = tooltip ?? label.replace(/^ ?@ ?/, '');
    dom.title = edit === undefined ? type : `${type}\nClick to insert`;
    if (edit !== undefined) {
      dom.onmousedown = event => {
        if (event.button !== 0) return;
        event.preventDefault();
        view.dispatch({ changes: { from: at, insert: edit } });
      };
    }
    return dom;
  }
  override ignoreEvent() { return true; }
}
const hintEffect = StateEffect.define<InlayHint[]>();
// Kept whether or not they're shown, so showing them needs no new check
const inlayHints = StateField.define<DecorationSet>({
  create: () => Decoration.none,
  update(value, transaction) {
    // An edit leaves them for a source no longer there, as the LSP's are
    if (transaction.docChanged) value = Decoration.none;
    for (const effect of transaction.effects) {
      if (effect.is(hintEffect)) {
        value = Decoration.set(effect.value.map(hint =>
          Decoration.widget({ widget: new HintWidget(hint), side: 1 }).range(hint.at)), true);
      }
    }
    return value;
  },
});
const showHints = new Compartment();
const hintsShown = (on: boolean) => on ? EditorView.decorations.from(inlayHints) : [];
const hintToggle = element<HTMLButtonElement>('type-hints');
const hintsOn = () => hintToggle.getAttribute('aria-pressed') === 'true';
hintToggle.setAttribute('aria-pressed', String(stored('hints') !== false));
hintToggle.onclick = () => {
  hintToggle.setAttribute('aria-pressed', String(!hintsOn()));
  store('hints', hintsOn());
  view.dispatch({ effects: showHints.reconfigure(hintsShown(hintsOn())) });
};

// How long the cursor must rest before its name's occurrences are marked.
// Longer than the analysis delay, so typing doesn't analyze early.
const occurrenceDelayMs = 250;

// How long a canceled run may take to unwind before its worker is replaced.
const stopGraceMs = 1000;
// How often the Strands tab asks for a snapshot, after the last one arrived
const strandPollMs = 250;
// How long a snapshot may take before the tree is marked stale
const strandStaleMs = 1000;

// A worker and its generation; replies from replaced workers are ignored.
interface Slot { worker?: Worker; generation: number; ready: boolean }
const analysis: Slot = { generation: 0, ready: false };
const runner: Slot = { generation: 0, ready: false };

let version = 0;
let requestId = 0;
let latestAnalysis = 0;
let analysisVersion: number | undefined;
// The compiler diagnostics of the latest analysis, which its type diagnostics join.
let compileDiagnostics: Diagnostic[] = [];
// The source version whose analysis made the analysis worker fail.
let failedAnalysis: number | undefined;
// Hover requests awaiting the analysis worker, by request id.
const hovers = new Map<number, (tip: HoverTip | undefined) => void>();
let activeRun: number | undefined;
// When the active run started, by `performance.now()`
let runStart = 0;
let stopping = false;
let stopTimer: ReturnType<typeof setTimeout> | undefined;
// Whether a snapshot request awaits its reply, and the timers for the next one
// and for marking the tree stale
let strandsPending = false;
let strandTimer: ReturnType<typeof setTimeout> | undefined;
let staleTimer: ReturnType<typeof setTimeout> | undefined;
let outputVersion: number | undefined;
let timer: ReturnType<typeof setTimeout>;
let occurrenceTimer: ReturnType<typeof setTimeout> | undefined;
let latestOccurrences = 0;
let view: EditorView;
// Output decoders for the active run, one pair per stream. Each keeps state
// across writes, which may end partway through a character or escape sequence.
type Decoder = { text: TextDecoder; ansi: AnsiUp };
const streams: Stream[] = ['console', 'stdout', 'stderr'];
let decoders = newDecoders();
// The output pane's size in cells, which a run's console reports
let consoleSize: Geometry | undefined;
watch(element('output'), geometry => {
  consoleSize = geometry;
  postRun({ type: 'resize', geometry });
});

function newDecoders(): Record<Stream, Decoder> {
  const decoder = () => {
    const ansi = new AnsiUp();
    ansi.use_classes = true;
    return { text: new TextDecoder(), ansi };
  };
  return { console: decoder(), stdout: decoder(), stderr: decoder() };
}

const blankLabel = 'Blank';
// How long edits must settle before the draft is saved.
const draftDelayMs = 500;
// The text last loaded into the editor and the example label it came with;
// replacing anything else asks first.
let loadedDoc = '';
let label = blankLabel;
// Whether the buffer changed since the draft was last saved. A shared link
// leaves the draft alone until it's edited.
let unsaved = false;
let draftTimer: ReturnType<typeof setTimeout> | undefined;

function flushDraft() {
  clearTimeout(draftTimer);
  if (!unsaved) return;
  unsaved = false;
  saveDraft({ doc: view.state.doc.toString(), label });
}

const exampleText = (label: string) => label === blankLabel ? '' : examples[label];

// The editor's first text, its example label, and the text that counts as
// unedited. A restored draft counts as edited unless it matches its example.
async function initialSource(): Promise<{ doc: string, label: string, loaded: string }> {
  const params = new URLSearchParams(location.search);
  const slug = params.get('example');
  if (slug !== null) {
    if (Object.hasOwn(exampleTitles, slug)) {
      const title = exampleTitles[slug];
      return { doc: examples[title], label: title, loaded: examples[title] };
    }
    console.warn(`No example "${slug}"; loading default example instead.`);
  }
  const shared = params.get('src');
  if (shared) {
    try {
      const doc = await decodeSource(shared);
      return { doc, label: blankLabel, loaded: doc };
    } catch {
      console.warn('Could not decode shared source from URL; loading default example instead.');
    }
  }
  const draft = loadDraft();
  if (draft) {
    const label = Object.hasOwn(examples, draft.label) ? draft.label : blankLabel;
    return { doc: draft.doc, label, loaded: exampleText(label) };
  }
  return { doc: examples['Hello, Do'], label: 'Hello, Do', loaded: examples['Hello, Do'] };
}

// One button runs, and stops the run in progress
function controls() {
  const running = activeRun !== undefined;
  runButton.classList.toggle('running', running);
  runButton.disabled = running ? stopping : !runner.ready;
  // A script's open files are locked until its run ends.
  fileTree.setRunning(running);
}
// Asks for a snapshot of the active run's strands, while the Strands tab is
// shown and no earlier request is pending.
function pollStrands() {
  clearTimeout(strandTimer);
  if (strandsPending || activeRun === undefined || document.hidden || element('strands-panel').hidden) return;
  strandsPending = true;
  postRun({ type: 'strands', id: activeRun });
  staleTimer = setTimeout(() => strandTree.setStale(true), strandStaleMs);
}
// Forgets a pending snapshot request, whose worker is gone.
function dropStrandRequest() {
  strandsPending = false;
  clearTimeout(strandTimer);
  clearTimeout(staleTimer);
}
function showSnapshot() {
  element('snapshot').textContent = outputVersion !== undefined && outputVersion !== version ? '(earlier source)' : '';
}
function postAnalysis(message: AnalysisRequest) {
  analysis.worker?.postMessage(message);
}
function postRun(message: RunRequest) {
  runner.worker?.postMessage(message);
}
function requestAnalysis() {
  clearTimeout(timer);
  if (!analysis.ready || version === failedAnalysis) return;
  latestAnalysis = ++requestId;
  analysisVersion = version;
  postAnalysis({ type: 'analyze', id: latestAnalysis, version, source: view.state.doc.toString() });
}
function scheduleAnalysis() {
  clearTimeout(timer);
  timer = setTimeout(requestAnalysis, 200);
}
// Marks the names of the declaration at the cursor once it rests, analyzing
// the current version first if needed. A selection marks none.
function scheduleOccurrences() {
  clearTimeout(occurrenceTimer);
  latestOccurrences = 0;
  const { main } = view.state.selection;
  if (!main.empty) {
    view.dispatch({ effects: occurrenceEffect.of([]) });
    return;
  }
  occurrenceTimer = setTimeout(() => {
    if (!analysis.ready || version === failedAnalysis) return;
    if (analysisVersion !== version) requestAnalysis();
    latestOccurrences = ++requestId;
    postAnalysis({ type: 'occurrences', id: latestOccurrences, version, pos: view.state.selection.main.head });
  }, occurrenceDelayMs);
}
// Gives up on pending hovers, whose answers would be for replaced text.
function dropHovers() {
  for (const resolve of hovers.values()) resolve(undefined);
  hovers.clear();
}
// Asks the analysis worker what hover shows at `pos`, analyzing the current
// version first if its analysis is still waiting for edits to settle.
function hover(pos: number): Promise<Tooltip | null> {
  if (!analysis.ready || version === failedAnalysis) return Promise.resolve(null);
  if (analysisVersion !== version) requestAnalysis();
  const id = ++requestId;
  const tip = new Promise<HoverTip | undefined>(resolve => hovers.set(id, resolve));
  postAnalysis({ type: 'hover', id, version, pos });
  return tip.then(tip => tip ? {
    pos: tip.from,
    end: tip.to,
    create() {
      const dom = document.createElement('div');
      dom.className = 'hover';
      dom.innerHTML = tip.html;
      return { dom };
    },
  } : null);
}
function setError(message: string) {
  element('error').textContent = message;
  element('error-section').hidden = !message;
}
// Renders a stream's output, or what its decoder holds back when `data` is
// absent; ansi_up escapes HTML and turns SGR styling into spans.
function appendOutput(stream: Stream, data?: Uint8Array) {
  const { text, ansi } = decoders[stream];
  const decoded = data ? text.decode(data, { stream: true }) : text.decode();
  if (decoded) element('output').insertAdjacentHTML('beforeend', ansi.ansi_to_html(decoded));
}
// Performs a host call forwarded by the worker for run `id`.
function hostCall(id: number, call: PageCall) {
  switch (call.method) {
    case 'write':
      if (id === activeRun) appendOutput(...call.args);
      break;
  }
}
// Says below the output how the run ended and how long it took.
function summarize(outcome: 'finished' | 'raised' | 'cancelled' | 'exited', note = '', status = 0) {
  const ms = performance.now() - runStart;
  const took = ms < 1000 ? `${Math.round(ms)} ms` : `${(ms / 1000).toFixed(2)} s`;
  const text = {
    finished: `Finished in ${took}`, raised: `Raised an error after ${took}`, cancelled: `Cancelled after ${took}`,
    exited: `Exited with status ${status} after ${took}`,
  };
  summary.textContent = text[outcome] + note;
  // A failing status reads as an error
  summary.className = outcome === 'exited' ? (status === 0 ? 'finished' : 'raised') : outcome;
}
// Shows the latest flash of `label` on `button`, as for a copy.
function flash(button: HTMLButtonElement, label: string) {
  const original = button.dataset.label ?? button.textContent ?? '';
  button.dataset.label = original;
  button.textContent = label;
  setTimeout(() => { button.textContent = original; delete button.dataset.label; }, 1500);
}
function endStop() {
  clearTimeout(stopTimer);
  stopping = false;
}
// Replaces `slot`'s worker with `worker`. `crash` handles a failure after the
// worker is ready; a failure while loading stops the playground.
function start<R extends AnalysisReply | RunReply>(slot: Slot, worker: Worker, handlers: {
  ready: () => void;
  crash: (message: string) => void;
  reply: (reply: R) => void;
}) {
  slot.worker?.terminate();
  const generation = ++slot.generation;
  slot.ready = false;
  slot.worker = worker;
  const fail = (message: string) => {
    if (slot.ready) handlers.crash(message);
    else failLoad(message);
  };
  worker.onmessage = (event: MessageEvent<R>) => {
    if (generation !== slot.generation) return;
    const reply = event.data;
    if (reply.type === 'ready') {
      slot.ready = true;
      handlers.ready();
    } else if (reply.type === 'failure') {
      fail(reply.message);
    } else {
      handlers.reply(reply);
    }
  };
  worker.onerror = event => {
    if (generation !== slot.generation) return;
    event.preventDefault();
    fail(event.message);
  };
}
function failLoad(message: string) {
  setError(`Could not load playground. Reload to retry.\n${message}`);
  showResults();
  dropHovers();
  clearTimeout(timer);
  for (const slot of [analysis, runner]) {
    slot.worker?.terminate();
    slot.generation++;
    slot.ready = false;
  }
  activeRun = undefined;
  endStop();
  controls();
}
function startAnalysisWorker() {
  dropHovers();
  start<AnalysisReply>(analysis, new Worker(new URL('./analysis-worker.ts', import.meta.url), { type: 'module' }), {
    ready: requestAnalysis,
    crash(message) {
      setError(message);
      // Wait for an edit rather than failing on the same source again.
      failedAnalysis = analysisVersion;
      startAnalysisWorker();
    },
    reply(reply) {
      if (reply.type === 'hover') {
        hovers.get(reply.id)?.(reply.version === version ? reply.value : undefined);
        hovers.delete(reply.id);
        return;
      }
      if (reply.type === 'occurrences') {
        if (reply.id === latestOccurrences && reply.version === version) {
          view.dispatch({ effects: occurrenceEffect.of(reply.spans) });
        }
        return;
      }
      if (reply.type !== 'analysis' && reply.type !== 'checked') return;
      if (reply.version !== version || reply.id !== latestAnalysis) return;
      if (reply.type === 'analysis') {
        view.dispatch({ effects: tokenEffect.of(reply.value.tokens) });
        compileDiagnostics = reply.value.diagnostics;
        problemList.show(compileDiagnostics);
      } else {
        problemList.show([...compileDiagnostics, ...reply.diagnostics]);
        view.dispatch({ effects: hintEffect.of(reply.hints) });
        element('problems').dataset.checked = '';
      }
    },
  });
  postAnalysis({ type: 'docs', url: new URL('docs/', document.baseURI).href });
}
function replaceRunWorker() {
  endStop();
  activeRun = undefined;
  dropStrandRequest();
  start<RunReply>(runner, new Worker(new URL('./run-worker.ts', import.meta.url), { type: 'module' }), {
    ready() {
      controls();
    },
    crash(message) {
      setError(message);
      strandTree.clear();
      replaceRunWorker();
    },
    reply(reply) {
      if (reply.type === 'call') {
        try {
          hostCall(reply.id, reply);
          postRun({ type: 'return', callId: reply.callId });
        } catch (error) {
          postRun({ type: 'return', callId: reply.callId, error: String(error) });
        }
      } else if (reply.type === 'abortCall') {
        // Page calls complete synchronously, so there is nothing to abort.
      } else if (reply.type === 'strands') {
        dropStrandRequest();
        // One for a run that has since ended can only hold up the next run's
        if (reply.id !== activeRun) {
          pollStrands();
          return;
        }
        if (reply.strands) strandTree.show(reply.strands);
        strandTimer = setTimeout(pollStrands, strandPollMs);
      } else if (reply.type === 'result' && reply.id === activeRun) {
        for (const stream of streams) appendOutput(stream);
        endStop();
        activeRun = undefined;
        outputVersion = reply.version;
        clearTimeout(staleTimer);
        strandTree.clear();
        const error = reply.value.error;
        setError(error?.message ?? '');
        if (error) trace.show(error);
        const { canceled, exit } = reply.value;
        const failed = error !== undefined || (exit ?? 0) !== 0;
        if (exit !== undefined) summarize('exited', '', exit);
        else summarize(canceled ? 'cancelled' : error ? 'raised' : 'finished');
        showSnapshot();
        controls();
      }
    },
  });
  controls();
}
function startRun() {
  if (!runner.ready || activeRun !== undefined) return;
  element('output').textContent = '';
  summary.textContent = '';
  decoders = newDecoders();
  setError('');
  trace.clear();
  trace.started();
  strandTree.clear();
  outputVersion = version;
  showSnapshot();
  showResults();
  // Strands stays up, to catch what the run does early
  if (element('strands-tab').getAttribute('aria-selected') !== 'true') selectTab('output-tab');
  // The pane may have just been shown, before an observer could see it
  consoleSize = measure(element('output')) ?? consoleSize;
  activeRun = ++requestId;
  runStart = performance.now();
  postRun({ type: 'run', id: activeRun, version, source: view.state.doc.toString(), geometry: consoleSize });
  controls();
  pollStrands();
}
function stopRun() {
  if (activeRun === undefined || stopping) return;
  stopping = true;
  postRun({ type: 'cancel', id: activeRun });
  controls();
  // Do code observes cancellation within a bounded amount of work, but native
  // work that never checks for it can't be stopped short of replacing the worker.
  stopTimer = setTimeout(() => {
    setError('Stopped. The run did not respond to cancellation.');
    summarize('cancelled', ', restarting');
    strandTree.stopped();
    replaceRunWorker();
  }, stopGraceMs);
}
runButton.onclick = () => activeRun === undefined ? startRun() : stopRun();
shareButton.onclick = async () => {
  try {
    // An unedited example is shared by name, so the link stays short and
    // follows later changes to the example.
    const doc = view.state.doc.toString();
    const query = label !== blankLabel && doc === loadedDoc
      ? `example=${exampleSlugs[label]}`
      : `src=${await encodeSource(doc)}`;
    const url = `${location.origin}${location.pathname}?${query}`;
    window.history.replaceState(null, '', url);
    await navigator.clipboard.writeText(url);
    flash(shareButton, 'Copied!');
  } catch (err) {
    setError(`Could not create share link: ${err instanceof Error ? err.message : String(err)}`);
  }
};
element('clear-output').onclick = () => {
  element('output').textContent = '';
  summary.textContent = '';
  setError('');
  trace.clear();
  outputVersion = undefined;
  showSnapshot();
};
copyButton.onclick = async () => {
  const error = element('error').textContent;
  try {
    await navigator.clipboard.writeText(element('output').textContent + (error ? `${error}\n${trace.text()}` : ''));
    flash(copyButton, 'Copied!');
  } catch (err) {
    setError(`Could not copy output: ${err instanceof Error ? err.message : String(err)}`);
  }
};
help(element<HTMLButtonElement>('help'), element<HTMLDialogElement>('help-dialog'), new URL('docs/', document.baseURI));
// Loads example `name`, asking first if that would replace edits. Choosing
// the current one again restores it, and undo brings the edits back.
function choose(name: string): boolean {
  if (view.state.doc.toString() !== loadedDoc && !confirm('Replace your edits with this example?')) return false;
  label = name;
  loadedDoc = exampleText(label);
  element('example-name').textContent = label;
  view.dispatch({ changes: { from: 0, to: view.state.doc.length, insert: loadedDoc }, annotations: isolateHistory.of('full') });
  view.focus();
  return true;
}
const markExample = picker({ pane: element('examples'), list: element('example-list'),
  toggle: element<HTMLButtonElement>('example-title') }, blankLabel, exampleGroups, choose);
addEventListener('pagehide', () => { if (view) flushDraft(); });
document.addEventListener('visibilitychange', pollStrands);

async function init() {
  const initial = await initialSource();
  const { doc } = initial;
  label = initial.label;
  loadedDoc = initial.loaded;
  view = new EditorView({
    parent: element('editor'),
    state: EditorState.create({
      doc,
      extensions: [lineNumbers(), history(), highlights, occurrences, inlayHints, showHints.of(hintsShown(hintsOn())),
        EditorView.lineWrapping, doIndentation(),
        highlightActiveLine(), highlightActiveLineGutter(), highlightSelectionMatches(), bracketMatching(),
        closeBrackets(), EditorState.languageData.of(() => [{ closeBrackets: { brackets: ['(', '[', '{', '"'] } }]),
        search({ top: true }),
        hoverTooltip((_, pos) => hover(pos), { hideOnChange: true }), problemList.extension, trace.extension,
        EditorView.theme({
          '.cm-gutters': { backgroundColor: '#1d202d', color: '#7f88a4', border: 'none' },
          '.cm-content': { padding: '1rem 0' },
        }, { dark: true }),
        EditorView.contentAttributes.of({ 'aria-label': 'Do source', spellcheck: 'false' }),
        keymap.of([{ key: 'Mod-Enter', run: () => { startRun(); return true; } }, ...closeBracketsKeymap, ...searchKeymap,
          ...defaultKeymap, ...historyKeymap, indentWithTab]),
        EditorView.updateListener.of(update => {
          if (update.docChanged) {
            version++;
            dropHovers();
            problemList.stale();
            delete element('problems').dataset.checked;
            showSnapshot();
            scheduleAnalysis();
            unsaved = true;
            clearTimeout(draftTimer);
            draftTimer = setTimeout(flushDraft, draftDelayMs);
          }
          if (update.docChanged || update.selectionSet) scheduleOccurrences();
        }),
      ],
    }),
  });
  // Lets tests edit through CodeMirror; DOM selection races its focus handling.
  problemList.attach(view);
  trace.attach(view);
  (window as { playground?: { view: EditorView } }).playground = { view };
  markExample(label);
  element('example-name').textContent = label;
  shareButton.disabled = false;
  startAnalysisWorker();
  replaceRunWorker();
}
init();
