// The Material 3 colour roles, worked out from one seed colour. Colours are HCT: the hue and chroma of CAM16 and the
// lightness of L*, called tone. A role is a palette's hue and chroma at a fixed tone, so a pair of roles keeps the same
// contrast whatever the seed.
import { hexToRgb, hslToRgb, KISETSU_ACCENT } from '../color.js';

// Kisetsu's own seed, the periwinkle of its classic primary button.
const KISETSU_SEED = '#8da2f5';

const toLinear = (v) => { v /= 255; return (v <= 0.04045 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4) * 100; };
const fromLinear = (l) => {
  const v = Math.min(1, Math.max(0, l / 100));
  return Math.round((v <= 0.0031308 ? v * 12.92 : 1.055 * v ** (1 / 2.4) - 0.055) * 255);
};
const yOfTone = (t) => { const f = (t + 16) / 116; return f ** 3 > 216 / 24389 ? f ** 3 * 100 : (116 * f - 16) / (24389 / 27) * 100; };
const toneOfY = (y) => (y > 216 / 24389 ? 116 * Math.cbrt(y) - 16 : 24389 / 27 * y);
const radians = (deg) => deg * Math.PI / 180;

// The standard viewing conditions: sRGB white, a mid-grey background, an average surround.
const VIEW = (() => {
  const [x, y, z] = [95.047, 100, 108.883];
  const white = cones(x, y, z);
  const la = 200 / Math.PI * yOfTone(50) / 100;
  const d = Math.min(1, Math.max(0, 1 - (1 / 3.6) * Math.exp((-la - 42) / 92)));
  const adapt = white.map(w => d * (100 / w) + 1 - d);
  const k4 = (1 / (5 * la + 1)) ** 4;
  const fl = k4 * la + 0.1 * (1 - k4) ** 2 * Math.cbrt(5 * la);
  const n = yOfTone(50) / 100;
  const nbb = 0.725 / n ** 0.2;
  const [r, g, b] = white.map((w, i) => { const t = (fl * adapt[i] * w / 100) ** 0.42; return 400 * t / (t + 27.13); });
  return { n, nbb, fl, adapt, aw: (40 * r + 20 * g + b) / 20 * nbb, cz: 0.69 * (1.48 + Math.sqrt(n)), inner: (1.64 - 0.29 ** n) ** 0.73 };
})();

function cones(x, y, z) {
  return [0.401288 * x + 0.650173 * y - 0.051461 * z, -0.250268 * x + 1.204414 * y + 0.045854 * z, -0.002079 * x + 0.048952 * y + 0.953127 * z];
}

const eccentricity = (hue) => 0.25 * (Math.cos(radians(hue) + 2) + 3.8);

export function hctOf(rgb) {
  const [r, g, b] = rgb.map(toLinear);
  const y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
  const [ra, ga, ba] = cones(0.41233895 * r + 0.35762064 * g + 0.18051042 * b, y, 0.01932141 * r + 0.11916382 * g + 0.95034478 * b)
    .map((c, i) => { const v = VIEW.adapt[i] * c; const t = (VIEW.fl * Math.abs(v) / 100) ** 0.42; return Math.sign(v) * 400 * t / (t + 27.13); });
  const a = (11 * ra - 12 * ga + ba) / 11, bb = (ra + ga - 2 * ba) / 9;
  const hue = (Math.atan2(bb, a) * 180 / Math.PI + 360) % 360;
  const j = Math.max(0, (40 * ra + 20 * ga + ba) / 20 * VIEW.nbb / VIEW.aw) ** VIEW.cz;
  const t = 50000 / 13 * eccentricity(hue) * VIEW.nbb * Math.hypot(a, bb) / ((20 * ra + 20 * ga + 21 * ba) / 20 + 0.305);
  return [hue, t ** 0.9 * VIEW.inner * Math.sqrt(j), toneOfY(y / 100)];
}

// The sRGB colour of exactly this hue, chroma and tone, or null when the screen has none.
function exact(hue, chroma, tone) {
  const y = yOfTone(tone);
  const sin = Math.sin(radians(hue)), cos = Math.cos(radians(hue));
  const p1 = eccentricity(hue) * (50000 / 13) * VIEW.nbb;
  let j = Math.sqrt(y) * 11;
  for (let round = 0; round < 5; round++) {
    const t = (chroma === 0 ? 0 : chroma / Math.sqrt(j / 100) / VIEW.inner) ** (1 / 0.9);
    const p2 = VIEW.aw * (j / 100) ** (1 / VIEW.cz) / VIEW.nbb;
    const gamma = 23 * (p2 + 0.305) * t / (23 * p1 + 11 * t * cos + 108 * t * sin);
    const a = gamma * cos, b = gamma * sin;
    const [r, g, bl] = [(460 * p2 + 451 * a + 288 * b) / 1403, (460 * p2 - 891 * a - 261 * b) / 1403, (460 * p2 - 220 * a - 6300 * b) / 1403]
      .map(v => Math.sign(v) * Math.max(0, 27.13 * Math.abs(v) / (400 - Math.abs(v))) ** (1 / 0.42));
    const linear = [
      1373.2198709594231 * r - 1100.4251190754821 * g - 7.278681089101213 * bl,
      -271.815969077903 * r + 559.6580465940733 * g - 32.46047482791194 * bl,
      1.9622899599665666 * r - 57.173814538844006 * g + 308.7233197812385 * bl,
    ];
    if (linear.some(v => !(v >= 0))) return null;
    const found = 0.2126 * linear[0] + 0.7152 * linear[1] + 0.0722 * linear[2];
    if (found <= 0) return null;
    if (round === 4 || Math.abs(found - y) < 0.002) return linear.some(v => v > 100.01) ? null : linear.map(fromLinear);
    j -= (found - y) * j / (2 * found);
  }
  return null;
}

const toHex = (rgb) => `#${rgb.map(v => v.toString(16).padStart(2, '0')).join('')}`;

// The nearest colour the screen has: the chroma gives way, the hue and tone stay.
export function hct(hue, chroma, tone) {
  if (tone <= 0 || tone >= 100) return tone <= 0 ? '#000000' : '#ffffff';
  // No chroma in CAM16 is a faintly warm white under these conditions; without a tint the greys are plain.
  if (!chroma) return toHex([0, 0, 0].fill(fromLinear(yOfTone(tone))));
  const whole = exact(hue, chroma, tone);
  if (whole) return toHex(whole);
  let lo = 0, hi = chroma;
  let best = exact(hue, 0, tone) || [0, 0, 0].fill(fromLinear(yOfTone(tone)));
  for (let i = 0; i < 12; i++) {
    const mid = (lo + hi) / 2;
    const found = exact(hue, mid, tone);
    if (found) { best = found; lo = mid; } else hi = mid;
  }
  return toHex(best);
}

// The chroma the surfaces and the outlines take from the hue. Light surfaces take less than dark ones.
const TINTS = {
  dark: { off: [0, 0], subtle: [14, 18], full: [26, 28] },
  light: { off: [0, 0], subtle: [8, 12], full: [18, 22] },
};

// Colours with a meaning of their own, each turned a little towards the seed's hue so they sit with it.
const MEANINGS = { ok: [148, 50], warn: [78, 58], info: [248, 46] };
const turned = (hue, towards) => {
  const gap = 180 - Math.abs(Math.abs(hue - towards) - 180);
  return (hue + ((towards - hue + 360) % 360 <= 180 ? 1 : -1) * Math.min(15, gap / 2) + 360) % 360;
};

const SURFACE_NAMES = ['surface', 'surface-container-low', 'surface-container', 'surface-container-high', 'surface-container-highest'];
const SURFACES = { dark: [6, 10, 12, 17, 22], light: [98, 96, 94, 92, 90] };

function accentRoles({ hue, chroma, third }, dark) {
  const [main, on, box, onBox] = dark ? [80, 20, 30, 90] : [40, 100, 90, 30];
  const roles = {};
  [['primary', hue, chroma[0]], ['secondary', hue, chroma[1]], ['tertiary', third, chroma[2]]].forEach(([name, h, c]) => {
    Object.assign(roles, { [name]: hct(h, c, main), [`on-${name}`]: hct(h, c, on), [`${name}-container`]: hct(h, c, box), [`on-${name}-container`]: hct(h, c, onBox) });
  });
  Object.keys(MEANINGS).forEach(name => {
    const [h, c] = MEANINGS[name];
    roles[name] = hct(chroma[0] ? turned(h, hue) : h, c, main);
  });
  return roles;
}

function surfaceRoles(hue, steps, dark) {
  // Yellow hues get up to half the chroma on dark surfaces.
  const keep = dark ? 1 - 0.5 * Math.exp(-(((hue - 100) / 30) ** 2)) : 1;
  const [neutral, variant] = steps.map(c => c * keep);
  const text = Math.min(neutral, 8);
  const roles = {};
  SURFACES[dark ? 'dark' : 'light'].forEach((tone, i) => { roles[SURFACE_NAMES[i]] = hct(hue, neutral, tone); });
  return Object.assign(roles, {
    'on-surface': hct(hue, text, dark ? 90 : 10), 'on-surface-variant': hct(hue, variant, dark ? 80 : 30),
    outline: hct(hue, variant, dark ? 60 : 50), 'outline-variant': hct(hue, variant, dark ? 30 : 80),
    'inverse-surface': hct(hue, text, dark ? 90 : 20), 'inverse-on-surface': hct(hue, text, dark ? 20 : 95),
  });
}

const tintOf = (tint, dark) => { const steps = TINTS[dark ? 'dark' : 'light']; return steps[tint] || steps.subtle; };

// What the palettes are made of for a seed colour. A grey seed gives a grey scheme.
function fromSeed(hex) {
  const [hue, chroma] = hctOf(hexToRgb(hex));
  const grey = chroma < 5;
  return { hue, third: (hue + 60) % 360, chroma: grey ? [0, 0, 0] : [48, 24, 32], grey };
}

const seedOf = (color) => (color === KISETSU_ACCENT ? KISETSU_SEED : color);

const made = new Map();
const once = (key, make) => { if (!made.has(key)) made.set(key, make()); return made.get(key); };

export const schemeFor = (color, tint, mode) => once(`${color}|${tint}|${mode}`, () => {
  const dark = mode !== 'light';
  const source = fromSeed(seedOf(color));
  return { ...accentRoles(source, dark), ...surfaceRoles(source.hue, source.grey ? [0, 0] : tintOf(tint, dark), dark) };
});

const asVars = (roles) => Object.fromEntries(Object.keys(roles).map(name => [`--${name}`, roles[name]]));

// The user's colours as one rule per theme. Kisetsu with a subtle tint is what tokens.css holds, so it needs no rule.
export function schemeCss(color, tint) {
  if (color === KISETSU_ACCENT && (tint === 'subtle' || !(tint in TINTS.dark))) return '';
  const rule = (mode) => {
    const vars = asVars(schemeFor(color, tint, mode));
    return `${mode === 'light' ? ':root[data-theme="light"]' : ':root'}{${Object.keys(vars).map(k => `${k}:${vars[k]}`).join(';')}}`;
  };
  return rule('dark') + rule('light');
}

// A show's palettes from its art: [accent hue, accent saturation, secondary hue, ...] in HSL. Art with little
// colour gives a quieter accent.
function fromArt([h1, s1, h2]) {
  const hueOf = (h, s) => hctOf(hslToRgb(h, s, 0.55))[0];
  const k = Math.min(1, Math.max(0.5, s1 * 2));
  return { hue: hueOf(h1, Math.max(0.4, s1)), third: hueOf(h2, 0.5), chroma: [48 * k, 24 * k, 32 * k] };
}

// The page's roles while a show is open. With the tint off the surfaces keep the user's own.
export function showSchemeVars(hues, tint, mode) {
  return once(`art|${hues.join()}|${tint}|${mode}`, () => {
    const dark = mode !== 'light';
    const source = fromArt(hues);
    return asVars({ ...accentRoles(source, dark), ...(tint === 'off' ? {} : surfaceRoles(source.hue, tintOf(tint, dark), dark)) });
  });
}

// The primary colour a show's own page would have, for its progress bar in a list.
export const showPrimary = (hues, mode) => once(`bar|${hues.join()}|${mode}`, () => {
  const { hue, chroma } = fromArt(hues);
  return hct(hue, chroma[0], mode === 'light' ? 40 : 80);
});

// The three colours a seed gives, for its swatch.
export function swatchColors(color, mode) {
  const { primary, secondary, tertiary, 'on-primary': ink } = schemeFor(color, 'subtle', mode);
  return { primary, secondary, tertiary, ink };
}
