// The episode ledger and the releases the feeds carry, as two lists of the show page.
import { html, useState } from '../ui.js';
import { apiFetch } from '../api.js';
import { airTime, expectedNote, relativeTime, localTime, releaseState } from '../format.js';
import { Icon, Spinner } from './Icon.js';
import { toast } from './Toast.js';

const ROLE_LABELS = { locked: 'Locked', picked: 'Picked by you', assigned: 'Trying', other: 'Not used by this show' };
const GROUPS = [['attention', 'Needs attention'], ['active', 'Downloading'], ['done', 'Completed'], ['waiting', 'Waiting'], ['skipped', 'Not downloading']];

const stalledNote = (stalled) => `The torrent has moved no data for hours.${stalled.alternatives ? '' : " No other release of this episode is in the feeds this show uses, so there is nothing to switch to; wait, or remove the torrent in qBittorrent."}`;

const version = (v) => (v > 1 ? ` v${v}` : '');

// "airs Sat 16:30, usually out ~17:05" for an episode still to come, with the date once it is a week or more away.
function airsLabel(ep, now, delay) {
  if (ep.status !== 'wanted' || !ep.air_at || new Date(ep.air_at) <= now) return '';
  const label = `airs ${airTime(ep.air_at, now)}`;
  const note = new Date(ep.air_at) - now < 6 * 86400000 ? expectedNote(ep.air_at, delay) : '';
  return note ? `${label}, ${note}` : label;
}

const WATCHED_NOTE = 'Its torrent is deleted with its files once qBittorrent stops seeding it, or a week after it finished. A batch waits until every episode in it is watched.';

// What an episode row says and which group it belongs to. `delay` is the show's `release_delay_minutes`; `watched` its
// AniList progress while watched episodes are deleted (null otherwise).
export function describe(ep, { paused, now, delay, watched = null }) {
  const aired = ep.status === 'wanted' && ep.air_at && new Date(ep.air_at) <= now;
  const retryAt = ep.retry_after ? new Date(ep.retry_after) : null;
  const retrying = aired && retryAt && retryAt > now && ep.last_error;
  let label;
  let tone = '';
  if (ep.stalled) { label = 'stalled'; tone = 'warn'; }
  else if (ep.status === 'completed' && ep.release && ep.release.watched) label = ep.release.watched === 'deleted' ? 'watched, deleted' : 'watched';
  else if (ep.status === 'completed') { label = ep.release && ep.release.completed_at ? relativeTime(ep.release.completed_at, now) : 'completed'; }
  else if (ep.status === 'failed') { label = 'failed'; tone = 'bad'; }
  else if (ep.status === 'missed') { label = 'missed'; tone = 'warn'; }
  else if (ep.status === 'skipped') label = watched !== null && ep.number <= watched ? 'watched' : 'skipped';
  else if (retrying) { label = `retry ${localTime(ep.retry_after)}`; tone = 'warn'; }
  else if (aired && !paused && releaseState(ep.air_at, delay, now) === 'late') { label = 'late, searching'; tone = 'warn'; }
  else if (aired) { label = paused ? 'aired, paused' : 'aired, searching'; tone = paused ? '' : 'info'; }
  else if (ep.status === 'downloading') { label = ep.replacing ? 'replacing' : 'downloading'; tone = 'info'; }
  else label = airsLabel(ep, now, delay) || ep.status;
  const hint = ep.release && ep.release.watched === 'pending' && ep.status === 'completed' ? WATCHED_NOTE
    : aired && !retrying ? expectedNote(ep.air_at, delay).replace(/^u/, 'U') : '';
  const group = ep.stalled ? 'attention'
    : ep.status === 'completed' ? 'done'
    : ep.status === 'skipped' ? 'skipped'
    : ep.status === 'failed' || ep.status === 'missed' || retrying ? 'attention'
    : ep.status === 'downloading' ? 'active' : 'waiting';
  return { label, tone, group, hint };
}

function RowButton({ pending, onClick, title, icon = 'download' }) {
  return html`<button type="button" class="row-btn" disabled=${pending} onClick=${onClick} title=${title}>${pending ? html`<${Spinner} small />` : html`<${Icon} name=${icon} small />`}</button>`;
}

// Runs one request for a row; the button is held while it is out so a second click does nothing.
export function useRowAction(showId, done) {
  const [pending, setPending] = useState(new Set());
  const run = async (key, url, json, success) => {
    if (pending.has(key)) return;
    setPending(set => new Set(set).add(key));
    try {
      const data = await apiFetch(url, { method: 'POST', json, quiet: true });
      toast((data && data.message) || success, 'success');
      if (done) done();
    } catch (err) {
      toast(err.message, err.status === 409 || err.status === 400 ? 'info' : 'error');
    } finally {
      setPending(set => { const next = new Set(set); next.delete(key); return next; });
    }
  };
  return { pending, tryAnother: (episodeId) => run(`another:${episodeId}`, `/api/shows/${showId}/episodes/${episodeId}/try-another`, undefined, 'Trying another release.'), download: (title) => run(title, `/api/shows/${showId}/download`, { title }, 'Download started.'), restore: (episodeId) => run(`restore:${episodeId}`, `/api/shows/${showId}/episodes/${episodeId}/restore`, undefined, 'Restored.'), want: (episodeId) => run(`want:${episodeId}`, `/api/shows/${showId}/episodes/${episodeId}/want`, undefined, 'It will be downloaded.') };
}

// Finished episodes shown before "Show all": a long-running show has hundreds of them.
const DONE_SHOWN = 50;

export function EpisodeList({ episodes, groups, paused, delay, watched = null, now, actions, onSearch, searching }) {
  const [allDone, setAllDone] = useState(false);
  const usable = (groups || []).filter(g => g.usable).flatMap(g => g.matches);
  const replacements = new Map();
  usable.forEach(m => { const best = replacements.get(m.episode); if (m.replaces && (!best || m.version > best.version)) replacements.set(m.episode, m); });
  const rows = episodes.map(ep => ({ ep, ...describe(ep, { paused, now, delay, watched }) }));
  const missedAny = (group) => rows.some(r => r.group === group && r.ep.status === 'missed');
  const search = (group) => !missedAny(group) ? null : searching
    ? html`<span class="muted row"><${Spinner} small /> Searching…</span>`
    : html`<button type="button" class="link" onClick=${onSearch} title="Ask the feeds' sites for the episodes that are no longer in their RSS">Search older</button>`;
  const body = GROUPS.map(([name, title]) => {
    const sorted = rows.filter(r => r.group === name).sort((a, b) => b.ep.number - a.ep.number);
    if (!sorted.length) return null;
    const folded = name === 'done' && !allDone && sorted.length > DONE_SHOWN ? sorted.length - DONE_SHOWN : 0;
    const entries = folded ? sorted.slice(0, DONE_SHOWN) : sorted;
    return html`<li class="list-head" key=${`g:${name}`}><span>${title}</span><span class="muted tabular">${sorted.length}</span><span class="push">${search(name)}</span></li>
      ${entries.map(({ ep, label, tone, hint }) => {
        const release = ep.release;
        const deleted = ep.status === 'completed' && release && release.watched === 'deleted';
        const unmanaged = ep.status === 'completed' && release && !release.tracked && !deleted;
        const retry = ep.status === 'failed' ? usable.find(m => m.episode === ep.number && m.downloadable) : null;
        const swap = ep.status === 'completed' && release && release.tracked ? replacements.get(ep.number) : null;
        const note = (tone === 'bad' || tone === 'warn') && !ep.stalled
          ? ep.last_error || (ep.status === 'missed' ? 'No matching release found. Try Search older or wait for a later release.' : null)
          : null;
        return html`<li class=${`list-row${note ? ' has-note' : ''}`} key=${`e:${ep.id}`}>
          <span class="ep-no">Ep ${ep.number}${release ? version(release.version) : ''}</span>
          <span class="release-name mono truncate" title=${release ? release.title : ''}>${release ? release.title : ''}</span>
          <span class="row-end">
            <span class=${`state ${tone}`} title=${ep.stalled ? stalledNote(ep.stalled) : ep.last_error || hint || undefined}>${label}${unmanaged ? ', unmanaged' : ''}</span>
            ${ep.stalled && ep.stalled.alternatives ? html`<${RowButton} icon="swap" pending=${actions.pending.has(`another:${ep.id}`)} onClick=${() => actions.tryAnother(ep.id)} title="Try another release: drop this torrent from qBittorrent and download the best other release of this episode from the show's feed." />` : null}
            ${retry ? html`<${RowButton} pending=${actions.pending.has(retry.title)} onClick=${() => actions.download(retry.title)} title="Try this release again" />` : null}
            ${ep.status === 'skipped' || deleted ? html`<${RowButton} pending=${actions.pending.has(`want:${ep.id}`)} onClick=${() => actions.want(ep.id)} title=${deleted ? 'Download this episode again' : 'Download this episode after all'} />` : null}
            ${unmanaged ? html`<${RowButton} pending=${actions.pending.has(`restore:${ep.id}`)} onClick=${() => actions.restore(ep.id)} title="Restore: find this torrent in qBittorrent and manage it, or add it again from the feed." />` : null}
            ${swap ? html`<${RowButton} icon="swap" pending=${actions.pending.has(swap.title)} onClick=${() => actions.download(swap.title)} title=${`Replace Ep ${ep.number} with this release. The current copy${release.feed ? ` from ${release.feed}` : ''} is deleted with its files once this one has finished.`} />` : null}
          </span>
          ${note ? html`<span class="row-note">${note}</span>` : null}
        </li>`;
      })}
      ${folded ? html`<li class="list-empty" key="g:done-more"><button type="button" class="link" onClick=${() => setAllDone(true)}>Show ${folded} older completed episode${folded === 1 ? '' : 's'}</button></li>` : null}`;
  });
  return html`<ul class="list" tabindex="0" aria-label="Episodes">${body.some(Boolean) ? body : html`<li class="list-empty">No episode records yet.</li>`}</ul>`;
}

function NotUsed({ group }) {
  const [open, setOpen] = useState(false);
  const rows = group.rejected || [];
  if (!rows.length) return null;
  // One reason often holds for many releases, so it is said once above them.
  const reasons = new Map();
  if (open) rows.forEach(r => { if (!reasons.has(r.reason)) reasons.set(r.reason, []); reasons.get(r.reason).push(r); });
  return html`
    <li class="list-head" key=${`r:${group.feed_id}`}>
      <button type="button" class="link" aria-expanded=${String(open)} onClick=${() => setOpen(!open)}>${open ? 'Hide' : 'Show'} ${rows.length} release${rows.length === 1 ? '' : 's'} not used</button>
    </li>
    ${[...reasons].map(([reason, items]) => html`<li class="list-head reason-head" key=${`r:${group.feed_id}:${reason}`}>
        <span class="grow">${reason}</span><span class="muted tabular">${items.length}</span>
      </li>
      ${items.map(r => html`<li class="list-row unused-row" key=${`r:${group.feed_id}:${r.title}`}>
        <span class="release-name truncate" title=${r.title}>${r.title}</span>
        ${r.published_at ? html`<span class="row-end muted">${relativeTime(r.published_at)}</span>` : null}
      </li>`)}`)}`;
}

const EPISODE_STATES = { completed: 'Downloaded', downloading: 'Downloading', failed: 'Failed', missed: 'Missed', wanted: 'Wanted', skipped: 'Skipped' };
const stateLabel = (status) => EPISODE_STATES[status] || status;

// What a release row that can't be downloaded says: the episode's state, but nothing when the episode has another copy.
function matchState(m) {
  if (m.this_release) return stateLabel(m.episode_status);
  return m.episode_status === 'completed' || m.episode_status === 'downloading' ? '' : stateLabel(m.episode_status);
}

export function ReleaseList({ groups, actions, loading }) {
  if (loading) return html`<ul class="list" aria-label="Releases"><li class="list-empty">Checking the feed…</li></ul>`;
  const any = (groups || []).some(g => g.matches.length || (g.rejected && g.rejected.length));
  return html`<ul class="list" tabindex="0" aria-label="Releases">
    ${any ? groups.map(g => html`<li class="list-head" key=${`h:${g.feed_id}`}>
        <span class="truncate">${g.feed_name}</span>
        ${ROLE_LABELS[g.role] ? html`<span class="muted">${ROLE_LABELS[g.role]}</span>` : null}
        <span class="push muted tabular">${g.matches.length}</span>
      </li>
      ${g.matches.map(m => html`<li class="list-row" key=${`f:${g.feed_id}:${m.title}`}>
        <span class="ep-no">Ep ${m.episode}${version(m.version)}</span>
        <span class="release-name mono truncate" title=${m.display_title && m.display_title !== m.title ? `${m.display_title}\n${m.title}` : m.title}>${m.display_title || m.title}</span>
        <span class="row-end wide">
          ${m.downloadable
            ? html`<${RowButton} icon=${m.replaces ? 'swap' : 'download'} pending=${actions.pending.has(m.title)} onClick=${() => actions.download(m.title)}
                title=${m.replaces ? `Replace Ep ${m.episode} with this release. The current copy is deleted with its files once this one has finished.` : m.restore ? 'Restore: add this release to qBittorrent, or tag the copy already there, so Kisetsu manages it.' : 'Download this release now. It is tracked like any other episode.'} />`
            : html`<span class="muted">${matchState(m)}</span>`}
        </span>
      </li>`)}
      <${NotUsed} group=${g} />`)
      : html`<li class="list-empty">Nothing in any feed matches this show right now. Try Search older.</li>`}
  </ul>`;
}
