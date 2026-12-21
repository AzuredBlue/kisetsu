// The pieces every place that shows a show is built from: poster, progress, air line, tags and problems.
import { html, useState } from '../ui.js';
import { apiFetch } from '../api.js';
import { posterEdgeColors, posterTextColor } from '../color.js';
import { edgeOf, readEdge, useEdges } from '../edges.js';
import { countdown, expectedNote, initials, localDateTime, localTime, plural, progressFraction, releaseState, shownExpected } from '../format.js';
import { coverSet, mediumCover } from '../covers.js';
import { go, prefetch } from '../router.js';
import { showPrimary } from '../m3/scheme.js';
import { useTheme } from '../theme.js';
import { DownloadMark, DownloadWord } from './Downloads.js';
import { Icon } from './Icon.js';
import { ConfirmFrame, showModal } from './Modal.js';
import { toast } from './Toast.js';

const TAGS = {
  testing: ['pill-info', 'No release found yet. Checking for matching releases.'],
  waiting: ['pill-info', 'Aired, but no release has turned up yet. It is grabbed as soon as a feed carries it.'],
  paused: ['pill-idle', 'Downloads are paused for this show.'],
};

// "Aired" while the release can still be on its way; "Late" once it is well past the time the show's releases
// usually come out. Without a learned time, an aired episode not found yet is worth a look at once.
function airedInfo(show, at, now) {
  const state = releaseState(at, show.release_delay_minutes, now);
  if (state === 'early') return { info: 'Aired', tone: '', expected: expectedShort(show, at) };
  return { info: state === 'late' ? 'Late' : 'Aired', tone: show.status !== 'waiting' ? 'warn' : '' };
}

// "~15:35": when the release usually comes out, for an episode airing within a day or aired and still due.
function expectedShort(show, at) {
  const expected = shownExpected(at, show.release_delay_minutes);
  return expected ? `~${localTime(expected.toISOString())}` : null;
}

// The air line's tooltip: the air time, and when the release usually comes out once the show has learned it.
function airTitle(show, at) {
  if (!at) return undefined;
  const note = expectedNote(at, show.release_delay_minutes);
  return note ? `${localDateTime(at)}, ${note}` : localDateTime(at);
}

// "Ep n" plus a countdown or outcome, and the tooltip that goes with it.
// The class of an air time, with its tone when it has one.
export const whenClass = (tone) => (tone ? `when ${tone}` : 'when');

export function airSummary(show, now) {
  const summary = summarize(show, now);
  return { ...summary, title: airTitle(show, summary.at) };
}

export function newestAired(show, now) {
  const airings = show.airings;
  for (let i = (airings?.length || 0) - 1; i >= 0; i--) {
    if (Date.parse(airings[i].at) <= now) return airings[i];
  }
  return null;
}

function summarize(show, now) {
  if (show.status === 'completed') {
    return { ep: show.progress.total ? plural(show.progress.total, 'episode') : '', info: '', tone: '', at: null };
  }
  // AniList's next airing moves on as soon as an episode airs, so the newest aired one that is not on disk yet is
  // still the one being looked for.
  const newest = newestAired(show, now);
  if (newest && newest.status === 'downloading') return { ep: `Ep ${newest.episode}`, info: 'Downloading', tone: '', at: null, live: true };
  if (newest && newest.status === 'wanted') return { ep: `Ep ${newest.episode}`, ...airedInfo(show, newest.at, now), at: newest.at };
  if (newest && newest.status === 'missed') {
    return { ep: `Ep ${newest.episode}`, info: 'Aired', tone: show.status !== 'waiting' ? 'warn' : '', at: newest.at };
  }
  const next = show.next_airing;
  if (next && next.at) {
    const cd = countdown(next.at, now);
    if (cd === 'Aired' && show.last_done && show.last_done >= next.episode) {
      return { ep: `Ep ${show.last_done}`, info: 'Downloaded', tone: 'ok', at: null };
    }
    if (cd === 'Aired') return { ep: `Ep ${next.episode}`, ...airedInfo(show, next.at, now), at: next.at };
    const soon = Date.parse(next.at) - now < 86400000;
    return { ep: `Ep ${next.episode}`, info: `in ${cd}`, tone: '', at: next.at, expected: soon ? expectedShort(show, next.at) : null };
  }
  if (show.last_done) return { ep: `Ep ${show.last_done}`, info: '', tone: '', at: null };
  return { ep: '', info: '', tone: '', at: null };
}

export function dimmed(show) {
  return show.paused || show.status === 'completed';
}

// A tag only says what the section and the countdown don't already say: Working, Upcoming and Completed get none.
export function StatusTag({ show }) {
  const tag = TAGS[show.status];
  return tag ? html`<span class=${`pill ${tag[0]}`} title=${tag[1]}>${show.status_label}</span>` : null;
}

// The cover, or the show's initials when it has none or it does not load. A `small` poster loads the medium cover;
// one given `sizes` (how wide it is drawn) loads whichever cover is sharp at that width.
// The cover is asked for with CORS, so its edge colour can be read from it (``edges.js``); should that ever be
// refused, it is shown without.
export function Poster({ show, dim: dimmedOverride, small = false, sizes }) {
  const [failure, setFailure] = useState(null);
  const plain = failure !== null && failure.cover === show.cover;
  const broken = plain && failure.broken;
  const dim = (dimmedOverride === undefined ? dimmed(show) : dimmedOverride) ? ' dim' : '';
  const art = show.cover && !broken
    ? html`<img key=${plain ? 'plain' : 'cors'} sizes=${sizes} srcset=${sizes ? coverSet(show.cover) : undefined} src=${small ? mediumCover(show.cover) : show.cover} alt=${show.title} loading="lazy" decoding="async" class=${dim.trim()}
        crossorigin=${plain ? undefined : 'anonymous'}
        onLoad=${(e) => { if (!plain) readEdge(e.currentTarget, show.cover); }}
        onError=${() => setFailure({ cover: show.cover, broken: plain })} />`
    : html`<div class=${`no-art${dim}`}>${initials(show.title)}</div>`;
  return html`<div class="poster on-art" data-poster-id=${show.id}>${art}</div>`;
}

// Filled with the accent the show's own page uses (its --ac-art), or the user's when its colours are not computed yet.
export function ProgressBar({ show }) {
  const { total } = show.progress;
  const { resolved } = useTheme();
  // Without a season total there is nothing to fill: the track stays empty, outlined.
  const open = !(total > 0);
  const hues = show.accent_hues;
  const color = hues && hues.length >= 4 ? showPrimary(hues, resolved) : null;
  return html`<div class=${open ? 'bar open' : 'bar'} title=${doneText(show)} style=${color ? `--bar:${color}` : undefined}>${open ? null : html`<div class=${dimmed(show) ? 'dim' : ''} style=${`width:${Math.round(progressFraction(show.progress) * 100)}%`}></div>`}</div>`;
}

export function countText(show) {
  const { done, total } = show.progress;
  return `${done}/${total || '?'}`;
}

// "3/12 downloaded"; while watched episodes are deleted, the ones the user watched count as well.
export function doneText(show) {
  return `${countText(show)} ${show.watched ? 'downloaded or watched' : 'downloaded'}`;
}

// Only what needs the user's eye, in plain words.
export function Problems({ show }) {
  const { failed, missed } = show.counts;
  if (!failed && !missed) return null;
  return html`<div class="problems">
    ${failed ? html`<span class="bad" title=${`${plural(failed, 'episode')} could not be downloaded. Open the show to see why.`}>${failed} failed</span>` : null}
    ${missed ? html`<span class="warn" title=${`${plural(missed, 'aired episode')} not found in any feed.`}>${missed} missed</span>` : null}
  </div>`;
}

// "NF, Dual" as "NF and Dual".
const words = (value, last) => {
  const terms = (value || '').split(',').map(term => term.trim()).filter(Boolean);
  return terms.length > 1 ? `${terms.slice(0, -1).join(', ')} ${last} ${terms[terms.length - 1]}` : terms[0] || '';
};
export const ruleGroups = (rule) => words(rule.release_group, 'or') || 'Any group';

// One rule: its group, then what a title must and must not have. `mark` is its number, or the lock on the one in use.
export function Rule({ mark, name, note, rule, children }) {
  const include = rule && words(rule.include, 'and');
  const any = rule && words(rule.include_any, 'or');
  const exclude = rule && words(rule.exclude, 'or');
  return html`<li class="show-rule">
    ${mark ? html`<span class="rule-mark">${mark}</span>` : null}
    <div class="rule-text"><b>${name}</b>${note ? html`<span>${note}</span>` : null}</div>
    ${children}
    ${include || any || exclude || (rule && rule.trusted) ? html`<dl>
      ${include ? html`<dt>With</dt><dd>${include}</dd>` : null}
      ${any ? html`<dt>With any of</dt><dd>${any}</dd>` : null}
      ${exclude ? html`<dt>Without</dt><dd>${exclude}</dd>` : null}
      ${rule.trusted ? html`<dt>Only</dt><dd>trusted releases</dd>` : null}
    </dl>` : null}
  </li>`;
}

// A profile's rules in the order they are tried. With several `feeds` a rule names its own, or the title does when all share one.
export function RuleList({ profile, feeds }) {
  const { rules } = profile;
  const many = rules.length > 1;
  const from = (rule) => (!feeds || feeds.length < 2 ? null : rule.feed ? feeds.find(f => f.id === rule.feed)?.name || 'Missing feed' : 'Any feed');
  const shared = many && rules.every(rule => rule.feed === rules[0].feed) ? from(rules[0]) : null;
  return html`${many ? html`<p class="rules-title">Takes the first rule that fits${shared ? html`<span class="muted">from ${rules[0].feed ? shared : 'any feed'}</span>` : null}</p>` : null}
    ${many ? html`<p class="field-hint">A later rule waits up to five minutes for a release that fits an earlier one.</p>` : null}
    <ol class="show-rules">${rules.map((rule, i) => html`<${Rule} key=${i} mark=${many ? i + 1 : null} name=${ruleGroups(rule)} note=${shared ? null : from(rule)} rule=${rule} />`)}</ol>`;
}

export async function togglePause(show) {
  try {
    await apiFetch(`/api/shows/${show.id}/${show.paused ? 'resume' : 'pause'}`, { method: 'POST' });
    toast(show.paused ? `Downloads resumed for ${show.title}.` : `Downloads paused for ${show.title}. Torrents already added carry on.`, 'success');
  } catch (err) { /* shown by apiFetch */ }
}

// A file about to be deleted is named in full. A long name may break after its separators, so it wraps between
// words of the name rather than inside one; its extension stays on the line before it.
const breakable = (name) => name.split(/(?<=[._\-\])\s])(?!\.?\w{1,4}$)/).flatMap((part, i) => (i ? [html`<wbr />`, part] : [part]));

function torrentList(torrents) {
  if (!Array.isArray(torrents)) return html`<p class="field-hint">The list of torrents is not available.</p>`;
  if (!torrents.length) return html`<p class="field-hint">No torrents in qBittorrent belong to this show.</p>`;
  return html`<div>
    <div class="field-label">Torrents <span class="count-badge">${torrents.length}</span></div>
    <ul class="torrent-list" tabindex="0" aria-label="Torrents">${torrents.map(t => html`<li key=${t.hash}>
      <span class="mono file-name">${breakable(t.name || t.hash)}</span>${t.tracked ? null : html`<span class="muted">found in its folder</span>`}
    </li>`)}</ul>
  </div>`;
}

// What the dialog says about the show's folder: `top` goes above the lists, `list` names the other files, `after` closes the body.
function folderNote(folder, slash) {
  if (!folder || !folder.exists) return {};
  const path = slash === '/' ? folder.path.replaceAll('\\', '/') : folder.path;
  if (!folder.remove) return { after: html`<p class="field-hint">The folder <span class="mono">${path}</span> is kept: ${folder.reason} Only this show's files are deleted.</p>` };
  if (!folder.leftover_count) return { after: html`<p class="field-hint">The folder <span class="mono">${path}</span> is deleted too.</p>` };
  const more = folder.leftover_count - folder.leftovers.length;
  return {
    top: html`<p class="add-note warn"><${Icon} name="alert" small /><span>${plural(folder.leftover_count, 'other file')} in <span class="mono">${path}</span> ${folder.leftover_count === 1 ? 'is' : 'are'} deleted too.</span></p>`,
    list: html`<div>
      <div class="field-label">Other files <span class="count-badge">${folder.leftover_count}</span></div>
      <ul class="torrent-list" tabindex="0" aria-label="Other files">${folder.leftovers.map(name => html`<li key=${name}><span class="mono file-name">${breakable(name)}</span></li>`)}
        ${more > 0 ? html`<li><span class="muted">and ${more} more</span></li>` : null}</ul>
    </div>`,
  };
}

// A nameless torrent is a stale hash qBittorrent no longer lists, and a folder that stays loses nothing.
const hasFiles = ({ torrents, folder }) => torrents.some(t => t.name) || !!(folder && folder.remove && folder.leftover_count);

function DeleteBody({ preview, kept, onKeep, slash }) {
  if (preview && !hasFiles(preview)) {
    return html`<p class="field-hint" style="margin:0">Removes the show. It has no torrents or files to delete.</p>
      ${preview.folder && preview.folder.remove ? folderNote(preview.folder, slash).after : null}`;
  }
  const note = kept ? {} : folderNote(preview && preview.folder, slash);
  return html`<p class="field-hint" style="margin:0">${kept ? 'Removes the show and its torrents. The files stay on disk.' : 'Removes the show, its torrents and their files.'}</p>
    <label class="switch-row"><span>Keep files</span>
      <input type="checkbox" class="sr-only" checked=${kept} onChange=${(e) => onKeep(e.target.checked)} />
      <span class="switch" aria-hidden="true"></span></label>
    ${note.top}
    ${torrentList(preview ? preview.torrents : null)}
    ${note.list}
    ${note.after}`;
}

// The switch is held here, so the confirm button follows it; `keep` is what the caller reads once the dialog closes.
function DeleteDialog({ show, preview, keep, close }) {
  const [kept, setKept] = useState(false);
  const onKeep = (value) => { keep.checked = value; setKept(value); };
  // Folder paths show in the separator the show's own save path is written in.
  const own = show.save_folder || show.save_path || '';
  const slash = own.includes('/') && !own.includes('\\') ? '/' : '\\';
  const files = !(preview && !hasFiles(preview)) && !kept;
  return html`<${ConfirmFrame} close=${close} title=${`Delete '${show.title}'?`} icon="trash" danger confirm=${files ? 'Delete show and files' : 'Delete show'}
    body=${html`<${DeleteBody} preview=${preview} kept=${kept} onKeep=${onKeep} slash=${slash} />`} />`;
}

// Returns true when the show was deleted.
export async function deleteShow(show) {
  let preview = null;
  try { preview = await apiFetch(`/api/shows/${show.id}/delete-preview`, { quiet: true }); } catch (err) { /* the dialog says it is unavailable */ }
  const keep = { checked: false };
  const confirmed = await showModal((close) => html`<${DeleteDialog} show=${show} preview=${preview} keep=${keep} close=${close} />`,
    { wide: !!preview && Array.isArray(preview.torrents) && hasFiles(preview) });
  if (!confirmed) return false;
  try {
    const result = await apiFetch(`/api/shows/${show.id}?delete_torrents=true&delete_files=${!keep.checked}`, { method: 'DELETE' });
    const folder = result && result.folder;
    if (folder && !folder.removed) toast(`Deleted ${show.title}. Its folder was kept: ${folder.reason}`, 'info');
    else toast(`Deleted ${show.title}.`, 'success');
    return true;
  } catch (err) { return false; }
}

function RowActions({ show }) {
  const stop = (fn) => (e) => { e.stopPropagation(); fn(); };
  return html`<div class="row-actions">
    ${show.status !== 'completed' ? html`<button type="button" class="btn plain icon-only sm" onClick=${stop(() => togglePause(show))} title=${show.paused ? 'Resume downloads' : 'Pause downloads'} aria-label=${show.paused ? 'Resume downloads' : 'Pause downloads'}><${Icon} name=${show.paused ? 'play' : 'pause'} small /></button>` : null}
    <button type="button" class="btn plain icon-only sm" onClick=${stop(() => deleteShow(show))} title="Delete show" aria-label="Delete show"><${Icon} name="trash" small /></button>
  </div>`;
}

const feedName = (show) => (show.feed ? show.feed.name : 'No feed yet');

// The poster's own bottom edge colours what it sits on; AniList's cover colour stands in for the title until
// the edge is read, or when the edge is too grey to give it a hue. A component using it calls useEdges(), with the
// cover's URL when it shows only that one.
// Worked out once per colours and theme, as every card and history row asks on each render.
const posterVarsMade = new Map();
export function posterVars({ cover, cover_color }, mode) {
  const edgeHex = edgeOf(cover) || null;
  const key = `${edgeHex}|${cover_color}|${mode}`;
  if (posterVarsMade.has(key)) return posterVarsMade.get(key);
  const edge = posterEdgeColors(edgeHex, mode);
  const text = (edge && edge.text) || posterTextColor(cover_color, mode);
  const vars = [text && `--show-text:rgb(${text})`, edge && `--show-panel:${edge.panel}`].filter(Boolean).join(';') || undefined;
  if (posterVarsMade.size >= 1000) posterVarsMade.delete(posterVarsMade.keys().next().value);
  posterVarsMade.set(key, vars);
  return vars;
}

// The air line comes before the title: every poster is the same height, so it lines up across a row whatever the title's length.
export function ShowCard({ show, now }) {
  const air = airSummary(show, now);
  const hasCount = show.progress.done > 0 || show.progress.total > 0;
  const hasAir = !!(air.ep || air.info);
  const { resolved } = useTheme();
  useEdges(show.cover);
  return html`<div class="show-card" role="link" tabindex="0" style=${posterVars(show, resolved)} onPointerEnter=${(e) => prefetch(show.id, e.currentTarget)} onClick=${() => go(show.id)} onKeyDown=${(e) => { if (e.key === 'Enter') go(show.id); }}>
    <div class="poster-frame">
      <${Poster} show=${show} sizes="auto, (min-width: 1024px) 15rem, 11rem" />
      ${show.status !== 'waiting' ? html`<div class="tag-slot"><${StatusTag} show=${show} /></div>` : null}
      <${DownloadMark} id=${show.id} />
    </div>
    <div class="show-text">
      ${hasAir || hasCount ? html`<div class="meta">
        ${hasAir ? html`<div class="air"><span class="ep">${air.ep}</span>${' '}<span class=${whenClass(air.tone)} title=${air.title}>${air.live ? html`<${DownloadWord} id=${show.id} />` : air.info}</span>${air.expected ? html`${' '}<span class="muted air-expected" title=${air.title}>${air.expected}</span>` : null}</div>` : html`<${Problems} show=${show} />`}
        ${hasCount ? html`<span class="count" title=${`${countText(show)} downloaded`}>${countText(show)}</span>` : null}
      </div>` : null}
      <h3 class="clamp-2" title=${show.title}>${show.title}</h3>
      ${hasAir ? html`<${Problems} show=${show} />` : hasCount ? null : html`<${Problems} show=${show} />`}
      ${show.feed && show.feed.failing ? html`<div class="meta warn truncate" title=${`${show.feed.name} is failing`}>${show.feed.name} is failing</div>` : null}
    </div>
  </div>`;
}

export function ShowRow({ show, now }) {
  const air = airSummary(show, now);
  return html`<div class="show-row" role="link" tabindex="0" onPointerEnter=${(e) => prefetch(show.id, e.currentTarget)} onClick=${() => go(show.id)} onKeyDown=${(e) => { if (e.key === 'Enter') go(show.id); }}>
    <div class="sr-poster"><${Poster} show=${show} small /><${DownloadMark} id=${show.id} small /></div>
    <div class="sr-title">
      <h3 class="truncate" title=${show.title}>${show.title}</h3>
      <div class="sr-feed-sub truncate" title=${feedName(show)}>${feedName(show)}${show.counts.failed ? html`<span class="bad"> ${show.counts.failed} failed</span>` : null}${show.counts.missed ? html`<span class="warn"> ${show.counts.missed} missed</span>` : null}</div>
    </div>
    <div class="sr-air"><span class="ep">${air.ep}</span>${' '}<span class=${whenClass(air.tone)} title=${air.title}>${air.live ? html`<${DownloadWord} id=${show.id} withPercent />` : air.info}</span>${air.expected ? html`<span class="muted" title=${air.title}>, out ${air.expected}</span>` : null}</div>
    <div class="sr-feed" title=${feedName(show)}><${Icon} name="feeds" small /><span class="truncate">${feedName(show)}</span></div>
    <div class="sr-progress" title=${doneText(show)}><${ProgressBar} show=${show} /><span class="count">${countText(show)}</span></div>
    <div class="sr-chip"><${StatusTag} show=${show} /></div>
    <${RowActions} show=${show} />
  </div>`;
}
