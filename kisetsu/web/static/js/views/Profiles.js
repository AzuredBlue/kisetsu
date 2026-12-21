import { html, useEffect, useLayoutEffect, useMemo, useRef, useState } from '../ui.js';
import { previewResults, ruleWarnings, savedRule, showCoverage } from '../profileRules.js';
import { apiFetch } from '../api.js';
import { useResource } from '../store.js';
import { feeds, profiles, settings } from '../data.js';
import { Seg } from '../components/Controls.js';
import { LoadError } from '../components/LoadError.js';
import { Icon, Spinner } from '../components/Icon.js';
import { confirmDialog, showModal } from '../components/Modal.js';
import { toast } from '../components/Toast.js';
import { useReorder } from '../reorder.js';
import { MenuButton, Select } from '../m3/Menu.js';

const RESOLUTIONS = [[0, 'Global'], [480, '480p'], [720, '720p'], [1080, '1080p']];
const MAX_RULES = 24;
const MAX_TERMS = 512;
const DEFAULT_WAIT = 5;
const MAX_WAIT = 24 * 60;

const splitTerms = (value) => value.split(',').map(term => term.trim()).filter(Boolean);
const feedName = (sources, id) => (id ? sources.find(([source]) => source === id)?.[1] || 'Missing feed' : 'any feed');

const groupsOf = (rule) => splitTerms(rule.release_group || '').join(' or ') || 'Any group';

// In the editor everything before a term field's last comma is a finished term and the rest is still being typed.
let lastKey = 0;
const editable = (rule) => ({
  key: ++lastKey,
  feed: rule.feed,
  release_group: rule.release_group ? `${rule.release_group},` : '',
  trusted: Boolean(rule.trusted),
  include: rule.include && `${rule.include},`,
  include_any: rule.include_any ? `${rule.include_any},` : '',
  exclude: rule.exclude && `${rule.exclude},`,
});
const blankRule = () => editable({ feed: 0, include: '', exclude: '' });

// A rule as one line that reads in order: whose release and where from, then what the title has and has not.
function RuleText({ rule, sources }) {
  const terms = (word, value, kind) => {
    const list = splitTerms(value || '');
    return list.length ? html`<span class=${`profile-phrase ${kind}`}>${word} ${list.map((term, i) => html`<span class="profile-term" key=${i}>${term}</span>`)}</span>` : null;
  };
  const feed = feedName(sources, rule.feed);
  return html`<span class="profile-reading">
    <span class="profile-from">${groupsOf(rule)}</span>
    ${sources.length > 1 || feed === 'Missing feed' ? html`<span>from ${feed}</span>` : null}
    ${terms('with', rule.include, 'include')}
    ${terms('with any of', rule.include_any, 'include')}
    ${terms('without', rule.exclude, 'exclude')}
    ${rule.trusted ? html`<span>trusted only</span>` : null}
  </span>`;
}

// The same as a list item, with its place in the order unless `number` is 0.
export function RuleLine({ rule, number, sources }) {
  return html`<li class="profile-line">${number ? html`<span class="profile-number">${number}</span>` : null}<${RuleText} rule=${rule} sources=${sources} /></li>`;
}

// A comma or Enter finishes a term. Backspace in an empty input takes the last one back for editing.
function TermField({ id, label, example, value, onChange, exclude = false }) {
  const input = useRef(null);
  const parts = value.split(',');
  const typing = parts[parts.length - 1].trimStart();
  const done = parts.slice(0, -1);
  const head = done.map(part => `${part},`).join('');
  const finish = () => { if (typing.trim()) onChange(`${head}${typing},`); };
  const onKey = (e) => {
    if (e.isComposing) return;
    if (e.key === 'Enter') { e.preventDefault(); finish(); }
    if (e.key === 'Backspace' && !typing && done.length) { e.preventDefault(); onChange(done.join(',')); }
  };
  // Pressing a button must not move it by adding a term first; an unfinished term is saved all the same.
  const onBlur = (e) => { if (!e.relatedTarget?.closest('button')) finish(); };
  const drop = (index) => { onChange([...done.filter((_, i) => i !== index), parts[parts.length - 1]].join(',')); input.current.focus(); };
  return html`<div>
    <label for=${id}>${label}</label>
    <div class=${`field profile-terms${exclude ? ' exclude' : ''}`} onClick=${(e) => { if (e.target === e.currentTarget) input.current.focus(); }}>
      ${done.map((term, i) => term.trim() && html`<button type="button" key=${`${i}-${term}`} class="profile-term" aria-label=${`Remove ${term.trim()}`} onClick=${() => drop(i)}><span>${term.trim()}</span><${Icon} name="x" /></button>`)}
      <input id=${id} ref=${input} type="text" style=${done.length ? `flex-basis:${typing.length + 1}ch` : undefined} autocomplete="off" autocapitalize="off" spellcheck=${false} maxlength=${Math.max(0, MAX_TERMS - head.length)}
        placeholder=${done.length ? '' : example} value=${typing} onInput=${(e) => onChange(head + e.target.value)} onKeyDown=${onKey} onBlur=${onBlur} />
    </div>
  </div>`;
}

// A native select, so its list is never laid out inside the dialog.
function FeedPicker({ id, value, sources, onChange }) {
  const options = [[0, 'Any feed'], ...sources];
  if (!options.some(([key]) => key === value)) options.push([value, 'Missing feed']);
  return html`<div class="profile-feed-field">
    <label for=${id}>Feed</label>
    <select class="field" id=${id} value=${value} onChange=${(e) => onChange(Number(e.target.value))}>
      ${options.map(([key, text]) => html`<option key=${key} value=${key}>${text}</option>`)}
    </select>
    <${Icon} name="drop" />
  </div>`;
}

function TrustedChoice({ rule, sources, last, onChange }) {
  const selected = sources.filter(([id]) => !rule.feed || id === rule.feed);
  const items = selected.reduce((sum, source) => sum + source[2], 0);
  const trusted = selected.reduce((sum, source) => sum + source[3], 0);
  const coverage = items ? ` ${trusted} of ${items} stored listings marked trusted.` : '';
  const hint = `Skip listings without a trusted marker${last ? '' : ', even if a later rule matches'}.${coverage}`;
  return html`<label class="switch-row"><span><span>Trusted only</span><span class="field-hint" id=${`trusted-hint-${rule.key}`}>${hint}</span></span>
      <input type="checkbox" role="switch" class="sr-only" aria-label="Trusted only" aria-describedby=${`trusted-hint-${rule.key}`} checked=${rule.trusted} onChange=${(e) => onChange(e.target.checked)} />
      <span class="switch" aria-hidden="true"></span></label>`;
}

// The server uses the same matcher as a grab. Filter the snapshot locally so
// looking through titles or switching rules never re-reads the database.
function Preview({ profile, sources, onBack, close }) {
  const [snapshot, setSnapshot] = useState(null);
  const [showId, setShowId] = useState(0);
  const [error, setError] = useState('');
  const [filter, setFilter] = useState('all');
  const [feed, setFeed] = useState(0);
  const [query, setQuery] = useState('');
  const [listOnly, setListOnly] = useState(true);
  const [limit, setLimit] = useState(40);
  useEffect(() => {
    let live = true;
    apiFetch('/api/profiles/preview', { method: 'POST', json: profile, quiet: true })
      .then(data => { if (live) setSnapshot(data); })
      .catch(err => { if (live) setError(err.message); });
    return () => { live = false; };
  }, []);
  const rows = snapshot?.rows;
  const coverage = useMemo(() => snapshot?.shows.length ? showCoverage(snapshot.shows, rows, feed) : [], [snapshot, feed]);
  const selected = coverage.find(show => show.id === showId);
  const covered = coverage.filter(show => show.matched).length;
  const { counts, matched, total, shown } = previewResults(rows || [], profile.rules.length, { listOnly, feed, query, filter, showId });
  const where = feed ? 'on this feed' : 'on your feeds';
  let hint = 'Preview ignores locks, fallback waits and episodes you already have. Nothing is downloaded.';
  if (selected && !selected.total) {
    hint = `No stored listings for this show ${where}. Use Search older on the show page to look for past releases.`;
  } else if (selected && !selected.matched) {
    hint = `This profile rejects every stored listing for this show ${where}.`;
  } else if (listOnly && !feed && !query.trim() && !total) {
    hint = 'No stored releases match your Watching or Planning shows. Turn off the switch to see all releases.';
  }
  const pick = (value) => { setFilter(value); setLimit(40); };
  const chip = (value, text, count) => html`<button type="button" class="chip" key=${value} aria-pressed=${String(filter === value)} title=${text} onClick=${() => pick(value)}><span class="truncate">${text}</span><span class="chip-count">${count}</span></button>`;
  return html`<section class="profile-editor profile-preview">
    <h2>${profile.name ? `Preview of '${profile.name}'` : 'Preview'}</h2>
    <div class="body">
      ${error ? html`<p role="alert" class="error-text">${error}</p>` : !rows ? html`<p class="row" role="status"><${Spinner} small />Checking stored releases…</p>` : html`
        <div>
          <h3>${total ? `Takes ${matched} of ${total} stored releases` : 'No matching releases'}</h3>
          <p class="field-hint">${hint}</p>
        </div>
        <div class="profile-term-fields">
          <div><label for="preview-search">Title or group</label>
            <input id="preview-search" type="search" class="field" autocomplete="off" placeholder=" " value=${query} onInput=${e => { setQuery(e.target.value); setLimit(40); }} />
          </div>
          ${sources.length > 1 ? html`<${FeedPicker} id="preview-feed" value=${feed} sources=${sources} onChange=${id => { setFeed(id); setLimit(40); }} />` : null}
          ${listOnly && coverage.length ? html`<div class="profile-feed-field">
            <label for="preview-show">Show</label>
            <select class="field" id="preview-show" value=${showId} onChange=${e => { setShowId(Number(e.target.value)); setQuery(''); pick('all'); }}>
              <option value="0">All shows (${covered} of ${coverage.length} with matches)</option>
              ${coverage.map(show => html`<option key=${show.id} value=${show.id}>${show.name} (${show.total ? `${show.matched} of ${show.total} taken` : 'no listings'})</option>`)}
            </select>
            <${Icon} name="drop" />
          </div>` : null}
          <label class="switch-row"><span>Watching and Planning only</span>
            <input type="checkbox" role="switch" class="sr-only" checked=${listOnly} onChange=${e => { setListOnly(e.target.checked); setShowId(0); setLimit(40); }} />
            <span class="switch" aria-hidden="true"></span>
          </label>
        </div>
        <div class="chips profile-tally" role="group" aria-label="Show releases">
          ${chip('all', 'All', total)}
          ${chip('null', 'Not taken', total - matched)}
          ${chip('matched', 'Taken', matched)}
          ${profile.rules.length > 1 ? profile.rules.map((rule, i) => chip(String(i), `${i + 1}. ${groupsOf(rule)}`, counts[i])) : null}
        </div>
        <ul class="profile-results">
          ${shown.slice(0, limit).map(row => html`<li key=${row.id} class=${row.rank === null ? 'refused' : ''}>
            <${Icon} name=${row.rank === null ? 'x' : 'tick'} small />
            <div>
              <p>${row.title}</p>
              <p class="profile-verdict">${row.rank === null ? html`<span>${row.reason}</span>` : html`<span>${profile.rules.length > 1 ? `Taken by rule ${row.rank + 1} (${groupsOf(profile.rules[row.rank])})` : 'Taken'}</span>`}${sources.length > 1 ? html`<span>from ${feedName(sources, row.feed)}</span>` : null}</p>
            </div>
          </li>`)}
        </ul>
        <p class="field-hint" role="status">${shown.length ? `Showing ${Math.min(limit, shown.length)} of ${shown.length}` : total ? 'No releases match this filter.' : null}</p>
        ${shown.length > limit ? html`<button class="btn preview-more" type="button" onClick=${() => setLimit(limit + 40)}>Show more</button>` : null}
      `}
    </div>
    <div class="actions">
      ${onBack ? html`<button type="button" class="btn primary" onClick=${onBack}>Back to editing</button>` : html`<button type="button" class="btn primary" onClick=${() => close(false)}>Close</button>`}
    </div>
  </section>`;
}

export function Editor({ initial, sources, global, close, hold }) {
  const [draft, setDraft] = useState(() => ({ ...initial, rules: initial.rules.map(editable) }));
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const form = useRef(null);
  const [preview, setPreview] = useState(false);
  useEffect(() => {
    if (!preview) return;
    const editor = form.current;
    editor.querySelector('.profile-preview .actions button')?.focus();
    const back = e => {
      if (e.key !== 'Escape') return;
      e.stopPropagation();
      e.preventDefault();
      setPreview(false);
    };
    window.addEventListener('keydown', back, true);
    return () => {
      window.removeEventListener('keydown', back, true);
      editor.querySelector('.preview-action')?.focus();
    };
  }, [preview]);
  const profile = { id: draft.id, name: draft.name.trim(), resolution: draft.resolution, wait_minutes: Number(draft.wait_minutes), rules: draft.rules.map(savedRule) };
  const content = JSON.stringify(profile);
  const opening = useRef(content);
  const [leaving, setLeaving] = useState(false);
  useEffect(() => hold(() => {
    if (content === opening.current) return false;
    setPreview(false);
    setLeaving(!leaving);
    return true;
  }));
  useEffect(() => { if (leaving) form.current.querySelector('.keep-editing').focus(); }, [leaving]);
  const warnings = ruleWarnings(profile.rules);
  const { rules } = draft;
  const many = rules.length > 1;
  const order = useRef(null);
  const [drag, setDrag] = useState({ from: null, over: null });
  // The one rule whose fields are shown. A rule on its own always shows them.
  const [opened, setOpened] = useState(0);
  // Each rule's height before the open one changes, to fold from.
  const heights = useRef(new Map());
  const openRule = (key) => {
    heights.current = new Map([...order.current.children].map(el => [el.dataset.rule, el.offsetHeight]));
    setOpened(key);
  };
  useLayoutEffect(() => {
    const sections = [...order.current.children];
    sections.forEach(el => el.fold?.cancel());
    form.current.querySelector(`[data-rule="${opened}"]`)?.scrollIntoView({ block: 'nearest' });
    if (!heights.current.size) return;
    const style = getComputedStyle(order.current);
    const timing = { duration: parseFloat(style.getPropertyValue('--spring-t')), easing: style.getPropertyValue('--fade').trim() };
    sections.forEach(el => {
      const from = heights.current.get(el.dataset.rule) || 0, to = el.offsetHeight;
      if (from !== to) el.fold = el.animate([{ height: `${from}px`, overflow: 'clip' }, { height: `${to}px`, overflow: 'clip' }], timing);
    });
    heights.current.clear();
  }, [opened]);
  useReorder(order, rules.map(rule => rule.key));
  const set = (patch) => setDraft(now => ({ ...now, ...patch }));
  const update = (key, patch) => setDraft(now => ({ ...now, rules: now.rules.map(rule => (rule.key === key ? { ...rule, ...patch } : rule)) }));
  // Adding, moving or removing a rule can take the pressed button away, so focus is put back once the rules are drawn.
  const focusRule = (key, button) => setTimeout(() => {
    const rule = form.current?.querySelector(`[data-rule="${key}"]`);
    const target = button && (rule?.querySelector(`${button}:not(:disabled)`) || rule?.querySelector('.profile-rule-foot .btn:not(:disabled)'));
    (target || rule?.querySelector('.rule-toggle, input'))?.focus();
  });
  const add = () => { const rule = blankRule(); set({ rules: [...rules, rule] }); openRule(rule.key); focusRule(rule.key, 'input'); };
  const move = (from, step) => {
    const next = [...rules];
    next.splice(from + step, 0, ...next.splice(from, 1));
    set({ rules: next });
    focusRule(rules[from].key, step < 0 ? '.move-up' : '.move-down');
  };
  const remove = (index) => {
    const next = rules.filter((_, i) => i !== index);
    set({ rules: next });
    focusRule(next[Math.min(index, next.length - 1)].key);
  };
  const submit = async (e) => {
    e.preventDefault();
    if (busy) return;
    const name = draft.name.trim();
    if (!name) { setError('Enter a profile name.'); return; }
    setBusy(true);
    setError('');
    try {
      await apiFetch('/api/profiles', { method: 'POST', json: profile, quiet: true });
      toast('Profile saved.', 'success');
      close(true);
    } catch (err) {
      setError(err.message);
      setBusy(false);
    }
  };
  return html`<form class=${preview ? 'profile-editor previewing' : 'profile-editor'} ref=${form} onSubmit=${e => preview ? e.preventDefault() : submit(e)}>
    ${preview ? html`<${Preview} profile=${profile} sources=${sources} onBack=${() => setPreview(false)} />` : null}
    <h2>${draft.id ? 'Edit profile' : 'New profile'}</h2>
    <div class="body">
      <div>
        <label for="profile-name">Name</label>
        <input id="profile-name" class="field" required maxlength="100" autocomplete="off" placeholder=" " value=${draft.name} onInput=${(e) => set({ name: e.target.value })} />
      </div>
      <div class="profile-resolution">
        <h3>Resolution</h3>
        <${Seg} label="Resolution" value=${draft.resolution} options=${RESOLUTIONS} onChange=${(resolution) => set({ resolution })} />
        <p class="field-hint">${draft.resolution ? `Prefers ${draft.resolution}p, then the next higher resolution.` : `Uses the resolution in Settings, now ${global}p.`} Releases that don't state a resolution can still be taken.</p>
      </div>
      <div class="profile-rules">
        <h3>${many ? 'Rules' : 'Releases'}</h3>
        <p class="field-hint">Separate several groups or words with commas. Leave out the brackets around group names.</p>
        ${many ? html`<div class="profile-wait">
          <div>
            <label for="profile-wait">Wait for a better rule (min)</label>
            <input id="profile-wait" type="number" class="field num" required min="0" max=${MAX_WAIT} step="1" value=${draft.wait_minutes} onInput=${(e) => set({ wait_minutes: e.target.value })} />
          </div>
          <p class="field-hint">Rule 1 is taken at once. A release that only fits a later rule waits this long after it was published, in case a better one appears. 0 takes it at once.</p>
        </div>` : null}
        ${sources.length ? null : html`<p class="add-note info"><${Icon} name="info" small /><span>You have no feeds yet. You can save this profile now and add a feed later.</span></p>`}
        ${warnings.length ? html`<div class="stack-sm" role="status">${warnings.map(message => html`<p key=${message} class="add-note warn"><${Icon} name="alert" small /><span>${message}</span></p>`)}</div>` : null}
        <div class="profile-rule-list" ref=${order}>
        ${rules.map((rule, i) => html`<section key=${rule.key} data-rule=${rule.key} aria-label=${many ? `Rule ${i + 1}` : 'Releases'}
          class=${`profile-rule${many && opened === rule.key ? ' open' : ''}${drag.from === i ? ' dragging' : ''}${drag.over === i && drag.from !== i ? (drag.from < i ? ' over-end' : ' over-start') : ''}`}
          onDragOver=${e => { if (drag.from === null) return; e.preventDefault(); if (drag.over !== i) setDrag({ from: drag.from, over: i }); }}
          onDrop=${e => {
            if (drag.from === null) return;
            e.preventDefault();
            setDrag({ from: null, over: null });
            if (drag.from !== i) move(drag.from, i - drag.from);
          }}>
          ${many ? html`<div class="profile-rule-head">
            <span class="rule-grip" draggable="true" title="Drag to reorder" aria-hidden="true"
              onDragStart=${e => { setDrag({ from: i, over: null }); e.dataTransfer.effectAllowed = 'move'; e.dataTransfer.setData('text/plain', String(i)); e.dataTransfer.setDragImage(e.currentTarget.parentNode, 20, 24); }}
              onDragEnd=${() => setDrag({ from: null, over: null })}><${Icon} name="grip" /></span>
            <button type="button" class="rule-toggle" aria-expanded=${String(opened === rule.key)} onClick=${() => openRule(opened === rule.key ? 0 : rule.key)}>
              <span class="profile-number">${i + 1}</span>
              ${opened === rule.key ? html`<span class="profile-from">${i ? 'Otherwise, take' : 'First, take'}</span>` : html`<${RuleText} rule=${rule} sources=${sources} />`}
              <${Icon} name="down" class="chev" />
            </button>
          </div>` : null}
          ${!many || opened === rule.key ? html`<div class="profile-rule-body">
            <div class="profile-term-fields">
              <${TermField} id=${`group-${rule.key}`} label="Release group" example="Any group" value=${rule.release_group} onChange=${(release_group) => update(rule.key, { release_group })} />
              <${FeedPicker} id=${`feed-${rule.key}`} value=${rule.feed} sources=${sources} onChange=${(feed) => update(rule.key, { feed })} />
              <${TermField} id=${`include-${rule.key}`} label="Title has all of" example="e.g. WEB, HEVC" value=${rule.include} onChange=${(include) => update(rule.key, { include })} />
              <${TermField} id=${`any-${rule.key}`} label="Title has any of" example="e.g. HEVC, x265" value=${rule.include_any} onChange=${(include_any) => update(rule.key, { include_any })} />
              <${TermField} id=${`exclude-${rule.key}`} label="Title has none of" example="e.g. REPACK, CAM" exclude value=${rule.exclude} onChange=${(exclude) => update(rule.key, { exclude })} />
            </div>
            <${TrustedChoice} rule=${rule} sources=${sources} last=${i === rules.length - 1} onChange=${(trusted) => update(rule.key, { trusted })} />
            ${many ? html`<div class="profile-rule-foot">
              <button type="button" class="btn plain icon-only move-up" aria-label=${`Move rule ${i + 1} up`} title="Move up" disabled=${i === 0} onClick=${() => move(i, -1)}><${Icon} name="up" /></button>
              <button type="button" class="btn plain icon-only move-down" aria-label=${`Move rule ${i + 1} down`} title="Move down" disabled=${i === rules.length - 1} onClick=${() => move(i, 1)}><${Icon} name="down" /></button>
              <button type="button" class="btn danger-outline" onClick=${() => remove(i)}><${Icon} name="trash" />Remove rule</button>
            </div>` : null}
          </div>` : null}
        </section>`)}
        </div>
        <button type="button" class="btn plain profile-add" disabled=${rules.length >= MAX_RULES} onClick=${add}><${Icon} name="plus" />Add another rule</button>
      </div>
    </div>
    ${leaving ? html`<div class="actions" key="leaving">
      <p class="grow" role="alert">Discard unsaved changes?</p>
      <button type="button" class="btn keep-editing" onClick=${() => setLeaving(false)}>Keep editing</button>
      <button type="button" class="btn danger" onClick=${() => close(false)}>Discard</button>
    </div>` : html`<div class="actions" key="actions">
      ${error ? html`<p class="error-text" role="alert">${error}</p>` : null}
      <button type="button" class="btn plain preview-action" disabled=${busy} onClick=${() => setPreview(true)}>Preview</button>
      <button type="button" class="btn" onClick=${() => close(false)}>Cancel</button>
      <button type="submit" class="btn primary" disabled=${busy}>${busy ? 'Saving…' : 'Save'}</button>
    </div>`}
  </form>`;
}

export function Profiles() {
  const list = useResource(profiles), feedsRes = useResource(feeds), prefs = useResource(settings);
  const failed = [list, feedsRes, prefs].find(res => res.error && !res.data);
  if (failed) return html`<${LoadError} what="the profiles" error=${failed.error} reload=${failed.reload} />`;
  if (!list.data || !feedsRes.data || !prefs.data) return null;
  const sources = feedsRes.data.map(feed => [feed.id, feed.name, feed.items || 0, feed.trusted_items || 0]);
  const global = prefs.data.min_resolution;
  const edit = async (initial) => {
    const done = await showModal((close, hold) => html`<${Editor} initial=${initial} sources=${sources} global=${global} close=${close} hold=${hold} />`, { wide: true });
    if (done) list.reload();
  };
  const create = () => edit({ id: 0, name: '', resolution: 0, wait_minutes: DEFAULT_WAIT, rules: [{ feed: 0, trusted: false, include: '', exclude: '' }] });
  const current = list.data.find(p => p.is_default)?.id || 0;
  const setDefault = async id => {
    try {
      await apiFetch(`/api/profiles/${id}/default`, { method: 'POST' });
      list.reload();
    } catch (err) { /* shown by apiFetch */ }
  };
  const apply = async profile => {
    const ok = await confirmDialog({ title: `Use '${profile.name}' for all shows?`,
      body: html`<p>Shows on another profile switch to this one. Feeds you picked and locked feeds stay, and a show is skipped if its feed is not in this profile.</p>`,
      confirm: 'Use for all shows' });
    if (!ok) return;
    try {
      const { changed, skipped } = await apiFetch(`/api/profiles/${profile.id}/apply`, { method: 'POST' });
      toast(`Updated ${changed} ${changed === 1 ? 'show' : 'shows'}.${skipped ? ` Skipped ${skipped} whose feed is not in this profile.` : ''}`, 'success');
      list.reload();
    } catch (err) { /* shown by apiFetch */ }
  };
  const remove = async (profile) => {
    const ok = await confirmDialog({ title: `Delete '${profile.name}'?`, body: html`<p>Its rules are removed. Your feeds stay.</p>`, confirm: 'Delete', danger: true });
    if (!ok) return;
    try {
      await apiFetch(`/api/profiles/${profile.id}`, { method: 'DELETE' });
      toast('Profile deleted.', 'success');
      list.reload();
    } catch (err) { /* shown by apiFetch */ }
  };
  return html`<div class="page profiles-page">
    <div class="profile-toolbar">
      <button type="button" class="btn primary" onClick=${create}><${Icon} name="plus" />New profile</button>
      ${list.data.length > 1 ? html`<div>
        <label for="profile-default">Default for new shows</label>
        <${Select} id="profile-default" value=${current} options=${list.data.map(p => [p.id, p.name])} onChange=${setDefault} />
      </div>` : null}
    </div>
    ${sources.length ? null : html`<p class="add-note warn"><${Icon} name="alert" small /><span>You have no feeds yet, so these profiles find nothing. Add one on the <a class="link" href="#feeds">RSS Feeds</a> page.</span></p>`}
    <ul class="profile-list">
      ${list.data.map(profile => html`<li class="profile-entry" key=${profile.id}>
        <div class="profile-title">
          <h2>${profile.name}</h2>
          <p>${profile.show_count ? `${profile.show_count} ${profile.show_count === 1 ? 'show' : 'shows'}` : 'No shows'}</p>
          <p>${profile.resolution ? `${profile.resolution}p` : `${global}p from Settings`}</p>
          <button type="button" class="btn plain" onClick=${() => showModal(close => html`<${Preview} profile=${{ id: profile.id, name: profile.name, resolution: profile.resolution, rules: profile.rules }} sources=${sources} close=${close} />`, { wide: true })}>Preview</button>
        </div>
        <div class="profile-detail">
          <ol>${profile.rules.map((rule, i) => html`<${RuleLine} key=${i} rule=${rule} number=${profile.rules.length > 1 ? i + 1 : 0} sources=${sources} />`)}</ol>
        </div>
        <div class="profile-actions">
          <button type="button" class="btn plain icon-only" aria-label=${`Edit ${profile.name}`} title="Edit" onClick=${() => edit(profile)}><${Icon} name="edit" /></button>
          <${MenuButton} label=${`More for ${profile.name}`} groups=${[
            [
              ['copy', 'Duplicate', () => edit({ ...profile, id: 0, name: `${profile.name.slice(0, 95)} copy` })],
              ...(list.data.length > 1 ? [['shows', 'Use for all shows', () => apply(profile)]] : []),
            ],
            [profile.is_default ? ['trash', "Can't delete the default", null, true]
              : profile.show_count ? ['trash', `Can't delete, ${profile.show_count} ${profile.show_count === 1 ? 'show uses' : 'shows use'} it`, null, true]
                : ['trash', 'Delete', () => remove(profile)]],
          ]} />
        </div>
      </li>`)}
    </ul>
  </div>`;
}
