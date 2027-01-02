import { html, useEffect, useMemo, useState } from '../ui.js';
import { apiFetch } from '../api.js';
import { useResource } from '../store.js';
import { go, onLeave } from '../router.js';
import { autostart as autostartData, settings as settingsData, status as statusResource, tray as trayData, update as updateData } from '../data.js';
import { applyUserAccent, currentAccent, setThemeMode, themeMode, useTheme } from '../theme.js';
import { exportBackup, restoreBackup } from '../components/Backup.js';
import { SERVICES, SendTo } from '../components/SendTo.js';
import { Seg, SaveBar, SetRow, Swatches } from '../components/Controls.js';
import { Icon } from '../components/Icon.js';
import { LoadError } from '../components/LoadError.js';
import { confirmDialog, confirmDiscard, showModal } from '../components/Modal.js';
import { episodeLabel, fileSize, localDateTime, plural } from '../format.js';
import { toast } from '../components/Toast.js';
import { FilenameChange, FilenameEditor, renameHistory, useFilenameSample, trackRestoration } from '../components/Filenames.js';
import { useDraft } from '../components/useDraft.js';

const NUMBER_FIELDS = ['default_seed_ratio', 'anilist_sync_minutes', 'feed_refresh_minutes', 'hunt_interval_minutes', 'early_air_tolerance_hours'];

function initialForm(s) {
  return {
    rename_template: s.rename_template, backup_dir: s.backup_dir,
    push_service: s.push_service, push_address: '', push_token: '', push_chat: s.push_chat,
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
      <p>Once you have watched all of a completed show and none of its downloads are left, Kisetsu removes it from your library. History keeps its entries, with the show’s name and cover.</p>
      ${some ? html`<p>You already watched ${plural(preview.episodes, 'downloaded episode')}${size(preview.size)}. Delete them too, or keep them?</p>
        <ul class="torrent-list">${preview.shows.map(s => html`<li key=${s.name}><span class="truncate">${s.name}</span><span class="push muted tabular">Ep ${episodeLabel(s.numbers)}${size(s.size)}</span></li>`)}</ul>` : null}
    </div>
    <div class="actions">
      <button class="btn" onClick=${() => close(false)}>Cancel</button>
      ${some ? html`<button class="btn" onClick=${() => close('later')}>Keep them</button>` : null}
      <button class=${`btn ${some ? 'danger' : 'primary'}`} onClick=${() => close(some ? 'now' : 'later')}>${some ? 'Delete them too' : 'Turn on'}</button>
    </div>`, { wide: some });
}

// Polls until a different build answers, then reloads the page into it. An update from git is built first, which can take
// minutes, and can end without a new build.
async function reloadWhenRestarted(before) {
  let deadline = Date.now() + 120000;
  while (Date.now() < deadline) {
    await new Promise(resolve => setTimeout(resolve, 1500));
    try {
      const now = await apiFetch('/api/update', { quiet: true });
      if (now.version !== before.version || now.commit !== before.commit) { location.reload(); return; }
      if (now.updating) deadline = Date.now() + 120000;
      else if (now.commit) {
        toast(now.error || 'Already on the latest commit.', now.error ? 'error' : 'info');
        return;
      }
    } catch (err) { /* still restarting */ }
  }
  toast('Kisetsu did not come back after the update. Start it again.', 'error');
}

// A setting that applies the moment it is clicked; the previous value comes back if the server refuses it.
async function applyNow(patch, undo) {
  try { return await apiFetch('/api/settings', { method: 'POST', json: patch }); } catch (err) { if (undo) undo(); return null; }
}

async function applyRenames(selected, setStatus) {
  const total = selected.length;
  const pending = new Map();
  const errors = [];
  let confirmed = 0;
  const progress = label => setStatus({ label, done: confirmed + errors.length, total });
  progress('Renaming');
  for (const plan of selected) {
    try {
      const result = await apiFetch('/api/settings/rename', { method: 'POST', json: plan, quiet: true });
      if (result.confirmed) confirmed++;
      else pending.set(plan.id, plan);
    } catch (err) { errors.push(`${plan.old}: ${err.message}`); }
    progress('Renaming');
  }
  // qBittorrent updates its file list asynchronously. Only read the journal here.
  const deadline = Date.now() + 45000;
  while (pending.size && Date.now() < deadline) {
    progress('Confirming filenames');
    await new Promise(resolve => setTimeout(resolve, 500));
    let rows;
    try { rows = await apiFetch('/api/settings/rename-history', { quiet: true }); }
    catch { break; }
    for (const row of rows) {
      const plan = pending.get(row.id);
      if (!plan || row.status === 'Requested' || row.queued) continue;
      pending.delete(row.id);
      if (row.status === 'Renamed' && row.changes.at(-1)?.files[0][1] === plan.new) confirmed++;
      else errors.push(`${plan.old}: ${row.status}`);
    }
  }
  if (pending.size) toast(`${confirmed} of ${total} confirmed. ${pending.size} still awaiting confirmation. Check Rename history.`, 'info');
  else toast(`Confirmed ${confirmed} of ${total} renames.`, errors.length ? 'info' : 'success');
  if (errors.length) await showModal(close => html`
    <h2>Renames to review</h2><div class="body">${errors.map(msg => html`<p style="overflow-wrap:anywhere">${msg}</p>`)}</div>
    <div class="actions"><button class="btn" onClick=${() => close()}>Close</button></div>`);
}

function renameSeriesDialog({ plans, skipped, warnings }) {
  const groups = new Map();
  for (const plan of plans) {
    if (!groups.has(plan.series_id)) groups.set(plan.series_id, []);
    groups.get(plan.series_id).push(plan);
  }
  const series = [...groups.values()].sort((a, b) => a[0].series.localeCompare(b[0].series));
  const subtitles = plans.reduce((n, p) => n + p.subtitles.length, 0);
  return showModal(close => html`
    <h2>Turn on file renaming?</h2>
    <div class="body">
      <p>New downloads will be renamed when they finish.</p>
      ${plans.length ? html`
        <p>You can also rename ${plural(plans.length, 'existing video')}${subtitles ? ' and ' + plural(subtitles, 'subtitle') : ''} across ${series.length} series. One example per series is shown below.</p>
        ${series.map(group => {
          const p = group.find(item => item.numbering) || group[0];
          return html`<div key=${p.series_id} class="rename-record">
            <div class="filename-choices"><strong>${p.series}</strong><span class="muted">${plural(group.length, 'video')}</span></div>
            <${FilenameChange} from=${p.old} to=${p.new} />
            ${p.numbering && html`<small>${p.numbering}</small>`}
          </div>`;
        })}` : html`<p>No existing files need a rename or are eligible.</p>`}
      ${skipped > 0 && html`<p class="muted">${skipped} unchanged or ineligible.</p>`}
      ${warnings.length > 0 && html`<details><summary>Why files were skipped</summary>${warnings.map(w => html`<p style="overflow-wrap:anywhere">${w}</p>`)}</details>`}
    </div>
    <div class="actions">
      <button class="btn" onClick=${() => close(null)}>Cancel</button>
      <button class=${plans.length ? 'btn' : 'btn primary'} onClick=${() => close('later')}>New downloads only</button>
      ${plans.length > 0 && html`<button class="btn primary" onClick=${() => close('now')}>Turn on and rename ${plans.length} videos</button>`}
    </div>`, { wide: true });
}

function RenameProgress({ label, done, total }) {
  const percent = 100 * done / total;
  return html`<span class="rename-progress" role="progressbar" aria-label=${label} aria-valuemin="0" aria-valuemax=${total} aria-valuenow=${done}>
    <span class="tabular">${label}, ${done} of ${total}</span>
    <span class="rename-track" style=${`--complete:${percent}%`}><span /></span>
  </span>`;
}

// A setting typed into a field at the end of its row, like the switches. A path takes the whole width on a phone.
function FieldRow({ id, name, hint, size, edited, children }) {
  return html`<div class=${`set-row field-end ${size}`}>
    <div class="set-text">
      <div><label class="set-name" for=${id}>${name}</label>${edited ? html`<span class="edited">Edited</span>` : null}</div>
      ${hint ? html`<p class="field-hint">${hint}</p>` : null}
    </div>
    <div class="set-ctl">${children}</div>
  </div>`;
}

// A form too big for a row: it says what is saved, and opens in place.
function Fold({ name, value, bad = false, edited = false, children }) {
  const [open, setOpen] = useState(false);
  // The form is built the first time it opens and then kept, so closing can be animated too.
  const [built, setBuilt] = useState(false);
  if (open && !built) setBuilt(true);
  // A problem opens its row, and its end leaves the row as it is.
  useEffect(() => { if (bad) setOpen(true); }, [bad]);
  return html`<div class="set-fold">
    <h3><button type="button" class="fold-head" aria-expanded=${String(open)} onClick=${() => setOpen(!open)}>
      <span class="set-name">${name}${edited ? html`<span class="edited">Edited</span>` : null}</span>
      <span class=${`fold-value${bad ? ' bad' : ''}`}>${value}</span>
      <${Icon} name="down" />
    </button></h3>
    ${open || built ? html`<div class="fold-clip" inert=${!open}><div><div class="fold-body">${children}</div></div></div>` : null}
  </div>`;
}

// What is running, and how an update of it goes.
function Version({ state }) {
  const commit = state.commit ? `, commit ${state.commit.slice(0, 7)}` : '';
  let note = null;
  if (state.updating) note = 'Building the latest commits. This can take a few minutes.';
  else if (state.error) note = state.error;
  else if (state.latest) note = html`${state.blocked ? `${state.blocked} ` : ''}<a href=${state.page} target="_blank" rel="noopener noreferrer">What's new in ${state.latest}</a>`;
  return html`<p class="set-version"><span class="tabular">Kisetsu ${state.version}${commit}</span>${note ? html`<span class=${state.error && !state.updating ? 'test-bad' : ''}>${note}</span>` : null}</p>`;
}

export function Settings() {
  const { data, error, reload } = useResource(settingsData);
  const { data: trayState, reload: reloadTray } = useResource(trayData);
  const { data: autostartState, reload: reloadAutostart } = useResource(autostartData);
  const { data: updateState } = useResource(updateData);
  const { data: statusData } = useResource(statusResource);
  const [updating, setUpdating] = useState(false);
  const theme = useTheme();
  const initial = useMemo(() => (data ? initialForm(data) : {}), [data]);
  const form = useDraft(initial, 'settings');
  const [saving, setSaving] = useState(false);
  const [renaming, setRenaming] = useState('');
  const [test, setTest] = useState({ state: '', text: '', login: '' });
  const [exporting, setExporting] = useState(false);
  const [restoring, setRestoring] = useState(false);
  const sampleName = data?.title_language === 'romaji' ? 'Ao no Hako Season 2' : 'Blue Box Season 2';
  const example = useFilenameSample(data?.rename_template, sampleName);
  useEffect(() => onLeave(async (target) => {
    if (form.dirty && target !== 'settings' && !(await confirmDiscard())) return false;
    return go(target);
  }));
  if (!data) return html`<div class="page wide settings">${error ? html`<${LoadError} what="the settings" error=${error} reload=${reload} />` : null}</div>`;
  const { bind } = form;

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

  const setRenamingEnabled = async on => {
    if (renaming || on === data.rename_files) return;
    if (on && 'rename_template' in form.changed()) {
      toast('Save your filename format before turning on renaming.', 'info');
      return;
    }
    setRenaming('Checking files…');
    try {
      if (!on) {
        const rows = await apiFetch('/api/settings/rename-history');
        const ids = rows.filter(r => r.status !== 'Restored').map(r => r.id);
        const count = ids.length;
        if (count && !await confirmDialog({
          title: 'Turn off file renaming?',
          body: html`<p>Kisetsu will restore the original names of ${plural(count, 'video')} and matching subtitles. Files with conflicts will be skipped.</p>`,
          confirm: 'Turn off and restore',
        })) return;
        if (await applyNow({ rename_files: false })) {
          reload();
          if (count) await trackRestoration(ids, setRenaming);
        }
        return;
      }
      const preview = await apiFetch('/api/settings/rename-preview');
      const choice = await renameSeriesDialog(preview);
      if (!choice || !await applyNow({ rename_files: true })) return;
      reload();
      if (choice === 'now') {
        // Only the switch changed since preview. The server rechecks every path and format.
        await applyRenames(preview.plans.map(p => ({ ...p, automatic: true })), setRenaming);
      }
    } catch { /* apiFetch reports errors */ } finally { setRenaming(''); }
  };

  // A result holds only for the address and login it was tested with.
  const login = ['qbit_host', 'qbit_username', 'qbit_password'].map(key => form.value(key)).join('\n');
  const testConnection = async () => {
    setTest({ state: 'wait', text: 'Testing…', login });
    const body = { qbit_host: form.value('qbit_host'), qbit_username: form.value('qbit_username') };
    if (form.value('qbit_password')) body.qbit_password = form.value('qbit_password');
    try {
      const result = await apiFetch('/api/settings/test-qbit', { method: 'POST', json: body, quiet: true });
      setTest({ state: 'ok', text: `Connected (qBit ${result.app_version})`, login });
    } catch (err) { setTest({ state: 'bad', text: err.message, login }); }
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
    reloadWhenRestarted(updateState);
  };
  const updateFromGit = async () => {
    setUpdating(true);
    try {
      await apiFetch('/api/update', { method: 'POST' });
      await reloadWhenRestarted(updateState);
    } catch (err) { /* shown by apiFetch */ }
    setUpdating(false);
  };

  const accent = currentAccent();
  const changed = form.changed();
  const edited = (...keys) => keys.some(key => key in changed);
  const host = data.qbit_host.replace(/^https?:\/\//, '');
  const unreachable = !!statusData?.qbit_error;
  const pushFailed = !!data.push_last?.error;
  const pushTo = data.push_service === 'off' ? 'Off' : SERVICES.find(([key]) => key === data.push_service)[1];
  const building = updating || !!updateState?.updating;
  const canUpdate = !!(updateState?.commit || updateState?.latest);
  const number = (id, name, hint, key, min, max) => html`<${FieldRow} id=${id} name=${name} hint=${hint} size="num" edited=${edited(key)}><input id=${id} type="number" min=${min} max=${max} class="field num" ...${bind(key)} /><//>`;
  return html`<div class="page wide settings">
    ${canUpdate ? html`<div class="set-top">
      <${Version} state=${updateState} />
      ${updateState.commit ? html`<button type="button" class="btn sm" onClick=${updateFromGit} disabled=${building}>${building ? 'Updating…' : 'Update from git'}</button>`
        : updateState.blocked ? html`<a class="btn sm primary" href=${updateState.page} target="_blank" rel="noopener noreferrer">Download ${updateState.latest}</a>`
        : html`<button type="button" class="btn sm primary" onClick=${runUpdate} disabled=${updating}>${updating ? 'Updating…' : `Update to ${updateState.latest}`}</button>`}
    </div>` : null}

    <div class="settings-cols">
      <div class="settings-col">
        <section>
          <h2 class="section-title section-gap">Downloads</h2>
          <div class="card card-divided">
            <${SetRow} name="Preferred quality" hint="Or the next higher one."><${Seg} label="Preferred quality" value=${data.min_resolution} onChange=${setMinResolution} options=${[[480, '480p'], [720, '720p'], [1080, '1080p']]} /><//>
            <${SetRow} name="Quality upgrades" hint="Replace unwatched episodes when the feed gets a better one."><${Seg} label="Quality upgrades" value=${data.quality_upgrades} onChange=${async on => { if (await applyNow({ quality_upgrades: on })) reload(); }} options=${[[true,'On'],[false,'Off']]} /><//>
            <${SetRow} name="Delete watched" hint="Delete each download with its files after you watch it."><${Seg} label="Delete watched" value=${data.delete_watched} onChange=${setDeleteWatched} options=${[[true, 'On'], [false, 'Off']]} /><//>
            <${FieldRow} id="set-ratio" name="Seed ratio" hint="Stop seeding at this ratio. Shows can set their own." size="num" edited=${edited('default_seed_ratio')}><input id="set-ratio" type="number" step="0.1" min="0" class="field num" ...${bind('default_seed_ratio')} /><//>
            <${FieldRow} id="set-category" name="Category" hint="In qBittorrent." size="mid" edited=${edited('default_category')}><input id="set-category" class="field" placeholder="None" ...${bind('default_category')} /><//>
          </div>
        </section>
        <section>
          <h2 class="section-title section-gap">Connections</h2>
          <div class="card card-divided">
            <${Fold} name="qBittorrent" value=${unreachable ? `Unreachable at ${host}` : host} bad=${unreachable} edited=${edited('qbit_host', 'qbit_username', 'qbit_password')}>
              <div class="set-stack">
                <div><label class="field-label" for="set-qbit-host">Address</label><input id="set-qbit-host" class="field" placeholder="http://localhost:8080" ...${bind('qbit_host')} /></div>
                <div class="set-pair">
                  <div><label class="field-label" for="set-qbit-user">Username</label><input id="set-qbit-user" class="field" placeholder=" " ...${bind('qbit_username')} /></div>
                  <div><label class="field-label" for="set-qbit-pass">Password</label><input id="set-qbit-pass" class="field" placeholder=${data.qbit_password_set ? 'Saved' : ' '} type="password" autocomplete="new-password" ...${bind('qbit_password')} /></div>
                </div>
                <div class="row wrap"><button type="button" class="btn sm" onClick=${testConnection}>Test connection</button>${test.login === login ? html`<span class=${`test-${test.state}`}>${test.text}</span>` : null}</div>
              </div>
            <//>
            <${FieldRow} id="set-anilist" name="AniList username" hint="Follows your Watching and Planning lists." size="mid" edited=${edited('anilist_username')}><input id="set-anilist" class="field" placeholder="None" ...${bind('anilist_username')} /><//>
          </div>
        </section>
        <section>
          <h2 class="section-title section-gap">Notifications</h2>
          <div class="card card-divided">
            <${SetRow} name="Desktop" hint="For finished downloads and problems."><${Seg} label="Desktop notifications" value=${data.desktop_notifications} onChange=${setNotifications} options=${[[true, 'On'], [false, 'Off']]} /><//>
            <${Fold} name="Phone" value=${pushFailed ? `${pushTo}, last one not sent` : pushTo} bad=${pushFailed} edited=${edited('push_service', 'push_address', 'push_token', 'push_chat')}><${SendTo} form=${form} data=${data} /><//>
          </div>
        </section>
      </div>
      <div class="settings-col">
        <section>
          <h2 class="section-title section-gap">Files</h2>
          <div class="card card-divided">
            <${FieldRow} id="set-base-dir" name="Save to" hint="{name} is the show's name." size="path" edited=${edited('base_dir')}><input id="set-base-dir" class="field mono" placeholder="qBittorrent's default" title="A folder as qBittorrent sees it (with Docker, the path inside the container)" ...${bind('base_dir')} /><//>
            <${SetRow} name="Rename files" hint=${renaming?.total ? html`<${RenameProgress} ...${renaming} />` : renaming || 'Turning it off restores the original names.'}><${Seg} label="Rename files" value=${data.rename_files} onChange=${setRenamingEnabled} options=${[[true, 'On'], [false, 'Off']]} /><//>
            <${Fold} name="Filename format" value=${example} edited=${edited('rename_template')}>
              <div><label class="sr-only" for="set-rename">Filename format</label><${FilenameEditor} id="set-rename" name=${sampleName} value=${form.value('rename_template')} onChange=${v => form.set('rename_template',v)} /></div>
              <p class="field-hint">Shows can override this format.</p>
            <//>
            <${SetRow} name="Rename history" hint="Undo renames, one by one or all."><button type="button" class="btn sm" disabled=${!!renaming} onClick=${() => renameHistory(setRenaming)}>Open</button><//>
          </div>
        </section>
        <section>
          <h2 class="section-title section-gap">Appearance</h2>
          <div class="card card-divided">
            <${SetRow} name="Theme"><${Seg} label="Theme" value=${themeMode()} onChange=${setThemeMode} options=${[['system', 'System'], ['light', 'Light'], ['dark', 'Dark']]} /><//>
            <${SetRow} name="Anime names"><${Seg} label="Anime names" value=${data.title_language} onChange=${setLanguage} options=${[['english', 'English'], ['romaji', 'Romaji']]} /><//>
            <${SetRow} name="Colour"><${Swatches} value=${accent.color} onPick=${(color) => setAccent(color.toLowerCase(), accent.tint)} onPreview=${(color) => applyUserAccent(color.toLowerCase(), accent.tint, { persist: false })} /><//>
            <${SetRow} name="Colour tint"><${Seg} label="Colour tint" value=${accent.tint} onChange=${(tint) => setAccent(accent.color, tint)} options=${[['off', 'Off'], ['subtle', 'Subtle'], ['full', 'Full']]} /><//>
            ${trayState?.available ? html`<${SetRow} name="Tray icon"><${Seg} label="Tray icon" value=${trayState.visible} onChange=${setTray} options=${[[true, 'On'], [false, 'Off']]} /><//>` : null}
            ${autostartState?.available ? html`<${SetRow} name="Start with Windows" hint="Adds Kisetsu, with the options it was started with, to the Startup apps in Task Manager."><${Seg} label="Start with Windows" value=${autostartState.enabled} onChange=${setAutostart} options=${[[true, 'On'], [false, 'Off']]} /><//>` : null}
          </div>
        </section>
        <section>
          <h2 class="section-title section-gap">Backups</h2>
          <div class="card card-divided">
            <${FieldRow} id="set-backup-dir" name="Daily backup" hint=${data.backup_error ? html`<span class="test-bad">The last one failed: ${data.backup_error}</span>` : data.backup_last ? `Last one ${localDateTime(data.backup_last)}. Keeps 7.` : 'Keeps the last 7.'} size="path" edited=${edited('backup_dir')}><input id="set-backup-dir" class="field mono" placeholder="Next to the database" title="A folder on another disk survives a disk failure" ...${bind('backup_dir')} /><//>
            <${SetRow} name="Backup file" hint="Settings, shows, feeds and history."><div class="row">
              <button type="button" class="btn sm" onClick=${() => restoreBackup(setRestoring)} disabled=${restoring}>${restoring ? 'Working…' : 'Restore…'}</button>
              <button type="button" class="btn sm" onClick=${runExport} disabled=${exporting}>${exporting ? 'Exporting…' : 'Export'}</button>
            </div><//>
          </div>
        </section>
      </div>
      <div class="card card-divided settings-more">
        <${Fold} name="Advanced" value=${canUpdate || !updateState ? '' : `Kisetsu ${updateState.version}`} edited=${edited('anilist_sync_minutes', 'feed_refresh_minutes', 'hunt_interval_minutes', 'early_air_tolerance_hours')}>
          ${number('set-sync', 'AniList sync (min)', 'How often your AniList list is read.', 'anilist_sync_minutes', 1, 10080)}
          ${number('set-feeds', 'Feed check (min)', 'Routine checks for missing episodes slow to hourly after a day. A shared Nyaa, Torznab, Tokyo Toshokan or Anime Tosho feed also checks hourly between airings.', 'feed_refresh_minutes', 5, 240)}
          ${number('set-hunt', 'Check after airing (min)', 'How often to hunt for a missing release during the first day after airing.', 'hunt_interval_minutes', 2, 60)}
          ${number('set-early', 'Look early for new shows (h)', "For a show's first episodes only: start looking this long before AniList's air time. 0 waits for the stated time.", 'early_air_tolerance_hours', 0, 168)}
          <div class="danger-zone"><${SetRow} name="Clear all shows" hint="Removes every show and the history. Downloads are kept."><button type="button" class="btn danger sm" onClick=${clearAll}>Clear all</button><//></div>
        <//>
      </div>
    </div>

    <${SaveBar} open=${form.dirty} saving=${saving} onDiscard=${form.reset} onSave=${save} />
  </div>`;
}
