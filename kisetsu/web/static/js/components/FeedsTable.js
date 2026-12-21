const isProfile = feed => feed?.url.includes('#kisetsu-profile=');
// The feed list, shared by the Feeds page and the setup wizard.
import { html, useState } from '../ui.js';
import { apiFetch } from '../api.js';
import { localDate, localTime, relativeTime } from '../format.js';
import { Icon } from './Icon.js';
import { confirmDialog, showModal } from './Modal.js';
import { toast } from './Toast.js';
import { EmptyState } from './EmptyState.js';

export function feedHealth(feed) {
  if (!feed.failing_since) return feed.last_ok_at ? html`<span class="muted" title="The last time this feed was read without an error.">Read ${relativeTime(feed.last_ok_at)}</span>` : null;
  const since = new Date(feed.failing_since);
  const sameDay = since.toDateString() === new Date().toDateString();
  const when = sameDay ? localTime(feed.failing_since) : `${localDate(feed.failing_since)}, ${localTime(feed.failing_since)}`;
  return html`<span class="bad" title=${feed.last_error || `This feed has not been readable since ${since.toLocaleString()}`}>Failing since ${when}</span>`;
}

// The URL as a person reads it: no scheme, the search terms decoded. The raw one stays in the tooltip.
function readableUrl(url) {
  const bare = url.replace(/^https?:\/\//, '');
  try { return decodeURIComponent(bare.replace(/\+/g, ' ')); } catch (err) { return bare; }
}

function FeedForm({ feed, close }) {
  const [name, setName] = useState(feed ? feed.name : '');
  const [url, setUrl] = useState(feed ? feed.url : '');
  const [error, setError] = useState('');
  const [busy, setBusy] = useState(false);
  const submit = async (e) => {
    e.preventDefault();
    const body = {};
    if (feed) {
      if (name.trim() !== feed.name) body.name = name.trim();
      if (url.trim() !== feed.url) body.url = url.trim();
      if (!Object.keys(body).length) { close(false); return; }
    }
    setBusy(true);
    setError('');
    try {
      if (feed) await apiFetch(`/api/feeds/${feed.id}`, { method: 'PATCH', json: body, quiet: true });
      else await apiFetch('/api/feeds', { method: 'POST', json: { name: name.trim(), url: url.trim() }, quiet: true });
      toast(feed ? 'Feed updated.' : 'Feed added.', 'success');
      close(true);
    } catch (err) {
      setError(err.message);
      setBusy(false);
    }
  };
  return html`<form onSubmit=${submit}>
    <h2>${feed ? `Edit '${feed.name}'` : 'Add RSS feed'}</h2>
    <div class="body">
      <div><label class="field-label" for="feed-name">Name</label><input id="feed-name" class="field" placeholder=" " required autocomplete="off" value=${name} onInput=${(e) => setName(e.target.value)} /></div>
      <div>
        <label class="field-label" for="feed-url">RSS URL</label>
        <input id="feed-url" class="field mono" type="url" disabled=${isProfile(feed)} required autocomplete="off" placeholder="https://…" value=${isProfile(feed) ? 'Legacy filtered feed' : url} onInput=${(e) => setUrl(e.target.value)} />
        <p class="field-hint">${feed ? "Changing the URL keeps locked shows and stored releases." : 'Choose release groups and quality in Profiles.'}</p>
      </div>
      ${error ? html`<p class="error-text" role="alert">${error}</p>` : null}
    </div>
    <div class="actions"><button type="button" class="btn" onClick=${() => close(false)}>Cancel</button><button type="submit" class="btn primary" disabled=${busy}>${feed ? 'Save' : 'Add'}</button></div>
  </form>`;
}

export const openFeedDialog = (feed = null) => showModal((close) => html`<${FeedForm} feed=${feed} close=${close} />`);

export async function deleteFeed(feed) {
  const usage = feed.shows > 0 ? ` ${feed.shows} show${feed.shows === 1 ? ' uses' : 's use'} it and will look for another feed in ${feed.shows === 1 ? 'its' : 'their'} profile.` : '';
  const ok = await confirmDialog({
    title: `Delete '${feed.name}'?`,
    danger: true,
    confirm: 'Delete',
    body: html`<p>Removes the feed from Kisetsu. qBittorrent's own RSS list is not touched.${usage}</p>
      ${feed.locked > 0 ? html`<p class="error-text">${feed.locked} show${feed.locked === 1 ? ' is' : 's are'} locked to this feed; ${feed.locked === 1 ? 'its' : 'their'} lock is released.</p>` : null}`,
  });
  if (!ok) return;
  try {
    await apiFetch(`/api/feeds/${feed.id}`, { method: 'DELETE' });
    toast('Feed deleted.', 'success');
  } catch (err) { /* shown by apiFetch */ }
}

export async function importFromQbit() {
  try {
    const { added } = await apiFetch('/api/feeds/sync', { method: 'POST' });
    toast(added ? `Imported ${added} feed${added === 1 ? '' : 's'} from qBittorrent.` : 'Every feed in qBittorrent is already here.', 'success');
  } catch (err) { /* shown by apiFetch */ }
}

export function FeedsTable({ feeds, editable = true, selected = null, onSelect = null }) {
  if (!feeds.length) return html`<${EmptyState} title="No feeds yet" hint="Add an RSS or Torznab URL you trust, or import feeds from qBittorrent." />`;
  // Before any show follows a feed (the setup wizard) "No shows" on every row says nothing.
  const inUse = feeds.some(feed => feed.shows > 0);
  const Main = onSelect ? 'button' : 'div';
  return html`<ul class="feed-list">
    ${feeds.map(feed => html`<li key=${feed.id} class=${`feed-row${selected === feed.id ? ' selected' : ''}`}>
      <${Main} type=${onSelect ? 'button' : undefined} class=${`feed-main${onSelect ? ' pickable' : ''}`} aria-pressed=${onSelect ? String(selected === feed.id) : undefined} onClick=${onSelect ? () => onSelect(selected === feed.id ? null : feed.id) : undefined}>
        <div class="row">
          <span class="feed-name truncate">${feed.name}</span>${feedHealth(feed)}
          ${inUse ? html`<span class=${`feed-use tabular${feed.shows > 0 ? '' : ' none'}`}>${feed.shows > 0
            ? `${feed.shows} show${feed.shows === 1 ? '' : 's'}${feed.locked > 0 ? `, ${feed.locked} locked` : ''}`
            : 'No shows'}</span>` : null}
        </div>
        <div class="feed-url mono truncate" title=${isProfile(feed) ? 'Legacy filtered feed' : feed.url}>${isProfile(feed) ? 'Legacy filtered feed' : readableUrl(feed.url)}</div>
      <//>
      ${editable ? html`<div class="feed-actions">
        <button type="button" class="btn plain icon-only sm" onClick=${async () => { await openFeedDialog(feed); }} title="Edit feed" aria-label=${`Edit ${feed.name}`}><${Icon} name="edit" small /></button>
        <button type="button" class="btn plain icon-only sm feed-delete" onClick=${() => deleteFeed(feed)} title="Delete feed" aria-label=${`Delete ${feed.name}`}><${Icon} name="trash" small /></button>
      </div>` : null}
    </li>`)}
  </ul>`;
}
