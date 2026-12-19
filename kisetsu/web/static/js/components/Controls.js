import { html, useLayoutEffect, useRef } from '../ui.js';
import { ACCENT_PRESETS, KISETSU_ACCENT, swatchColor } from '../color.js';
import { isM3 } from '../interface.js';
import { Seg as M3Seg, SetRow as M3SetRow, Swatches as M3Swatches } from '../m3/controls.js';
import { Icon } from './Icon.js';

export const Seg = isM3 ? M3Seg : ClassicSeg;
export const Swatches = isM3 ? M3Swatches : ClassicSwatches;
export const SetRow = isM3 ? M3SetRow : ClassicSetRow;

// A row of mutually exclusive choices. `options` are [value, label] or [value, label, icon].
function ClassicSeg({ value, options, onChange, small = false, icons = false, label }) {
  const box = useRef(null);
  // The highlight is one element that slides to the pressed button.
  useLayoutEffect(() => {
    const el = box.current;
    const place = () => {
      const on = el.querySelector('[aria-pressed="true"]');
      if (!on) { el.style.setProperty('--thumb-w', '0px'); return; }
      // Both read before either is written, so the page is laid out once, not twice.
      const x = on.offsetLeft, w = on.offsetWidth;
      el.style.setProperty('--thumb-x', `${x}px`);
      el.style.setProperty('--thumb-w', `${w}px`);
      requestAnimationFrame(() => el.classList.add('placed'));
    };
    place();
    const watch = new ResizeObserver(place);
    watch.observe(el);
    return () => watch.disconnect();
  }, [value, options.length]);
  return html`<div ref=${box} class=${`seg${small ? ' sm' : ''}${icons ? ' icons' : ''}`} role="group" aria-label=${label}>
    ${options.map(([v, text, icon, title]) => html`<button type="button" key=${v} aria-pressed=${String(value === v)} title=${title} aria-label=${icons ? text : undefined} onClick=${() => onChange(v)}>
      ${icon ? html`<${Icon} name=${icon} small />` : null}${icons ? null : html`<span>${text}</span>`}
    </button>`)}
  </div>`;
}

// Kisetsu, the accent presets and a custom colour picker, each drawn in the accent's bright colour.
function ClassicSwatches({ value, onPick, onPreview }) {
  const kisetsu = value === KISETSU_ACCENT;
  const preset = kisetsu || ACCENT_PRESETS.some(p => p[1] === value);
  const shown = ACCENT_PRESETS.map(([name, hex]) => [name, hex, swatchColor(hex)]);
  const wheel = `conic-gradient(${[...shown, shown[0]].map(s => s[2]).join(', ')})`;
  return html`<div class="swatches">
    <button type="button" class="swatch kisetsu" title="Kisetsu" aria-label="Kisetsu" aria-pressed=${String(kisetsu)} onClick=${() => onPick(KISETSU_ACCENT)}></button>
    ${shown.map(([name, hex, color]) => html`<button type="button" class="swatch" key=${hex} title=${name} aria-label=${name} aria-pressed=${String(hex === value)} style=${`background:${color}`} onClick=${() => onPick(hex)}></button>`)}
    <label class=${`swatch${preset ? '' : ' on'}`} title="Custom colour" style=${`background:${preset ? wheel : swatchColor(value)}`}>
      <input type="color" value=${kisetsu ? ACCENT_PRESETS[0][1] : value} aria-label="Custom colour" onInput=${(e) => onPreview && onPreview(e.target.value)} onChange=${(e) => onPick(e.target.value)} />
    </label>
  </div>`;
}

export function SaveBar({ open, onDiscard, onSave, saving = false, label = 'Save changes' }) {
  return html`<div class="save-bar-slot">
    <div class=${`save-bar${open ? ' open' : ''}`} inert=${!open} aria-hidden=${String(!open)}>
      <span>Unsaved changes</span>
      <div class="actions">
        <button type="button" class="btn sm" onClick=${onDiscard} disabled=${saving}>Discard</button>
        <button type="button" class="btn sm primary" onClick=${onSave} disabled=${saving}>${saving ? 'Saving…' : label}</button>
      </div>
    </div>
  </div>`;
}

// One labelled settings line: name and hint on the left, the control on the right.
function ClassicSetRow({ name, hint, htmlFor, size, children }) {
  return html`<div class="set-row">
    <div class="set-text">
      ${htmlFor ? html`<label class="set-name" for=${htmlFor}>${name}</label>` : html`<div class="set-name">${name}</div>`}
      ${hint ? html`<p class="field-hint">${hint}</p>` : null}
    </div>
    <div class=${`set-ctl${size ? ` ${size}` : ''}`}>${children}</div>
  </div>`;
}
