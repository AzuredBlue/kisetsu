import { html, useState, useEffect } from '../ui.js';
import { apiFetch } from '../api.js';
import { showModal } from './Modal.js';
import { toast } from './Toast.js';

const formats = {
  Default: '{name} {season} - {episode}',
  Plex: '{name} - {season}E{episode} - {title}',
  Jellyfin: '{name} {season}E{episode} [{resolution}]',
  Anime: '[{group}] {name} {season} - {episode} [{resolution}]',
};

// The examples already made, so an editor that opens has its own at once.
const samples = new Map();

// An example name in the format, or what is wrong with the format.
export function useFilenameSample(pattern, name = '', season = '', offset = '', custom = false) {
  const key = JSON.stringify([pattern, name, season, offset, custom]);
  const [sample, setSample] = useState(() => samples.get(key) || '');
  useEffect(() => {
    if (!pattern) return undefined;
    if (samples.has(key)) { setSample(samples.get(key)); return undefined; }
    let current = true;
    const timer = setTimeout(async () => {
      try {
        const result = await apiFetch('/api/settings/filename-sample', {
          method: 'POST', quiet: true, json: { pattern, name, season, offset, custom },
        });
        if (samples.size >= 64) samples.delete(samples.keys().next().value);
        samples.set(key, result.sample);
        if (current) setSample(result.sample);
      } catch (e) { if (current) setSample(e.message); }
    }, 140);
    return () => { current = false; clearTimeout(timer); };
  }, [key]);
  return pattern ? sample : '';
}

export function FilenameEditor({ id, value, onChange, fallback = '', name = '', season = '', offset = '', custom = false }) {
  const pattern = value || fallback;
  const sample = useFilenameSample(pattern, name, season, offset, custom);
  const number = pattern.includes('{source') && !pattern.includes('{episode') ? 'source' : 'episode';
  const padded = size => onChange(pattern.replace(/\{(episode|source)(?::0?[123])?\}/g, (match, key) => key === number ? size : match));
  return html`<div class="filename-editor">
    <div class="filename-choices">${Object.entries(formats).map(([label, format]) => html`
      <button key=${label} type="button" class="chip" aria-pressed=${pattern === format} onClick=${() => onChange(format)}>${label}</button>`)}</div>
    <input id=${id} class="field mono" value=${value} placeholder=${fallback} onInput=${e => onChange(e.target.value)} spellcheck="false" />
    <div class="filename-choices"><span class="muted">Episode</span>${[['1',`{${number}:1}`],['01',`{${number}}`],['001',`{${number}:03}`]].map(([label, token]) => html`
      <button type="button" key=${label} class="chip" aria-pressed=${pattern.includes(token)} onClick=${() => padded(token)}>${label}</button>`)}</div>
    <output class="mono" aria-live="polite">${sample}</output>
    <details class="adv"><summary>Filename tokens</summary>
      <p class="field-hint">Include {episode} for the matched episode or {source} for the original release number. Optional tokens include {name}, {season}, {title} (AniList episode title when available), {group}, {resolution}, {year}, {version} (v2 and later), {anilist}, {codec}, {audio}, {language} or {media_source}. The extension stays.</p>
    </details>
  </div>`;
}

export function FilenameChange({ from, to }) {
  return html`<span class="filename-change">
    <span class="change-before">Before</span><span class="mono">${from}</span>
    <span class="change-after">After</span><span class="mono change-after">${to}</span>
  </span>`;
}

// Undo runs in the background. Count only the downloads in this request.
export async function trackRestoration(ids, setProgress) {
  const wanted = new Set(ids);
  const total = wanted.size;
  if (!total) return;
  const deadline = Date.now() + 120000;
  let done = 0;
  let lastChange = Date.now();
  setProgress({ label: 'Restoring', done, total });
  try {
    while (Date.now() < deadline) {
      await new Promise(resolve => setTimeout(resolve, done ? 800 : 400));
      const rows = await apiFetch('/api/settings/rename-history');
      const tracked = rows.filter(r => wanted.has(r.id));
      const remaining = tracked.filter(r => r.queued).length;
      if (done !== total - remaining) lastChange = Date.now();
      done = total - remaining;
      setProgress({ label: 'Restoring', done, total });
      if (!remaining) {
        const restored = tracked.filter(r => r.status === 'Restored').length;
        if (restored === total) toast(`Restored original names for ${total} ${total === 1 ? 'video' : 'videos'}.`, 'success');
        else toast(`Restored ${restored} of ${total}. Check Rename history for details.`, 'info');
        return;
      }
      if (Date.now() - lastChange > 15000) break;
    }
    toast('Restoration is still queued. Check Rename history for results.', 'info');
  } finally { setProgress(''); }
}

export async function renameHistory(setProgress) {
  try {
    const rows = await apiFetch('/api/settings/rename-history');
    const pending = rows.filter(r => r.queued).length;
    const available = rows.filter(r => !r.queued && r.status !== 'Restored');
    const action = await showModal(close => html`
      <h2>Rename history</h2>
      <div class="body">
        <p>${rows.length ? `${pending} queued for restoration. Undo restores the original filename and matching subtitles.` : 'No managed files have been renamed.'}</p>
        ${rows.map(r => html`<div key=${r.id} class="rename-record">
          <strong>${r.original}</strong>
          <div class="filename-choices"><span class="muted">${r.queued ? 'Queued' : r.status || 'Original saved'}</span>
            ${available.includes(r) && html`<button class="btn sm" onClick=${() => close({ id: r.id })}>Undo</button>`}</div>
          ${r.changes.length > 0 && html`<details><summary>Changes (${r.changes.length})</summary>
            ${[...r.changes].reverse().map(c => html`<p><small class="muted">${c.at && new Date(c.at).toLocaleString()}</small>
              ${c.files.map(([a,b]) => html`<${FilenameChange} from=${a} to=${b} />`)}</p>`)}
          </details>`}
        </div>`)}
      </div>
      <div class="actions"><button class="btn" onClick=${() => close(null)}>Close</button>
        ${available.length > 0 && html`<button class="btn primary" onClick=${() => close({ all: true })}>Restore all originals</button>`}
      </div>`, { wide: true });
    if (!action) return;
    const result = await apiFetch('/api/settings/rename-undo', { method: 'POST', json: action });
    if (result.queued) await trackRestoration(available.filter(r => action.all || action.id === r.id).map(r => r.id), setProgress);
  } catch { /* apiFetch displays the error */ }
}
