import { html, useEffect, useRef, useState } from '../ui.js';
import { apiFetch } from '../api.js';
import { feedMerge as offerData } from '../data.js';
import { ruleWarnings } from '../profileRules.js';
import { useResource } from '../store.js';
import { Icon } from './Icon.js';
import { showModal } from './Modal.js';
import { Rule } from './ShowSummary.js';
import { toast } from './Toast.js';

function Review({ plan, close }) {
  const [groups, setGroups] = useState(() => plan.sources.map(s => s.rule.release_group));
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const [backup, setBackup] = useState('');
  const done = useRef(null);
  useEffect(() => { done.current?.focus(); }, [backup]);
  const warnings = ruleWarnings(plan.sources.map(({ rule }, i) => ({ ...rule, feed: 0, release_group: groups[i] })));
  const submit = async e => {
    e.preventDefault();
    if (busy) return;
    setBusy(true);
    setError('');
    try {
      const result = await apiFetch('/api/feeds/merge', { method: 'POST', json: { plan, groups }, quiet: true });
      setBackup(result.backup);
      offerData.invalidate();
    } catch (err) {
      setError(err.message);
      setBusy(false);
    }
  };
  if (backup) return html`
    <h2 id="modal-title">Feeds moved</h2>
    <div class="body">
      <p>To undo, restore this backup in Settings, Backup.</p>
      <p class="mono">${backup}</p>
    </div>
    <div class="actions"><button type="button" class="btn primary" ref=${done} onClick=${() => close(true)}>Done</button></div>`;
  return html`<form onSubmit=${submit}>
    <h2>Move ${plan.sources.length} feeds to one ${plan.target} feed?</h2>
    <div class="body">
      <p>Each feed becomes a rule in the ${plan.profile.name} profile, in the same order. Releases that match no rule are skipped${plan.target === 'Nyaa' ? ', and only English-translated anime is included' : ''}.</p>
      ${plan.sources.some(s => s.uploader) ? html`<p>One feed can't follow an uploader's account, so check the release groups filled in for each uploader.</p>` : null}
      <ol class="show-rules">${plan.sources.map(({ name, uploader, rule }, i) => html`<${Rule} key=${rule.feed} mark=${i + 1} name=${name} rule=${rule}>
        ${uploader ? html`<div class="rule-field"><label for=${`merge-${i}`}>Release groups by ${uploader}</label>
          <input id=${`merge-${i}`} class="field" placeholder="Separate groups with commas" required disabled=${busy} maxlength="512" value=${groups[i]}
            onInput=${e => setGroups(groups.map((g, j) => i === j ? e.target.value : g))} /></div>` : null}
      <//>`)}</ol>
      ${warnings.map(w => html`<p key=${w} class="add-note warn"><${Icon} name="alert" small /><span>${w}</span></p>`)}
      <p>Your shows and history stay. A backup is saved first.</p>
      ${error ? html`<p class="error-text" role="alert">${error}</p>` : null}
    </div>
    <div class="actions"><button type="button" class="btn" disabled=${busy} onClick=${() => close(false)}>Cancel</button>
      <button class="btn primary" type="submit" disabled=${busy}>${busy ? 'Moving…' : 'Move feeds'}</button>
    </div>
  </form>`;
}

// Offered once to a setup that ranked its feeds before profiles, until the user combines or keeps them.
export function FeedMergeOffer() {
  const { data } = useResource(offerData);
  const [busy, setBusy] = useState(false);
  if (!data) return null;
  const answer = async work => {
    setBusy(true);
    try { await work(); } catch (err) { toast(err.message, 'error'); }
    setBusy(false);
  };
  // The plan is read again, because the feeds may have changed since the page was opened.
  const review = () => answer(async () => {
    const plan = await apiFetch('/api/feeds/merge', { quiet: true });
    if (plan) showModal(close => html`<${Review} plan=${plan} close=${close} />`, { wide: true });
    else offerData.invalidate();
  });
  const keep = () => answer(async () => {
    await apiFetch('/api/feeds/merge', { method: 'DELETE', quiet: true });
    offerData.invalidate();
  });
  return html`<section class="card feed-offer">
    <p>Move your ${data.sources.length} feeds to one feed with a profile?</p>
    <div class="row">
      <button type="button" class="btn sm" disabled=${busy} onClick=${keep}>Keep my feeds</button>
      <button type="button" class="btn sm primary" disabled=${busy} onClick=${review}>Review</button>
    </div>
  </section>`;
}
