import { html, useEffect, useMemo, useState } from '../ui.js';
import { apiFetch } from '../api.js';
import { useResource } from '../store.js';
import { autostart as autostartData, settings as settingsData, tray as trayData, update as updateData } from '../data.js';
import { applyUserAccent, currentAccent, setThemeMode, themeMode, useTheme } from '../theme.js';
import { currentInterface, setInterface } from '../interface.js';
import { exportBackup, restoreBackup } from '../components/Backup.js';
import { Seg, SaveBar, SetRow, Swatches } from '../components/Controls.js';
import { LoadError } from '../components/LoadError.js';
import { confirmDialog, showModal } from '../components/Modal.js';
import { episodeLabel, fileSize, plural } from '../format.js';
import { toast } from '../components/Toast.js';
import { useDraft } from '../components/useDraft.js';

const NUMBER_FIELDS = ['default_seed_ratio', 'anilist_sync_minutes', 'feed_refresh_minutes', 'hunt_interval_minutes', 'early_air_tolerance_hours'];

function initialForm(s) {
  return {
    qbit_host: s.qbit_host, qbit_username: s.qbit_username, qbit_password: '', base_dir: s.base_dir, default_category: s.default_category,
    default_seed_ratio: s.default_seed_ratio, anilist_username: s.anilist_username, anilist_sync_minutes: s.anilist_sync_minutes,
    feed_refresh_minutes: s.feed_refresh_minutes, hunt_interval_minutes: s.hunt_interval_minutes, early_air_tolerance_hours: s.early_air_tolerance_hours,
  };
}

// Before deleting watched episodes is turned on: what it does, and which of the episodes already watched it would delete now.
// Resolves to 'now' (delete those too), 'later' (keep them) or a false value (cancel).
function deleteWatchedDialog(preview) {
  const some = preview.episodes > 0;
  const size = (bytes) => (bytes ? `, ${fileSize(bytes)}` : '');
  return showModal((close) => html`
    <h2>Delete watched episodes?</h2>
    <div class="body">
      <p>Episodes your AniList progress has passed are no longer downloaded. When your progress passes a downloaded episode, its torrent is deleted from qBittorrent with its files once it stops seeding, or a week after it finished. A batch waits until every episode in it is watched.</p>
      ${some ? html`<p>You already watched ${plural(preview.episodes, 'downloaded episode')}${size(preview.size)}. Delete them too, or keep them?</p>
        <ul class="torrent-list">${preview.shows.map(s => html`<li key=${s.name}><span class="truncate">${s.name}</span><span class="push muted tabular">Ep ${episodeLabel(s.numbers)}${size(s.size)}</span></li>`)}</ul>` : null}
    </div>
    <div class="actions">
      <button class="btn" onClick=${() => close(false)}>Cancel</button>
      ${some ? html`<button class="btn" onClick=${() => close('later')}>Keep them</button>` : null}
      <button class=${`btn ${some ? 'danger' : 'primary'}`} onClick=${() => close(some ? 'now' : 'later')}>${some ? 'Delete them too' : 'Turn on'}</button>
    </div>`, { wide: some });
}

// Polls until a different version answers, then reloads the page into it.
async function reloadWhenRestarted(oldVersion) {
  const deadline = Date.now() + 120000;
  while (Date.now() < deadline) {
    await new Promise(resolve => setTimeout(resolve, 1500));
    try {
      const response = await fetch('/api/update');
      if (response.ok && (await response.json()).version !== oldVersion) { location.reload(); return; }
    } catch (err) { /* still restarting */ }
  }
  toast('Kisetsu did not come back after the update. Start it again.', 'error');
}

// A setting that applies the moment it is clicked; the previous value comes back if the server refuses it.
async function applyNow(patch, undo) {
  try { return await apiFetch('/api/settings', { method: 'POST', json: patch }); } catch (err) { if (undo) undo(); return null; }
}

export function Settings() {
  const { data, error, reload } = useResource(settingsData);
  const { data: trayState, reload: reloadTray } = useResource(trayData);
  const { data: autostartState, reload: reloadAutostart } = useResource(autostartData);
  const { data: updateState } = useResource(updateData);
  const [updating, setUpdating] = useState(false);
  const theme = useTheme();
  const initial = useMemo(() => (data ? initialForm(data) : {}), [data]);
  const form = useDraft(initial, 'settings');
  const [saving, setSaving] = useState(false);
  const [test, setTest] = useState({ state: '', text: '' });
  const [exporting, setExporting] = useState(false);
  const [restoring, setRestoring] = useState(false);
  if (!data) return html`<div class="page wide settings">${error ? html`<${LoadError} what="the settings" error=${error} reload=${reload} />` : null}</div>`;
  const bind = (key) => form.bind(key);

  const save = async () => {
    const changed = form.changed();
    const patch = {};
    Object.keys(changed).forEach(key => {
      const raw = changed[key];
      if (key === 'qbit_password') { if (raw) patch[key] = raw; return; }
      patch[key] = NUMBER_FIELDS.includes(key) ? Number(raw) : raw;
    });
    setSaving(true);
    const result = await applyNow(patch);
    setSaving(false);
    if (!result) return;
    toast(result.message || 'Settings saved.', 'success');
    (result.logs || []).forEach(line => toast(line, 'info'));
    form.reset();
    reload();
  };

  const testConnection = async () => {
    setTest({ state: 'wait', text: 'Testing…' });
    const body = { qbit_host: form.value('qbit_host'), qbit_username: form.value('qbit_username') };
    if (form.value('qbit_password')) body.qbit_password = form.value('qbit_password');
    try {
      const result = await apiFetch('/api/settings/test-qbit', { method: 'POST', json: body, quiet: true });
      setTest({ state: 'ok', text: `Connected (qBit ${result.app_version})` });
    } catch (err) { setTest({ state: 'bad', text: err.message }); }
  };

  const setNotifications = async (on) => { await applyNow({ desktop_notifications: on }); reload(); };
  const setTray = async (visible) => {
    try { await apiFetch('/api/tray', { method: 'PUT', json: { visible } }); } catch (err) { /* shown by apiFetch */ }
    reloadTray();
  };
  const setAutostart = async (enabled) => {
    try { await apiFetch('/api/autostart', { method: 'PUT', json: { enabled } }); } catch (err) { /* shown by apiFetch */ }
    reloadAutostart();
  };
  const setMinResolution = async (value) => { if (await applyNow({ min_resolution: value })) reload(); };
  const setDeleteWatched = async (on) => {
    if (on === data.delete_watched) return;
    if (!on) { if (await applyNow({ delete_watched: false })) reload(); return; }
    let preview;
    try { preview = await apiFetch('/api/settings/watched-preview'); } catch (err) { return; }
    const choice = await deleteWatchedDialog(preview);
    if (!choice) return;
    if (await applyNow({ delete_watched: true, delete_watched_now: choice === 'now' })) reload();
  };
  const setLanguage = async (lang) => {
    if (lang === data.title_language) return;
    let moveExisting = false;
    try {
      const plan = await apiFetch(`/api/settings/title-language-preview?lang=${encodeURIComponent(lang)}`);
      if (plan.torrents > 0) {
        const ok = await confirmDialog({
          title: `Switch to ${lang === 'romaji' ? 'Romaji' : 'English'} names?`,
          confirm: 'Switch and move',
          body: html`<p>This renames the download folders of ${plan.shows.length} show${plan.shows.length === 1 ? '' : 's'}. Their ${plan.torrents} download${plan.torrents === 1 ? '' : 's'} will move to the new folders.</p>
            <ul class="torrent-list">${plan.shows.map(s => html`<li key=${s.name}><span class="mono">${s.old} → ${s.new}</span></li>`)}</ul>`,
        });
        if (!ok) return;
        moveExisting = true;
      }
    } catch (err) { return; }
    const result = await applyNow({ title_language: lang, move_existing: moveExisting });
    if (result) { (result.logs || []).forEach(line => toast(line, 'info')); reload(); }
  };
  const setAccent = async (color, tint) => {
    const previous = currentAccent();
    applyUserAccent(color, tint);
    const result = await applyNow({ accent_color: color, accent_tint: tint }, () => applyUserAccent(previous.color, previous.tint));
    if (result) reload();
  };
  // The page loads again in the other interface, so typed changes would be lost.
  const switchInterface = async (value) => {
    if (form.dirty && !(await confirmDialog({ title: 'Discard unsaved changes?', body: html`<p>The changes on this page have not been saved.</p>`, confirm: 'Discard', danger: true }))) return;
    setInterface(value);
  };
  const clearAll = async () => {
    if (!(await confirmDialog({ title: 'Clear all shows?', body: html`<p>Removes every show and its history. Downloads in qBittorrent are kept.</p><p>Shows still on your AniList list come back with the next sync and look for their feed again.</p>`, confirm: 'Clear all', danger: true }))) return;
    try { const r = await apiFetch('/api/settings/clear-all', { method: 'POST' }); toast(r.message, 'success'); } catch (err) { /* shown by apiFetch */ }
  };

  const runExport = async () => {
    setExporting(true);
    try { await exportBackup(); } catch (err) { /* shown by apiDownload */ }
    setExporting(false);
  };

  const runUpdate = async () => {
    const ok = await confirmDialog({
      title: `Update to ${updateState.latest}?`,
      body: html`<p>Kisetsu downloads the new version, checks its signature and restarts into it. This page reloads when it is back.</p>`,
      confirm: 'Update',
    });
    if (!ok) return;
    setUpdating(true);
    try {
      await apiFetch('/api/update', { method: 'POST' });
    } catch (err) {
      // No answer at all means it is already restarting.
      if (err.status) { setUpdating(false); return; }
    }
    toast('Restarting into the new version…', 'info');
    reloadWhenRestarted(updateState.version);
  };

  const accent = currentAccent();
  return html`<div class="page wide settings">
    <div class="settings-cols">
      <div class="settings-col">
        <section class="sec-downloads">
          <h2 class="section-title section-gap">Downloads</h2>
          <div class="card card-divided form-grid">
            <${SetRow} name="Save to" htmlFor="set-base-dir" hint="{name} becomes the show name. Blank uses qBittorrent's default." size="wide"><input id="set-base-dir" class="field mono" placeholder="~/Anime/{name}" title="A folder as qBittorrent sees it (with Docker, the path inside the container)" ...${bind('base_dir')} /><//>
            <${SetRow} name="Category" htmlFor="set-category" size="mid"><input id="set-category" class="field" placeholder="(none)" ...${bind('default_category')} /><//>
            <${SetRow} name="Seed ratio" htmlFor="set-ratio" hint="Stop seeding at this ratio. Shows can set their own." size="num"><input id="set-ratio" type="number" step="0.1" min="0" class="field num" ...${bind('default_seed_ratio')} /><//>
            <${SetRow} name="Delete watched" hint="Skip episodes your AniList progress has passed, and delete each download with its files after you watch it."><${Seg} label="Delete watched" value=${data.delete_watched} onChange=${setDeleteWatched} options=${[[true, 'On'], [false, 'Off']]} /><//>
            <${SetRow} name="Preferred quality" hint="If a feed lacks this quality, Kisetsu takes the next higher one."><${Seg} label="Preferred quality" value=${data.min_resolution} onChange=${setMinResolution} options=${[[480, '480p'], [720, '720p'], [1080, '1080p']]} /><//>
            <${SetRow} name="Notifications" hint="A desktop popup when an episode finishes."><${Seg} label="Notifications" value=${data.desktop_notifications} onChange=${setNotifications} options=${[[true, 'On'], [false, 'Off']]} /><//>
          </div>
        </section>
        <section class="sec-backup">
          <h2 class="section-title section-gap">Backup</h2>
          <div class="card card-divided form-grid">
            <${SetRow} name="Export" hint="Settings, shows, feeds and history. Keep it private: feed addresses can hold keys."><button type="button" class="btn sm" onClick=${runExport} disabled=${exporting}>${exporting ? 'Exporting…' : 'Export backup'}</button><//>
            <${SetRow} name="Restore" hint="Replaces your settings, shows, feeds and history after a preview. Kisetsu saves the current data first."><button type="button" class="btn sm" onClick=${() => restoreBackup(setRestoring)} disabled=${restoring}>${restoring ? 'Working…' : 'Choose file…'}</button><//>
          </div>
        </section>
        ${updateState ? html`<section class="sec-version">
          <h2 class="section-title section-gap">Kisetsu <span class="version-tag muted tabular">v${updateState.version}</span></h2>
          ${updateState.latest ? html`<div class="card card-divided form-grid">
            <${SetRow} name=${`Version ${updateState.latest} is available`} hint=${updateState.blocked || html`<a href=${updateState.page} target="_blank" rel="noopener noreferrer">What's new</a>`}>
              ${updateState.blocked ? html`<a class="btn sm" href=${updateState.page} target="_blank" rel="noopener noreferrer">Download</a>` : html`<button type="button" class="btn sm primary" onClick=${runUpdate} disabled=${updating}>${updating ? 'Updating…' : 'Update'}</button>`}
            <//>
          </div>` : null}
        </section>` : null}
      </div>
      <div class="settings-col">
        <section class="sec-connections">
          <h2 class="section-title section-gap">Connections</h2>
          <div class="card card-divided form-grid">
            <${SetRow} name="qBittorrent" size="wide">
              <div class="set-stack">
                <div><label class="field-label" for="set-qbit-host">Address</label><input id="set-qbit-host" class="field" placeholder="http://localhost:8080" ...${bind('qbit_host')} /></div>
                <div class="set-pair">
                  <div><label class="field-label" for="set-qbit-user">Username</label><input id="set-qbit-user" class="field" placeholder=" " ...${bind('qbit_username')} /></div>
                  <div><label class="field-label" for="set-qbit-pass">Password</label><input id="set-qbit-pass" class="field" placeholder=" " type="password" autocomplete="new-password" ...${bind('qbit_password')} /></div>
                </div>
                <p class="field-hint">Leave the password blank to keep the saved one.</p>
                <div class="row"><button type="button" class="btn sm" onClick=${testConnection}>Test connection</button><span class=${`test-${test.state}`}>${test.text}</span></div>
              </div>
            <//>
            <${SetRow} name="AniList username" htmlFor="set-anilist" hint="Kisetsu follows what airs this season or next on your Watching and Planning lists." size="mid"><input id="set-anilist" class="field" placeholder=" " ...${bind('anilist_username')} /><//>
          </div>
        </section>
        <section class="sec-appearance">
          <h2 class="section-title section-gap">Appearance</h2>
          <div class="card card-divided form-grid">
            <${SetRow} name="Theme"><${Seg} label="Theme" value=${themeMode()} onChange=${setThemeMode} options=${[['system', 'System'], ['light', 'Light'], ['dark', 'Dark']]} /><//>
            <${SetRow} name="Interface"><${Seg} label="Interface" value=${currentInterface} onChange=${switchInterface} options=${[['m3', 'Material 3'], ['classic', 'Classic']]} /><//>
            <${SetRow} name="Anime names"><${Seg} label="Anime names" value=${data.title_language} onChange=${setLanguage} options=${[['english', 'English'], ['romaji', 'Romaji']]} /><//>
            <${SetRow} name="Colour"><${Swatches} value=${accent.color} onPick=${(color) => setAccent(color.toLowerCase(), accent.tint)} onPreview=${(color) => applyUserAccent(color.toLowerCase(), accent.tint, { persist: false })} /><//>
            <${SetRow} name="Colour tint" hint="How much of the colour goes into backgrounds and panels."><${Seg} label="Colour tint" value=${accent.tint} onChange=${(tint) => setAccent(accent.color, tint)} options=${[['off', 'Off'], ['subtle', 'Subtle'], ['full', 'Full']]} /><//>
            ${trayState ? html`<${SetRow} name="Tray icon" hint=${trayState.available ? 'The icon in the notification area: open Kisetsu, pause all, quit.' : 'Not available in this run (Windows only, and not with --no-tray).'}><div inert=${!trayState.available} style=${trayState.available ? undefined : 'opacity:.55'}><${Seg} label="Tray icon" value=${trayState.visible} onChange=${setTray} options=${[[true, 'On'], [false, 'Off']]} /></div><//>` : null}
            ${autostartState && autostartState.available ? html`<${SetRow} name="Start with Windows" hint="Adds Kisetsu, with the options it was started with, to the Startup apps in Task Manager."><${Seg} label="Start with Windows" value=${autostartState.enabled} onChange=${setAutostart} options=${[[true, 'On'], [false, 'Off']]} /><//>` : null}
          </div>
        </section>
      </div>
    </div>

    <details class="adv">
      <summary class="section-title">Advanced</summary>
      <div class="card card-divided form-grid">
        <${SetRow} name="AniList sync (min)" htmlFor="set-sync" hint="How often your AniList list is read." size="num"><input id="set-sync" type="number" min="1" max="10080" class="field num" ...${bind('anilist_sync_minutes')} /><//>
        <${SetRow} name="Feed check (min)" htmlFor="set-feeds" hint="How often a show's feed is read while an episode that aired in the last 3 days is still missing. Feeds no show needs are read every 6 hours." size="num"><input id="set-feeds" type="number" min="5" max="240" class="field num" ...${bind('feed_refresh_minutes')} /><//>
        <${SetRow} name="Check after airing (min)" htmlFor="set-hunt" hint="Right after an episode airs, how often its show's feed is read until the release turns up." size="num"><input id="set-hunt" type="number" min="2" max="60" class="field num" ...${bind('hunt_interval_minutes')} /><//>
        <${SetRow} name="Look early for new shows (h)" htmlFor="set-early" hint="For a show's first episodes only: start looking this long before AniList's air time. 0 waits for the stated time." size="num"><input id="set-early" type="number" min="0" max="168" class="field num" ...${bind('early_air_tolerance_hours')} /><//>
      </div>
      <div class="card form-grid danger-zone">
        <${SetRow} name="Clear all shows" hint="Removes every show and the history. Downloads are kept."><button type="button" class="btn danger sm" onClick=${clearAll}>Clear all</button><//>
      </div>
    </details>

    <${SaveBar} open=${form.dirty} saving=${saving} onDiscard=${form.reset} onSave=${save} />
  </div>`;
}
