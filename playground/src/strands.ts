// The Strands tab: the running script's strands as a tree, from snapshots
// the page polls for. Each strand shows its frames outermost first, and its
// scoped children branch from its innermost frame, as in `dolang`'s SIGUSR1
// dump. Items are keyed by strand ID, so expansion and focus survive updates.
import { hotkeysCoreFeature, syncDataLoaderFeature, type TreeInstance } from '@headless-tree/core';
import { mountTree } from './tree';
import { frameName } from './trace';
import type { RunFrame, StrandInfo } from './protocol';

type Item =
  | { kind: 'root' }
  | { kind: 'strand'; id: number }
  | { kind: 'frame'; frame: RunFrame };

/** Where a frame in the source is, and how to go there */
export interface Places {
  line(pos: number): number | undefined;
  goTo(at: { from: number; to: number }): void;
}

/** The tab, as the rest of the page drives it */
export interface Strands {
  /** Shows a snapshot of the running strands */
  show(strands: StrandInfo[]): void;
  /** Marks the tree as out of date while a snapshot is overdue, or not */
  setStale(stale: boolean): void;
  /** Keeps the last snapshot, marked as where a stuck run was stopped */
  stopped(): void;
  /** Empties the tree, as when a run ends */
  clear(): void;
}

const rootId = 'root';
const strandId = (id: number) => `s${id}`;
// Counted from the outermost frame, so a frame keeps its key as calls nest deeper
const frameId = (id: number, index: number) => `s${id}/${index}`;

export function strands(container: HTMLElement, note: HTMLElement, places: Places): Strands {
  let items = new Map<string, Item>([[rootId, { kind: 'root' }]]);
  let children = new Map<string, string[]>();
  // The folders seen in this run, which start expanded once
  let seen = new Set<string>();

  const tree: TreeInstance<Item> = mountTree<Item>(container, {
    rootItemId: rootId,
    getItemName: item => {
      const data = item.getItemData();
      if (data.kind === 'strand') return `strand ${data.id}`;
      if (data.kind === 'frame') {
        const { module, receiver, method } = data.frame;
        return `${module !== undefined ? `${module}.` : ''}${receiver}${method !== undefined ? `.${method}` : ''}`;
      }
      return '';
    },
    isItemFolder: item => (children.get(item.getId())?.length ?? 0) > 0,
    dataLoader: {
      getItem: id => items.get(id) ?? { kind: 'root' },
      getChildren: id => children.get(id) ?? [],
    },
    features: [syncDataLoaderFeature, hotkeysCoreFeature],
    onPrimaryAction: item => {
      const data = item.getItemData();
      const at = data.kind === 'frame' ? data.frame.at : undefined;
      if (at && 'from' in at) places.goTo(at);
    },
  }, {
    label: 'Strands',
    renderItem(item, element) {
      const data = item.getItemData();
      const level = item.getItemMeta().level;
      const marker = document.createElement('span');
      marker.className = 'tree-marker';
      marker.setAttribute('aria-hidden', 'true');
      marker.textContent = item.isFolder() ? (item.isExpanded() ? '▾' : '▸') : '';
      element.classList.toggle('focused', item.isFocused());
      element.style.setProperty('--level', String(level));
      if (data.kind === 'strand') {
        const name = document.createElement('span');
        name.className = 'tree-name strand';
        name.textContent = `strand ${data.id}`;
        element.replaceChildren(marker, name);
      } else if (data.kind === 'frame') {
        const at = data.frame.at;
        const place = document.createElement('span');
        place.className = 'frame-place';
        const here = at !== undefined && 'from' in at;
        element.classList.toggle('here', here);
        if (here) {
          const line = places.line(at.from);
          place.textContent = line === undefined ? '' : `line ${line}`;
        } else if (at) {
          place.textContent = `${at.path}:${at.line}:${at.column}`;
        }
        element.replaceChildren(marker, frameName(data.frame), place);
      }
    },
  });

  function show(strands: StrandInfo[]) {
    const ids = new Set(strands.map(strand => strand.id));
    items = new Map([[rootId, { kind: 'root' }]]);
    children = new Map([[rootId, []]]);
    // Where each strand's scoped children go: its innermost frame, or the
    // strand itself if it has none
    const branch = new Map<number, string>();
    for (const strand of strands) {
      const id = strandId(strand.id);
      items.set(id, { kind: 'strand', id: strand.id });
      const frames = [...strand.frames].reverse().map((frame, index) => {
        const key = frameId(strand.id, index);
        items.set(key, { kind: 'frame', frame });
        return key;
      });
      children.set(id, frames);
      branch.set(strand.id, frames.at(-1) ?? id);
    }
    for (const strand of strands) {
      // A parent the snapshot missed leaves its child at the top
      const parent = strand.parent !== undefined && ids.has(strand.parent) ? branch.get(strand.parent)! : rootId;
      const siblings = children.get(parent) ?? [];
      siblings.push(strandId(strand.id));
      children.set(parent, siblings);
    }
    const fresh = [...children].filter(([id, list]) => list.length > 0 && !seen.has(id)).map(([id]) => id);
    for (const id of fresh) seen.add(id);
    tree.applySubStateUpdate('expandedItems', expanded => [...expanded.filter(id => items.has(id)), ...fresh]);
    tree.rebuildTree();
    setStale(false);
  }

  function setStale(stale: boolean) {
    container.classList.toggle('stale', stale);
    note.textContent = stale ? 'Waiting for the script to answer…' : '';
    note.hidden = !stale;
  }

  return {
    show,
    setStale,
    stopped() {
      if (items.size <= 1) return;
      container.classList.add('stale');
      note.textContent = 'Where the script was when it was stopped.';
      note.hidden = false;
    },
    clear() {
      seen = new Set();
      show([]);
    },
  };
}
