// The output pane's size in character cells, which a run's console reports as
// its geometry so that output fitted to the console, such as progress lines,
// fits the pane.

/** A console's size in character cells */
export interface Geometry { rows: number; cols: number }

/** The width of one cell and the height of one line in `pane`'s font. */
function cell(pane: HTMLElement): { width: number; height: number } {
  // Measured inside the pane, whose font it inherits, and removed before the
  // page is next drawn
  const probe = document.createElement('span');
  probe.style.cssText = 'position: absolute; visibility: hidden; white-space: pre';
  probe.textContent = '0'.repeat(100);
  pane.append(probe);
  const width = probe.getBoundingClientRect().width / 100;
  probe.remove();
  return { width, height: parseFloat(getComputedStyle(pane).lineHeight) };
}

/** The cells that fit in `pane` inside its padding, or none while it's hidden. */
export function measure(pane: HTMLElement): Geometry | undefined {
  if (pane.clientWidth === 0) return undefined;
  const style = getComputedStyle(pane);
  const { width, height } = cell(pane);
  const inner = (size: number, ...padding: string[]) =>
    padding.reduce((rest, pad) => rest - parseFloat(pad), size);
  const cols = Math.floor(inner(pane.clientWidth, style.paddingLeft, style.paddingRight) / width);
  const rows = Math.floor(inner(pane.clientHeight, style.paddingTop, style.paddingBottom) / height);
  return cols > 0 && rows > 0 ? { rows, cols } : undefined;
}

/**
 * Calls `changed` with `pane`'s size whenever the number of cells that fit in
 * it changes, including once its font has loaded. A hidden pane keeps the last
 * size it had.
 */
export function watch(pane: HTMLElement, changed: (geometry: Geometry) => void) {
  let last: Geometry | undefined;
  const check = () => {
    const geometry = measure(pane);
    if (!geometry || (geometry.rows === last?.rows && geometry.cols === last.cols)) return;
    last = geometry;
    changed(geometry);
  };
  new ResizeObserver(check).observe(pane);
  void document.fonts.ready.then(check);
}
