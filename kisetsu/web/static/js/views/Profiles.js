import { html, useRef, useState } from '../ui.js';
import { apiFetch } from '../api.js';
import { useResource } from '../store.js';
import { feeds, profiles, settings } from '../data.js';
import { Seg } from '../components/Controls.js';
import { EmptyState } from '../components/EmptyState.js';
import { LoadError } from '../components/LoadError.js';
import { Icon } from '../components/Icon.js';
import { confirmDialog, showModal } from '../components/Modal.js';
import { toast } from '../components/Toast.js';
import { MenuButton } from '../m3/Menu.js';

const RESOLUTIONS = [[0, 'Global'], [480, '480p'], [720, '720p'], [1080, '1080p']];
const MAX_RULES = 24;
const MAX_TERMS = 512;

const splitTerms = (value) => value.split(',').map(term => term.trim()).filter(Boolean);
const feedName = (sources, id) => (id ? sources.find(([source]) => source === id)?.[1] || 'Missing feed' : 'Any feed');

// In the editor everything before a term field's last comma is a finished term and the rest is still being typed.
// `trusted` stays null on a rule with an old second feed check until its replacement is picked.
let lastKey = 0;
const editable = (rule) => ({
  key: ++lastKey,
  feed: rule.feed,
  confirm: rule.confirm || 0,
  trusted: rule.confirm ? null : Boolean(rule.trusted),
  include: rule.include && `${rule.include},`,
  exclude: rule.exclude && `${rule.exclude},`,
});
const blankRule = () => editable({ feed: 0, include: '', exclude: '' });
const savedTerms = (value) => value.split(',').filter(term => term.trim()).join(',').trim();
const saved = ({ feed, trusted, include, exclude }) => ({ feed, trusted, include: savedTerms(include), exclude: savedTerms(exclude) });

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
    <label for=${id}>${label} (optional)</label>
    <div class=${`field profile-terms${exclude ? ' exclude' : ''}`} onClick=${(e) => { if (e.target === e.currentTarget) input.current.focus(); }}>
      ${done.map((term, i) => term.trim() && html`<button type="button" key=${`${i}-${term}`} class="profile-term" aria-label=${`Remove ${term.trim()}`} onClick=${() => drop(i)}><span>${term.trim()}</span><${Icon} name="x" /></button>`)}
      <input id=${id} ref=${input} type="text" autocomplete="off" autocapitalize="off" spellcheck=${false} maxlength=${Math.max(0, MAX_TERMS - head.length)}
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
  if (!rule.confirm) {
    return html`<div>
      <label class="switch-row"><span>Trusted only</span>
        <input type="checkbox" role="switch" class="sr-only" aria-describedby=${`trusted-hint-${rule.key}`} checked=${rule.trusted} onChange=${(e) => onChange(e.target.checked)} />
        <span class="switch" aria-hidden="true"></span></label>
      <p class="field-hint" id=${`trusted-hint-${rule.key}`}>${hint}</p>
    </div>`;
  }
  const choice = (value, name, hint) => html`<label>
    <input type="radio" name=${`legacy-${rule.key}`} required checked=${rule.trusted === value} onChange=${() => onChange(value)} />
    <span><b>${name}</b><span class="field-hint">${hint}</span></span>
  </label>`;
  return html`<fieldset class="profile-legacy" aria-describedby=${`legacy-hint-${rule.key}`}>
    <legend class="warn"><${Icon} name="alert" small />Replace the second feed check (required)</legend>
    <p id=${`legacy-hint-${rule.key}`}>This rule only takes releases that '${feedName(sources, rule.confirm)}' lists too. That option is gone, so pick what to use instead. The old check stays if you cancel.</p>
    ${choice(true, 'Trusted only', hint)}
    ${choice(false, 'No check', 'Take any release that fits this rule.')}
  </fieldset>`;
}

function Editor({ initial, sources, global, close }) {
  const [draft, setDraft] = useState(() => ({ ...initial, rules: initial.rules.map(editable) }));
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const form = useRef(null);
  const { rules } = draft;
  const many = rules.length > 1;
  const set = (patch) => setDraft(now => ({ ...now, ...patch }));
  const update = (key, patch) => setDraft(now => ({ ...now, rules: now.rules.map(rule => (rule.key === key ? { ...rule, ...patch } : rule)) }));
  // Adding, moving or removing a rule can take the pressed button away, so focus is put back once the rules are drawn.
  const focusRule = (key, button) => setTimeout(() => {
    const rule = form.current?.querySelector(`[data-rule="${key}"]`);
    ((button && rule?.querySelector(`${button}:not(:disabled)`)) || rule?.querySelector('select, input'))?.focus();
  });
  const add = () => { const rule = blankRule(); set({ rules: [...rules, rule] }); focusRule(rule.key); };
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
    if (rules.some(rule => rule.trusted === null)) { setError('Replace the second feed check before saving.'); return; }
    setBusy(true);
    setError('');
    try {
      await apiFetch('/api/profiles', { method: 'POST', json: { id: draft.id, name, resolution: draft.resolution, rules: rules.map(saved) }, quiet: true });
      toast('Profile saved.', 'success');
      close(true);
    } catch (err) {
      setError(err.message);
      setBusy(false);
    }
  };
  return html`<form class="profile-editor" ref=${form} onSubmit=${submit}>
    <h2>${draft.id ? 'Edit profile' : 'New profile'}</h2>
    <div class="body">
      <div>
        <label for="profile-name">Name (required)</label>
        <input id="profile-name" class="field" required maxlength="100" autocomplete="off" placeholder=" " value=${draft.name} onInput=${(e) => set({ name: e.target.value })} />
      </div>
      <div class="profile-resolution">
        <h3>Resolution</h3>
        <${Seg} label="Resolution" value=${draft.resolution} options=${RESOLUTIONS} onChange=${(resolution) => set({ resolution })} />
        <p class="field-hint">${draft.resolution ? `Prefers ${draft.resolution}p, then the next higher resolution.` : `Uses the resolution in Settings, now ${global}p.`} Releases that don't state a resolution can still be taken.</p>
      </div>
      <div class="profile-rules">
        <h3>${many ? 'Rules' : 'Releases'}</h3>
        ${sources.length ? null : html`<p class="profile-note">You have no feeds yet. You can save this profile now and add a feed later.</p>`}
        ${rules.map((rule, i) => html`<section class="profile-rule" key=${rule.key} data-rule=${rule.key} aria-label=${many ? `Rule ${i + 1}` : 'Releases'}>
          ${many ? html`<div class="profile-rule-head">
            <h4>${i ? `${i + 1}. Otherwise, take` : '1. First, take'}</h4>
            <button type="button" class="btn plain icon-only move-up" aria-label=${`Move rule ${i + 1} up`} title="Move up" disabled=${i === 0} onClick=${() => move(i, -1)}><${Icon} name="up" /></button>
            <button type="button" class="btn plain icon-only move-down" aria-label=${`Move rule ${i + 1} down`} title="Move down" disabled=${i === rules.length - 1} onClick=${() => move(i, 1)}><${Icon} name="down" /></button>
            <button type="button" class="btn plain icon-only" aria-label=${`Remove rule ${i + 1}`} title="Remove" onClick=${() => remove(i)}><${Icon} name="trash" /></button>
          </div>` : null}
          ${sources.length || rule.feed ? html`<${FeedPicker} id=${`feed-${rule.key}`} value=${rule.feed} sources=${sources} onChange=${(feed) => update(rule.key, { feed })} />` : null}
          <div class="profile-term-fields">
            <${TermField} id=${`include-${rule.key}`} label="Title has all of" example="WEB, HEVC" value=${rule.include} onChange=${(include) => update(rule.key, { include })} />
            <${TermField} id=${`exclude-${rule.key}`} label="Title has none of" example="REPACK, CAM" exclude value=${rule.exclude} onChange=${(exclude) => update(rule.key, { exclude })} />
          </div>
          <${TrustedChoice} rule=${rule} sources=${sources} last=${i === rules.length - 1} onChange=${(trusted) => update(rule.key, { trusted })} />
        </section>`)}
        <button type="button" class="btn plain profile-add" disabled=${rules.length >= MAX_RULES} onClick=${add}><${Icon} name="plus" />Add another rule</button>
      </div>
    </div>
    <div class="actions">
      ${error ? html`<p class="error-text" role="alert">${error}</p>` : null}
      <button type="button" class="btn" onClick=${() => close(false)}>Cancel</button>
      <button type="submit" class="btn primary" disabled=${busy}>${busy ? 'Saving…' : 'Save profile'}</button>
    </div>
  </form>`;
}

// A rule as one line that reads in order: where from, then what the title has and has not.
function RuleLine({ rule, number, sources }) {
  const include = splitTerms(rule.include), exclude = splitTerms(rule.exclude);
  const terms = (word, list, kind) => (list.length ? html`<span class=${`profile-phrase ${kind}`}>${word} ${list.map((term, i) => html`<span class="profile-term" key=${i}>${term}</span>`)}</span>` : null);
  return html`<li>
    ${number ? html`<span class="profile-number">${number}</span>` : null}
    <div class="profile-reading">
      <span class="profile-from">${feedName(sources, rule.feed)}</span>
      ${rule.trusted ? html`<span>trusted only</span>` : null}
      ${terms('with', include, 'include')}
      ${terms('without', exclude, 'exclude')}
      ${include.length || exclude.length ? null : html`<span>any title</span>`}
    </div>
  </li>`;
}

export function Profiles() {
  const list = useResource(profiles), feedsRes = useResource(feeds), prefs = useResource(settings);
  const failed = [list, feedsRes, prefs].find(res => res.error && !res.data);
  if (failed) return html`<${LoadError} what="the profiles" error=${failed.error} reload=${failed.reload} />`;
  if (!list.data || !feedsRes.data || !prefs.data) return null;
  const sources = feedsRes.data.map(feed => [feed.id, feed.name, feed.items || 0, feed.trusted_items || 0]);
  const global = prefs.data.min_resolution;
  const edit = async (initial) => {
    const done = await showModal((close) => html`<${Editor} initial=${initial} sources=${sources} global=${global} close=${close} />`, { wide: true });
    if (done) list.reload();
  };
  const create = () => edit({ id: 0, name: '', resolution: 0, rules: [{ feed: 0, trusted: false, include: '', exclude: '' }] });
  const remove = async (profile) => {
    const ok = await confirmDialog({ title: `Delete '${profile.name}'?`, body: html`<p>Its rules are removed. Your feeds stay.</p>`, confirm: 'Delete', danger: true });
    if (!ok) return;
    try {
      await apiFetch(`/api/profiles/${profile.id}`, { method: 'DELETE' });
      toast('Profile deleted.', 'success');
      list.reload();
    } catch (err) { /* shown by apiFetch */ }
  };
  if (!list.data.length) {
    return html`<div class="page medium"><${EmptyState} card title="No profiles yet" hint="A profile limits which releases a show takes. Make one here, then pick it in the show's Feed settings. Until then, shows follow your feed order and global settings.">
      <button type="button" class="btn primary" onClick=${create}>New profile</button>
    <//></div>`;
  }
  return html`<div class="page profiles-page">
    <div><button type="button" class="btn primary" onClick=${create}><${Icon} name="plus" />New profile</button></div>
    ${sources.length ? null : html`<p class="profile-note">You have no feeds yet, so these profiles find nothing. Add one on the <a class="link" href="#feeds">RSS Feeds</a> page.</p>`}
    <ul class="profile-list">
      ${list.data.map(profile => html`<li class="profile-entry" key=${profile.id}>
        <div class="profile-title">
          <h2>${profile.name}</h2>
          <p>${profile.resolution ? `${profile.resolution}p` : `Global, now ${global}p`}</p>
        </div>
        <div class="profile-detail">
          <ol>${profile.rules.map((rule, i) => html`<${RuleLine} key=${i} rule=${rule} number=${profile.rules.length > 1 ? i + 1 : 0} sources=${sources} />`)}</ol>
          ${profile.rules.some(rule => rule.confirm) ? html`<p class="profile-old warn"><${Icon} name="alert" small /><span>Still uses the old second feed check. Edit this profile to replace it.</span></p>` : null}
        </div>
        <div class="profile-actions">
          <button type="button" class="btn plain icon-only" aria-label=${`Edit ${profile.name}`} title="Edit" onClick=${() => edit(profile)}><${Icon} name="edit" /></button>
          <${MenuButton} label=${`More for ${profile.name}`} groups=${[
            [['copy', 'Duplicate', () => edit({ ...profile, id: 0, name: `${profile.name.slice(0, 95)} copy` })]],
            [['trash', 'Delete', () => remove(profile)]],
          ]} />
        </div>
      </li>`)}
      <li class="profile-entry">
        <div class="profile-title"><h2>Any</h2><p>Global, now ${global}p</p></div>
        <div class="profile-detail"><p>Uses feed priority and global quality settings. Existing feed locks still apply.</p></div>
      </li>
    </ul>
  </div>`;
}
