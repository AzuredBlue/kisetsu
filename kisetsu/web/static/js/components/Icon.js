import { html } from '../ui.js';
import { symbol } from '../m3/icons.js';
import { Loading } from '../m3/Loading.js';

// `filled` is the Material symbol's filled form, for the view that is open.
export function Icon({ name, small = false, filled, class: extra = '' }) {
  return html`<svg class=${`icon${small ? ' icon-sm' : ''}${extra ? ` ${extra}` : ''}`} viewBox="0 -960 960 960" aria-hidden="true"><path d=${symbol(name, filled)} /></svg>`;
}

export function Spinner({ small = false }) {
  return html`<${Loading} small=${small} />`;
}
