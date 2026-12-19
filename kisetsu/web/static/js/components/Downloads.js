// The downloads under way: the button that opens the Downloads page, a row of that page, and the mark on a show.
import { html, useLayoutEffect, useRef } from '../ui.js';
import { downloads } from '../data.js';
import { overall, percent, useShowDownload, word } from '../downloads.js';
import { episodeLabel, fileSize, timeLeft } from '../format.js';
import { requestLeave } from '../router.js';
import { useResource } from '../store.js';

const ARROW = 'M480-337q-8 0-15-2.5t-13-8.5L308-492q-12-12-11.5-28t11.5-28q12-12 28.5-12.5T365-549l75 75v-286q0-17 11.5-28.5T480-800q17 0 28.5 11.5T520-760v286l75-75q12-12 28.5-11.5T652-548q11 12 11.5 28T652-492L508-348q-6 6-13 8.5t-15 2.5Z';
const TRAY = 'M240-160q-33 0-56.5-23.5T160-240v-80q0-17 11.5-28.5T200-360q17 0 28.5 11.5T240-320v80h480v-80q0-17 11.5-28.5T760-360q17 0 28.5 11.5T800-320v80q0 33-23.5 56.5T720-160H240Z';
const BANG = 'M480-280q17 0 28.5-11.5T520-320q0-17-11.5-28.5T480-360q-17 0-28.5 11.5T440-320q0 17 11.5 28.5T480-280Zm0-160q17 0 28.5-11.5T520-480v-160q0-17-11.5-28.5T480-680q-17 0-28.5 11.5T440-640v160q0 17 11.5 28.5T480-440Z';
const TICK = 'm382-354 339-339q12-12 28-12t28 12q12 12 12 28.5T777-636L410-268q-12 12-28 12t-28-12L182-440q-12-12-11.5-28.5T183-497q12-12 28.5-12t28.5 12l142 143Z';

// Keyed by what is drawn, so a glyph that takes another's place is a new element and plays its entrance.
function Glyph({ state, small }) {
  if (state === 'error') return html`<svg key="error" class="icon icon-fill" viewBox="200 -760 560 560" aria-hidden="true"><path d=${BANG} /></svg>`;
  if (state === 'done') return html`<svg key="done" class="icon icon-fill" viewBox="0 -960 960 960" aria-hidden="true"><path d=${TICK} /></svg>`;
  return html`<svg key="arrow" class="icon icon-fill" viewBox=${small ? '240 -808 480 480' : '0 -960 960 960'} aria-hidden="true"><path class="arrow" d=${ARROW} />${small ? null : html`<path d=${TRAY} />`}</svg>`;
}

// A ring that fills with the progress, around what the download is doing. A percentage not known yet is a short piece going round.
function Ring({ state, progress, small = false }) {
  const phase = progress === null && ['downloading', 'checking'].includes(state) ? 'starting' : state;
  const done = state === 'error' ? 100 : percent(progress) || 0;
  const line = useRef(null);
  // Every ring going round is counted from the same moment, so they all turn together.
  useLayoutEffect(() => {
    if (phase === 'starting') line.current.getAnimations().forEach(turn => { if (turn.animationName) turn.startTime = 0; });
  }, [phase]);
  return html`<span class="ring" data-dl=${phase || undefined} style=${phase && phase !== 'starting' ? `--p:${done}` : undefined}>
    <svg ref=${line} class="ring-line" viewBox="0 0 40 40" aria-hidden="true"><circle class="ring-rest" cx="20" cy="20" r="17.5" pathLength="100" /><circle class="ring-done" cx="20" cy="20" r="17.5" pathLength="100" /></svg>
    <${Glyph} state=${phase} small=${small} />
  </span>`;
}

export function DownloadsButton({ route, class: extra = 'btn plain icon-only', onGo }) {
  const { data } = useResource(downloads);
  const { state, progress } = overall();
  const done = percent(progress);
  const current = route.name === 'history';
  const unseen = data && !current ? data.unseen : 0;
  const label = `Downloads${state ? `: ${word({ state }).toLowerCase()}${done === null || state === 'done' ? '' : `, ${done}%`}` : ''}${unseen ? ` (${unseen} new)` : ''}`;
  const open = async () => { if (await requestLeave('history') !== false && onGo) onGo(); };
  return html`<button type="button" class=${`${extra} downloads`} aria-current=${current ? 'page' : undefined} onClick=${open} title=${label} aria-label=${label}><${Ring} state=${state} progress=${progress} />${unseen ? html`<span class="unseen tabular" aria-hidden="true">${unseen > 99 ? '99+' : unseen}</span>` : null}</button>`;
}

// What a show's download is doing, over its poster.
export function DownloadMark({ id, small = false }) {
  const { state, progress } = useShowDownload(id, true);
  if (!state) return null;
  const done = percent(progress);
  return html`<span class="dl-mark" data-dl=${state} title=${word({ state })}><${Ring} state=${state} progress=${progress} small />${small || done === null || state === 'done' ? null : html`<span class="tabular">${done}%</span>`}</span>`;
}

// "Downloading" in a show's air line, or what its download really does; with the percentage where the mark has no room for it.
export function DownloadWord({ id, withPercent = false }) {
  const { state, progress } = useShowDownload(id);
  if (!state) return 'Downloading';
  const done = percent(progress);
  return html`${word({ state })}${withPercent && done !== null && state !== 'done' ? ` ${done}%` : ''}`;
}

const speed = (bytes) => (bytes >= 1e6 ? `${(bytes / 1e6).toFixed(1)} MB/s` : `${Math.max(1, Math.round(bytes / 1e3))} KB/s`);

const WAVE = `M0 5${'q10-6 20 0t20 0'.repeat(32)}`;

// The progress of a row: how much is here, how fast it comes in and how long it still takes.
export function LiveProgress({ item }) {
  const done = percent(item.progress);
  if (done === null && item.state !== 'starting') return null;
  const moving = item.state === 'downloading';
  return html`<div class="live-progress" role="progressbar" aria-valuemin="0" aria-valuemax="100" aria-valuenow=${done === null ? undefined : done} aria-label=${`${item.show}, Ep ${episodeLabel(item.episodes)}`}>
    <div class="wavy" style=${`--p:${done || 0}`}><span><svg viewBox="0 0 1280 10" aria-hidden="true"><path d=${WAVE} /></svg></span></div>
    ${item.size > 0 ? html`<div class="live-facts tabular">
      <span>${done ? `${fileSize(item.size * item.progress)} of ${fileSize(item.size)}` : fileSize(item.size)}</span>
      ${moving && item.speed > 0 ? html`<span class="push">${speed(item.speed)}</span>` : null}
      ${moving && item.eta !== null ? html`<span class=${item.speed > 0 ? '' : 'push'}>${timeLeft(item.eta)} left</span>` : null}
    </div>` : null}
  </div>`;
}
