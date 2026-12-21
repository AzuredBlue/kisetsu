// Menus: a list of choices that opens at its button, by pointer or keyboard.
import { html, useEffect, useLayoutEffect, useRef, useState } from '../ui.js';
import { Icon } from '../components/Icon.js';

// The open list. The arrow keys, Home, End and the first letters move through it; Escape and a press outside close it.
function Popup({ anchor, role, label, onClose, wide, children }) {
  const box = useRef(null);
  const typed = useRef({ text: '', at: 0 });
  const items = () => [...box.current.querySelectorAll('[role="option"], [role="menuitem"]')].filter(el => !el.disabled);
  useLayoutEffect(() => {
    const el = box.current;
    const at = anchor.current.getBoundingClientRect();
    if (wide) el.style.minWidth = `${at.width}px`;
    const below = window.innerHeight - at.bottom - 16, above = at.top - 16;
    const up = below < Math.min(el.scrollHeight, 240) && above > below;
    el.style.maxHeight = `${Math.max(120, Math.min(up ? above : below, 416))}px`;
    el.classList.toggle('up', up);
    const left = Math.min(wide || at.left < window.innerWidth / 2 ? at.left : at.right - el.offsetWidth, window.innerWidth - el.offsetWidth - 8);
    el.style.left = `${Math.max(8, left)}px`;
    el.style[up ? 'bottom' : 'top'] = `${up ? window.innerHeight - at.top + 4 : at.bottom + 4}px`;
    (el.querySelector('[aria-selected="true"]') || items()[0] || el).focus();
  }, []);
  useEffect(() => {
    const outside = (e) => { if (!box.current.contains(e.target) && !anchor.current.contains(e.target)) onClose(); };
    const moved = (e) => { if (!box.current.contains(e.target)) onClose(); };
    document.addEventListener('pointerdown', outside, true);
    document.addEventListener('scroll', moved, true);
    window.addEventListener('resize', onClose);
    return () => {
      document.removeEventListener('pointerdown', outside, true);
      document.removeEventListener('scroll', moved, true);
      window.removeEventListener('resize', onClose);
    };
  }, []);
  const onKey = (e) => {
    const list = items();
    const at = list.indexOf(document.activeElement);
    let next = null;
    if (e.key === 'Escape' || e.key === 'Tab') {
      if (e.key === 'Escape') e.preventDefault();
      e.stopPropagation();
      onClose();
      anchor.current.focus();
      return;
    }
    if (e.key === 'ArrowDown') next = list[(at + 1) % list.length];
    else if (e.key === 'ArrowUp') next = list[(at - 1 + list.length) % list.length];
    else if (e.key === 'Home') next = list[0];
    else if (e.key === 'End') next = list[list.length - 1];
    else if (e.key.length === 1 && e.key !== ' ' && !e.ctrlKey && !e.metaKey && !e.altKey) {
      const now = Date.now();
      typed.current = { text: (now - typed.current.at < 700 ? typed.current.text : '') + e.key.toLowerCase(), at: now };
      next = list.find(el => el.textContent.trim().toLowerCase().startsWith(typed.current.text));
    } else return;
    e.preventDefault();
    if (next) next.focus();
  };
  return html`<div class="menu" ref=${box} role=${role} aria-label=${label} tabindex="-1" onKeyDown=${onKey}>${children}</div>`;
}

// One choice out of a list, in the place of a <select>. `options` are [value, label].
export function Select({ id, value, options, onChange, disabled = false }) {
  const [open, setOpen] = useState(false);
  const button = useRef(null);
  const chosen = options.find(o => o[0] === value) || options[0];
  const pick = (v) => { setOpen(false); button.current.focus(); if (v !== value) onChange(v); };
  const onKey = (e) => { if ((e.key === 'ArrowDown' || e.key === 'ArrowUp') && !open) { e.preventDefault(); setOpen(true); } };
  return html`<button type="button" id=${id} disabled=${disabled} ref=${button} class=${`field select${open ? ' open' : ''}`} aria-haspopup="listbox" aria-expanded=${String(open)} onClick=${() => setOpen(!open)} onKeyDown=${onKey}>
      <span class="truncate">${chosen ? chosen[1] : ''}</span><${Icon} name="drop" />
    </button>
    ${open ? html`<${Popup} anchor=${button} role="listbox" wide onClose=${() => setOpen(false)}>
      <div class="menu-group">${options.map(([v, text]) => html`<button type="button" role="option" key=${v} class="menu-item" aria-selected=${String(v === value)} onClick=${() => pick(v)}><${Icon} name="tick" /><span>${text}</span></button>`)}</div>
    <//>` : null}`;
}

// An icon button that opens a menu of actions. `groups` hold [icon, label, action, disabled] rows; `head` is shown above them.
export function MenuButton({ label, icon = 'more', head = null, groups }) {
  const [open, setOpen] = useState(false);
  const button = useRef(null);
  return html`<button type="button" ref=${button} class="btn plain icon-only" aria-haspopup="menu" aria-expanded=${String(open)} aria-label=${label} title=${label} onClick=${() => setOpen(!open)}><${Icon} name=${icon} /></button>
    ${open ? html`<${Popup} anchor=${button} role="menu" label=${label} onClose=${() => setOpen(false)}>
      ${head ? html`<div class="menu-head">${head}</div>` : null}
      ${groups.map((rows, i) => html`<div class="menu-group" role="group" key=${i}>${rows.map(([name, text, action, disabled]) => html`<button type="button" role="menuitem" key=${text} class="menu-item" disabled=${disabled} onClick=${() => { setOpen(false); button.current.focus(); action(); }}><${Icon} name=${name} /><span>${text}</span></button>`)}</div>`)}
    <//>` : null}`;
}
