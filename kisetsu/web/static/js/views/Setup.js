import { html, useEffect, useMemo, useRef, useState } from '../ui.js';
import { apiFetch } from '../api.js';
import { useResource } from '../store.js';
import { feeds as feedsData, profiles as profilesData, settings as settingsData, status as statusData } from '../data.js';
import { applyUserAccent, currentAccent, setThemeMode, themeMode, useTheme } from '../theme.js';
import { useReorder } from '../reorder.js';
import { Editor } from './Profiles.js';
import { restoreBackup } from '../components/Backup.js';
import { Seg, SetRow, Swatches } from '../components/Controls.js';
import { FeedsTable, importFromQbit, openFeedDialog } from '../components/FeedsTable.js';
import { useDraft } from '../components/useDraft.js';
import { confirmDialog, showModal } from '../components/Modal.js';
import { Icon, Spinner } from '../components/Icon.js';
import { LoadError } from '../components/LoadError.js';
import { RuleList } from '../components/ShowSummary.js';
import { plural } from '../format.js';
import { decideFirstDownloads, problemOf, searchingOf, ShowList, Summary, totalOf, useFirstDownloads } from '../components/FirstDownloads.js';

const STEPS = ['welcome', 'qbit', 'feeds', 'profiles', 'downloads', 'appearance', 'anilist', 'import', 'review'];
// Once the AniList step is finished there is no going back: the shows are in and wait to be confirmed.
const AFTER_FINISH = STEPS.indexOf('import');
// A profile holds 24 rules, and the last one may be for any other group.
const MAX_GROUPS = 23;

const named = (id, label, field) => html`<div><label for=${id}>${label}</label>${field}</div>`;

async function save(patch) {
  await apiFetch('/api/setup/save', { method: 'POST', json: patch });
}

// A profile as release groups in order and whether any other group will do, or null when its rules say more than that.
function groupsOf({ rules, resolution }) {
  const groups = rules.map(rule => rule.release_group.trim());
  const any = !groups[groups.length - 1];
  if (any) groups.pop();
  const plain = rules.every(rule => !rule.feed && !rule.trusted && !rule.include && !rule.include_any && !rule.exclude);
  return plain && groups.every(group => group && !group.includes(',')) ? { groups, any, resolution, typing: '' } : null;
}

// The groups with what is still being typed added, each once and without the brackets a title has around it.
function withTyped(draft) {
  const groups = [...draft.groups];
  for (const part of draft.typing.split(',')) {
    const group = part.trim().replace(/^\[(.*)\]$/, '$1').trim();
    if (group && groups.length < MAX_GROUPS && !groups.some(other => other.toLowerCase() === group.toLowerCase())) groups.push(group);
  }
  return { ...draft, groups, typing: '' };
}

const rulesOf = ({ groups, any }) => [...groups, ...(any || !groups.length ? [''] : [])]
  .map(release_group => ({ feed: 0, trusted: false, release_group, include: '', include_any: '', exclude: '' }));

function GroupOrder({ draft, setDraft, global }) {
  const { groups, any, resolution, typing } = draft;
  const list = useRef(null), input = useRef(null);
  useReorder(list, groups);
  const set = (patch) => setDraft({ ...draft, ...patch });
  const add = () => { setDraft(withTyped(draft)); input.current.focus(); };
  // The pressed button moves or goes away with its row, so focus is put back once the rows are drawn.
  const move = (from, step) => {
    const next = [...groups];
    next.splice(from + step, 0, ...next.splice(from, 1));
    set({ groups: next });
    setTimeout(() => {
      const [up, down] = list.current.children[from + step].querySelectorAll('button');
      (step < 0 ? (up.disabled ? down : up) : (down.disabled ? up : down)).focus();
    });
  };
  const remove = (index) => { set({ groups: groups.filter((_, i) => i !== index) }); input.current.focus(); };
  return html`
    <div class="setup-add-group">
      ${named('su-group', 'Release group', html`<input id="su-group" ref=${input} class="field" placeholder="SubsPlease, Erai-raws" autocomplete="off" autocapitalize="off" spellcheck=${false} maxlength="512" disabled=${groups.length >= MAX_GROUPS}
        value=${typing} onInput=${(e) => set({ typing: e.target.value })} onKeyDown=${(e) => { if (e.key === 'Enter' && !e.isComposing) { e.preventDefault(); add(); } }} />`)}
      <button type="button" class="btn" onClick=${add} disabled=${!typing.trim()}>Add</button>
    </div>
    <div class="setup-groups">
      <ol ref=${list}>${groups.map((group, i) => html`<li key=${group} class="setup-group">
        <span class="rule-mark">${i + 1}</span><b>${group}</b>
        <button type="button" class="btn plain icon-only" aria-label=${`Move ${group} up`} title="Move up" disabled=${i === 0} onClick=${() => move(i, -1)}><${Icon} name="up" /></button>
        <button type="button" class="btn plain icon-only" aria-label=${`Move ${group} down`} title="Move down" disabled=${i === groups.length - 1} onClick=${() => move(i, 1)}><${Icon} name="down" /></button>
        <button type="button" class="btn plain icon-only" aria-label=${`Remove ${group}`} title="Remove" onClick=${() => remove(i)}><${Icon} name="x" /></button>
      </li>`)}</ol>
      ${groups.length ? html`<label class="setup-group switch-row">
        <span class="rule-mark">${any ? groups.length + 1 : ''}</span>
        <span><b>Any other group</b><span class="field-hint" id="su-any-hint">${any ? 'When none of the groups above has the show.' : "Off: shows that none of the groups above release won't download."}</span></span>
        <input type="checkbox" role="switch" class="sr-only" aria-label="Any other group" aria-describedby="su-any-hint" checked=${any} onChange=${(e) => set({ any: e.target.checked })} />
        <span class="switch" aria-hidden="true"></span>
      </label>` : html`<div class="setup-group"><span><b>Any group</b><span class="field-hint">Takes whichever group has the show. Add groups above if you prefer some.</span></span></div>`}
    </div>
    <div class="card card-divided">
      <${SetRow} name="Resolution" hint="If a show lacks this resolution, Kisetsu takes the next higher one."><${Seg} label="Resolution" value=${resolution || global} onChange=${(lines) => set({ resolution: lines === global ? 0 : lines })} options=${[[480, '480p'], [720, '720p'], [1080, '1080p']]} /><//>
    </div>`;
}

// The profile new shows get. One with rules the group list can't show is only edited in the full editor.
function DefaultProfile({ profile, draft, setDraft, feeds, global, reload }) {
  const edit = async () => {
    const sources = feeds.map(feed => [feed.id, feed.name, feed.items || 0, feed.trusted_items || 0]);
    if (await showModal((close, hold) => html`<${Editor} initial=${profile} sources=${sources} global=${global} close=${close} hold=${hold} />`, { wide: true })) reload();
  };
  return html`
    <p class="page-sub">Kisetsu tries release groups from top to bottom and takes the first that has the show. The show then stays with it, so its episodes match.</p>
    ${draft ? html`<${GroupOrder} draft=${draft} setDraft=${setDraft} global=${global} />` : html`
      <div><${RuleList} profile=${profile} feeds=${feeds} /></div>
      <div class="row"><span class="muted" style="flex:1">Resolution ${profile.resolution || global}p</span><button type="button" class="btn sm" onClick=${edit}>Edit '${profile.name}'</button></div>`}
    <p class="field-hint">Every new show uses this profile. Change it or add others later on the Profiles page.</p>`;
}

// Until the shows are in and the feeds and qBittorrent are read; the search for older episodes goes on in the review.
function Importing({ info, onDone }) {
  const ready = !!(info && info.ready);
  useEffect(() => { if (ready) onDone(); }, [ready]);
  const phase = info && info.shows ? 'Checking the feeds and qBittorrent' : 'Reading your AniList list';
  const problem = problemOf(info);
  return html`
    <h1>Importing your shows</h1>
    <div class="setup-bar busy" role="progressbar" aria-label=${phase}><div></div></div>
    <div class="setup-bar-meta"><span>${phase}</span></div>
    ${problem ? html`<p class="setup-error" role="alert">${problem}</p>` : null}`;
}

// The setup's last step: the first downloads, filling in while older episodes are searched for; the shows with nothing to
// take yet fold away.
function Review({ shows, progress, problem }) {
  if (!shows) return html`<h1>Finding episodes</h1><${Spinner} />`;
  const searching = searchingOf(progress);
  const taking = shows.filter(s => s.episodes.length);
  const idle = shows.filter(s => !s.episodes.length);
  if (!totalOf(shows) && !searching) {
    return html`
      <h1>Nothing to download yet</h1>
      <p class="page-sub">${shows.length ? `None of your ${plural(shows.length, 'show')} has a released episode to download. New episodes download as they air.` : 'No shows were imported. Add them later from Shows, Add show.'}</p>
      ${shows.length ? html`<${ShowList} shows=${shows} />` : null}`;
  }
  return html`
    <h1>${searching ? 'Finding episodes' : 'Ready to download'}</h1>
    <${Summary} shows=${shows} progress=${progress} />
    ${problem ? html`<p class="setup-error" role="alert">${problem}</p>` : null}
    ${taking.length ? html`<${ShowList} shows=${taking} />` : null}
    ${idle.length ? html`<details class="adv setup-idle">
      <summary>${plural(idle.length, 'show')} with nothing to download yet</summary>
      <${ShowList} shows=${idle} />
    </details>` : null}
    <p class="field-hint">${searching ? 'Continue in background opens Kisetsu now; nothing downloads until you confirm on the Shows page. ' : ''}Not yet keeps every show paused until you choose Resume all downloads.</p>`;
}

export function Setup({ sandbox, reviewing }) {
  useTheme();
  const settings = useResource(settingsData);
  const feeds = useResource(feedsData);
  const profiles = useResource(profilesData);
  const info = useResource(statusData).data;
  const [step, setStep] = useState(reviewing ? AFTER_FINISH : 0);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const [tested, setTested] = useState({ state: '', text: '' });
  const [suggested, setSuggested] = useState(false);
  const [checked, setChecked] = useState({ state: '', text: '' });
  const data = settings.data;
  const initial = useMemo(() => (data ? {
    qbit_host: data.qbit_host, qbit_username: data.qbit_username, qbit_password: '', base_dir: data.base_dir,
    default_category: data.default_category, default_seed_ratio: data.default_seed_ratio, anilist_username: data.anilist_username,
    delete_watched: data.delete_watched,
  } : {}), [data]);
  const form = useDraft(initial, 'setup');
  const profile = profiles.data && profiles.data.find(p => p.is_default);
  const savedGroups = useMemo(() => (profile ? groupsOf(profile) : null), [profile]);
  const [typedGroups, setTypedGroups] = useState(null);
  const groups = savedGroups && (typedGroups || savedGroups);
  const name = STEPS[step];
  useEffect(() => { setError(''); }, [step]);
  const progress = info && info.setup_progress;
  const qbitRequest = useRef(0);
  const listRequest = useRef(0);
  const review = useFirstDownloads(progress, name === 'review');
  if (!data) return html`<main class="setup">${settings.error ? html`<${LoadError} what="the settings" error=${settings.error} reload=${settings.reload} />` : html`<${Spinner} />`}</main>`;

  const connection = () => {
    const body = { qbit_host: form.value('qbit_host'), qbit_username: form.value('qbit_username') };
    if (form.value('qbit_password')) body.qbit_password = form.value('qbit_password');
    return body;
  };
  const testQbit = async () => {
    const id = ++qbitRequest.current;
    setTested({ state: 'wait', text: 'Testing…' });
    try {
      const r = await apiFetch('/api/settings/test-qbit', { method: 'POST', json: connection(), quiet: true });
      if (id !== qbitRequest.current) return;
      setTested({ state: 'ok', text: `Connected (qBit ${r.app_version})` });
      // The first answer fills Save to with a folder inside qBittorrent's own, unless one is typed already.
      if (!suggested && r.default_save_path && !form.value('base_dir').trim()) {
        const root = r.default_save_path.replace(/[\\/]+$/, '');
        const sep = root.includes('\\') && !root.includes('/') ? '\\' : '/';
        form.set('base_dir', `${root}${sep}Anime${sep}{name}`);
      }
      setSuggested(true);
    } catch (err) { if (id === qbitRequest.current) setTested({ state: 'bad', text: err.message }); }
  };
  const checkAnilist = async () => {
    const id = ++listRequest.current;
    setChecked({ state: 'wait', text: 'Checking…' });
    try {
      const { shows } = await apiFetch('/api/setup/check-anilist', { method: 'POST', json: { anilist_username: form.value('anilist_username') }, quiet: true });
      if (id !== listRequest.current) return;
      setChecked({ state: 'ok', text: shows ? `Found ${shows} show${shows === 1 ? '' : 's'} airing this season or next.` : 'Found no shows airing this season or next. You can add them later.' });
    } catch (err) { if (id === listRequest.current) setChecked({ state: 'bad', text: err.message }); }
  };
  const next = async () => {
    if (name === 'feeds' && feeds.data && !feeds.data.length) {
      const ok = await confirmDialog({
        title: 'Continue without RSS feeds?',
        body: html`<p>Nothing can be found or downloaded until you add a feed. You can add one later on the RSS Feeds page.</p>`,
        confirm: 'Continue',
      });
      if (!ok) return;
    }
    setBusy(true);
    setError('');
    try {
      if (name === 'qbit') await save(connection());
      if (name === 'profiles' && groups && typedGroups) {
        const draft = withTyped(groups);
        setTypedGroups(draft);
        await apiFetch('/api/profiles', { method: 'POST', json: { id: profile.id, name: profile.name, resolution: draft.resolution, wait_minutes: profile.wait_minutes, rules: rulesOf(draft) }, quiet: true });
        profiles.reload();
      }
      if (name === 'downloads') await save({ base_dir: form.value('base_dir'), default_category: form.value('default_category'), default_seed_ratio: Number(form.value('default_seed_ratio')), delete_watched: form.value('delete_watched') });
      if (name === 'anilist') {
        await apiFetch('/api/setup/complete', { method: 'POST', json: { anilist_username: form.value('anilist_username') }, quiet: true });
        settings.reload();
      }
      setStep(step + 1);
    } catch (err) { setError(err instanceof Error ? err.message : String(err)); }
    setBusy(false);
  };
  // Each leaves the setup once the server says so (the 'settings' change), so busy is only undone on an error.
  const leave = async (request) => {
    setBusy(true);
    setError('');
    try { await request(); } catch (err) { setError(err.message); setBusy(false); }
  };
  const decide = (download) => leave(() => decideFirstDownloads(download));
  const later = () => leave(() => apiFetch('/api/setup/review/later', { method: 'POST', quiet: true }));
  const blocked = (name === 'qbit' && tested.state !== 'ok') || (name === 'anilist' && checked.state !== 'ok');
  const total = totalOf(review.shows);
  const searching = searchingOf(progress);
  const accent = currentAccent();
  const applyAppearance = async (patch, undo) => {
    try { await save(patch); settings.reload(); } catch (err) { if (undo) undo(); }
  };

  return html`<main class="setup">
    <div class="setup-card" data-step=${name} key=${name}>
      ${name === 'welcome' ? html`
        <h1>Welcome to Kisetsu</h1>
        <p class="page-sub">Kisetsu follows your AniList watching list and has qBittorrent download each new episode as it airs.</p>
        ${sandbox ? html`<p class="field-hint">Sandbox: Kisetsu only logs downloads. qBittorrent and your files stay as they are, and Kisetsu drops this data when it stops.</p>` : null}` : null}
      ${name === 'qbit' ? html`
        <h1>qBittorrent</h1>
        <p class="page-sub">Turn on the Web UI in qBittorrent (Options, Web UI), then enter its address and login.</p>
        <div class="stack">
          ${named('su-host', 'Address', html`<input id="su-host" class="field" placeholder=" " aria-label="qBittorrent host or URL" ...${form.bind('qbit_host')} onInput=${(e) => { form.set('qbit_host', e.target.value); ++qbitRequest.current; setTested({ state: '', text: '' }); }} />`)}
          <div class="set-pair">
            ${named('su-user', 'Username', html`<input id="su-user" class="field" placeholder=" " aria-label="qBittorrent username" ...${form.bind('qbit_username')} onInput=${(e) => { form.set('qbit_username', e.target.value); ++qbitRequest.current; setTested({ state: '', text: '' }); }} />`)}
            ${named('su-pass', 'Password', html`<input id="su-pass" class="field" type="password" placeholder=" " aria-label="qBittorrent password" autocomplete="new-password" ...${form.bind('qbit_password')} onInput=${(e) => { form.set('qbit_password', e.target.value); ++qbitRequest.current; setTested({ state: '', text: '' }); }} />`)}
          </div>
          <div class="row"><button type="button" class="btn sm" onClick=${testQbit}>Test connection</button><span class=${`mono test-${tested.state}`}>${tested.text}</span></div>
        </div>` : null}
      ${name === 'feeds' ? html`
        <h1>RSS feeds</h1>
        <p class="page-sub">Add sources for releases. Next you choose which release groups you prefer.</p>
        <div class="row"><button type="button" class="btn sm" onClick=${() => openFeedDialog()}>Add feed</button><button type="button" class="btn sm" onClick=${importFromQbit}>Import from qBittorrent</button></div>
        <div class="card" style="margin-top:.75rem">${feeds.data ? html`<${FeedsTable} feeds=${feeds.data} />` : feeds.error ? html`<${LoadError} what="the feeds" error=${feeds.error} reload=${feeds.reload} />` : null}</div>` : null}
      ${name === 'profiles' ? html`
        <h1>Release profile</h1>
        ${profile ? html`<${DefaultProfile} profile=${profile} draft=${groups} setDraft=${setTypedGroups} feeds=${feeds.data || []} global=${data.min_resolution} reload=${profiles.reload} />`
          : profiles.error ? html`<${LoadError} what="the profile" error=${profiles.error} reload=${profiles.reload} />` : html`<${Spinner} />`}` : null}
      ${name === 'downloads' ? html`
        <h1>Downloads</h1>
        <div class="card card-divided">
          <${SetRow} name="Save to" htmlFor="su-base" hint="{name} becomes the show name. It must be a folder qBittorrent can see; with qBittorrent in Docker, the path inside the container. Blank uses qBittorrent's default." size="wide"><input id="su-base" class="field mono" placeholder="~/Anime/{name}" ...${form.bind('base_dir')} /><//>
          <${SetRow} name="Category" htmlFor="su-cat" size="mid"><input id="su-cat" class="field" placeholder="(blank)" ...${form.bind('default_category')} /><//>
          <${SetRow} name="Seed ratio" htmlFor="su-ratio" hint="Stop seeding at this ratio." size="num"><input id="su-ratio" type="number" step="0.1" min="0" class="field num" ...${form.bind('default_seed_ratio')} /><//>
          <${SetRow} name="Delete watched" hint="Skip episodes your AniList progress has passed, and delete each download with its files after you watch it, once it stops seeding."><${Seg} label="Delete watched" value=${form.value('delete_watched')} onChange=${(v) => form.set('delete_watched', v)} options=${[[true, 'On'], [false, 'Off']]} /><//>
        </div>` : null}
      ${name === 'appearance' ? html`
        <h1>Appearance</h1>
        <div class="card card-divided">
          <${SetRow} name="Theme"><${Seg} label="Theme" value=${themeMode()} onChange=${setThemeMode} options=${[['system', 'System'], ['light', 'Light'], ['dark', 'Dark']]} /><//>
          <${SetRow} name="Anime names"><${Seg} label="Anime names" value=${data.title_language} onChange=${(v) => applyAppearance({ title_language: v })} options=${[['english', 'English'], ['romaji', 'Romaji']]} /><//>
          <${SetRow} name="Colour"><${Swatches} value=${accent.color} onPick=${(c) => { const prev = accent; applyUserAccent(c.toLowerCase(), accent.tint); applyAppearance({ accent_color: c.toLowerCase() }, () => applyUserAccent(prev.color, prev.tint)); }} onPreview=${(c) => applyUserAccent(c.toLowerCase(), accent.tint, { persist: false })} /><//>
          <${SetRow} name="Colour tint" hint="How much the accent colours the backgrounds."><${Seg} label="Colour tint" value=${accent.tint} onChange=${(t) => { const prev = accent; applyUserAccent(accent.color, t); applyAppearance({ accent_tint: t }, () => applyUserAccent(prev.color, prev.tint)); }} options=${[['off', 'Off'], ['subtle', 'Subtle'], ['full', 'Full']]} /><//>
          <${SetRow} name="Notifications" hint="A desktop popup when an episode finishes downloading."><${Seg} label="Notifications" value=${data.desktop_notifications} onChange=${(v) => applyAppearance({ desktop_notifications: v })} options=${[[true, 'On'], [false, 'Off']]} /><//>
        </div>` : null}
      ${name === 'anilist' ? html`
        <h1>AniList</h1>
        <p class="page-sub">Your username. Kisetsu follows what airs this season or next on your Watching and Planning lists; anything else can be added later from Shows, Add show.</p>
        <div class="stack">
          ${named('su-anilist', 'AniList username', html`<input id="su-anilist" class="field" placeholder=" " aria-label="AniList username" autofocus ...${form.bind('anilist_username')} onInput=${(e) => { form.set('anilist_username', e.target.value); ++listRequest.current; setChecked({ state: '', text: '' }); }} onKeyDown=${(e) => { if (e.key !== 'Enter' || busy || checked.state === 'wait' || !form.value('anilist_username').trim()) return; if (checked.state === 'ok') next(); else checkAnilist(); }} />`)}
          <div class="row"><button type="button" class="btn sm" onClick=${checkAnilist} disabled=${!form.value('anilist_username').trim() || checked.state === 'wait'}>Check</button><span class=${`test-${checked.state}`} role="status">${checked.text}</span></div>
        </div>` : null}
      ${name === 'import' ? html`<${Importing} info=${info} onDone=${() => setStep(STEPS.indexOf('review'))} />` : null}
      ${name === 'review' ? review.error ? html`<${LoadError} what="first downloads" error=${review.error} reload=${review.reload} />` : html`<${Review} shows=${review.shows} progress=${progress} problem=${problemOf(info)} />` : null}
      ${error ? html`<p class="setup-error" role="alert">${error}</p>` : null}
      <div class="setup-foot">
        <div class="setup-steps"><div class="setup-dots" aria-hidden="true">${STEPS.map((s, i) => html`<span key=${s} class=${i < step ? 'past' : i === step ? 'on' : ''}></span>`)}</div><span>Step ${step + 1} of ${STEPS.length}</span></div>
        <div class="row">
          ${name === 'welcome' && !sandbox ? html`<button type="button" class="btn" onClick=${() => restoreBackup(setBusy)} disabled=${busy}>Restore a backup</button>` : null}
          ${step > 0 && step < AFTER_FINISH ? html`<button type="button" class="btn" onClick=${() => setStep(step - 1)} disabled=${busy}>Back</button>` : null}
          ${name === 'review' && (total || searching) ? html`<button type="button" class="btn" onClick=${() => decide(false)} disabled=${busy}>Not yet</button>` : null}
          ${name === 'review'
            ? searching
              ? html`<button type="button" class="btn primary" onClick=${later} disabled=${busy}>Continue in background</button>`
              : html`<button type="button" class="btn primary" onClick=${() => decide(true)} disabled=${busy || !review.shows}>${busy ? 'Working…' : total ? `Download ${plural(total, 'episode')}` : 'Finish'}</button>`
            : name === 'import' ? null
            : html`<button type="button" class="btn primary" onClick=${next} disabled=${busy || blocked}>${busy ? 'Working…' : name === 'welcome' ? 'Get started' : name === 'anilist' ? 'Import shows' : 'Next'}</button>`}
        </div>
      </div>
    </div>
  </main>`;
}
