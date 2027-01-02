import { html, useEffect, useMemo, useRef } from '../ui.js';
import { apiFetch } from '../api.js';
import { useResource } from '../store.js';
import { prefetch, useNow } from '../router.js';
import { downloads as downloadsData, history as historyData } from '../data.js';
import { active, percent, word } from '../downloads.js';
import { LiveProgress } from '../components/Downloads.js';
import { dayLabel, episodeLabel, localTime, relativeTime } from '../format.js';
import { Icon } from '../components/Icon.js';
import { LoadError } from '../components/LoadError.js';
import { EmptyState } from '../components/EmptyState.js';
import { confirmDialog } from '../components/Modal.js';
import { Poster, posterVars } from '../components/ShowSummary.js';
import { toast } from '../components/Toast.js';
import { useEdges } from '../edges.js';
import { useTheme } from '../theme.js';

// A finished download is the normal case, so its word stays quiet and only its icon carries the colour.
const KINDS = { grabbed: ['Queued', null], done: ['Downloaded', 'check'], replaced: ['Replaced', 'swap'], failed: ['Failed', null], missed: ['Missed', null], deleted: ['Deleted', 'trash'] };
// A failure or a miss is told by its reason, not by a release name (a missed episode has none).
const PROBLEMS = ['failed', 'missed'];

// Episodes added as one batch come from one release, so they share a row: only the number differs.
// Failures and misses share one only when the reason is the same too, since their title may be empty.
function collapseBatches(items, completed) {
  const out = [];
  items.forEach(item => {
    const last = out[out.length - 1];
    const same = last && last.show_id === item.show_id && last.show === item.show && last.kind === item.kind && last.feed === item.feed && last.title === item.title && (!PROBLEMS.includes(item.kind) || last.message === item.message);
    if (same && item.episode && last.episodes.length) {
      last.episodes.push(item.episode);
      last.fresh ||= completed?.has(item.id);
    }
    else out.push({ ...item, fresh: completed?.has(item.id), episodes: item.episode ? [item.episode] : [] });
  });
  return out;
}

function Row({ item, now, mode }) {
  useEdges(item.cover);
  const [verb, icon] = KINDS[item.kind] || [item.kind, null];
  const title = item.show || item.title || 'Unknown show';
  const problem = PROBLEMS.includes(item.kind);
  const poster = html`<div class="sr-poster"><${Poster} show=${{ id: item.show_id, title, cover: item.cover }} dim=${false} small /></div>`;
  return html`<div class=${item.fresh ? 'history-row fresh' : 'history-row'} style=${posterVars(item, mode)}>
    ${item.show_id ? html`<a href=${`#show/${item.show_id}`} tabindex="-1" aria-hidden="true" onPointerEnter=${(e) => prefetch(item.show_id, e.currentTarget)}>${poster}</a>` : poster}
    <div class="history-main">
      <div class="history-title">
        ${item.show_id ? html`<a class="history-show" href=${`#show/${item.show_id}`} title=${title} onPointerEnter=${(e) => prefetch(item.show_id, e.currentTarget)}>${title}</a>` : html`<span class="history-show" title=${title}>${title}</span>`}
        ${item.episodes.length ? html`<span class="ep tabular">Ep ${episodeLabel(item.episodes)}</span>` : null}
      </div>
      ${problem && item.message ? html`<div class=${`history-reason ${item.title ? 'clamp-1' : 'clamp-2'}`} title=${item.message}>${item.message}</div>` : null}
      ${item.title && item.title !== title ? html`<div class=${`release-name mono ${problem && item.message ? 'clamp-1' : 'clamp-2'}`} title=${item.title}>${item.title}</div>` : null}
    </div>
    <div class="history-meta">
      <span class=${`history-status ${item.kind}`}>${icon ? html`<${Icon} name=${icon} small />` : null}${verb}</span>
      <span class="history-feed truncate" title=${item.feed}>${item.feed}</span>
      <span class="history-time tabular" title=${item.at ? `${new Date(item.at).toLocaleString()} (${relativeTime(item.at, now)})` : ''}>${localTime(item.at)}</span>
    </div>
  </div>`;
}

function LiveRow({ item, mode }) {
  useEdges(item.cover);
  const done = percent(item.progress);
  return html`<div class="history-row live" data-dl=${item.state} style=${posterVars(item, mode)}>
    <a href=${`#show/${item.show_id}`} tabindex="-1" aria-hidden="true" onPointerEnter=${(e) => prefetch(item.show_id, e.currentTarget)}><div class="sr-poster"><${Poster} show=${{ id: item.show_id, title: item.show, cover: item.cover }} dim=${false} small /></div></a>
    <div class="history-main">
      <div class="history-title">
        <a class="history-show" href=${`#show/${item.show_id}`} title=${item.show} onPointerEnter=${(e) => prefetch(item.show_id, e.currentTarget)}>${item.show}</a>
        <span class="ep tabular">Ep ${episodeLabel(item.episodes)}</span>
      </div>
      ${item.message ? html`<div class="history-reason clamp-2" title=${item.message}>${item.message}</div>` : null}
      <div class=${`release-name mono ${item.message ? 'clamp-1' : 'clamp-2'}`} title=${item.title}>${item.title}</div>
    </div>
    <div class="history-meta">
      <span class="history-status">${word(item)}</span>
      <span class="history-feed truncate" title=${item.feed}>${item.feed}</span>
      ${done === null ? null : html`<span class="history-time tabular">${done}%</span>`}
    </div>
    <${LiveProgress} item=${item} />
  </div>`;
}

// Tells the server that the history was seen, once the page is in view.
function useSeen(downloads, data) {
  useEffect(() => {
    if (!downloads || !downloads.unseen || !data?.length) return undefined;
    const see = () => {
      if (!document.hidden && !historyData.stale && !historyData.inflight) {
        apiFetch('/api/history/seen', { method: 'POST', json: { id: data[0].id }, quiet: true }).catch(() => {});
      }
    };
    if (!document.hidden) return see();
    document.addEventListener('visibilitychange', see, { once: true });
    return () => document.removeEventListener('visibilitychange', see);
  }, [downloads, data]);
}

export function History() {
  const { data, error, reload } = useResource(historyData);
  const downloads = useResource(downloadsData).data;
  // Keep the opening snapshot while the seen acknowledgement clears the badge.
  const opening = useRef(null);
  if (!opening.current && downloads) opening.current = new Set(downloads.unseen_completed);
  const completed = opening.current;
  useSeen(data && !error && !historyData.stale && !historyData.inflight ? downloads : null, data);
  const live = active();
  useEffect(() => { downloadsData.watch(true); return () => downloadsData.watch(false); }, []);
  const now = useNow(60000);
  const { resolved } = useTheme();
  const minute = Math.floor(now / 60000);
  const liveKeys = live.map(item => `${item.show_id} ${item.title}`).join('\n');
  const groups = useMemo(() => {
    const out = [];
    // What is under way has a row of its own.
    const listed = new Set(liveKeys.split('\n'));
    (data || []).filter(item => item.kind !== 'grabbed' || !listed.has(`${item.show_id} ${item.title}`)).forEach(item => {
      const label = dayLabel(item.at);
      const last = out[out.length - 1];
      if (last && last.label === label) last.items.push(item); else out.push({ label, items: [item] });
    });
    return out.map(group => ({ ...group, items: collapseBatches(group.items, completed) }));
  }, [data, minute, liveKeys, completed]);
  const clear = async () => {
    if (!(await confirmDialog({ title: 'Clear the history?', body: html`<p>The list of downloads is emptied. Downloads and shows are not touched.</p>`, confirm: 'Clear', danger: true }))) return;
    try { await apiFetch('/api/history', { method: 'DELETE' }); toast('History cleared.', 'success'); } catch (err) { /* shown by apiFetch */ }
  };
  // Speed and progress updates only affect the live section.
  const past = useMemo(() => html`${groups.map((group, i) => html`<section key=${group.label}>
          <div class="history-day"><h2 class="section-title">${group.label}</h2>${i ? null : html`<button type="button" class="btn sm danger-outline" onClick=${clear}><${Icon} name="trash" small />Clear history…</button>`}</div>
          <div class="card card-divided history-card">${group.items.map(item => html`<${Row} key=${item.id} item=${item} now=${now} mode=${resolved} />`)}</div>
        </section>`)}`, [groups, now, resolved]);
  return html`<div class="page narrow history">
    ${live.length ? html`<section key="live">
      <div class="history-day"><h2 class="section-title">In progress</h2></div>
      <div class="card card-divided history-card">${live.map(item => html`<${LiveRow} key=${item.id} item=${item} mode=${resolved} />`)}</div>
    </section>` : null}
    ${!data ? (error ? html`<${LoadError} what="the downloads" error=${error} reload=${reload} />` : null) : !groups.length
      ? (live.length ? null : html`<${EmptyState} card title="Nothing here yet" hint="Episodes show up here once Kisetsu queues them." />`)
      : past}
  </div>`;
}
