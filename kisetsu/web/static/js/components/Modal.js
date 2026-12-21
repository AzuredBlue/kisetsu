import { html, useEffect, useRef, useState } from '../ui.js';
import { Icon } from './Icon.js';

let open = () => {};

// Shows a modal built by `build(close, hold)`; resolves with whatever `close` is called with. `hold` takes a function that
// returns true to keep the modal open when Escape or a press outside would close it.
export function showModal(build, { wide = false } = {}) {
  return new Promise(resolve => open({ build, wide, resolve }));
}

// A confirmation's heading, body and buttons; `close` is called with true on confirm and false on cancel.
export function ConfirmFrame({ close, title, body, confirm = 'Confirm', danger = false, cancel = 'Cancel', icon = null }) {
  return html`
    ${icon ? html`<div class="modal-head"><span class=${`modal-badge${danger ? ' danger' : ''}`}><${Icon} name=${icon} /></span><h2>${title}</h2></div>` : html`<h2>${title}</h2>`}
    <div class="body">${body}</div>
    <div class="actions">
      <button class="btn" onClick=${() => close(false)}>${cancel}</button>
      <button class=${`btn ${danger ? 'danger' : 'primary'}`} onClick=${() => close(true)}>${confirm}</button>
    </div>`;
}

export function confirmDialog({ wide = false, ...frame }) {
  return showModal((close) => html`<${ConfirmFrame} close=${close} ...${frame} />`, { wide });
}

export const confirmDiscard = () => confirmDialog({ title: 'Discard unsaved changes?', body: html`<p>The changes on this page have not been saved.</p>`, confirm: 'Discard', danger: true });

export function ModalHost() {
  const [modal, setModal] = useState(null);
  const panel = useRef(null);
  useEffect(() => { open = setModal; return () => { open = () => {}; }; }, []);
  useEffect(() => {
    if (!modal) return undefined;
    const previous = document.activeElement;
    // The dialog is named by its heading.
    const heading = panel.current && panel.current.querySelector('h2');
    if (heading) { heading.id = 'modal-title'; panel.current.setAttribute('aria-labelledby', 'modal-title'); }
    const focusable = panel.current && panel.current.querySelector('input, button.primary, button.danger, button');
    if (focusable) focusable.focus();
    const onKey = (e) => {
      if (e.key === 'Escape') {
        e.stopPropagation();
        dismiss();
        return;
      }
      if (e.key !== 'Tab') return;
      const controls = [...panel.current.querySelectorAll('input, select, textarea, button, a[href], [tabindex]')]
        .filter(el => el.tabIndex >= 0 && !el.disabled && el.getClientRects().length);
      const first = controls[0];
      const last = controls[controls.length - 1];
      if (!controls.includes(document.activeElement) || document.activeElement === (e.shiftKey ? first : last)) {
        e.preventDefault();
        (e.shiftKey ? last : first)?.focus();
      }
    };
    document.addEventListener('keydown', onKey, true);
    return () => { document.removeEventListener('keydown', onKey, true); if (previous && previous.focus) previous.focus(); };
  }, [modal]);
  if (!modal) return null;
  const close = (value) => { setModal(null); modal.resolve(value); };
  const hold = (fn) => { modal.held = fn; };
  const dismiss = () => { if (!modal.held || !modal.held()) close(undefined); };
  return html`<div class="modal-backdrop" onMouseDown=${(e) => { if (e.target === e.currentTarget) dismiss(); }}>
    <div class=${`modal${modal.wide ? ' wide' : ''}`} role="dialog" aria-modal="true" ref=${panel}>${modal.build(close, hold)}</div>
  </div>`;
}

