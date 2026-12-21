import { html, useEffect, useMemo, useRef, useState } from '../ui.js';
import { useResource } from '../store.js';
import { useReorder } from '../reorder.js';
import { go, useNow } from '../router.js';
import { shows as showsData, status as statusData } from '../data.js';
import { ClearSearch, Seg } from '../components/Controls.js';
import { Icon, Spinner } from '../components/Icon.js';
import { LoadError } from '../components/LoadError.js';
import { newestAired, ShowCard, ShowRow } from '../components/ShowSummary.js';
import { NeedsAttention } from '../components/Attention.js';
import { FeedMergeOffer } from '../components/FeedMerge.js';
import { PendingFirstDownloads } from '../components/FirstDownloads.js';
import { EmptyState } from '../components/EmptyState.js';

const read = (key, fallback) => { try { return localStorage.getItem(key) || fallback; } catch (err) { return fallback; } };
const write = (key, value) => { try { localStorage.setItem(key, value); } catch (err) { /* only a convenience */ } };

// The filter outlives the page, so coming back from a show finds the same list at the same place.
let lastQuery = '';

const matches = (show, needle) => [show.title, show.title_romaji, show.title_english, ...(show.custom_aliases || [])]
  .some(name => name && name.toLowerCase().includes(needle));

// `/` focuses the filter, unless the key is being typed somewhere or a dialog is open.
function useSlashFocus(ref) {
  useEffect(() => {
    const onKey = (e) => {
      if (e.key !== '/' || e.ctrlKey || e.metaKey || e.altKey || document.querySelector('.modal')) return;
      const el = e.target;
      if (el && (el.isContentEditable || ['INPUT', 'TEXTAREA', 'SELECT'].includes(el.tagName))) return;
      e.preventDefault();
      if (ref.current) ref.current.focus();
    };
    document.addEventListener('keydown', onKey);
    return () => document.removeEventListener('keydown', onKey);
  }, []);
}

// When the newest aired episode aired, while it downloads or, for a day, while it is looked for; null otherwise.
const ARRIVING_FOR = 86400000;
function arriving(show, now) {
  if (show.paused) return null;
  const newest = newestAired(show, now);
  if (!newest) return null;
  const at = Date.parse(newest.at);
  return newest.status === 'downloading' || (newest.status === 'wanted' && now - at < ARRIVING_FOR) ? at : null;
}

// Soonest airing first, then A to Z; whatever has nothing coming up goes last. A show whose episode has aired keeps its
// place until that is downloaded, and then goes to where its next one puts it.
function sortShows(list, now) {
  const placed = list.map(show => {
    const held = arriving(show, now);
    const next = show.next_airing ? Date.parse(show.next_airing.at) : Infinity;
    return { show, at: held ?? next, upcoming: held !== null || (next > now && next !== Infinity) };
  });
  placed.sort((a, b) => {
    if (a.upcoming !== b.upcoming) return a.upcoming ? -1 : 1;
    if (a.at !== b.at) return a.at - b.at;
    return a.show.title.localeCompare(b.show.title);
  });
  return placed.map(item => item.show);
}

// Finished shows with no pending releases have neither countdowns nor timed moves.
function needsClock(show) {
  return show.next_airing || (show.status !== 'completed' && show.airings?.length)
    || show.airings?.some(a => a.status === 'wanted' || a.status === 'downloading');
}

function Section({ title, count, tone, list: shows, view, empty, tools, swap }) {
  const ticking = useMemo(() => shows.some(needsClock), [shows]);
  const now = useNow(60000, ticking ? Infinity : 0);
  const list = useMemo(() => sortShows(shows, Math.floor(now / 60000) * 60000), [shows, now]);
  const Item = view === 'list' ? ShowRow : ShowCard;
  const items = useRef(null);
  useReorder(items, list.map(show => show.id));
  return html`<section class="stack-sm show-section">
    <div class="page-head">
      <div class="row"><h2 class="section-title">${title}</h2><span class=${`count-badge ${tone}`}>${count}</span></div>
      ${tools}
    </div>
    <div key=${swap} ref=${items} class=${`${view === 'list' ? 'show-list' : 'show-grid'}${swap ? ' show-swap' : ''}`}>
      ${list.length ? list.map(show => html`<${Item} key=${show.id} show=${show} now=${now} />`) : html`<div style="grid-column:1/-1">${empty}</div>`}
    </div>
  </section>`;
}

function FirstDownloads() {
  const { data } = useResource(statusData);
  return html`<${PendingFirstDownloads} info=${data} />`;
}

export function Shows() {
  const { data, loading, error, reload } = useResource(showsData);
  const [view, setView] = useState(read('show_view_mode', 'grid') === 'list' ? 'list' : 'grid');
  const [swap, setSwap] = useState(0);
  const [query, setQuery] = useState(lastQuery);
  const filter = useRef(null);
  useSlashFocus(filter);
  const groups = useMemo(() => {
    const needle = query.trim().toLowerCase();
    const groups = { releasing: [], planned: [], completed: [] };
    for (const show of data || []) {
      if (!needle || matches(show, needle)) groups[show.section]?.push(show);
    }
    return groups;
  }, [data, query]);
  if (loading) return html`<div class="page"><div class="empty"><${Spinner} /></div></div>`;
  if (!data) return html`<div class="page"><${LoadError} what="your shows" error=${error} reload=${reload} /></div>`;

  const changeView = (value) => { setSwap(n => n + 1); setView(value); write('show_view_mode', value); };
  const search = (value) => { lastQuery = value; setQuery(value); };
  const onFilterKey = (e) => {
    if (e.key !== 'Escape') return;
    if (query) search(''); else e.target.blur();
  };
  const filtering = !!query.trim();
  const elsewhere = groups.completed.length + groups.planned.length;
  const tools = html`<div class="row wrap">
    <div class="add-search shows-filter">
      <${Icon} name="search" small />
      <input ref=${filter} class="field" type="search" placeholder="Filter shows" aria-label="Filter shows" title="Press / to filter" value=${query} onInput=${(e) => search(e.target.value)} onKeyDown=${onFilterKey} />
      ${query ? html`<${ClearSearch} onClear=${() => search('')} />` : null}
    </div>
    <button type="button" class="btn sm primary" onClick=${() => go('add')} aria-label="Add show" title="Add a show from your AniList list"><${Icon} name="plus" small /><span>Add show</span></button>
    <${Seg} small icons label="View" value=${view} onChange=${changeView} options=${[['grid', 'Grid view', 'grid', 'Poster grid'], ['list', 'List view', 'list', 'Compact list']]} />
  </div>`;
  return html`<div class="page full">
    <${FirstDownloads} />
    <${FeedMergeOffer} />
    <${NeedsAttention} />
    <${Section} title="Releasing" tone="" count=${groups.releasing.length} list=${groups.releasing} view=${view} swap=${swap} empty=${filtering ? (elsewhere ? null : html`<${EmptyState} title=${`No show matches "${query.trim()}"`} />`) : html`<${EmptyState} title="Nothing airing right now" hint="Shows on your AniList Watching list that air this season appear here after a sync. Use Add show for anything else." />`} tools=${tools} />
    ${groups.completed.length ? html`<${Section} title="Completed" tone="done" count=${groups.completed.length} list=${groups.completed} view=${view} swap=${swap} />` : null}
    ${groups.planned.length ? html`<${Section} title="Planned" tone="info" count=${groups.planned.length} list=${groups.planned} view=${view} swap=${swap} />` : null}
  </div>`;
}
