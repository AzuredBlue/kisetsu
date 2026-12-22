// The server data the views read.
import { Resource, keyedResource, resource } from './store.js';

// 'shows' is any change to the shows; 'episodes' is one only to their episodes and downloads, which also names the show
// (`show:<id>`), so the feeds and another show's page are not refetched for it.
export const shows = resource('/api/shows', ['shows', 'episodes']);
export const status = resource('/api/status', ['status', 'shows', 'episodes', 'feeds']);
export const profiles = resource('/api/profiles', ['profiles']);
export const feeds = resource('/api/feeds', ['feeds', 'shows']);
// The offer to move an upgraded setup's ranked feeds to one feed; null when there is none.
export const feedMerge = resource('/api/feeds/merge', ['feeds', 'profiles']);
export const settings = resource('/api/settings', ['settings']);
// Whether the notification-area icon is shown, and whether this run can show one.
export const tray = resource('/api/tray', ['tray']);
// Whether Kisetsu starts with Windows, and whether this run can change that.
export const autostart = resource('/api/autostart', ['autostart']);
// This version, and a newer release when there is one. A copy built from source has its commit and how its update goes.
export const update = resource('/api/update', ['update']);
// The downloads under way, which qBittorrent does not announce, so it is asked again while there are any: when the next
// percent or the end is due, every other second where the speed is shown, and less often while nothing moves or another
// window is in use. Like any resource it rests while the page is hidden. With them comes how much of the history is unseen.
const SOONEST_MS = 2000;
const LATEST_MS = 10000;
const WAITING_MS = { waiting: 5000, queued: 15000, paused: 15000, stalled: 15000, retrying: 15000, offline: 15000, error: 15000 };
function nextLook({ state, progress, eta }, closely) {
  if (WAITING_MS[state]) return WAITING_MS[state];
  if (closely || progress === null || eta === null) return SOONEST_MS;
  const percent = eta * 10 / Math.max(1 - progress, 0.01);
  return Math.max(SOONEST_MS, Math.min(percent, eta * 1000, LATEST_MS));
}
class LiveDownloads extends Resource {
  async load() {
    if (this.inflight) return super.load();
    clearTimeout(this.next);
    await super.load();
    // A failed poll has no answer to schedule the next one. Retry even on initial failure.
    if (this.error) this.next = setTimeout(() => this.invalidate(), LATEST_MS);
  }

  take(answer) {
    let wait = Infinity;
    for (const item of answer.items) {
      if (item.state !== 'done') wait = Math.min(wait, nextLook(item, this.closely));
    }
    this.slowed = wait !== Infinity && !document.hasFocus();
    if (wait !== Infinity) this.next = setTimeout(() => this.invalidate(), Math.max(wait, this.slowed ? LATEST_MS : 0));
    return answer;
  }

  // Set by the page that shows speeds while it is open.
  watch(closely) {
    this.closely = closely;
    if (closely) this.invalidate();
  }
}
export const downloads = resource('/api/downloads', ['episodes', 'history', 'seen'], LiveDownloads);
window.addEventListener('focus', () => { if (downloads.slowed) downloads.invalidate(); });
export const history = resource('/api/history?limit=100', ['history']);
// Episodes across every show that need the user's eye (Shows page).
export const attention = resource('/api/attention', ['shows', 'episodes', 'history']);
const LOG_LINES = 300;
// The log lines: a refetch asks only for the lines after the newest one held, and keeps the last LOG_LINES.
class LogLines extends Resource {
  url() {
    const last = this.data && this.data.length ? this.data[this.data.length - 1].seq : null;
    return last === null || !this.run ? this.path : `${this.path}&after=${last}&run=${this.run}`;
  }

  take(answer) {
    this.run = answer.run;
    return (answer.full || !this.data ? answer.lines : this.data.concat(answer.lines)).slice(-LOG_LINES);
  }
}
export const logs = resource(`/api/logs?limit=${LOG_LINES}`, ['logs'], LogLines);
// Requests sent to each site since start (Logs page, sandbox only); the server says when they change, every few seconds at most.
export const requests = resource('/api/requests', ['requests']);
// Changes only when setup is finished (which emits 'settings') or a backup is restored (which emits everything).
export const setupStatus = resource('/api/setup/status', ['settings']);
// The AniList list the Add show view offers, with a flag on the entries already followed.
export const addList = resource('/api/add/list', ['shows']);
export const showPage = (id) => keyedResource(`/api/shows/${id}`, [`show:${id}`, 'shows']);
export const feedMatches = (id) => keyedResource(`/api/shows/${id}/feed-matches`, [`show:${id}`, 'shows', 'feeds']);
export const feedItems = (query) => keyedResource(`/api/feeds/items?${query}`, ['feed_items', 'feeds', 'shows', 'episodes']);
