import { html } from '../ui.js';
import { ACCENT_PRESETS, KISETSU_ACCENT } from '../color.js';
import { useTheme } from '../theme.js';
import { Icon } from './Icon.js';
import { swatchColors } from '../m3/scheme.js';

// Empties the search box it is in and puts the cursor back there.
export function ClearSearch({ onClear }) {
  return html`<button type="button" class="btn plain icon-only" aria-label="Clear" title="Clear (Esc)" onClick=${(e) => { onClear(); e.currentTarget.parentElement.querySelector('input').focus(); }}><${Icon} name="x" small /></button>`;
}

// A switch for a choice between on and off; a connected button group for any other.
export function Seg({ value, options, onChange, small = false, icons = false, label }) {
  if (typeof options[0][0] === 'boolean') {
    return html`<label class="switch-hit"><input type="checkbox" role="switch" class="sr-only" aria-label=${label} checked=${value} onChange=${(e) => { const on = e.target.checked; e.target.checked = value; onChange(on); }} /><span class="switch" aria-hidden="true"></span></label>`;
  }
  return html`<div class=${`seg${small ? ' sm' : ''}${icons ? ' icons' : ''}`} role="group" aria-label=${label}>
    ${options.map(([v, text, icon, title]) => html`<button type="button" key=${v} aria-pressed=${String(value === v)} title=${title} aria-label=${icons ? text : undefined} onClick=${() => onChange(v)}>
      ${icon ? html`<${Icon} name=${icon} />` : null}${icons ? null : html`<span>${text}</span>`}
    </button>`)}
  </div>`;
}

const CUSTOM_START = ACCENT_PRESETS[0][1];

// Each seed as the three colours it gives: the primary above, the secondary and the tertiary below.
export function Swatches({ value, onPick, onPreview }) {
  const { resolved } = useTheme();
  const fill = (color) => {
    const { primary, secondary, tertiary, ink } = swatchColors(color, resolved);
    return `--swatch:conic-gradient(from 270deg, ${primary} 50%, ${tertiary} 0 75%, ${secondary} 0);--swatch-main:${primary};--swatch-ink:${ink}`;
  };
  const tick = html`<span class="swatch-tick"><${Icon} name="tick" /></span>`;
  const preset = value === KISETSU_ACCENT || ACCENT_PRESETS.some(p => p[1] === value);
  const wheel = `--swatch:conic-gradient(${[...ACCENT_PRESETS, ACCENT_PRESETS[0]].map(([, hex]) => swatchColors(hex, resolved).primary).join(', ')})`;
  return html`<div class="swatches">
    ${[['Kisetsu', KISETSU_ACCENT], ...ACCENT_PRESETS].map(([name, color]) => html`<button type="button" class="swatch" key=${color} title=${name} aria-label=${name} aria-pressed=${String(color === value)} style=${fill(color)} onClick=${() => onPick(color)}>${color === value ? tick : null}</button>`)}
    <label class=${`swatch${preset ? '' : ' on'}`} title="Custom colour" style=${preset ? wheel : fill(value)}>
      <input type="color" value=${value === KISETSU_ACCENT ? CUSTOM_START : value} aria-label="Custom colour" onInput=${(e) => onPreview && onPreview(e.target.value)} onChange=${(e) => onPick(e.target.value)} />${preset ? null : tick}
    </label>
  </div>`;
}

// One settings row. A text field carries its name inside it and its hint below; any other control sits at the row's end.
export function SetRow({ name, hint, htmlFor, size, children }) {
  if (htmlFor) {
    return html`<div class=${`set-row field-row${size ? ` ${size}` : ''}`}>
      <div><label class="field-label" for=${htmlFor}>${name}</label>${children}</div>
      ${hint ? html`<p class="field-hint">${hint}</p>` : null}
    </div>`;
  }
  return html`<div class=${`set-row${size ? ` ${size}` : ''}`}>
    <div class="set-text">
      <div class="set-name">${name}</div>
      ${hint ? html`<p class="field-hint">${hint}</p>` : null}
    </div>
    <div class="set-ctl">${children}</div>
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
