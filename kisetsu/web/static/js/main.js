import { html, render, useEffect, useState } from './ui.js';
import { setErrorHandler, apiFetch } from './api.js';
import { connect, useResource } from './store.js';
import { applyTheme, applyUserAccent, toggleTheme, resolvedTheme, useTheme } from './theme.js';
import { leaveTarget, requestLeave, useNow, useRoute } from './router.js';
import { wait } from './format.js';
import { warmFonts } from './fonts.js';
import { addList, settings, setupStatus, showPage, status } from './data.js';
import { Icon, Spinner } from './components/Icon.js';
import { LoadError } from './components/LoadError.js';
import { ModalHost } from './components/Modal.js';
import { toast, Toasts } from './components/Toast.js';
import { Shows } from './views/Shows.js';
import { Show } from './views/Show.js';
import { Add } from './views/Add.js';
import { Calendar } from './views/Calendar.js';
import { History } from './views/History.js';
import { Feeds } from './views/Feeds.js';
import { Logs } from './views/Logs.js';
import { Settings } from './views/Settings.js';
import { Setup } from './views/Setup.js';

const NAV = [
  ['shows', 'Shows', 'shows'],
  ['calendar', 'Calendar', 'calendar'],
  ['history', 'History', 'history'],
  ['feeds', 'RSS Feeds', 'feeds'],
  ['settings', 'Settings', 'settings'],
  ['logs', 'Logs', 'logs'],
];
const TITLES = { ...Object.fromEntries(NAV.map(([id, label]) => [id, label])), add: 'Add show' };
const CHECK_JOBS = ['startup', 'refresh_feeds', 'sync_anilist', 'backfill'];

function Notes({ info }) {
  if (!info) return null;
  const offline = info.offline;
  const failed = info.episodes ? info.episodes.failed : 0;
  const testing = info.by_status ? info.by_status.testing || 0 : 0;
  const anilist = info.anilist_blocked_until && Date.parse(info.anilist_blocked_until) > Date.now();
  const failing = info.failing_feeds || [];
  const stuck = info.qbit_error ? 0 : info.stuck_adds || 0;
  const jobs = Object.entries(info.jobs_failing || {});
  const background = [info.grab_error, ...jobs.map(([name, error]) => `${name}: ${error}`)].filter(Boolean);
  return html`<div class="notes">
    ${info.sandbox ? html`<span class="pill pill-info" title="A throwaway copy: downloads are pretended and logged (see Logs). qBittorrent and your files are never changed.">Sandbox</span>` : null}
    ${offline ? html`<span class="note-bad" title="Kisetsu did not answer the last check. Trying again.">Not responding</span>` : null}
    ${info.all_paused ? html`<span class="note-warn">Paused</span>` : null}
    ${info.qbit_error ? html`<span class="note-bad" title=${info.qbit_error}>qBittorrent unreachable</span>` : null}
    ${info.feeds === 0 ? html`<button type="button" class="note-bad" onClick=${() => requestLeave('feeds')} title="Nothing can be found or downloaded until you add an RSS feed.">No RSS feeds</button>` : null}
    ${background.length ? html`<button type="button" class="note-bad" onClick=${() => requestLeave('logs')} title=${`${background.join('\n')}\nIt is tried again in a minute. Open the Logs to see more.`}>Background task failing</button>` : null}
    ${testing ? html`<span class="note-info" title="No release found yet for these shows. The feeds are tried by priority.">${testing} Searching</span>` : null}
    ${stuck ? html`<span class="note-bad" title=${`${stuck} episode${stuck === 1 ? ' was' : 's were'} added but qBittorrent never showed ${stuck === 1 ? 'it' : 'them'} (or kept refusing ${stuck === 1 ? 'it' : 'them'}) for over an hour, though it answers. Check that qBittorrent can download: its network or VPN, free space and the save folder. Kisetsu keeps trying.`}>qBittorrent isn't picking up new torrents</span>` : null}
    ${failed ? html`<button type="button" class="note-bad" onClick=${() => requestLeave('history')} title="Episodes that could not be downloaded. Open the History to see why.">${failed} Failed</button>` : null}
    ${failing.length ? html`<button type="button" class="note-warn" onClick=${() => requestLeave('feeds')} title=${`Could not read: ${failing.join(', ')}. Open the RSS Feeds to see why.`}>${failing.length} feed${failing.length === 1 ? '' : 's'} failing</button>` : null}
    ${anilist ? html`<span class="note-warn" title="AniList is limiting requests or not answering. Downloads carry on meanwhile.">AniList paused</span>` : null}
  </div>`;
}

function NextCheck({ info, at }) {
  const now = useNow();
  if (!info) return html`<span>…</span>`;
  const running = (info.running || []).some(name => CHECK_JOBS.includes(name));
  if (running) return html`<span>Checking…</span>`;
  if (info.next_feed_read_in === null || info.next_feed_read_in === undefined) {
    return html`<span>${info.feeds === 0 ? 'No feeds' : !info.ready ? 'Starting…' : 'Idle'}</span>`;
  }
  const left = info.next_feed_read_in - (now - at) / 1000;
  return html`<span>${left <= 0 ? 'Checking…' : wait(left)}</span>`;
}

function Sidebar({ route, open, onClose, info, at }) {
  useTheme();
  const [busy, setBusy] = useState(false);
  const running = (info && (info.running || []).some(name => CHECK_JOBS.includes(name))) || busy;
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
  const badge = (id) => {
    if (!info) return null;
    if (id === 'shows') return info.shows;
    return null;
  };
  const light = resolvedTheme() === 'light';
  return html`
    ${open ? html`<div class="backdrop" onClick=${onClose}></div>` : null}
    <aside class=${`sidebar${open ? ' open' : ''}`} aria-label="Kisetsu">
      <div class="brand">
        <span>Kisetsu</span>
        <button type="button" class="btn plain icon-only sm" onClick=${toggleTheme} title=${light ? 'Switch to dark theme' : 'Switch to light theme'} aria-label=${light ? 'Switch to dark theme' : 'Switch to light theme'}>
          <${Icon} name=${light ? 'moon' : 'sun'} />
        </button>
      </div>
      <nav aria-label="Views">
        ${NAV.map(([id, label, icon]) => html`<button type="button" class="nav-item" key=${id} aria-current=${route.name === id || (route.name === 'show' && id === leaveTarget()) || (id === 'shows' && route.name === 'add') ? 'page' : undefined} onClick=${async () => { if (await requestLeave(id) !== false) onClose(); }}>
          <${Icon} name=${icon} /><span>${label}</span>
          ${badge(id) !== null && badge(id) !== undefined ? html`<span class="badge">${badge(id)}</span>` : null}
        </button>`)}
      </nav>
      <div class="foot">
        <div class="next-check"><span>Next check</span><${NextCheck} info=${info} at=${at} /></div>
        <div class="row">
          <button type="button" class="btn sm" style="flex:1" onClick=${sync} disabled=${running} title="Re-sync AniList, read the RSS feeds, grab new episodes and reconcile with qBittorrent">
            ${running ? html`<${Spinner} small />` : null}<span>Sync now</span>
          </button>
          <button type="button" class="btn sm icon-only" onClick=${togglePause} title=${paused ? 'Resume all downloads' : 'Pause all downloads'} aria-label=${paused ? 'Resume all downloads' : 'Pause all downloads'}>
            <${Icon} name=${paused ? 'play' : 'pause'} small />
          </button>
        </div>
      </div>
    </aside>`;
}

// On a show's page the title is a trail: Shows, which leads back, then the show.
function ShowTitle({ id }) {
  const page = useResource(showPage(id));
  const name = page.data ? page.data.title : '';
  return html`<h1 class="crumbs"><button type="button" class="crumb" onClick=${() => requestLeave()} title="Back (Esc)">${TITLES[leaveTarget()] || 'Shows'}</button>${name ? html`<${Icon} name="forward" small /><span class="truncate">${name}</span>` : null}</h1>`;
}

// A picked entry on the Add show page is titled the same way: Add show, which leads back to the list, then the show.
function AddTitle({ id }) {
  const list = useResource(addList);
  const entry = list.data && list.data.entries.find(e => e.anilist_id === id);
  return html`<h1 class="crumbs"><button type="button" class="crumb" onClick=${() => requestLeave('add')} title="Back (Esc)">${TITLES.add}</button>${entry ? html`<${Icon} name="forward" small /><span class="truncate">${entry.title}</span>` : null}</h1>`;
}

function Shell() {
  const route = useRoute();
  const [menu, setMenu] = useState(false);
  const live = useResource(status);
  const online = useResource(settings);
  const info = live.data ? { ...live.data, offline: !!live.error } : null;
  useEffect(() => {
    window.scrollTo(0, 0);
  }, [route.name]);
  useEffect(() => {
    if (online.data) applyUserAccent(online.data.accent_color, online.data.accent_tint);
  }, [online.data && online.data.accent_color, online.data && online.data.accent_tint]);
  const View = { shows: Shows, show: Show, add: Add, calendar: Calendar, history: History, feeds: Feeds, logs: Logs, settings: Settings }[route.name];
  const title = TITLES[route.name];
  return html`
    <${Sidebar} route=${route} open=${menu} onClose=${() => setMenu(false)} info=${info} at=${live.at} />
    <main>
      <header class="topbar">
        <div class="row" style="min-width:0">
          <button type="button" class="btn plain icon-only menu-btn" onClick=${() => setMenu(true)} aria-label="Open menu"><${Icon} name="menu" /></button>
          ${route.name === 'show' ? html`<${ShowTitle} id=${route.id} />` : route.name === 'add' && route.id ? html`<${AddTitle} id=${route.id} />` : html`<h1 class="truncate">${title}</h1>`}
        </div>
        <${Notes} info=${info} />
      </header>
      <div class=${`content${route.name === 'show' ? ' flush' : ''}`} id="content"><${View} key=${route.name === 'show' ? `show-${route.id}` : route.name} route=${route} /></div>
    </main>`;
}

function App() {
  const setup = useResource(setupStatus);
  if (!setup.data) return html`<div style="margin:auto">${setup.error ? html`<${LoadError} what="the page" error=${null} reload=${setup.reload} />` : null}</div>`;
  // Setup stays up after it is finished until the user has confirmed (or put off) the first downloads.
  const inSetup = !setup.data.setup_completed || setup.data.reviewing;
  return html`${inSetup ? html`<${Setup} sandbox=${setup.data.sandbox} reviewing=${setup.data.reviewing} />` : html`<${Shell} />`}<${ModalHost} /><${Toasts} />`;
}

setErrorHandler((message) => toast(message, 'error'));
applyTheme();
connect();
render(html`<${App} />`, document.getElementById('app'));
warmFonts();
