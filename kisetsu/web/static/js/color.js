export const KISETSU_ACCENT = 'kisetsu';
// A saved accent is one of these hexes or a custom colour. It is the seed: the colours drawn come from its hue and chroma.
export const ACCENT_PRESETS = [
  ['Teal', '#2dd4bf'], ['Sky', '#38bdf8'], ['Indigo', '#818cf8'], ['Violet', '#a78bfa'], ['Pink', '#f472b6'],
  ['Rose', '#fb7185'], ['Orange', '#fb923c'], ['Amber', '#fbbf24'], ['Lime', '#a3e635'], ['Emerald', '#34d399'],
];

export function hslToRgb(h, s, l) {
  const c = (1 - Math.abs(2 * l - 1)) * s;
  const x = c * (1 - Math.abs(((h / 60) % 2) - 1));
  const m = l - c / 2;
  const [r, g, b] = h < 60 ? [c, x, 0] : h < 120 ? [x, c, 0] : h < 180 ? [0, c, x] : h < 240 ? [0, x, c] : h < 300 ? [x, 0, c] : [c, 0, x];
  return [r + m, g + m, b + m].map(v => Math.round(v * 255));
}

function srgbToLinear(v) {
  v /= 255;
  return v <= 0.04045 ? v / 12.92 : Math.pow((v + 0.055) / 1.055, 2.4);
}

export function rgbToOklch([r, g, b]) {
  const [lr, lg, lb] = [r, g, b].map(srgbToLinear);
  const l = Math.cbrt(0.4122214708 * lr + 0.5363325363 * lg + 0.0514459929 * lb);
  const m = Math.cbrt(0.2119034982 * lr + 0.6806995451 * lg + 0.1073969566 * lb);
  const s = Math.cbrt(0.0883024619 * lr + 0.2817188376 * lg + 0.6299787005 * lb);
  const L = 0.2104542553 * l + 0.7936177850 * m - 0.0040720468 * s;
  const a = 1.9779984951 * l - 2.4285922050 * m + 0.4505937099 * s;
  const bb = 0.0259040371 * l + 0.7827717662 * m - 0.8086757660 * s;
  return [L, Math.hypot(a, bb), (Math.atan2(bb, a) * 180 / Math.PI + 360) % 360];
}

function oklchToLinear(L, C, h) {
  const a = C * Math.cos(h * Math.PI / 180), b = C * Math.sin(h * Math.PI / 180);
  const l = Math.pow(L + 0.3963377774 * a + 0.2158037573 * b, 3);
  const m = Math.pow(L - 0.1055613458 * a - 0.0638541728 * b, 3);
  const s = Math.pow(L - 0.0894841775 * a - 1.2914855480 * b, 3);
  return [
    4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s,
    -1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s,
    -0.0041960863 * l - 0.7034186147 * m + 1.7076147010 * s,
  ];
}

function oklchToRgb(L, C, h) {
  return oklchToLinear(L, C, h).map(v => {
    const c = v <= 0.0031308 ? v * 12.92 : 1.055 * Math.pow(v, 1 / 2.4) - 0.055;
    return Math.round(Math.min(1, Math.max(0, c)) * 255);
  });
}

// The largest chroma up to C that stays inside sRGB: pulling a colour towards grey keeps its hue,
// clipping a channel would shift it.
function fitChroma(L, C, h) {
  const inGamut = (c) => oklchToLinear(L, c, h).every(v => v >= -0.0005 && v <= 1.0005);
  if (inGamut(C)) return C;
  let lo = 0, hi = C;
  for (let i = 0; i < 12; i++) {
    const mid = (lo + hi) / 2;
    if (inGamut(mid)) lo = mid; else hi = mid;
  }
  return lo;
}

export function hexToRgb(hex) {
  const n = parseInt(hex.slice(1), 16);
  return [n >> 16 & 255, n >> 8 & 255, n & 255];
}

// A poster's AniList colour as title text: its hue at one OKLCH lightness per theme, so every hue
// reads equally bright (above 5:1 on the page). Near-grey posters have no hue to show and get null.
export function posterTextColor(hex, mode = 'dark') {
  if (!/^#[0-9a-f]{6}$/i.test(hex || '')) return null;
  const [, C, h] = rgbToOklch(hexToRgb(hex));
  if (C < 0.03) return null;
  const L = mode === 'light' ? 0.45 : 0.8;
  return oklchToRgb(L, fitChroma(L, Math.min(0.17, Math.max(0.08, C)), h), h).join(' ');
}

// The colours a poster's bottom edge lends its card on hover: the edge's hue at one OKLCH lightness per
// theme, so the panel under the poster carries the art on and the title on it reads. A near-grey edge
// keeps its grey panel but has no hue worth giving the title, so its text stays null.
export function posterEdgeColors(hex, mode = 'dark') {
  if (!/^#[0-9a-f]{6}$/i.test(hex || '')) return null;
  const [, C, h] = rgbToOklch(hexToRgb(hex));
  const light = mode === 'light';
  const [panelL, panelC, textL] = light ? [0.93, 0.04, 0.40] : [0.30, 0.08, 0.84];
  const color = (L, c) => oklchToRgb(L, fitChroma(L, Math.min(c, C), h), h).join(' ');
  return { panel: color(panelL, panelC), text: C < 0.02 ? null : color(textL, 0.14) };
}
