// The server data the views read.
import { Resource, keyedResource, resource } from './store.js';

// 'shows' is any change to the shows; 'episodes' is one only to their episodes and downloads, which also names the show
// (`show:<id>`), so the feeds and another show's page are not refetched for it.
export const shows = resource('/api/shows', ['shows', 'episodes']);
export const status = resource('/api/status', ['status', 'shows', 'episodes', 'feeds']);
export const feeds = resource('/api/feeds', ['feeds', 'shows']);
export const settings = resource('/api/settings', ['settings']);
// Whether the notification-area icon is shown, and whether this run can show one.
export const tray = resource('/api/tray', ['tray']);
// Whether Kisetsu starts with Windows, and whether this run can change that.
export const autostart = resource('/api/autostart', ['autostart']);
// This version, and a newer release when there is one.
export const update = resource('/api/update', ['update']);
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
