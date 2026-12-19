// The loading indicator: one shape that turns while it changes into the next. It exists only while something loads.
import { html } from '../ui.js';

// Each shape is a closed curve of as many segments, so one can change into another.
const SEGMENTS = 40;
const wave = (n, depth) => (a) => 1 - depth + depth * Math.cos(n * a);
const ellipse = (x, y) => (a) => x * y / Math.hypot(y * Math.cos(a), x * Math.sin(a));
const SHAPES = [wave(10, 0.08), wave(9, 0.05), wave(5, 0.07), ellipse(1, 0.68), wave(8, 0.09), wave(4, 0.1), ellipse(0.98, 0.78)];

function outline(radius) {
  const at = Array.from({ length: SEGMENTS }, (_, i) => {
    const a = i / SEGMENTS * 2 * Math.PI;
    return [12 + 10.5 * radius(a) * Math.cos(a), 12 + 10.5 * radius(a) * Math.sin(a)];
  });
  const p = (i) => at[(i + SEGMENTS) % SEGMENTS];
  const n = (v) => v.toFixed(2);
  let d = `M${n(at[0][0])} ${n(at[0][1])}`;
  for (let i = 0; i < SEGMENTS; i++) {
    const [a, b, c, e] = [p(i - 1), p(i), p(i + 1), p(i + 2)];
    d += `C${n(b[0] + (c[0] - a[0]) / 6)} ${n(b[1] + (c[1] - a[1]) / 6)} ${n(c[0] - (e[0] - b[0]) / 6)} ${n(c[1] - (e[1] - b[1]) / 6)} ${n(c[0])} ${n(c[1])}`;
  }
  return `${d}Z`;
}

let frames = null;
const STEP = 0.65;
const EASE = '0.3 0 0.1 1';

export function Loading({ small = false }) {
  frames = frames || SHAPES.map(outline);
  const still = window.matchMedia('(prefers-reduced-motion: reduce)').matches;
  const length = `${SHAPES.length * STEP}s`;
  const splines = SHAPES.map(() => EASE).join(';');
  const turns = [...SHAPES, 0].map((_, i) => `${i * 140} 12 12`).join(';');
  return html`<svg class=${`loading${small ? ' small' : ''}`} viewBox="0 0 24 24" aria-hidden="true"><path d=${frames[0]}>
    ${still ? null : html`<animate attributeName="d" dur=${length} repeatCount="indefinite" calcMode="spline" keySplines=${splines} values=${[...frames, frames[0]].join(';')} />
    <animateTransform attributeName="transform" type="rotate" dur=${length} repeatCount="indefinite" calcMode="spline" keySplines=${splines} values=${turns} />`}
  </path></svg>`;
}
