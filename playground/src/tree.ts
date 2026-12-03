// A plain DOM binding for `@headless-tree/core`, in place of its React one.
// The tree's state lives in the library, which calls `setState` when it
// changes; this renders its flat list of visible items into a container,
// reusing each item's element so focus survives.
import { createTree, type ItemInstance, type TreeConfig, type TreeInstance } from '@headless-tree/core';

type Props = Record<string, unknown>;

// The listeners last applied to each element, to replace on the next render
const applied = new WeakMap<HTMLElement, Map<string, EventListener>>();

// React's prop names for the few events whose DOM names aren't the lowercase
const eventNames: Record<string, string> = { onDoubleClick: 'dblclick' };

/** Applies props written for React to `element`: handlers, attributes and `ref` */
function applyProps(element: HTMLElement, props: Props) {
  const listeners = applied.get(element) ?? new Map<string, EventListener>();
  const next = new Map<string, EventListener>();
  for (const [key, value] of Object.entries(props)) {
    if (key === 'ref') continue;
    if (/^on[A-Z]/.test(key)) {
      if (typeof value === 'function') next.set(eventNames[key] ?? key.slice(2).toLowerCase(), value as EventListener);
    } else if (key === 'style') {
      Object.assign(element.style, value);
    } else if (key === 'tabIndex') {
      element.tabIndex = value as number;
    } else if (key === 'draggable') {
      element.draggable = Boolean(value);
    } else if (key === 'className') {
      // Ours, not the library's
    } else if (value === undefined || value === null) {
      element.removeAttribute(key);
    } else {
      element.setAttribute(key, String(value));
    }
  }
  for (const [name, listener] of listeners) {
    if (next.get(name) !== listener) element.removeEventListener(name, listener);
  }
  for (const [name, listener] of next) {
    if (listeners.get(name) !== listener) element.addEventListener(name, listener);
  }
  applied.set(element, next);
  (props.ref as ((element: HTMLElement | null) => void) | undefined)?.(element);
}

/** What a rendered tree needs beyond the library's configuration */
export interface View<T> {
  /** The tree's accessible name */
  label: string;
  /** Fills a newly made item element, or one whose item changed */
  renderItem: (item: ItemInstance<T>, element: HTMLElement) => void;
  /** Called after each render, as for a drop indicator */
  afterRender?: (tree: TreeInstance<T>) => void;
}

/**
 * Creates the tree `config` describes and renders it into `container`,
 * again whenever its state changes. The tree is rendered as a flat list of
 * `treeitem`s, whose ARIA attributes give its structure.
 */
export function mountTree<T>(container: HTMLElement, config: Omit<TreeConfig<T>, 'setState'>, view: View<T>):
  TreeInstance<T> {
  const elements = new Map<string, HTMLElement>();
  let scheduled = false;
  const render = () => {
    scheduled = false;
    applyProps(container, tree.getContainerProps(view.label));
    const items = tree.getItems();
    const seen = new Set<string>();
    let previous: Element | null = null;
    for (const item of items) {
      const id = item.getId();
      seen.add(id);
      let element = elements.get(id);
      if (!element) {
        element = document.createElement('div');
        element.className = 'tree-item';
        elements.set(id, element);
      }
      applyProps(element, item.getProps());
      view.renderItem(item, element);
      const position: Element | null = previous ? previous.nextElementSibling : container.firstElementChild;
      if (position !== element) container.insertBefore(element, position);
      previous = element;
    }
    for (const [id, element] of elements) {
      if (seen.has(id)) continue;
      element.remove();
      elements.delete(id);
      tree.getItemInstance(id).registerElement(null);
    }
    view.afterRender?.(tree);
  };
  const tree: TreeInstance<T> = createTree<T>({
    ...config,
    setState: () => {
      if (scheduled) return;
      scheduled = true;
      queueMicrotask(render);
    },
  } as TreeConfig<T>);
  tree.setMounted(true);
  tree.rebuildTree();
  return tree;
}
