// The Files tab: the origin private file system, which `fs` uses, as a tree
// that lists each directory when it's first expanded, with upload, download,
// new folder, delete and move by dragging. While a script runs, its open
// files are locked, so the tab only reads.
import {
  AssistiveDndState, asyncDataLoaderFeature, dragAndDropFeature, hotkeysCoreFeature, keyboardDragAndDropFeature, selectionFeature,
  type DragTarget, type ItemInstance, type TreeInstance,
} from '@headless-tree/core';
import { mountTree } from './tree';
import { confirmDialog, promptDialog } from './dialog';
import * as opfs from './opfs';

type Item = ItemInstance<opfs.Entry>;

const root: opfs.Entry = { name: '/', path: '/', kind: 'directory' };

const units = ['B', 'KiB', 'MiB', 'GiB'];
/** A size in bytes, as a person reads it */
export function formatSize(size: number): string {
  let unit = 0;
  while (size >= 1024 && unit < units.length - 1) {
    size /= 1024;
    unit++;
  }
  return unit === 0 ? `${size} B` : `${size < 10 ? size.toFixed(1) : Math.round(size)} ${units[unit]}`;
}

/** The parts of the page the tab uses */
export interface FilesElements {
  tree: HTMLElement;
  error: HTMLElement;
  /** Announces moves made from the keyboard */
  status: HTMLElement;
  note: HTMLElement;
  input: HTMLInputElement;
  upload: HTMLButtonElement;
  newFolder: HTMLButtonElement;
  download: HTMLButtonElement;
  remove: HTMLButtonElement;
  refresh: HTMLButtonElement;
}

/** The tab, as the rest of the page drives it */
export interface Files {
  /** Lists everything shown again */
  refresh(): Promise<void>;
  /** Makes the tab read-only while a script runs, and refreshes it after */
  setRunning(running: boolean): void;
}

/** Sets up the Files tab; it lists nothing until `refresh` is first called. */
export function files(elements: FilesElements): Files {
  let running = false;
  let loaded = false;
  // The operation in progress, which the others wait for
  let busy: Promise<unknown> = Promise.resolve();

  const showError = (message: string) => { elements.error.textContent = message; };

  const tree: TreeInstance<opfs.Entry> = mountTree<opfs.Entry>(elements.tree, {
    rootItemId: '/',
    getItemName: item => item.getItemData()?.name ?? '',
    isItemFolder: item => item.getItemData()?.kind === 'directory',
    createLoadingItemData: () => ({ name: '…', path: '', kind: 'file' }),
    dataLoader: {
      async getItem(path) {
        if (path === '/') return root;
        const handle = await opfs.entryHandle(path);
        const entry: opfs.Entry = { name: handle.name, path, kind: handle.kind };
        if (handle instanceof FileSystemFileHandle) entry.size = (await handle.getFile()).size;
        return entry;
      },
      getChildrenWithData: path => loaded ? listing(path) : Promise.resolve([]),
    },
    features: [asyncDataLoaderFeature, selectionFeature, hotkeysCoreFeature, dragAndDropFeature,
      keyboardDragAndDropFeature],
    canReorder: false,
    hotkeys: {
      startDrag: {
        // The library looks only downward for a first target, so a move
        // started from the last item would never begin; start on the item
        // itself, from which Up reaches the folders above. Matching replaces
        // the whole preset, so this restates its key.
        hotkey: 'Control+Shift+KeyD',
        preventDefault: true,
        isEnabled: tree => !tree.getState().dnd,
        handler: (_, tree) => {
          const focusedItem = tree.getFocusedItem();
          const selected = tree.getSelectedItems();
          const items = selected.includes(focusedItem) ? selected : [...selected, focusedItem];
          tree.startKeyboardDrag(items);
          if (!running && !tree.getState().dnd?.dragTarget) {
            tree.applySubStateUpdate('dnd', { draggedItems: items, dragTarget: { item: focusedItem } });
            tree.applySubStateUpdate('assistiveDndState', AssistiveDndState.Started);
          }
        },
      },
    },
    canDrag: items => !running,
    canDrop: (items, target) => !running && target.item.isFolder()
      && items.every(item => opfs.split(item.getId())[0] !== target.item.getId()),
    canDragForeignDragObjectOver: dataTransfer => !running && dataTransfer.types.includes('Files'),
    canDropForeignDragObject: dataTransfer => !running && dataTransfer.types.includes('Files'),
    onDrop: (items, target) => operate(target.item.getId(), () => moveAll(items, target)),
    onDropForeignDragObject: (dataTransfer, target) =>
      operate(target.item.getId(), () => upload(target.item.getId(), Array.from(dataTransfer.files))),
  }, {
    label: 'Files',
    renderItem(item, element) {
      const entry = item.getItemData();
      const key = `${entry.kind}:${entry.name}:${entry.size}:${item.getItemMeta().level}:${item.isExpanded()}`;
      element.classList.toggle('focused', item.isFocused());
      element.classList.toggle('drop-target', item.isUnorderedDragTarget());
      if (element.dataset.key === key) return;
      element.dataset.key = key;
      element.dataset.path = entry.path;
      element.style.setProperty('--level', String(item.getItemMeta().level));
      const marker = document.createElement('span');
      marker.className = 'tree-marker';
      marker.setAttribute('aria-hidden', 'true');
      marker.textContent = entry.kind === 'directory' ? (item.isExpanded() ? '▾' : '▸') : '';
      const name = document.createElement('span');
      name.className = `tree-name ${entry.kind}`;
      name.textContent = entry.name;
      element.replaceChildren(marker, name);
      if (entry.size !== undefined) {
        const size = document.createElement('span');
        size.className = 'tree-size';
        size.textContent = formatSize(entry.size);
        element.append(size);
      }
    },
    afterRender() {
      const dnd = tree.getState().dnd;
      elements.tree.classList.toggle('drop-target', dnd?.dragTarget?.item.getId() === '/');
      announce();
      updateActions();
    },
  });

  // The entry the actions apply to: the focused one, or the root
  const focused = (): opfs.Entry => {
    const id = tree.getState().focusedItem;
    return (id && id !== '/' && tree.getItemInstance(id).getItemData()) || root;
  };
  // The directory the actions that add entries put them in
  const targetDir = () => {
    const entry = focused();
    return entry.kind === 'directory' ? entry.path : opfs.split(entry.path)[0];
  };

  // Describes a move from the keyboard as it goes, since only a highlight shows it.
  let announced = '';
  const announce = () => {
    const state = tree.getState();
    let text = '';
    if (state.assistiveDndState === AssistiveDndState.Started || state.assistiveDndState === AssistiveDndState.Dragging) {
      const moving = (state.dnd?.draggedItems ?? []).map(item => item.getItemData().path).join(', ');
      const target = state.dnd?.dragTarget?.item;
      const into = target?.isFolder() ? ` into ${target.getId()}` : '';
      text = `Moving ${moving}${into}. Up and down choose a folder, Enter moves, Escape cancels.`;
    } else if (state.assistiveDndState === AssistiveDndState.Aborted) {
      text = 'Move cancelled.';
    }
    if (text !== announced) elements.status.textContent = announced = text;
  };

  const updateActions = () => {
    const entry = focused();
    for (const button of [elements.upload, elements.newFolder, elements.remove]) button.disabled = running;
    elements.remove.disabled ||= entry.path === '/';
    elements.download.disabled = entry.kind !== 'file';
    elements.upload.title = `Upload files into ${targetDir()}`;
    elements.newFolder.title = `Create a folder in ${targetDir()}`;
    elements.download.title = entry.kind === 'file' ? `Download ${entry.path}` : 'Focus a file to download it';
    elements.remove.title = entry.path === '/' ? 'Focus an entry to delete it' : `Delete ${entry.path}`;
  };

  // A directory's entries, as the tree keeps them
  async function listing(path: string) {
    try {
      return (await opfs.list(path)).map(entry => ({ id: entry.path, data: entry }));
    } catch (error) {
      // The directory went away; the next refresh collapses it.
      showError(opfs.describe(error, path));
      return [];
    }
  }

  // Runs `fn` after any operation in progress, shows what it throws, and
  // refreshes afterwards whatever happened, so the tree is never left stale.
  // `fn` may name a directory to expand, which the refresh shows open.
  function operate(path: string, fn: () => Promise<string | void>): Promise<void> {
    const next = busy.then(async () => {
      showError('');
      let reveal: string | void = undefined;
      try {
        reveal = await fn();
      } catch (error) {
        showError(opfs.describe(error, path));
      }
      await reload(reveal);
    });
    busy = next;
    return next;
  }

  async function upload(dir: string, chosen: File[]) {
    const handle = await opfs.dirHandle(dir);
    for (const file of chosen) {
      if (await opfs.exists(handle, file.name)
        && !(await confirmDialog({
          title: 'Replace file',
          message: `Replace ${opfs.join(dir, file.name)} with the uploaded file?`,
          confirmLabel: 'Replace',
          danger: true,
        }))) continue;
      await opfs.writeFile(handle, file.name, file);
    }
    return dir;
  }

  async function moveAll(items: Item[], target: DragTarget<opfs.Entry>) {
    const to = target.item.getId();
    const handle = await opfs.dirHandle(to);
    for (const item of items) {
      const { name, path } = item.getItemData();
      const replaced = opfs.join(to, name);
      if (await opfs.exists(handle, name)) {
        if (!(await confirmDialog({
          title: 'Replace entry',
          message: `Replace ${replaced} with ${path}?`,
          confirmLabel: 'Replace',
          danger: true,
        }))) continue;
        await opfs.remove(replaced);
      }
      await opfs.move(path, to);
    }
    return to;
  }

  // Lists the root and every expanded directory again, with `reveal` expanded,
  // collapsing the ones that are gone, and moves focus off a removed entry.
  // Every listing is read before any is shown, since the tree shows each as it
  // loads: a moved entry would show in both places, or in neither.
  async function reload(reveal?: string | void) {
    loaded = true;
    const expanded = tree.getState().expandedItems;
    const wanted = reveal && reveal !== '/' && !expanded.includes(reveal) ? [...expanded, reveal] : expanded;
    const kept: string[] = [];
    for (const path of wanted) {
      try {
        await opfs.dirHandle(path);
        kept.push(path);
      } catch {
        // Gone, or no longer a directory
      }
    }
    const listings = await Promise.all(['/', ...kept].map(async path => [path, await listing(path)] as const));
    for (const [path, children] of listings) {
      for (const { id, data } of children) tree.getItemInstance(id).updateCachedData(data, true);
      tree.getItemInstance(path).updateCachedChildrenIds(children.map(child => child.id), true);
    }
    if (kept.length !== expanded.length || kept.some((path, index) => path !== expanded[index])) {
      tree.applySubStateUpdate('expandedItems', kept);
    }
    const focus = tree.getState().focusedItem;
    if (focus && focus !== '/' && !tree.getItems().some(item => item.getId() === focus)) {
      tree.applySubStateUpdate('focusedItem', null);
    }
    tree.rebuildTree();
  }

  elements.upload.onclick = () => elements.input.click();
  elements.input.onchange = () => {
    const chosen = Array.from(elements.input.files ?? []);
    elements.input.value = '';
    const dir = targetDir();
    if (chosen.length > 0) void operate(dir, () => upload(dir, chosen));
  };
  elements.newFolder.onclick = async () => {
    const dir = targetDir();
    const name = (await promptDialog({
      title: 'New folder',
      message: `Name of the new folder in ${dir}:`,
      confirmLabel: 'Create',
    }))?.trim();
    if (!name) return;
    void operate(opfs.join(dir, name), async () => {
      await opfs.makeDir(dir, name);
      return dir;
    });
  };
  elements.download.onclick = () => {
    const { path } = focused();
    void operate(path, () => opfs.download(path));
  };
  elements.remove.onclick = async () => {
    const { path, kind } = focused();
    if (path === '/') return;
    const question = kind === 'directory' ? `Delete ${path} and everything in it?` : `Delete ${path}?`;
    const confirmed = await confirmDialog({
      title: kind === 'directory' ? 'Delete folder' : 'Delete file',
      message: question,
      confirmLabel: 'Delete',
      danger: true,
    });
    if (!confirmed) return;
    void operate(path, () => opfs.remove(path));
  };
  elements.refresh.onclick = () => void operate('/', async () => {});
  updateActions();

  return {
    refresh: () => operate('/', async () => {}),
    setRunning(value) {
      if (value === running) return;
      running = value;
      elements.tree.classList.toggle('read-only', running);
      elements.note.hidden = !running;
      updateActions();
      if (!running && loaded) void operate('/', async () => {});
    },
  };
}
