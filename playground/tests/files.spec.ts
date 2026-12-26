import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { test, expect, type Page } from '@playwright/test';
import type { EditorView } from '@codemirror/view';

// The examples drawer's entry for example `name`
const example = (page: Page, name: string) => page.locator(`#examples [data-example="${name}"]`);
// Loads example `name` from the drawer, opening it if need be
async function pick(page: Page, name: string) {
  const toggle = page.locator('#example-title');
  if (await toggle.getAttribute('aria-expanded') !== 'true') await toggle.click();
  await example(page, name).click();
}

// Each test has a context of its own, so its origin private file system starts
// empty.

async function source(page: Page, value: string) {
  const view = await page.waitForFunction(() =>
    (window as { playground?: { view: EditorView } }).playground?.view as EditorView);
  await view.evaluate((view, value) =>
    view.dispatch({ changes: { from: 0, to: view.state.doc.length, insert: value } }), value);
}
async function run(page: Page) {
  await page.getByRole('button', { name: 'Run', exact: true }).click();
  await expect(page.locator('#run-summary')).not.toBeEmpty();
  await expect(page.locator('#error')).toBeEmpty();
}

// Writes files, by path, into the file system; `null` makes a directory.
async function seed(page: Page, entries: Record<string, string | null>) {
  await page.evaluate(async entries => {
    for (const [path, contents] of Object.entries(entries)) {
      const names = path.split('/').filter(Boolean);
      const last = names.pop()!;
      let dir = await navigator.storage.getDirectory();
      for (const name of names) dir = await dir.getDirectoryHandle(name, { create: true });
      if (contents === null) {
        await dir.getDirectoryHandle(last, { create: true });
      } else {
        const writable = await (await dir.getFileHandle(last, { create: true })).createWritable();
        await writable.write(contents);
        await writable.close();
      }
    }
  }, entries);
}

// The contents of the file at `path`, or null if there's none.
const contents = (page: Page, path: string) => page.evaluate(async path => {
  const names = path.split('/').filter(Boolean);
  const last = names.pop()!;
  try {
    let dir = await navigator.storage.getDirectory();
    for (const name of names) dir = await dir.getDirectoryHandle(name);
    return await (await (await dir.getFileHandle(last)).getFile()).text();
  } catch {
    return null;
  }
}, path);

const item = (page: Page, name: string) => page.getByRole('treeitem', { name, exact: true });
const button = (page: Page, name: string) =>
  page.locator('#files-actions').getByRole('button', { name, exact: true });

async function openFiles(page: Page) {
  await page.getByRole('tab', { name: 'Files' }).click();
  await expect(page.getByRole('tree', { name: 'Files' })).toBeVisible();
}

test.beforeEach(async ({ page }) => {
  await page.goto('/');
  await expect(page.getByRole('button', { name: 'Run', exact: true })).toBeEnabled();
});

test('the Files tab lists the file system as a tree, from the keyboard', async ({ page }) => {
  await seed(page, { '/a/b.txt': 'bee', '/c.txt': 'sea!' });
  await openFiles(page);
  await expect(page.getByRole('treeitem')).toHaveCount(2);
  await expect(item(page, 'a')).toHaveAttribute('aria-expanded', 'false');
  await expect(item(page, 'c.txt')).toContainText('4 B');
  await item(page, 'c.txt').click();
  await page.keyboard.press('ArrowUp');
  await expect(item(page, 'a')).toBeFocused();
  await page.keyboard.press('ArrowRight');
  await expect(item(page, 'a')).toHaveAttribute('aria-expanded', 'true');
  await expect(item(page, 'b.txt')).toHaveAttribute('aria-level', '2');
  await expect(item(page, 'b.txt')).toContainText('3 B');
  await page.keyboard.press('ArrowLeft');
  await expect(item(page, 'b.txt')).toHaveCount(0);
});

test('the Files tab refreshes after a run', async ({ page }) => {
  await openFiles(page);
  await expect(page.getByRole('treeitem')).toHaveCount(0);
  await source(page, 'import fs\nfs.write /made.txt "made"\n');
  await run(page);
  // The run shows the Output tab, so the hidden tree is checked.
  await expect(page.locator('#files [role=treeitem]', { hasText: 'made.txt' })).toBeAttached();
});

test('files upload into the focused directory, asking before replacing one', async ({ page }) => {
  await seed(page, { '/up': null });
  await openFiles(page);
  await item(page, 'up').click();
  const upload = (text: string) =>
    page.locator('#files-input').setInputFiles({ name: 'u.txt', mimeType: 'text/plain', buffer: Buffer.from(text) });
  await upload('first');
  await expect(item(page, 'u.txt')).toBeVisible();
  expect(await contents(page, '/up/u.txt')).toBe('first');

  await upload('second');
  const firstModal = page.getByRole('dialog', { name: 'Replace file' });
  await expect(firstModal).toBeVisible();
  await firstModal.getByRole('button', { name: 'Cancel' }).click();
  await expect(firstModal).toBeHidden();
  await expect(page.locator('#files-error')).toBeEmpty();
  expect(await contents(page, '/up/u.txt')).toBe('first');

  await upload('third');
  const secondModal = page.getByRole('dialog', { name: 'Replace file' });
  await expect(secondModal).toContainText('/up/u.txt');
  await secondModal.getByRole('button', { name: 'Replace' }).click();
  await expect.poll(() => contents(page, '/up/u.txt')).toBe('third');
});

test('a file downloads with its name and contents', async ({ page }) => {
  await seed(page, { '/notes.txt': 'take me' });
  await openFiles(page);
  await expect(button(page, 'Download')).toBeDisabled();
  await item(page, 'notes.txt').click();
  const [download] = await Promise.all([page.waitForEvent('download'), button(page, 'Download').click()]);
  expect(download.suggestedFilename()).toBe('notes.txt');
  expect(readFileSync(await download.path(), 'utf8')).toBe('take me');
});

test('folders are created, and deleted with what they hold', async ({ page }) => {
  await openFiles(page);
  await button(page, 'New folder').click();
  const promptModal = page.getByRole('dialog', { name: 'New folder' });
  await expect(promptModal).toBeVisible();
  await promptModal.getByRole('textbox').fill('docs');
  await promptModal.getByRole('button', { name: 'Create' }).click();
  await expect(item(page, 'docs')).toBeVisible();
  await seed(page, { '/docs/inner/x.txt': 'x' });
  await button(page, 'Refresh').click();
  await item(page, 'docs').click();
  await expect(item(page, 'inner')).toBeVisible();

  await item(page, 'docs').focus();
  await button(page, 'Delete').click();
  const deleteModal = page.getByRole('dialog', { name: 'Delete folder' });
  await expect(deleteModal).toContainText('everything in it');
  await deleteModal.getByRole('button', { name: 'Delete' }).click();
  await expect(page.getByRole('treeitem')).toHaveCount(0);
  expect(await contents(page, '/docs/inner/x.txt')).toBeNull();
});

test('dragging an entry onto a folder moves it', async ({ page }) => {
  await seed(page, { '/dest': null, '/m.txt': 'moving' });
  await openFiles(page);
  await item(page, 'm.txt').dragTo(item(page, 'dest'));
  await expect(item(page, 'dest')).toHaveAttribute('aria-expanded', 'true');
  await expect(item(page, 'm.txt')).toHaveAttribute('aria-level', '2');
  expect(await contents(page, '/dest/m.txt')).toBe('moving');
  expect(await contents(page, '/m.txt')).toBeNull();
});

test('dragging a folder onto another moves it with its contents', async ({ page }) => {
  await seed(page, { '/dest': null, '/src/inner/x.txt': 'inside' });
  await openFiles(page);
  await item(page, 'src').dragTo(item(page, 'dest'));
  // Both show while the folder is copied and not yet removed.
  await expect(page.locator('[data-path="/src"]')).toHaveCount(0);
  await expect(page.locator('[data-path="/dest/src"]')).toHaveAttribute('aria-level', '2');
  expect(await contents(page, '/dest/src/inner/x.txt')).toBe('inside');
  expect(await contents(page, '/src/inner/x.txt')).toBeNull();
});

test('a folder holding a locked file stays where it is', async ({ page }) => {
  await seed(page, { '/dest': null, '/src/locked.txt': 'locked' });
  await page.evaluate(() => new Promise<void>(resolve => {
    const code = `(async () => {
      const root = await navigator.storage.getDirectory();
      const dir = await root.getDirectoryHandle('src');
      const file = await dir.getFileHandle('locked.txt');
      self.handle = await file.createSyncAccessHandle();
      postMessage('locked');
    })();`;
    const worker = new Worker(URL.createObjectURL(new Blob([code], { type: 'text/javascript' })));
    (window as { locker?: Worker }).locker = worker;
    worker.onmessage = () => resolve();
  }));
  await openFiles(page);
  await item(page, 'src').dragTo(item(page, 'dest'));
  await expect(page.locator('#files-error')).toHaveText('locked.txt is open in a running script.');
  await page.evaluate(() => (window as { locker?: Worker }).locker?.terminate());
  expect(await contents(page, '/src/locked.txt')).toBe('locked');
  expect(await page.evaluate(async () => {
    const dest = await (await navigator.storage.getDirectory()).getDirectoryHandle('dest');
    for await (const _ of (dest as unknown as { values(): AsyncIterable<unknown> }).values()) return false;
    return true;
  })).toBe(true);
});

test('the Files tab is read-only while a script runs', async ({ page }) => {
  await seed(page, { '/kept.txt': 'kept' });
  await source(page, 'import time\ntime.sleep 1000\n');
  await page.getByRole('button', { name: 'Run', exact: true }).click();
  await expect(page.getByRole('button', { name: 'Stop', exact: true })).toBeEnabled();
  await openFiles(page);
  await expect(page.locator('#files-note')).toBeVisible();
  for (const name of ['Upload', 'New folder', 'Delete']) await expect(button(page, name)).toBeDisabled();
  await item(page, 'kept.txt').click();
  await expect(button(page, 'Delete')).toBeDisabled();
  await expect(button(page, 'Download')).toBeEnabled();

  await page.getByRole('button', { name: 'Stop', exact: true }).click();
  await expect(page.locator('#run-summary')).toHaveText(/^Cancelled after /);
  await openFiles(page);
  await expect(page.locator('#files-note')).toBeHidden();
  await expect(button(page, 'Delete')).toBeEnabled();
});

test('a file a script leaves open is released when its run ends', async ({ page }) => {
  await source(page, 'import fs\nlet held = fs.open /held.txt w\nheld.write "held"\n');
  await run(page);
  await openFiles(page);
  await item(page, 'held.txt').click();
  await button(page, 'Delete').click();
  await page.getByRole('dialog', { name: 'Delete file' }).getByRole('button', { name: 'Delete' }).click();
  await expect(page.getByRole('treeitem')).toHaveCount(0);
  await expect(page.locator('#files-error')).toBeEmpty();
});

test('a locked file gives an error, and the tree still works', async ({ page }) => {
  await seed(page, { '/locked.txt': 'locked' });
  // A worker holds the file's sync access handle, as a running script would.
  await page.evaluate(() => new Promise<void>(resolve => {
    const code = `(async () => {
      const root = await navigator.storage.getDirectory();
      const file = await root.getFileHandle('locked.txt');
      self.handle = await file.createSyncAccessHandle();
      postMessage('locked');
    })();`;
    const worker = new Worker(URL.createObjectURL(new Blob([code], { type: 'text/javascript' })));
    (window as { locker?: Worker }).locker = worker;
    worker.onmessage = () => resolve();
  }));
  await openFiles(page);
  await item(page, 'locked.txt').click();
  await button(page, 'Delete').click();
  await page.getByRole('dialog', { name: 'Delete file' }).getByRole('button', { name: 'Delete' }).click();
  await expect(page.locator('#files-error')).toHaveText('locked.txt is open in a running script.');
  await expect(item(page, 'locked.txt')).toBeVisible();

  await page.evaluate(() => (window as { locker?: Worker }).locker?.terminate());
  await item(page, 'locked.txt').click();
  await button(page, 'Delete').click();
  await page.getByRole('dialog', { name: 'Delete file' }).getByRole('button', { name: 'Delete' }).click();
  await expect(page.getByRole('treeitem')).toHaveCount(0);
  await expect(page.locator('#files-error')).toBeEmpty();
});

test('an entry moves from the keyboard, announced as it goes', async ({ page }) => {
  await seed(page, { '/dest': null, '/m.txt': 'moving' });
  await openFiles(page);
  await item(page, 'm.txt').click();
  await page.keyboard.press('Control+Shift+KeyD');
  await expect(page.locator('#files-status')).toContainText('Moving /m.txt');
  await page.keyboard.press('ArrowUp');
  await expect(page.locator('#files-status')).toContainText('into /dest');
  await page.keyboard.press('Enter');
  await expect(item(page, 'm.txt')).toHaveAttribute('aria-level', '2');
  expect(await contents(page, '/dest/m.txt')).toBe('moving');
});

test('a folder moves from the keyboard', async ({ page }) => {
  await seed(page, { '/dest': null, '/src/inner/x.txt': 'inside' });
  await openFiles(page);
  await item(page, 'src').click();
  await page.keyboard.press('Control+Shift+KeyD');
  await expect(page.locator('#files-status')).toContainText('Moving /src');
  await page.keyboard.press('ArrowUp');
  await expect(page.locator('#files-status')).toContainText('into /dest');
  await page.keyboard.press('Enter');
  // Both show while the folder is copied and not yet removed.
  await expect(page.locator('[data-path="/src"]')).toHaveCount(0);
  await expect(page.locator('[data-path="/dest/src"]')).toHaveAttribute('aria-level', '2');
  expect(await contents(page, '/dest/src/inner/x.txt')).toBe('inside');
  expect(await contents(page, '/src/inner/x.txt')).toBeNull();
});

test('/tmp is emptied when the page loads', async ({ page }) => {
  await seed(page, { '/tmp/left.txt': 'left', '/kept.txt': 'kept' });
  await page.reload();
  await expect(page.getByRole('button', { name: 'Run', exact: true })).toBeEnabled();
  expect(await contents(page, '/tmp/left.txt')).toBeNull();
  expect(await contents(page, '/kept.txt')).toBe('kept');
});

test('the Files example keeps its files from one run to the next', async ({ page }) => {
  await pick(page, 'Files');
  await run(page);
  await expect(page.locator('#output')).toContainText('run 1\n');
  await run(page);
  await expect(page.locator('#output')).toContainText('run 2\n');
  await expect(page.locator('#output')).toContainText('errors-2.txt');
  await openFiles(page);
  // Clicking a folder expands it.
  await item(page, 'examples').click();
  await item(page, 'files').click();
  await expect(item(page, 'log.txt')).toBeVisible();
});

test('the Checksums example lists the files in storage', async ({ page }) => {
  await seed(page, { '/a.txt': 'alpha', '/d/b.txt': 'beta' });
  await pick(page, 'Checksums');
  await run(page);
  const sha256 = (text: string) => createHash('sha256').update(text).digest('hex');
  await expect(page.locator('#output')).toContainText(`${sha256('alpha')}  /a.txt`);
  await expect(page.locator('#output')).toContainText(`${sha256('beta')}  /d/b.txt`);
  await expect(page.locator('#output')).toContainText('2 files, 9 bytes');
});
