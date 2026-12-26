// CodeMirror extensions for Do source: semantic token highlights, declaration
// occurrences under the cursor, and clickable inlay type hints.
import { Compartment, StateEffect, StateField } from '@codemirror/state';
import { Decoration, EditorView, WidgetType, type DecorationSet } from '@codemirror/view';
import type { InlayHint, Occurrence, TokenRange } from './protocol';

export const tokenEffect = StateEffect.define<TokenRange[]>();
export const highlights = StateField.define<DecorationSet>({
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
export const occurrenceEffect = StateEffect.define<Occurrence[]>();
const occurrenceMark = Decoration.mark({ class: 'cm-occurrence' });
const writeMark = Decoration.mark({ class: 'cm-occurrence cm-occurrence-write' });
export const occurrences = StateField.define<DecorationSet>({
  create: () => Decoration.none,
  update(value, transaction) {
    if (transaction.docChanged) value = Decoration.none;
    for (const effect of transaction.effects) {
      if (effect.is(occurrenceEffect)) {
        value = Decoration.set(
          effect.value.map(span => (span.write ? writeMark : occurrenceMark).range(span.from, span.to)),
          true,
        );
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

export const hintEffect = StateEffect.define<InlayHint[]>();
// Kept whether or not they're shown, so showing them needs no new check
export const inlayHints = StateField.define<DecorationSet>({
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

export const showHints = new Compartment();
export const hintsShown = (on: boolean) => on ? EditorView.decorations.from(inlayHints) : [];
