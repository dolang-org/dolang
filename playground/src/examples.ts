// Each example lives in a group directory under `examples/`, labeled from
// `groupLabels`, whose order is the display order of the groups. Within a
// group, files are sorted by name; a numeric prefix orders them. Each file's
// first line is a `# title: ...` comment naming the example, stripped below
// along with the file's trailing newline. Titles are unique across groups,
// since they also name the selected example, and short enough to fit the
// editor's title bar. A share link to an unedited example names it by slug:
// its group directory and file name, minus any numeric prefix, so reordering
// a group keeps old links working.
const files = import.meta.glob('./examples/*/*.dol', { eager: true, query: '?raw', import: 'default' }) as Record<string, string>;

const groupLabels: Record<string, string> = {
  language: 'Language',
  modules: 'Modules',
  types: 'Type Checking',
  playground: 'Playground',
};

const titleLine = /^# title: (.+)\n/;
const examplePath = /^\.\/examples\/([^/]+)\/(?:\d+-)?([^/]+)\.dol$/;
// The longest title the editor's title bar fits beside its buttons
const maxTitle = 24;

function parse(path: string, source: string): [title: string, body: string] {
  const match = titleLine.exec(source);
  if (!match) throw new Error(`${path}: missing leading "# title: ..." comment`);
  return [match[1], source.slice(match[0].length).replace(/\n$/, '')];
}

/** Example sources by title */
export const examples: Record<string, string> = {};
/** Example titles by slug */
export const exampleTitles: Record<string, string> = {};
/** Example slugs by title */
export const exampleSlugs: Record<string, string> = {};
/** Example titles in display order, by group label */
export const exampleGroups = new Map<string, string[]>(Object.values(groupLabels).map(label => [label, []]));

for (const path of Object.keys(files).sort()) {
  const [, dir, stem] = examplePath.exec(path)!;
  const label = groupLabels[dir];
  if (!label) throw new Error(`${path}: no label for example group "${dir}"`);
  const [title, body] = parse(path, files[path]);
  if (title.length > maxTitle) throw new Error(`${path}: example title "${title}" is longer than ${maxTitle} characters`);
  if (title in examples) throw new Error(`${path}: duplicate example title "${title}"`);
  const slug = `${dir}/${stem}`;
  if (slug in exampleTitles) throw new Error(`${path}: duplicate example slug "${slug}"`);
  examples[title] = body;
  exampleTitles[slug] = title;
  exampleSlugs[title] = slug;
  exampleGroups.get(label)!.push(title);
}
