// Times arrive as UTC ISO strings; they are shown in the viewer's own timezone and written in the browser's language.

const toDate = (iso) => {
  if (!iso) return null;
  const d = new Date(iso);
  return isNaN(d) ? null : d;
};

// A date in the browser's language. `toLocale*String` with options builds a new formatter on every call, which costs
// far more than formatting; a list of rows did that hundreds of times per render. Every option set used names at
// least one field, so the result is the same as theirs.
// Formatters are found by the options object itself, so callers pass options held in a constant.
const formatters = new WeakMap();
const byKey = new Map();
export function formatDate(date, options) {
  let formatter = formatters.get(options);
  if (!formatter) {
    const key = JSON.stringify(options);
    formatter = byKey.get(key) || new Intl.DateTimeFormat([], options);
    byKey.set(key, formatter);
    formatters.set(options, formatter);
  }
  return formatter.format(date);
}

const CLOCK = { hour: '2-digit', minute: '2-digit', hourCycle: 'h23' };
const CLOCK_SECONDS = { hour: '2-digit', minute: '2-digit', second: '2-digit', hourCycle: 'h23' };
const DAY_TIME = { day: '2-digit', month: '2-digit', hour: '2-digit', minute: '2-digit', hourCycle: 'h23' };
const SHORT_DATE = { day: 'numeric', month: 'short' };
const WEEKDAY_TIME = { weekday: 'short', hour: '2-digit', minute: '2-digit', hourCycle: 'h23' };
const LONG_DAY = { weekday: 'long', day: 'numeric', month: 'long' };

export function localTime(iso, seconds = false) {
  const d = toDate(iso);
  if (!d) return '';
  return formatDate(d, seconds ? CLOCK_SECONDS : CLOCK);
}

export function localDateTime(iso) {
  const d = toDate(iso);
  if (!d) return '';
  return formatDate(d, DAY_TIME);
}

export function localDate(iso) {
  const d = toDate(iso);
  if (!d) return '';
  return formatDate(d, SHORT_DATE);
}

// "2d 1h" until the time, or "Aired" once it has passed; null without a time.
export function countdown(iso, now = Date.now()) {
  const d = toDate(iso);
  if (!d) return null;
  const seconds = Math.floor((d.getTime() - now) / 1000);
  if (seconds <= 0) return 'Aired';
  const days = Math.floor(seconds / 86400);
  const hours = Math.floor((seconds % 86400) / 3600);
  const minutes = Math.floor((seconds % 3600) / 60);
  if (days >= 7) return `${days}d`;
  if (days > 0) return `${days}d ${hours}h`;
  if (hours > 0) return `${hours}h ${minutes}m`;
  return `${Math.max(1, minutes)}m`;
}

// "Sat 16:30" for a time up to a week out, "Feb 18" beyond that; empty without a time.
export function airTime(iso, now = Date.now()) {
  const d = toDate(iso);
  if (!d) return '';
  if (d.getTime() - now >= 6 * 86400000) return formatDate(d, SHORT_DATE);
  return formatDate(d, WEEKDAY_TIME);
}

export function relativeTime(iso, now = Date.now()) {
  const d = toDate(iso);
  if (!d) return '';
  const seconds = Math.max(0, Math.floor((now - d.getTime()) / 1000));
  if (seconds < 60) return 'just now';
  const minutes = Math.floor(seconds / 60);
  if (minutes < 60) return `${minutes}m ago`;
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return `${hours}h ago`;
  return `${Math.floor(hours / 24)}d ago`;
}

// A heading starts with a capital, as some languages write weekdays and months in lower case.
export const capitalize = (text) => text.charAt(0).toUpperCase() + text.slice(1);

export function dayLabel(iso, now = new Date()) {
  const d = toDate(iso);
  if (!d) return 'Earlier';
  const startOf = (x) => new Date(x.getFullYear(), x.getMonth(), x.getDate()).getTime();
  const days = Math.round((startOf(now) - startOf(d)) / 86400000);
  if (days <= 0) return 'Today';
  if (days === 1) return 'Yesterday';
  return capitalize(formatDate(d, LONG_DAY));
}

// "in 4m", or "in 42s" in the last minute, for a wait of `seconds`.
export function wait(seconds) {
  const total = Math.max(0, Math.floor(seconds));
  if (total <= 0) return 'now';
  if (total < 60) return `in ${total}s`;
  const minutes = Math.floor(total / 60);
  if (minutes < 60) return `in ${minutes}m`;
  const h = Math.floor(minutes / 60);
  const m = minutes % 60;
  return m > 0 ? `in ${h}h ${m}m` : `in ${h}h`;
}

// How full a show's progress bar is, for a season with a known total.
export function progressFraction({ done, total }) {
  return Math.min(1, done / total);
}

export function initials(name) {
  const title = (name || '').replace(/^(\s*(\[[^\]]*\]|\([^)]*\)))+/, '');
  const words = title.split(/\s+/).map(w => w.replace(/^[^\p{L}\p{N}]+/u, '')).filter(Boolean);
  return words.slice(0, 2).map(w => Array.from(w)[0]).join('').toUpperCase() || '?';
}

export function plural(n, one, many = `${one}s`) {
  return `${n} ${n === 1 ? one : many}`;
}

// 1503238553 -> "1.4 GB"
export function fileSize(bytes) {
  return bytes >= 1e9 ? `${(bytes / 1e9).toFixed(1)} GB` : `${Math.max(1, Math.round(bytes / 1e6))} MB`;
}

// "58 s", "2 min" or "1 h 5 min" for a wait of `seconds`.
export function timeLeft(seconds) {
  if (seconds < 60) return `${Math.max(1, Math.round(seconds))} s`;
  const minutes = Math.round(seconds / 60);
  return minutes < 60 ? `${minutes} min` : `${Math.floor(minutes / 60)} h ${minutes % 60} min`;
}

// [10, 9, 8, 3] -> "3, 8–10"
export function episodeLabel(numbers) {
  const runs = [];
  [...numbers].sort((a, b) => a - b).forEach(n => {
    const run = runs[runs.length - 1];
    if (run && run[1] === n - 1) run[1] = n; else runs.push([n, n]);
  });
  return runs.map(([a, b]) => (a === b ? a : `${a}–${b}`)).join(', ');
}

// A show's `release_delay_minutes` is a duration added to an instant, so expected times follow the viewer's timezone.
const FIVE_MINUTES = 5 * 60000;
// A delay shorter than this is not worth a second time next to the air time.
const EXPECTED_SHOWN_FROM = 10;
// An aired episode is late once this long past its expected time.
const LATE_AFTER = 30 * 60000;

// When the release of an episode airing at `iso` usually comes out, to the nearest 5 minutes; null without a learned delay.
export function expectedAt(iso, delayMinutes) {
  const d = toDate(iso);
  if (!d || delayMinutes == null) return null;
  return new Date(Math.round((d.getTime() + delayMinutes * 60000) / FIVE_MINUTES) * FIVE_MINUTES);
}

// The expected time, but only when it says something the air time does not.
export function shownExpected(iso, delayMinutes) {
  return delayMinutes != null && Math.abs(delayMinutes) >= EXPECTED_SHOWN_FROM ? expectedAt(iso, delayMinutes) : null;
}

// For an aired episode not found yet: 'late' once well past its expected time, 'early' before that, null without a learned delay.
export function releaseState(iso, delayMinutes, now = Date.now()) {
  const expected = expectedAt(iso, delayMinutes);
  if (!expected) return null;
  return now - expected.getTime() > LATE_AFTER ? 'late' : 'early';
}

// "usually out ~15:35" for an episode airing at `iso`; empty when there is nothing worth saying.
export function expectedNote(iso, delayMinutes) {
  const expected = shownExpected(iso, delayMinutes);
  return expected ? `usually out ~${localTime(expected.toISOString())}` : '';
}
