// The examples drawer: the examples by group, each group collapsible, over
// the side of the workspace. It closes once an example is loaded, on Escape,
// and on a click elsewhere. Which groups are collapsed is kept across visits.
// The arrow keys move between the visible entries, and only the current
// example is a tab stop among them.
import { store, stored } from './drafts';

export interface PickerElements {
  /** The drawer, opened and closed by `toggle` */
  pane: HTMLElement;
  /** Where the entries go */
  list: HTMLElement;
  toggle: HTMLButtonElement;
}

/**
 * Lists `blank`, then the examples of `groups`, in `list`. Clicking one calls
 * `choose`, which loads it and returns whether it did. The returned function
 * marks the example loaded some other way.
 */
export function picker(elements: PickerElements, blank: string, groups: Map<string, string[]>,
  choose: (name: string) => boolean | Promise<boolean>): (name: string) => void {
  const { pane, list, toggle } = elements;
  const collapsed = new Set(Array.isArray(stored('collapsed-examples')) ? stored('collapsed-examples') as string[] : []);
  const entries: HTMLButtonElement[] = [];

  const entry = (name: string) => {
    const button = Object.assign(document.createElement('button'), { className: 'example', textContent: name, tabIndex: -1 });
    button.dataset.example = name;
    button.onclick = async () => {
      if (!(await choose(name))) return;
      mark(name);
      show(false);
    };
    entries.push(button);
    return button;
  };
  list.append(entry(blank));
  for (const [label, names] of groups) {
    const group = Object.assign(document.createElement('details'), { open: !collapsed.has(label) });
    const summary = Object.assign(document.createElement('summary'), { textContent: label });
    group.append(summary, ...names.map(entry));
    group.ontoggle = () => {
      if (group.open) collapsed.delete(label);
      else collapsed.add(label);
      store('collapsed-examples', [...collapsed]);
    };
    list.append(group);
  }

  const mark = (name: string) => {
    for (const button of entries) {
      const current = button.dataset.example === name;
      button.tabIndex = current ? 0 : -1;
      if (current) button.setAttribute('aria-current', 'true');
      else button.removeAttribute('aria-current');
    }
  };

  list.onkeydown = event => {
    // Entries in collapsed groups aren't rendered, so have no client rects
    const visible = Array.from(list.querySelectorAll<HTMLElement>('summary, .example'))
      .filter(item => item.getClientRects().length > 0);
    const at = visible.indexOf(document.activeElement as HTMLElement);
    if (at < 0) return;
    const to = { ArrowUp: at - 1, ArrowDown: at + 1, Home: 0, End: visible.length - 1 }[event.key];
    if (to === undefined) return;
    event.preventDefault();
    visible[Math.min(visible.length - 1, Math.max(0, to))].focus();
  };

  // Brings the current example into view within the list, not the page;
  // the list is the entries' offset parent.
  const reveal = () => {
    const current = entries.find(button => button.tabIndex === 0);
    if (current && current.getClientRects().length > 0) {
      list.scrollTop = current.offsetTop - (list.clientHeight - current.offsetHeight) / 2;
    }
  };

  const show = (shown: boolean) => {
    pane.hidden = !shown;
    toggle.setAttribute('aria-expanded', String(shown));
    if (shown) {
      reveal();
      (entries.find(button => button.tabIndex === 0 && button.getClientRects().length > 0) ?? list.querySelector('summary'))
        ?.focus();
    }
  };
  show(false);
  toggle.onclick = () => show(pane.hidden);
  pane.addEventListener('keydown', event => {
    if (event.key !== 'Escape') return;
    event.preventDefault();
    show(false);
    toggle.focus();
  });
  document.addEventListener('pointerdown', event => {
    const target = event.target as Node;
    if (target instanceof Element && target.closest('dialog[open]')) return;
    if (!pane.hidden && !pane.contains(target) && !toggle.contains(target)) show(false);
  });

  return mark;
}
