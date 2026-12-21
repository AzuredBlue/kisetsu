import { html, useEffect, useState } from '../ui.js';
import { Icon } from './Icon.js';

let push = () => {};
const ICONS = { error: 'alert', success: 'check', info: 'info' };
// How long a message stays, by how much there is to read. An error stays until it is dismissed.
const lifetime = (message) => Math.min(10000, Math.max(4000, 2000 + 60 * String(message).length));
let nextId = 1;

export function toast(message, type = 'info') {
  push({ id: nextId++, message, type });
}

function Toast({ item, onClose }) {
  const [held, setHeld] = useState(false);
  useEffect(() => {
    if (item.type === 'error' || held) return undefined;
    const timer = setTimeout(onClose, lifetime(item.message));
    return () => clearTimeout(timer);
  }, [held]);
  return html`<div class=${`toast ${item.type}`} role=${item.type === 'error' ? 'alert' : 'status'} onPointerEnter=${() => setHeld(true)} onPointerLeave=${() => setHeld(false)}>
    <${Icon} name=${ICONS[item.type] || 'info'} />
    <p>${item.message}</p>
    <button class="btn plain icon-only sm" aria-label="Dismiss" onClick=${onClose}><${Icon} name="x" small /></button>
  </div>`;
}

export function Toasts() {
  const [items, setItems] = useState([]);
  useEffect(() => {
    // A message that is already up is shown again instead of twice.
    push = (item) => setItems(list => [...list.filter(t => t.message !== item.message || t.type !== item.type), item]);
    return () => { push = () => {}; };
  }, []);
  const close = (id) => setItems(list => list.filter(t => t.id !== id));
  return html`<div class="toasts">
    ${items.map(t => html`<${Toast} key=${t.id} item=${t} onClose=${() => close(t.id)} />`)}
  </div>`;
}
