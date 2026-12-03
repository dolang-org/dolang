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

// Fails if a file in the directory at `path` is open in a running script,
// which `getFile()` doesn't notice: a writable it starts and abandons does.
async function checkUnlocked(dir: FileSystemDirectoryHandle, path: string) {
  for await (const handle of (dir as Listable).values()) {
    const inner = join(path, handle.name);
    if (handle instanceof FileSystemFileHandle) {
      try {
        await (await handle.createWritable()).abort();
      } catch (error) {
        throw new Error(describe(error, inner));
      }
    } else {
      await checkUnlocked(handle as FileSystemDirectoryHandle, inner);
    }
  }
}

// Copies the directory `source` into `parent` as `name`, with its contents.
async function copyDir(source: FileSystemDirectoryHandle, parent: FileSystemDirectoryHandle, name: string) {
  const dir = await parent.getDirectoryHandle(name, { create: true });
  for await (const handle of (source as Listable).values()) {
    if (handle instanceof FileSystemFileHandle) await writeFile(dir, handle.name, await handle.getFile());
    else await copyDir(handle as FileSystemDirectoryHandle, dir, handle.name);
  }
}

/**
 * Moves the entry at `path` into the directory at `to`, keeping its name. A
 * file moves with `move()` where the browser has it. A directory, which
 * `move()` can't move, and a file without it, is copied and then removed. A
 * directory holding a locked file isn't copied, and one copied only in part
 * is removed again.
 */
export async function move(path: string, to: string) {
  const [parent, name] = split(path);
  if (parent === to) return;
  if (within(to, path)) throw new DOMException(`can't move ${name} into itself`, 'InvalidModificationError');
  const handle = await entryHandle(path) as Movable;
  const destination = await dirHandle(to);
  if (handle.kind === 'file') {
    if (handle.move) return handle.move(destination, name);
    await writeFile(destination, name, await (handle as FileSystemFileHandle).getFile());
  } else {
    await checkUnlocked(handle as FileSystemDirectoryHandle, path);
    try {
      await copyDir(handle as FileSystemDirectoryHandle, destination, name);
    } catch (error) {
      await destination.removeEntry(name, { recursive: true }).catch(() => undefined);
      throw error;
    }
  }
  try {
    await remove(path);
  } catch (error) {
    throw new Error(`${name} was copied, but couldn't be removed: ${describe(error, path)}`);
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
