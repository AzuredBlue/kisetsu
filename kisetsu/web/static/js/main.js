import { html, render, useEffect, useMemo } from './ui.js';
import { setErrorHandler } from './api.js';
import { connect, useConnection, useResource } from './store.js';
import { applyTheme, applyUserAccent } from './theme.js';
import { leaveTarget, requestLeave, useRoute } from './router.js';
import { NAV, useDownloads } from './nav.js';
import { BarMenu, NavBar, NavRail } from './m3/Navigation.js';
import { DownloadsButton } from './components/Downloads.js';
import { warmFonts } from './fonts.js';
import { addList, settings, setupStatus, showPage, status } from './data.js';
import { Icon } from './components/Icon.js';
import { LoadError } from './components/LoadError.js';
import { ModalHost } from './components/Modal.js';
import { toast, Toasts } from './components/Toast.js';
import { Shows } from './views/Shows.js';
import { Show } from './views/Show.js';
import { Add } from './views/Add.js';
import { Calendar } from './views/Calendar.js';
import { History } from './views/History.js';
import { Profiles } from './views/Profiles.js';
import { Feeds } from './views/Feeds.js';
import { Logs } from './views/Logs.js';
import { Settings } from './views/Settings.js';
import { Setup } from './views/Setup.js';

const TITLES = { ...Object.fromEntries(NAV.map(([id, label]) => [id, label])), add: 'Add show', history: 'Downloads' };

function Notes({ info }) {
  const { togglePause } = useDownloads(info);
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
    ${info.all_paused ? html`<span class="note-warn">All downloads paused</span><button type="button" class="btn plain" onClick=${togglePause}>Resume</button>` : null}
    ${info.qbit_error ? html`<button type="button" class="note-bad" onClick=${() => requestLeave('settings')} title=${`${info.qbit_error}\nOpen the Settings to check its address.`}>qBittorrent unreachable</button>` : null}
    ${info.feeds === 0 ? html`<button type="button" class="note-bad" onClick=${() => requestLeave('feeds')} title="Nothing can be found or downloaded until you add an RSS feed.">No RSS feeds</button>` : null}
    ${background.length ? html`<button type="button" class="note-bad" onClick=${() => requestLeave('logs')} title=${`${background.join('\n')}\nIt is tried again in a minute. Open the Logs to see more.`}>Background task failing</button>` : null}
    ${testing ? html`<span class="note-info" title="No release found yet for these shows. Checking for matching releases.">${testing} searching</span>` : null}
    ${stuck ? html`<span class="note-bad" title=${`${stuck} episode${stuck === 1 ? ' was' : 's were'} added but qBittorrent never showed ${stuck === 1 ? 'it' : 'them'} (or kept refusing ${stuck === 1 ? 'it' : 'them'}) for over an hour, though it answers. Check that qBittorrent can download: its network or VPN, free space and the save folder. Kisetsu keeps trying.`}>qBittorrent isn't picking up new torrents</span>` : null}
    ${failed ? html`<button type="button" class="note-bad" onClick=${() => requestLeave('history')} title="Episodes that could not be downloaded. Open Downloads to see why.">${failed} failed</button>` : null}
    ${failing.length ? html`<button type="button" class="note-warn" onClick=${() => requestLeave('feeds')} title=${`Could not read: ${failing.join(', ')}. Open the RSS Feeds to see why.`}>${failing.length} feed${failing.length === 1 ? '' : 's'} failing</button>` : null}
    ${anilist ? html`<span class="note-warn" title="AniList is limiting requests or not answering. Downloads carry on meanwhile.">AniList paused</span>` : null}
  </div>`;
}

const backIcon = html`<${Icon} name="exit" />`;

// On a show's page the title is a trail: Shows, which leads back, then the show.
function ShowTitle({ id }) {
  const page = useResource(showPage(id));
  const name = page.data ? page.data.title : '';
  return html`<h1 class="crumbs"><button type="button" class="crumb" onClick=${() => requestLeave()} title="Back (Esc)">${backIcon}${TITLES[leaveTarget()] || 'Shows'}</button>${name ? html`<${Icon} name="forward" small /><span class="truncate">${name}</span>` : null}</h1>`;
}

// A picked entry on the Add show page is titled the same way: Add show, which leads back to the list, then the show.
function AddTitle({ id }) {
  const list = useResource(addList);
  const entry = list.data && list.data.entries.find(e => e.anilist_id === id);
  return html`<h1 class="crumbs"><button type="button" class="crumb" onClick=${() => requestLeave('add')} title="Back (Esc)">${backIcon}${TITLES.add}</button>${entry ? html`<${Icon} name="forward" small /><span class="truncate">${entry.title}</span>` : null}</h1>`;
}

function Shell() {
  const route = useRoute();
  const live = useResource(status);
  const online = useResource(settings);
  const connection = useConnection();
  const info = live.data ? { ...live.data, offline: !!live.error || !connection.online } : null;
  useEffect(() => {
    window.scrollTo(0, 0);
  }, [route.name]);
  useEffect(() => {
    if (online.data) applyUserAccent(online.data.accent_color, online.data.accent_tint);
  }, [online.data && online.data.accent_color, online.data && online.data.accent_tint]);
  const View = { shows: Shows, show: Show, add: Add, calendar: Calendar, history: History, feeds: Feeds, profiles: Profiles, logs: Logs, settings: Settings }[route.name];
  // Status changes update the header without reconciling the entire current view.
  const page = useMemo(() => html`<${View} key=${route.name === 'show' ? `show-${route.id}` : route.name} route=${route} />`, [route]);
  const title = TITLES[route.name];
  return html`
    <${NavRail} route=${route} info=${info} at=${live.at} />
    <main>
      <header class="topbar">
        <div class="row" style="min-width:0">
          ${route.name === 'show' ? html`<${ShowTitle} id=${route.id} />` : route.name === 'add' && route.id ? html`<${AddTitle} id=${route.id} />` : html`${route.name === 'add' ? html`<button type="button" class="btn plain icon-only bar-back" onClick=${() => requestLeave('shows')} aria-label="Back to Shows" title="Back to Shows (Esc)">${backIcon}</button>` : null}<h1 class="truncate">${title}</h1>`}
        </div>
        <${Notes} info=${info} />
        <div class="bar-menu"><${DownloadsButton} route=${route} /><${BarMenu} info=${info} at=${live.at} /></div>
      </header>
      <div class=${`content${route.name === 'show' ? ' flush' : ''}`} id="content">${page}</div>
    </main>
    <${NavBar} route=${route} />`;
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
