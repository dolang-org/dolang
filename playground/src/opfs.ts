// The origin private file system as the Files tab sees it: entries by absolute
// path, `/` being the root, through the asynchronous API on the main thread.
// A file a running script has open is locked, and changing it fails with
// `NoModificationAllowedError`.

/** An entry of a directory */
export interface Entry { name: string; path: string; kind: 'file' | 'directory'; size?: number }

// `FileSystemHandle.move()`, which the DOM library lacks, as some engines lack it.
type Movable = FileSystemHandle & { move?: (destination: FileSystemDirectoryHandle, name: string) => Promise<void> };
// The async iteration the DOM library declares only with `DOM.AsyncIterable`
type Listable = FileSystemDirectoryHandle & { values(): AsyncIterable<FileSystemHandle> };

const names = (path: string) => path.split('/').filter(name => name !== '');

/** The path of `name` in the directory at `dir` */
export const join = (dir: string, name: string) => dir === '/' ? `/${name}` : `${dir}/${name}`;

/** The path of the directory holding `path`, and the last name of it */
export function split(path: string): [string, string] {
  const all = names(path);
  const name = all.pop() ?? '';
  return [`/${all.join('/')}`, name];
}

/** Whether `path` is `ancestor` or inside it */
export const within = (path: string, ancestor: string) =>
  ancestor === '/' || path === ancestor || path.startsWith(`${ancestor}/`);

/** The directory at `path` */
export async function dirHandle(path: string): Promise<FileSystemDirectoryHandle> {
  let dir = await navigator.storage.getDirectory();
  for (const name of names(path)) dir = await dir.getDirectoryHandle(name);
  return dir;
}

/** The entry at `path`, of either kind */
export async function entryHandle(path: string): Promise<FileSystemHandle> {
  const [parent, name] = split(path);
  if (name === '') return dirHandle('/');
  const dir = await dirHandle(parent);
  try {
    return await dir.getFileHandle(name);
  } catch (error) {
    if (error instanceof DOMException && error.name === 'TypeMismatchError') return dir.getDirectoryHandle(name);
    throw error;
  }
}

/** Whether `dir` has an entry `name` */
export async function exists(dir: FileSystemDirectoryHandle, name: string): Promise<boolean> {
  for await (const handle of (dir as Listable).values()) if (handle.name === name) return true;
  return false;
}

/** The entries of the directory at `path`: directories first, then by name */
export async function list(path: string): Promise<Entry[]> {
  const entries: Entry[] = [];
  for await (const handle of (await dirHandle(path) as Listable).values()) {
    const entry: Entry = { name: handle.name, path: join(path, handle.name), kind: handle.kind };
    if (handle instanceof FileSystemFileHandle) entry.size = (await handle.getFile()).size;
    entries.push(entry);
  }
  return entries.sort((a, b) => a.kind === b.kind ? (a.name < b.name ? -1 : a.name > b.name ? 1 : 0)
    : a.kind === 'directory' ? -1 : 1);
}

/** Writes `data` as the file `name` in `dir`, replacing any there */
export async function writeFile(dir: FileSystemDirectoryHandle, name: string, data: Blob) {
  const file = await dir.getFileHandle(name, { create: true });
  const writable = await file.createWritable();
  try {
    await writable.write(data);
  } catch (error) {
    await writable.abort();
    throw error;
  }
  await writable.close();
}

/** Saves the file at `path` through the browser's downloads */
export async function download(path: string) {
  const file = await (await entryHandle(path) as FileSystemFileHandle).getFile();
  const url = URL.createObjectURL(file);
  const link = document.createElement('a');
  link.href = url;
  link.download = split(path)[1];
  link.click();
  // The download has its own reference once it starts.
  setTimeout(() => URL.revokeObjectURL(url));
}

/** Creates the directory `name` in the one at `parent` */
export async function makeDir(parent: string, name: string) {
  const dir = await dirHandle(parent);
  if (await exists(dir, name)) throw new DOMException(`${name} already exists`, 'InvalidModificationError');
  await dir.getDirectoryHandle(name, { create: true });
}

/** Removes the entry at `path`, a directory with its contents */
export async function remove(path: string) {
  const [parent, name] = split(path);
  await (await dirHandle(parent)).removeEntry(name, { recursive: true });
}

/** Whether the entry at `path` can be moved: a directory only with `move()` */
export const canMove = (kind: Entry['kind']) =>
  kind === 'file' || typeof (FileSystemHandle.prototype as Movable).move === 'function';

/** Moves the entry at `path` into the directory at `to`, keeping its name */
export async function move(path: string, to: string) {
  const [parent, name] = split(path);
  if (parent === to) return;
  if (within(to, path)) throw new DOMException(`can't move ${name} into itself`, 'InvalidModificationError');
  const handle = await entryHandle(path) as Movable;
  const destination = await dirHandle(to);
  if (handle.move) {
    await handle.move(destination, name);
  } else if (handle instanceof FileSystemFileHandle) {
    await writeFile(destination, name, await handle.getFile());
    await remove(path);
  } else {
    throw new DOMException("this browser can't move directories", 'NotSupportedError');
  }
}

/** A message for an error from an operation on `path` */
export function describe(error: unknown, path: string): string {
  const name = split(path)[1] || '/';
  if (!(error instanceof DOMException)) return error instanceof Error ? error.message : String(error);
  switch (error.name) {
    case 'NoModificationAllowedError': return `${name} is open in a running script.`;
    case 'NotFoundError': return `${name} no longer exists.`;
    case 'QuotaExceededError': return 'The browser has no more storage for this page.';
    case 'TypeMismatchError': return `${name} is not the kind of entry expected.`;
    default: return error.message;
  }
}
