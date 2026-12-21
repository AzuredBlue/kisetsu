import { html, useState } from '../ui.js';
import { apiFetch } from '../api.js';
import { ruleWarnings } from '../profileRules.js';
import { showModal } from './Modal.js';
import { toast } from './Toast.js';

function Review({ plan, close, refresh }) {
  const uploaders = plan.sources.some(s => s.uploader);
  const [groups, setGroups] = useState(() => plan.sources.map(s => s.rule.release_group));
  const [confirmed, setConfirmed] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const [backup, setBackup] = useState('');
  const warnings = ruleWarnings(plan.sources.map(({ rule }, i) => ({ ...rule, feed: 0, release_group: groups[i] })));
  const submit = async e => {
    e.preventDefault();
    if (busy || !confirmed) return;
    setBusy(true);
    setError('');
    try {
      const result = await apiFetch('/api/feeds/merge', { method: 'POST', json: { plan, groups }, quiet: true });
      setBackup(result.backup);
      refresh();
      toast(`Combined feeds into one ${plan.target} feed.`, 'success');
    } catch (err) {
      setError(err.message);
      setBusy(false);
    }
  };
  if (backup) return html`
    <h2>Feeds combined</h2>
    <div class="body">
      <p>Review matches in Profiles → Preview. For missing episodes, use Search older on the show.</p>
      <p>To undo, choose this file in Settings → Backup → Restore. The backup excludes the qBittorrent password.</p>
      <code style="overflow-wrap:anywhere">${backup}</code>
    </div>
    <div class="actions"><button class="btn primary" onClick=${() => close(true)}>Done</button></div>`;
  return html`<form onSubmit=${submit}>
    <h2>Combine ${plan.sources.length} feeds into one?</h2>
    <div class="body">
      <p>Replace these feeds with one ${plan.target} feed. ${plan.target === 'Nyaa' ? 'Only English-translated anime will be included.' : 'The indexer and its shared settings stay the same.'} <strong>${plan.profile.name}</strong> will use these rules in order. Releases matching no rule will be skipped.</p>
      <p>Keep ${plan.shows} shows, download history and ${plan.listings} listings. Merge ${plan.duplicates} duplicate listings. Locked and pinned shows stay on their corresponding rule.</p>
      <p>${uploaders ? 'Check the suggested groups for each uploader.' : 'Group tags are optional.'} Separate multiple tags with commas. Title filters match literal text.</p>
      ${plan.sources.map(({ name, uploader, rule, fixed }, i) => html`<div key=${rule.feed}>
        <label class="field-label" for=${'merge-' + i}>${i + 1}. ${name} · Release groups${uploader ? ' for @' + uploader : ''}</label>
        <input id=${'merge-' + i} class="field" placeholder="Any group" required=${!!uploader} disabled=${busy} maxlength="512" value=${groups[i]}
          onInput=${e => setGroups(groups.map((g, j) => i === j ? e.target.value : g))} />
        <p class="field-hint">${[rule.include && 'Require ' + rule.include, rule.exclude && 'Exclude ' + rule.exclude, rule.trusted && 'Trusted only'].filter(Boolean).join(' · ') || 'No extra title or trust filters'}</p>
        ${fixed.length ? html`<p class="field-hint">Stays on this rule — ${fixed.join(', ')}</p>` : null}
      </div>`)}
      ${warnings.map(w => html`<p class="error-text">${w}</p>`)}
      <p>Kisetsu will save a backup first. qBittorrent’s RSS configuration stays unchanged.</p>
      <label><input type="checkbox" required disabled=${busy} checked=${confirmed} onChange=${e => setConfirmed(e.target.checked)} /> I reviewed the rules and understand that ${uploaders ? 'title tags cannot verify uploader accounts.' : 'literal title filters may differ from indexer searches.'}</label>
      ${error ? html`<p class="error-text" role="alert">${error}</p>` : null}
    </div>
    <div class="actions"><button type="button" class="btn" disabled=${busy} onClick=${() => close(false)}>Cancel</button>
      <button class="btn primary" type="submit" disabled=${busy || !confirmed}>${busy ? 'Combining…' : 'Back up and combine'}</button>
    </div>
  </form>`;
}

export async function reviewFeedMerge(refresh) {
  try {
    const plan = await apiFetch('/api/feeds/merge');
    return showModal(close => html`<${Review} plan=${plan} close=${close} refresh=${refresh} />`, { wide: true });
  } catch (err) { /* shown by apiFetch */ }
}
