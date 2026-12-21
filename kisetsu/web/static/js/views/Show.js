import { html, useEffect, useLayoutEffect, useMemo, useState } from '../ui.js';
import { apiFetch } from '../api.js';
import { useResource } from '../store.js';
import { go, leaveTarget, onLeave, useNow } from '../router.js';
import { mediumCover, SHOW_POSTER_SIZES } from '../covers.js';
import { applyShowPalette } from '../theme.js';
import { feedMatches, feeds as feedsData, profiles as profilesData, settings as settingsData, shows as showsData, showPage } from '../data.js';
import { Icon, Spinner } from '../components/Icon.js';
import { LoadError } from '../components/LoadError.js';
import { confirmDialog } from '../components/Modal.js';
import { SaveBar, Seg } from '../components/Controls.js';
import { Select } from '../m3/Menu.js';
import { FilenameEditor } from '../components/Filenames.js';
import { useDraft } from '../components/useDraft.js';
import { toast } from '../components/Toast.js';
import { EpisodeList, ReleaseList, useRowAction } from '../components/Episodes.js';
import { airSummary, deleteShow, dimmed, doneText, Poster, ProgressBar, StatusTag, togglePause, whenClass } from '../components/ShowSummary.js';

// The values the side form starts from.
function initialForm(page) {
  return {
    profile_id: page.profile_id || 0,
    feed_id: page.feed && ['pinned', 'locked'].includes(page.feed.state) ? page.feed.id : 0,
    filename_template: page.filenames?.template || '',
    filename_name: page.filenames?.name || '',
    filename_season: String(page.filenames?.season ?? ''),
    filename_offset: String(page.filenames?.offset || ''),
    save_folder: page.save_folder || page.save_path || '',
    category: page.category || '',
    seed_ratio: page.seed_ratio === null || page.seed_ratio === undefined ? '' : String(page.seed_ratio),
    aliases: (page.custom_aliases || []).join(', '),
  };
}

// How the feed was chosen, in the words used everywhere: Auto-discover, Trying, Picked by you, Locked.
function feedHint(page) {
  const feed = page.feed;
  if (!feed) return page.released ? 'Auto-discover: feeds are tried in priority order.' : 'Auto-discover: the first feed to post is used.';
  if (feed.state === 'locked') return 'Locked: every episode comes from this feed.';
  if (feed.state === 'pinned') return 'Picked by you. Locks after its first download.';
  if (feed.state === 'candidate') return 'Trying: posted first; a higher feed can still win.';
  return 'Trying. Locks after its first download.';
}

function Header({ page, now }) {
  const air = airSummary(page, now);
  const alt = [page.title_romaji, page.title_english].find(t => t && t !== page.title);
  const subtitle = [alt, page.season].filter(Boolean).join(', ');
  const { done, total } = page.progress;
  const showProgress = page.status !== 'upcoming' && (done > 0 || total > 0 || !!page.next_airing);
  return html`<div class="show-head">
    <div class="show-head-top">
      <div class="grow">
        <div class="row">
          <h2 class="show-title clamp-2" title=${page.title}>${page.title}</h2>
          <a href=${`https://anilist.co/anime/${page.anilist_id}`} target="_blank" rel="noopener noreferrer" class="ext" title="Open on AniList" aria-label="Open on AniList"><${Icon} name="link" /></a>
        </div>
        ${subtitle ? html`<p class="muted truncate" style="margin-top:.25rem">${subtitle}</p>` : null}
      </div>
      <div class="row">
        ${page.status !== 'completed' ? html`<button type="button" class="btn sm" onClick=${() => togglePause(page)} title=${page.paused ? 'Resume downloads for this show' : 'Pause downloads for this show'}><${Icon} name=${page.paused ? 'play' : 'pause'} small />${page.paused ? 'Resume' : 'Pause'}</button>` : null}
        <button type="button" class="btn sm show-delete" onClick=${async () => { if (await deleteShow(page)) go(leaveTarget()); }} title="Delete show"><${Icon} name="trash" small />Delete</button>
      </div>
    </div>
    <div class="show-facts">
      <span class=${`pill ${{ working: 'pill-ok', testing: 'pill-info', waiting: 'pill-info', upcoming: 'pill-info', paused: 'pill-idle', completed: 'pill-done' }[page.status]}`}>${page.status_label}</span>
      ${air.ep || air.info ? html`<span><b>${air.ep}</b> <span class=${whenClass(air.tone)} title=${air.title}>${air.info}</span></span>` : null}
      <span class="feed-fact" title=${page.feed ? `${page.feed.name}: ${feedHint(page)}` : feedHint(page)}><${Icon} name="feeds" small /><span class="truncate">${page.feed ? page.feed.name : 'Auto-discover'}</span>${page.feed ? html`<span class=${`feed-state ${page.feed.state}`}>${page.feed.state === 'locked' ? html`<${Icon} name="lock" small />` : null}${page.feed.state_label}</span>` : null}</span>
    </div>
    ${showProgress ? html`<div class="show-progress"><${ProgressBar} show=${page} /><span class="muted tabular">${doneText(page)}</span></div>` : null}
  </div>`;
}

export function Show({ route }) {
  const id = route.id;
  const page = useResource(showPage(id));
  const matches = useResource(feedMatches(id));
  const profiles = useResource(profilesData);
  const feedsRes = useResource(feedsData);
  const settings = useResource(settingsData);
  // The grid may already have the poster while the detail request is pending.
  const known = !page.data && showsData.data?.find(sh => sh.id === id);
  const now = useNow(60000);
  const [listTab, setListTab] = useState('episodes');
  const [sideTab, setSideTab] = useState('feed');
  const [saving, setSaving] = useState(false);
  const [searching, setSearching] = useState(false);
  const data = page.data;

  const hues = (data || known)?.accent_hues || null;
  const huesKey = hues ? hues.join(',') : '';
  useLayoutEffect(() => {
    applyShowPalette(hues);
    return () => applyShowPalette(null);
  }, [huesKey]);

  useLayoutEffect(() => { document.getElementById('content').scrollTop = 0; }, [id]);
  useEffect(() => { setListTab('episodes'); }, [id]);
  useEffect(() => onLeave(leave));
  useEffect(() => {
    const onKey = (e) => { if (e.key === 'Escape' && !document.querySelector('.modal-backdrop')) leave(); };
    document.addEventListener('keydown', onKey);
    return () => document.removeEventListener('keydown', onKey);
  });

  const initial = useMemo(() => (data ? initialForm(data) : {}), [data]);
  const form = useDraft(initial, id);
  const { value, dirty } = form;
  const actions = useRowAction(id, () => { page.reload(); matches.reload(); });

  const leave = async (target = leaveTarget()) => {
    if (dirty && !(await confirmDialog({ title: 'Discard unsaved changes?', body: html`<p>The changes on this page have not been saved.</p>`, confirm: 'Discard', danger: true }))) return false;
    return go(target);
  };

  if (page.error && page.error.status === 404) return html`<div class="page"><div class="empty">This show is gone.</div><button class="btn" onClick=${() => go(leaveTarget())}>Back to shows</button></div>`;
  if (!data && page.error) return html`<div class="page"><${LoadError} what="this show" error=${page.error} reload=${page.reload} /><button type="button" class="btn" onClick=${() => go(leaveTarget())}>Back to shows</button></div>`;
  if (!data) {
    return html`<div class="show-page">
      <div class="show-banner on-art"></div>
      <div class="show-body"><div class="show-top">${known ? html`<div class="show-poster"><${Poster} show=${known} sizes=${SHOW_POSTER_SIZES} /></div>` : null}</div></div>
    </div>`;
  }

  const feedList = feedsRes.data || [];
  const save = async (override) => {
    const changed = override || form.changed();
    const body = {};
    let movesFeed = false;
    if ('profile_id' in changed) body.profile_id = changed.profile_id;
    if ('feed_id' in changed) { body.feed_id = changed.feed_id; movesFeed = true; }
    if (Object.keys(changed).some(k => k.startsWith('filename_'))) {
      const season = form.value('filename_season');
      const offset = Number(form.value('filename_offset'));
      if ((season !== '' && !/^\d{1,3}$/.test(season)) || !Number.isInteger(offset) || Math.abs(offset) > 9999) {
        toast('Enter a season from 0 to 999 and a whole episode offset from −9999 to 9999.', 'error');
        return;
      }
      body.filenames = { template: form.value('filename_template').trim(), name: form.value('filename_name').trim(), season: season === '' ? null : Number(season), offset };
    }
    if ('save_folder' in changed) body.save_folder = String(changed.save_folder).trim();
    if ('category' in changed) body.category = String(changed.category).trim();
    if ('seed_ratio' in changed) body.seed_ratio = changed.seed_ratio === '' ? -1 : parseFloat(changed.seed_ratio);
    if ('aliases' in changed) body.aliases = String(changed.aliases).split(',').map(a => a.trim()).filter(Boolean);
    const unfinished = data.counts.downloading + data.counts.replacing;
    const note = unfinished && movesFeed && body.feed_id > 0 ? 'Unfinished downloads from the old feed will be canceled and fetched again from the new one. Batch files will stay on disk, including partial files.' : '';
    if (movesFeed && data.feed && data.feed.state === 'locked' && body.feed_id !== data.feed.id) {
      const target = feedList.find(f => f.id === body.feed_id);
      const ok = await confirmDialog({
        title: `Move ${data.title}?`,
        body: html`<p>It is locked to <b>${data.feed.name}</b> because a release was recorded from it.</p>
          <p>Move it to ${target ? html`<b>${target.name}</b>` : 'auto-detect'} anyway? The next release downloaded will lock the show to that feed.</p>${note ? html`<p>${note}</p>` : null}`,
        confirm: 'Move',
      });
      if (!ok) return;
      body.release_lock = true;
    } else if (note) {
      const ok = await confirmDialog({ title: `Change the feed for ${data.title}?`, body: html`<p>${note}</p>`, confirm: 'Change feed' });
      if (!ok) return;
    }
    setSaving(true);
    try {
      const result = await apiFetch(`/api/shows/${id}/edit`, { method: 'POST', json: body });
      toast(result.message || 'Saved.', 'success');
      form.reset();
      page.reload();
      matches.reload();
    } catch (err) { /* shown by apiFetch */ }
    setSaving(false);
  };

  const rediscover = async () => {
    if (data.feed && data.feed.state === 'locked') {
      const ok = await confirmDialog({
        title: 'Reset to auto-discover?',
        body: html`<p><b>${data.title}</b> already downloaded a release from <b>${data.feed.name}</b>. That feed is locked and is what Kisetsu keeps using.</p><p>Resetting abandons it and discovers a feed again, which may move the show to a different one.</p>`,
        confirm: 'Reset',
      });
      if (!ok) return;
    }
    try {
      const locked = data.feed && data.feed.state === 'locked';
      await apiFetch(`/api/shows/${id}/rediscover${locked ? '?release_lock=true' : ''}`, { method: 'POST' });
      toast('Set to auto-discover.', 'success');
      form.reset();
      page.reload();
    } catch (err) { /* shown by apiFetch */ }
  };

  const searchOlder = async () => {
    if (searching) return;
    setSearching(true);
    try {
      const { found, missing } = await apiFetch(`/api/shows/${id}/search-releases`, { method: 'POST' });
      toast(found ? `Found ${found} past release${found === 1 ? '' : 's'}.${data.paused ? ' Resume the show to download them.' : ' Checking for episodes to download.'}`
        : missing === 0 ? 'No episode is missing, so there was nothing to search for.' : 'Nothing older was found in the feeds.', found ? 'success' : 'info');
      if (found) { setListTab('releases'); page.reload(); matches.reload(); }
    } catch (err) { /* shown by apiFetch */ }
    setSearching(false);
  };

  // A cover is drawn blurred behind the page, where the medium one is as good as the large.
  const art = data.banner || (data.cover && mediumCover(data.cover));
  // The cover is asked for with CORS by its poster; asking for it without would load it again, as AniList varies on Origin.
  const artCors = data.banner ? undefined : 'anonymous';
  const matchData = matches.data;
  const numbering = (data.episode_offsets || []).find(o => data.feed && o.feed_id === data.feed.id);
  return html`<div class="show-page">
    <div class="show-backdrop" aria-hidden="true">${art ? html`<img src=${art} alt="" class=${data.banner ? 'sharp' : 'blur'} crossorigin=${artCors} />` : null}</div>
    <div class="show-banner on-art">
      ${art ? html`<img src=${art} alt="" class=${data.banner ? 'sharp' : 'blur'} crossorigin=${artCors} />` : null}
    </div>
    <div class="show-body">
      <div class="show-top">
        <div class="show-poster"><${Poster} show=${data} sizes=${SHOW_POSTER_SIZES} /></div>
        <${Header} page=${data} now=${now} />
      </div>
      <section class="show-lists">
        <div class="pane-head">
          <${Seg} label="List" value=${listTab} onChange=${setListTab} options=${[['episodes', 'Episodes'], ['releases', 'Releases']]} />
          <span class="row">
            <span class="muted tabular">${listTab === 'episodes' ? `${data.episodes.length} episode${data.episodes.length === 1 ? '' : 's'}` : matchData ? `${matchData.reduce((n, g) => n + g.matches.length, 0)} releases` : matches.error ? 'not loaded' : 'checking feed…'}</span>
            ${searching ? html`<span class="muted row"><${Spinner} small /> Searching…</span>` : data.status === 'upcoming' ? null : html`<button type="button" class="btn outline sm" onClick=${searchOlder} title="Ask the feeds' sites for this show's older releases, for episodes that are no longer in their RSS">Search older</button>`}
          </span>
        </div>
        <div class="card list-card">
          ${listTab === 'episodes'
            ? html`<${EpisodeList} episodes=${data.episodes} groups=${matchData} paused=${data.paused} delay=${data.release_delay_minutes} watched=${data.watched} now=${new Date(now)} actions=${actions} onSearch=${searchOlder} searching=${searching} />`
            : !matchData && matches.error ? html`<${LoadError} what="the releases" error=${matches.error} reload=${matches.reload} />`
            : html`<${ReleaseList} groups=${matchData} loading=${!matchData} actions=${actions} onUseFeed=${(feedId) => save({ feed_id: feedId })} />`}
        </div>
      </section>
      <aside class="show-side" aria-label="Show settings">
        <div class="pane-head">
          <${Seg} label="Settings" value=${sideTab} onChange=${setSideTab} options=${[['feed', 'Feed'], ['download', 'Download'], ['naming', 'Naming']]} />
        </div>
        <div class="card side-card">
          ${sideTab === 'naming' ? html`
            <div>
              <label for="filename-name" class="field-label">Filename title</label>
              <input id="filename-name" class="field" placeholder=${data.title} ...${form.bind('filename_name')} />
              <p class="field-hint">Replaces {name} in the filename only. Leave blank for the AniList title.</p>
            </div>
            <div class="pair">
              <div>
                <label for="filename-season" class="field-label">Season</label>
                <input id="filename-season" type="number" min="0" max="999" class="field num" placeholder="Auto" ...${form.bind('filename_season')} />
              </div>
              <div>
                <label for="filename-offset" class="field-label">Episode offset</label>
                <input id="filename-offset" type="number" min="-9999" max="9999" class="field num" placeholder="0" ...${form.bind('filename_offset')} />
              </div>
            </div>
            <p class="field-hint">Season overrides detection for {season}. An offset of 1 names episode 01 as 02. Feed matching, AniList progress and {source} stay unchanged.</p>
            <div>
              <label for="show-filename" class="field-label">Filename format</label>
              <${FilenameEditor} id="show-filename" value=${value('filename_template')} fallback=${settings.data?.rename_template || '{name} {season} - {episode}'} name=${value('filename_name') || data.title} season=${value('filename_season') || String(data.matched_season ?? '')} offset=${value('filename_offset')} onChange=${v => form.set('filename_template',v)} />
              <p class="field-hint">Leave blank to follow the global format.</p>
            </div>
            <p class="field-hint">Save before turning on Rename files in Settings to review existing episodes.</p>
            <button type="button" class="btn sm" onClick=${() => ['filename_name', 'filename_season', 'filename_offset', 'filename_template'].forEach(k => form.set(k, ''))}>Reset to automatic</button>
          ` : sideTab === 'feed' ? html`
            <div>
              <label for="show-profile" class="field-label">Profile</label>
              <${Select} id="show-profile" value=${value('profile_id')} onChange=${id => form.set('profile_id',id)} options=${[[0,'Any'], ...(profiles.data || []).map(p=>[p.id,p.name])]} />
              <p class="field-hint">Changing profiles resets the rule. A picked or locked feed stays selected.</p>
            </div>
            <div>
              <label for="show-feed-id" class="field-label">Feed</label>
              <${Select} id="show-feed-id" value=${value('feed_id')} onChange=${(feedId) => form.set('feed_id', feedId)} options=${[[0, 'Auto-discover'], ...feedList.map(f => [f.id, `#${f.priority} ${f.name}`])]} />
              ${data.release_rule ? html`<p class="field-hint">Locked to rule ${data.release_rule.number}</p>` : null}
              <p class="field-hint">${feedHint(data)}${numbering && numbering.offset > 0 ? ` It numbers the season from episode ${numbering.offset + 1}.` : ''}</p>
              ${data.feed && ['locked', 'pinned'].includes(data.feed.state) ? html`<button type="button" class="btn sm feed-reset" onClick=${rediscover} title="Let Kisetsu find the feed again by itself">${data.feed.state === 'locked' ? 'Unlock and auto-discover…' : 'Reset to auto-discover'}</button>` : null}
            </div>
            <div>
              <label for="show-aliases" class="field-label">Custom aliases</label>
              <input type="text" id="show-aliases" class="field mono" placeholder="Comma separated" ...${form.bind('aliases')} />
              <p class="field-hint">Write names as release titles spell them, separated by commas. A release whose title adds words to one of these names counts as another show and is skipped.</p>
            </div>
            <div class="matched-as">
              <span class="field-label">Matched as</span>
              ${data.learned_name
                ? html`<span class="matched-name"><span class="mono">${data.learned_name}</span>${data.matched_season ? ` (season ${data.matched_season})` : ''}</span>`
                : html`<span class="field-hint">By name and aliases until a release arrives.</span>`}
            </div>` : html`
            <div>
              <label for="show-save-path" class="field-label">Save path</label>
              <textarea id="show-save-path" class="field path-field" rows="3" spellcheck="false" ...${form.bind('save_folder')} placeholder=${`~/Anime/${data.title}`}></textarea>
            </div>
            <div class="pair">
              <div>
                <label for="show-category" class="field-label">Category</label>
                <input type="text" id="show-category" class="field" ...${form.bind('category')} placeholder=${(settings.data && settings.data.default_category) || 'anime'} />
              </div>
              <div>
                <label for="show-ratio" class="field-label">Seed ratio</label>
                <input type="number" step="0.1" min="0" id="show-ratio" class="field num" ...${form.bind('seed_ratio')} placeholder=${settings.data ? settings.data.default_seed_ratio : ''} />
              </div>
            </div>`}
        </div>
      </aside>
      <${SaveBar} open=${dirty} saving=${saving} onDiscard=${form.reset} onSave=${() => save()} />
    </div>
  </div>`;
}
