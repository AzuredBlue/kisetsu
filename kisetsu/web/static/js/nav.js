// What the app's navigation holds: the views, the next check and the actions on every show.
import { html, useState } from './ui.js';
import { apiFetch } from './api.js';
import { wait } from './format.js';
import { leaveTarget, useNow } from './router.js';
import { toast } from './components/Toast.js';

export const NAV = [
  ['shows', 'Shows', 'shows'],
  ['calendar', 'Calendar', 'calendar'],
  ['feeds', 'RSS Feeds', 'feeds'],
  ['profiles', 'Profiles', 'profiles'],
  ['settings', 'Settings', 'settings'],
  ['logs', 'Logs', 'logs'],
];
const CHECK_JOBS = ['startup', 'refresh_feeds', 'hunt', 'sync_anilist', 'backfill'];
const checking = (info) => (info.running || []).some(name => CHECK_JOBS.includes(name));

// Whether `route` belongs to the view `id`: a show and the Add show page belong to the one they were opened from.
export const isCurrent = (id, route) => route.name === id || (route.name === 'show' && id === leaveTarget()) || (id === 'shows' && route.name === 'add');

export function NextCheck({ info, at }) {
  if (!info) return html`<span>…</span>`;
  if (checking(info)) return html`<span>Checking…</span>`;
  if (info.next_feed_read_in === null || info.next_feed_read_in === undefined) {
    return html`<span>${info.feeds === 0 ? 'No feeds' : !info.ready ? 'Starting…' : 'Idle'}</span>`;
  }
  return html`<${Countdown} until=${at + info.next_feed_read_in * 1000} />`;
}

function Countdown({ until }) {
  const lastMinute = until - 60000;
  const now = useNow(...(Date.now() < lastMinute ? [60000, lastMinute] : [1000, until]));
  const left = (until - now) / 1000;
  return html`<span>${left <= 0 ? 'Checking…' : wait(left)}</span>`;
}

// Syncing now, and pausing or resuming every show.
export function useDownloads(info) {
  const [busy, setBusy] = useState(false);
  const paused = info && info.all_paused;
  const sync = async () => {
    setBusy(true);
    try { await apiFetch('/api/refresh', { method: 'POST' }); } catch (err) { /* shown by apiFetch */ }
    setBusy(false);
  };
  const togglePause = async () => {
    try {
      await apiFetch(paused ? '/api/shows/resume-all' : '/api/shows/pause-all', { method: 'POST' });
      toast(paused ? 'All downloads resumed.' : 'All downloads paused. Torrents already added carry on.', 'success');
    } catch (err) { /* shown by apiFetch */ }
  };
  return { running: (info && checking(info)) || busy, paused, sync, togglePause };
}
