// What the downloads under way add up to: which are new, which have just finished, and how far they are together.
import { useEffect, useState } from './ui.js';
import { downloads } from './data.js';
import { catchingUp } from './store.js';
import { flyIn } from './fly.js';

// How long a finished download is shown as such.
const FINISHED_MS = 4000;
const MAX_FLIGHTS = 4;
const FLIGHT_GAP_MS = 220;

const WORDS = {
  downloading: 'Downloading', starting: 'Starting', checking: 'Checking files', waiting: 'Waiting for peers', queued: 'Queued in qBittorrent',
  paused: 'Paused', stalled: 'Stalled', retrying: 'Retrying', offline: 'qBittorrent unreachable', error: 'Failed', done: 'Downloaded',
};
// Of several downloads, the one that tells how they are doing together is the first of these.
const ORDER = ['downloading', 'starting', 'checking', 'error', 'stalled', 'retrying', 'offline', 'waiting', 'queued', 'paused', 'done'];
const MOVING = ['downloading', 'starting', 'checking', 'waiting', 'queued'];

export const word = (item) => (item.replacing && item.state === 'downloading' ? 'Replacing' : WORDS[item.state]);
export const percent = (progress) => (progress === null ? null : Math.floor(progress * 100));

// Recent downloads seen; those since the last time nothing was under way, by id; and the shows whose poster has not landed yet.
const seen = new Set();
const byShow = new Map();
const watchers = new Map();
const run = new Map();
const finished = new Set();
const arriving = new Set();

function finish(id) {
  finished.add(id);
  setTimeout(() => { finished.delete(id); downloads.notify(); }, FINISHED_MS);
}

function track() {
  if (!downloads.data) return;
  const now = new Map(downloads.data.items.map(item => [item.id, item]));
  run.forEach((item, id) => {
    const latest = now.get(id);
    if (item.state === 'done') return;
    if (latest && !(latest.state === 'done' && catchingUp())) {
      run.set(id, latest);
      if (latest.state === 'done') finish(id);
    } else run.delete(id);
  });
  const fresh = [];
  now.forEach((item, id) => {
    if (item.state === 'done') { seen.add(id); return; }
    run.set(id, item);
    if (!seen.has(id) && MOVING.includes(item.state)) fresh.push(item);
    seen.add(id);
  });
  // Once a download leaves both the response and the current run it need not be remembered.
  for (const id of seen) if (!now.has(id) && !run.has(id)) seen.delete(id);
  if (!finished.size && [...run.values()].every(item => item.state === 'done')) run.clear();
  // Group once per answer, and notify only shows with a current or previous download.
  const changed = new Set(byShow.keys());
  byShow.clear();
  for (const item of run.values()) {
    if (item.state === 'done' && !finished.has(item.id)) continue;
    if (!byShow.has(item.show_id)) byShow.set(item.show_id, []);
    byShow.get(item.show_id).push(item);
    changed.add(item.show_id);
  }
  // Several episodes of a show are one poster.
  const flights = new Set();
  for (const item of fresh) {
    if (flights.size === MAX_FLIGHTS) break;
    if (flights.has(item.show_id) || catchingUp()) continue;
    const i = flights.size;
    flights.add(item.show_id);
    arriving.add(item.show_id);
    setTimeout(() => flyIn(item).then(() => { arriving.delete(item.show_id); downloads.notify(); }), i * FLIGHT_GAP_MS);
  }
  for (const id of changed) watchers.get(id)?.forEach(look => look());
}
downloads.listeners.add(track);

// The state and progress (0 to 1, or null) of several downloads as one, weighed by size.
function together(items) {
  if (!items.length) return { state: null, progress: null };
  const state = ORDER.find(name => items.some(item => item.state === name));
  const known = items.filter(item => item.progress !== null);
  const size = known.reduce((sum, item) => sum + (item.size || 1), 0);
  const progress = known.length ? known.reduce((sum, item) => sum + item.progress * (item.size || 1), 0) / size : null;
  return { state, progress };
}

// The finished ones of this run count as well, so the progress does not fall when one of several finishes.
export const overall = () => together([...run.values()].filter(item => !arriving.has(item.show_id)));
export const active = () => (downloads.data ? downloads.data.items.filter(item => item.state !== 'done') : []);
const sameShow = (a, b) => a.state === b.state && percent(a.progress) === percent(b.progress);

// How a show's own downloads are doing: once its poster has `landed`, so a mark on it appears together with the button's
// ring, or from the start. A card using it is drawn again only when what it shows changes.
export function useShowDownload(id, landed = false) {
  const read = () => together(landed && arriving.has(id) ? [] : byShow.get(id) || []);
  const [held, setHeld] = useState(read);
  useEffect(() => {
    const look = () => setHeld(was => { const next = read(); return sameShow(was, next) ? was : next; });
    look();
    if (!watchers.has(id)) watchers.set(id, new Set());
    const listeners = watchers.get(id);
    listeners.add(look);
    return () => {
      listeners.delete(look);
      if (!listeners.size) watchers.delete(id);
    };
  }, [id, landed]);
  return held;
}
