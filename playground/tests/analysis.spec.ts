// Analysis through the module the playground ships, without a page:
// highlighting, checks, occurrences and hover. Offsets are UTF-16, as JS
// strings index.
import { readFileSync } from 'node:fs';
import { expect, test } from '@playwright/test';
import type { Declaration, Hover } from '../src/protocol';
import { Analysis, checked } from './wasm';

const kinds = (source: string) => new Set(new Analysis(source).tokens().map(token => token.kind));

/** The bundled items `hover` names, as `[module, item, overload]` */
function bundled(hover: Hover | undefined) {
  return hover?.declarations.map(declaration => {
    if (declaration.kind !== 'bundled') throw new Error(`not bundled: ${JSON.stringify(declaration)}`);
    return [declaration.module, declaration.item, declaration.overload];
  });
}

/** The local declaration `hover` names, the only one */
function local(hover: Hover | undefined): Extract<Declaration, { kind: 'local' }> {
  const [declaration, ...rest] = hover?.declarations ?? [];
  if (declaration?.kind !== 'local' || rest.length) throw new Error(`not one local: ${JSON.stringify(hover)}`);
  return declaration;
}

test('tokens are UTF-16 ranges, through Unicode and recovery', () => {
  const source = 'echo "é é 😀"\nlet x = 42\nlet =';
  const analysis = new Analysis(source);
  expect(analysis.diagnostics()).not.toEqual([]);
  const tokens = analysis.tokens();
  const number = tokens.find(token => token.kind === 'number');
  const at = source.indexOf('42');
  expect(number).toMatchObject({ from: at, to: at + 2 });
  for (const token of tokens) {
    expect(token.from).toBeLessThan(token.to);
    expect(token.to).toBeLessThanOrEqual(source.length);
  }
});

test('names are highlighted as the compiler resolves them', () => {
  const found = kinds('class Widget\n  pub field x\ndef identity value\n  value\nlet w = Widget()\n'
    + 'identity $w\n# comment\necho "value: $w"');
  for (const kind of ['class', 'function', 'parameter', 'comment', 'string']) expect(found, kind).toContain(kind);
});

test('type syntax has highlights of its own', () => {
  const found = kinds('def first[T] value@T -> Array[T]\n  value');
  for (const kind of ['annotation', 'type', 'type-parameter']) expect(found, kind).toContain(kind);
});

test('delimiters are punctuation', () => {
  // `(`, `)` and the vertical `-`, which the playground has no other highlighting for
  expect(kinds('let x = (1 + 2)\nfoo\n  - 1\n')).toContain('punctuation');
});

test('the `do` ending vertical parameters is a keyword, in functions and methods', () => {
  const source = 'def build\n  :tag\ndo\n  tag\nclass C\n  def m\n    self\n  do self\n';
  const tokens = new Analysis(source).tokens();
  for (const at of [source.indexOf('do\n'), source.lastIndexOf('do')]) {
    expect(tokens.find(token => token.from === at), `at ${at}`).toEqual({ from: at, to: at + 2, kind: 'keyword' });
  }
});

test('a sigil is highlighted apart from what it introduces, in strings too', () => {
  const sigilAt = (source: string, at: number) => {
    const tokens = new Analysis(source).tokens();
    expect(tokens.find(token => token.from === at), `${source} at ${at}`).toEqual({ from: at, to: at + 1, kind: 'sigil' });
    return tokens;
  };
  const plain = 'let x = 1\necho $x';
  expect(sigilAt(plain, plain.lastIndexOf('$')).map(token => token.kind)).toContain('variable');
  // The bare and formatted forms
  const interpolated = 'let x = 1\necho "$x and ${x:x}"';
  sigilAt(interpolated, interpolated.indexOf('$'));
  sigilAt(interpolated, interpolated.lastIndexOf('$'));
});

test('a comment at the end includes its last character', () => {
  for (const source of ['#', '# latest', '# é', '# 😀', '# é']) {
    expect(new Analysis(source).tokens().map(({ from, to }) => [from, to]), source).toEqual([[0, source.length]]);
  }
});

test('an empty source has no tokens, and a diagnostic at the end stays in it', () => {
  expect(new Analysis('').tokens()).toEqual([]);
  const diagnostics = new Analysis('let x =').diagnostics();
  expect(diagnostics).not.toEqual([]);
  for (const { from, to } of diagnostics) {
    expect(from).toBeLessThanOrEqual(to);
    expect(to).toBeLessThanOrEqual(7);
  }
});

test('only an import that is not bundled is reported', () => {
  // `json` is bundled and `sqlite` is not
  const reported = new Analysis('import sqlite\nimport json\nsqlite.open (json.encode 1)').check()
    .map(({ from, to, message }) => [from, to, message]);
  expect(reported).toEqual([[7, 13, 'module `sqlite` not found']]);
});

test('the library modules check', () => {
  const analysis = new Analysis(readFileSync(new URL('./library.dol', import.meta.url), 'utf8'));
  expect(analysis.diagnostics()).toEqual([]);
  expect(analysis.check().map(diagnostic => diagnostic.message)).toEqual([]);
});

test('occurrences are the names of one declaration, the one it binds written', () => {
  // Characters before them are one and two code units
  const source = '# é 😀\nlet x = 1\nlet x = (x + 1)\necho $x\n';
  const occurrences = (at: number) => new Analysis(source).occurrences(at)
    .map(({ from, to, write }) => [from, source.slice(from, to), write]);
  const second = source.lastIndexOf('x = (');
  expect(occurrences(source.lastIndexOf('x'))).toEqual([[second, 'x', true], [source.lastIndexOf('x'), 'x', false]]);
  const first = source.indexOf('x = 1');
  expect(occurrences(first)).toEqual([[first, 'x', true], [source.lastIndexOf('x + 1'), 'x', false]]);
});

test('a parameter is written where it is declared', () => {
  const source = 'def double n\n  (n * 2)\n';
  const occurrences = new Analysis(source).occurrences(source.lastIndexOf('n'));
  expect(occurrences.map(({ from, write }) => [from, write]))
    .toEqual([[source.lastIndexOf('n\n'), true], [source.lastIndexOf('n'), false]]);
});

test('a prelude item has no name that binds it, and a word naming nothing has no occurrences', () => {
  const source = 'echo a\necho b';
  const analysis = new Analysis(source);
  expect(analysis.occurrences(source.lastIndexOf('echo'))).toEqual([
    { from: 0, to: 4, write: false },
    { from: 7, to: 11, write: false },
  ]);
  expect(analysis.occurrences(source.lastIndexOf('b'))).toEqual([]);
});

test('hover on a local family has its cases as written', () => {
  const source = 'let w = 0\npub @match Spec[T]\n  | kind: :FLAG:\n  => Spec[Bool]\n  | @[P]\n'
    + '    parse: (Str -> P)\n  => Spec[P]\n  {} => Spec[nil]\ndef take[T] spec @ BaseDict[Spec[T]] -> T\n  ...\n';
  expect(local(checked(source).hover(source.lastIndexOf('Spec') + 1)).signature).toEqual({
    form: 'family',
    pub: true,
    name: 'Spec',
    binders: ['T'],
    cases: [
      '| kind: :FLAG:\n  => Spec[Bool]',
      '| @[P]\n    parse: (Str -> P)\n  => Spec[P]',
      '{} => Spec[nil]',
    ],
  });
});

test('hover on an opaque alias has no type', () => {
  const source = 'let w = 0\n@let Hidden = ...\ndef f h@Hidden\n  h\n';
  const declaration = local(checked(source).hover(source.lastIndexOf('Hidden') + 1));
  expect(declaration.doc).toBe('');
  expect(declaration.signature).toEqual({ form: 'alias', pub: false, name: 'Hidden', binders: [] });
});

test('hover before a check has declarations only', () => {
  const source = 'let count = 1\necho $count';
  const hover = new Analysis(source).hover(source.lastIndexOf('count'));
  expect(hover?.types).toEqual([]);
  expect(local(hover).signature.form).toBe('let');
  // Overloads, with the implementation's doc for one with none
  const overloaded = 'let n = 1\n# Twice a number\n@def twice x @ Int -> Int\n@def twice x @ Str -> Str\n'
    + '# Twice anything\ndef twice x\n  (x + x)\nlet f = twice';
  const declarations = new Analysis(overloaded).hover(overloaded.lastIndexOf('twice'))?.declarations ?? [];
  expect(declarations.map(declaration => declaration.kind === 'local' && declaration.signature.form === 'def'
    && [declaration.doc, declaration.signature.typeOnly, declaration.signature.returns]))
    .toEqual([['Twice a number', true, 'Int'], ['Twice anything', true, 'Str']]);
});

test("the source's own declarations are named bare", () => {
  // The source is a script, which has no module to qualify them by
  const source = 'class Foo\n  pub def get self\n    1\nlet f = Foo()\nlet n = f.get()\n';
  const analysis = checked(source);
  const hover = analysis.hover(source.lastIndexOf('get'));
  expect(hover?.types.map(line => line.name)).toEqual(['Foo.get']);
  expect((local(hover) as { module?: string }).module).toBeUndefined();
  expect(analysis.hover(source.lastIndexOf('f.get'))?.types[0].type).toBe('Foo');
});

test('a type named through a module is a bundled item', () => {
  const source = 'import json: j\nimport toml\ndef f() -> std.Never\n  throw std.ValueError "x"\n'
    + 'def g _v@(j.DecodeValue | nil)\n  nil\nlet v = ({a: 1} !@ toml.EncodeValue)\n';
  const analysis = checked(source);
  // Through the prelude's module, through an import inside a group, and in a
  // cast, which is outside any declaration
  for (const [needle, module] of [['Never', 'std'], ['DecodeValue', 'json'], ['EncodeValue', 'toml']]) {
    const at = source.lastIndexOf(needle);
    const hover = analysis.hover(at + 2);
    expect(bundled(hover), needle).toEqual([[module, needle, undefined]]);
    expect(hover, needle).toMatchObject({ from: at, to: at + needle.length, types: [] });
    // A range that is exactly the name
    expect(bundled(analysis.hover(at, at + needle.length)), needle).toEqual([[module, needle, undefined]]);
  }
});

test('nothing describable has no hover', () => {
  const source = 'let x = 1\n\n# note\n';
  const analysis = checked(source);
  expect(analysis.hover(source.lastIndexOf('\n\n') + 1)).toBeUndefined();
  expect(analysis.hover(source.lastIndexOf('note'))).toBeUndefined();
});

test('a range takes the innermost node containing it', () => {
  const source = 'let count = (1 + 2)\necho $count';
  const analysis = checked(source);
  // Exactly a reference, as a position in it does
  const at = source.lastIndexOf('count');
  const reference = analysis.hover(at, at + 5);
  expect(reference).toMatchObject({ from: at, to: at + 5 });
  expect(reference?.declarations).not.toEqual([]);
  // An expression
  const sum = source.lastIndexOf('1 + 2');
  const expression = analysis.hover(sum, sum + 5);
  expect(expression?.from).toBeLessThanOrEqual(sum);
  expect(expression?.to).toBeGreaterThanOrEqual(sum + 5);
  expect(expression?.types).not.toEqual([]);
  expect(expression?.declarations).toEqual([]);
});
