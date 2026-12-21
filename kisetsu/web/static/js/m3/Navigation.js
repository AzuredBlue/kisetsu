// The navigation of the Material 3 interface: a rail that is expanded on a wide window, narrow on a medium one (where it
// expands over the page), and a bar at the bottom of a compact one, whose other actions are in the app bar's menu.
import { html, useEffect, useState } from '../ui.js';
import { requestLeave } from '../router.js';
import { resolvedTheme, toggleTheme, useTheme } from '../theme.js';
import { isCurrent, NAV, NextCheck, useDownloads } from '../nav.js';
import { Icon, Spinner } from '../components/Icon.js';
import { DownloadsButton } from '../components/Downloads.js';
import { MenuButton } from './Menu.js';

const KEY = 'kisetsu_rail';
const COMPACT = window.matchMedia('(max-width: 599px)');
const WIDE = window.matchMedia('(min-width: 1200px)');
const saved = () => { try { return localStorage.getItem(KEY) !== 'narrow'; } catch (err) { return true; } };
const save = (open) => { try { localStorage.setItem(KEY, open ? 'expanded' : 'narrow'); } catch (err) { /* only a convenience */ } };

const SYNC_TITLE = 'Re-sync AniList, read the RSS feeds, grab new episodes and reconcile with qBittorrent';
const themeLabel = () => (resolvedTheme() === 'light' ? 'Switch to dark theme' : 'Switch to light theme');
const pauseLabel = (paused) => (paused ? 'Resume all downloads' : 'Pause all downloads');

function Destination({ id, label, icon, route, count = null, onGo }) {
  const current = isCurrent(id, route);
  return html`<button type="button" class="nav-item" aria-current=${current ? 'page' : undefined} onClick=${onGo}>
    <span class="nav-icon"><${Icon} name=${icon} filled=${current} /></span><span class="nav-label">${label}</span>
    ${count !== null ? html`<span class="badge">${count}</span>` : null}
  </button>`;
}

export function NavRail({ route, info, at }) {
  useTheme();
  const [compact, setCompact] = useState(COMPACT.matches);
  const [wide, setWide] = useState(WIDE.matches);
  const [kept, setKept] = useState(saved);
  const [over, setOver] = useState(false);
  const { running, paused, sync, togglePause } = useDownloads(info);
  useEffect(() => {
    const change = () => { setCompact(COMPACT.matches); setWide(WIDE.matches); setOver(false); };
    WIDE.addEventListener('change', change);
    COMPACT.addEventListener('change', change);
    return () => { WIDE.removeEventListener('change', change); COMPACT.removeEventListener('change', change); };
  }, []);
  useEffect(() => {
    if (!over) return undefined;
    const onKey = (e) => { if (e.key === 'Escape') { e.stopPropagation(); setOver(false); } };
    document.addEventListener('keydown', onKey, true);
    return () => document.removeEventListener('keydown', onKey, true);
  }, [over]);
  if (compact) return null;
  const expanded = wide ? kept : over;
  const toggle = () => { if (wide) { setKept(!kept); save(!kept); } else setOver(!over); };
  const label = expanded ? 'Collapse menu' : 'Expand menu';
  return html`
    ${over ? html`<div class="backdrop" onClick=${() => setOver(false)}></div>` : null}
    <div class=${`rail-slot${wide && kept ? ' expanded' : ''}`}><aside class=${`rail${expanded ? ' expanded' : ''}${over ? ' over' : ''}`} aria-label="Kisetsu">
      <div class="rail-head">
        <button type="button" class="btn plain icon-only" aria-expanded=${String(expanded)} aria-label=${label} title=${label} onClick=${toggle}><${Icon} name=${expanded ? 'collapse' : 'menu'} /></button>
        <span class="brand">Kisetsu</span>
        <button type="button" class="btn plain icon-only theme" onClick=${toggleTheme} title=${themeLabel()} aria-label=${themeLabel()}><${Icon} name=${resolvedTheme() === 'light' ? 'moon' : 'sun'} /></button>
      </div>
      <nav aria-label="Views">
        ${NAV.map(([id, text, icon]) => html`<${Destination} key=${id} id=${id} label=${text} icon=${icon} route=${route} count=${id === 'shows' && info ? info.shows : null} onGo=${async () => { if (await requestLeave(id) !== false) setOver(false); }} />`)}
      </nav>
      <div class="rail-foot">
        <div class="next-check" title="Next feed check"><span>Next feed check</span><${NextCheck} info=${info} at=${at} /></div>
        <div class="rail-actions">
          <button type="button" class="btn sync" onClick=${sync} disabled=${running} aria-label="Sync now" title=${SYNC_TITLE}>${running ? html`<${Spinner} small />` : html`<${Icon} name="refresh" />`}<span>Sync now</span></button>
          <${DownloadsButton} route=${route} onGo=${() => setOver(false)} />
          <button type="button" class="btn plain icon-only" onClick=${togglePause} title=${pauseLabel(paused)} aria-label=${pauseLabel(paused)}><${Icon} name=${paused ? 'play' : 'pause'} /></button>
        </div>
      </div>
    </aside></div>`;
}

const inBar = (id) => id !== 'logs' && id !== 'profiles';

export function NavBar({ route }) {
  return html`<nav class="nav-bar" aria-label="Views">
    ${NAV.filter(([id]) => inBar(id)).map(([id, text, icon]) => html`<${Destination} key=${id} id=${id} label=${text} icon=${icon} route=${route} onGo=${() => requestLeave(id)} />`)}
  </nav>`;
}

// What the rail holds beyond the bar's views, on a compact window.
export function BarMenu({ info, at }) {
  useTheme();
  const { running, paused, sync, togglePause } = useDownloads(info);
  const head = html`<span>Next feed check</span><${NextCheck} info=${info} at=${at} />`;
  return html`<${MenuButton} label="Open menu" head=${head} groups=${[
    [['refresh', 'Sync now', sync, running], [paused ? 'play' : 'pause', pauseLabel(paused), togglePause]],
    [...NAV.filter(([id]) => !inBar(id)).map(([id, text, icon]) => [icon, text, () => requestLeave(id)]), [resolvedTheme() === 'light' ? 'moon' : 'sun', themeLabel(), toggleTheme]],
  ]} />`;
}
