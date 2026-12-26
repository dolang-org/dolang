// In-app modal dialogs replacing browser `confirm()` and `prompt()`, styled
// to match the playground's Help dialog.
import { el } from './dom';

let nextDialogId = 0;

export interface ConfirmOptions {
  title: string;
  message: string;
  confirmLabel?: string;
  danger?: boolean;
}

export interface PromptOptions {
  title: string;
  message: string;
  confirmLabel?: string;
  placeholder?: string;
  initialValue?: string;
}

function createDialog(title: string): {
  dialog: HTMLDialogElement;
  body: HTMLElement;
  closeButton: HTMLButtonElement;
} {
  const dialog = el('dialog', 'modal-dialog');
  const titleId = `modal-title-${++nextDialogId}`;
  dialog.setAttribute('aria-labelledby', titleId);

  const header = el('div', 'dialog-title');
  const heading = el('h2', undefined, title);
  heading.id = titleId;
  const closeButton = el('button', undefined, '✕');
  closeButton.type = 'button';
  closeButton.setAttribute('aria-label', 'Close');
  header.append(heading, closeButton);

  const body = el('div', 'dialog-body');
  dialog.append(header, body);
  return { dialog, body, closeButton };
}

/** Shows a styled confirmation dialog and resolves to whether the user confirmed. */
export function confirmDialog(options: ConfirmOptions): Promise<boolean> {
  return new Promise(resolve => {
    const { dialog, body, closeButton } = createDialog(options.title);
    const form = el('form', 'modal-form');
    form.method = 'dialog';

    const message = el('p', 'modal-message', options.message);
    const actions = el('div', 'modal-actions');

    const cancel = el('button', undefined, 'Cancel');
    cancel.type = 'button';

    const confirm = el('button', options.danger ? 'modal-danger' : 'modal-primary', options.confirmLabel ?? 'OK');
    confirm.type = 'submit';
    confirm.value = 'confirm';

    actions.append(cancel, confirm);
    form.append(message, actions);
    body.append(form);

    let confirmed = false;
    form.onsubmit = () => { confirmed = true; };
    cancel.onclick = () => dialog.close();
    closeButton.onclick = () => dialog.close();
    dialog.onclick = event => { if (event.target === dialog) dialog.close(); };
    dialog.addEventListener('close', () => {
      dialog.remove();
      resolve(confirmed);
    }, { once: true });

    document.body.append(dialog);
    dialog.showModal();
    confirm.focus();
  });
}

/** Shows a styled text-input dialog and resolves to the entered value, or `null` if cancelled. */
export function promptDialog(options: PromptOptions): Promise<string | null> {
  return new Promise(resolve => {
    const { dialog, body, closeButton } = createDialog(options.title);
    const form = el('form', 'modal-form');
    form.method = 'dialog';

    const inputId = `modal-input-${nextDialogId}`;
    const label = el('label', 'modal-message', options.message);
    label.htmlFor = inputId;

    const input = el('input', 'modal-input');
    input.id = inputId;
    input.type = 'text';
    input.value = options.initialValue ?? '';
    if (options.placeholder) input.placeholder = options.placeholder;

    const actions = el('div', 'modal-actions');
    const cancel = el('button', undefined, 'Cancel');
    cancel.type = 'button';

    const confirm = el('button', 'modal-primary', options.confirmLabel ?? 'OK');
    confirm.type = 'submit';

    actions.append(cancel, confirm);
    form.append(label, input, actions);
    body.append(form);

    let submitted = false;
    form.onsubmit = () => { submitted = true; };
    cancel.onclick = () => dialog.close();
    closeButton.onclick = () => dialog.close();
    dialog.onclick = event => { if (event.target === dialog) dialog.close(); };
    dialog.addEventListener('close', () => {
      const value = submitted ? input.value : null;
      dialog.remove();
      resolve(value);
    }, { once: true });

    document.body.append(dialog);
    dialog.showModal();
    input.focus();
    input.select();
  });
}
