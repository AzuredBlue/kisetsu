import { html, useEffect, useState } from '../ui.js';
import { apiFetch } from '../api.js';
import { useResource } from '../store.js';
import { feeds as feedsData } from '../data.js';
import { Icon } from '../components/Icon.js';
import { LoadError } from '../components/LoadError.js';
import { FeedItems } from '../components/FeedItems.js';
import { FeedsTable, importFromQbit, openFeedDialog } from '../components/FeedsTable.js';
import { confirmDialog } from '../components/Modal.js';
import { toast } from '../components/Toast.js';

const KEY = 'kisetsu.feeds.releases';
const saved = () => { try { return localStorage.getItem(KEY) === '1'; } catch (err) { return false; } };
const save = (on) => { try { localStorage.setItem(KEY, on ? '1' : '0'); } catch (err) { /* only a convenience */ } };

const autoDiscover = async () => {
  const ok = await confirmDialog({
    title: 'Reset every show to auto-discover?',
    body: html`<p>Feeds you picked for a show are cleared, and those shows go back to auto-discover. Locked shows and completed shows keep their feed.</p>`,
    confirm: 'Reset',
  });
  if (!ok) return;
  try {
    const { released } = await apiFetch('/api/shows/auto-discover-all', { method: 'POST' });
    toast(released ? `${released} show${released === 1 ? '' : 's'} set to auto-discover.` : 'No show had a feed picked by you.', 'success');
  } catch (err) { /* shown by apiFetch */ }
};

export function Feeds() {
  const { data, error, reload } = useResource(feedsData);
  const [picked, setPicked] = useState(null);
  const [open, setOpen] = useState(saved);
  // The panel is mounted a frame before it is shown and stays mounted until it has faded out, so both directions animate.
  const [mounted, setMounted] = useState(open);
  const [visible, setVisible] = useState(open);
  const selected = data && data.some(feed => feed.id === picked) ? picked : null;
  useEffect(() => {
    if (open) {
      setMounted(true);
      const frame = requestAnimationFrame(() => requestAnimationFrame(() => setVisible(true)));
      return () => cancelAnimationFrame(frame);
    }
    setVisible(false);
    const timer = setTimeout(() => setMounted(false), 400);
    return () => clearTimeout(timer);
  }, [open]);
  const show = (on) => { setOpen(on); save(on); };
  // Clicking a feed while the releases are hidden opens them on that feed.
  const pick = (id) => {
    if (open) { setPicked(id); return; }
    if (id !== null) setPicked(id);
    show(true);
  };
  // Clicking the feed already shown again closes the panel.
  const pickRow = (id) => (id === null ? show(false) : pick(id));
  return html`<div class=${`page full feeds-page${mounted ? ' with-side' : ''}${visible ? ' open' : ''}`}>
    <div class="feeds-layout">
      <div class="feeds-col">
        <div class="feeds-tools">
          <button type="button" class="btn sm primary" onClick=${() => openFeedDialog()}>Add feed</button>
          <button type="button" class="btn sm" onClick=${importFromQbit} title="Add the feeds qBittorrent has that Kisetsu does not">Import from qBittorrent</button>
          <button type="button" class="btn sm danger-outline" onClick=${autoDiscover} title="Clear the feed you picked for any show and let Kisetsu find it again. Locked shows keep their feed.">Reset picked feeds…</button>
          <button type="button" class="btn sm feeds-toggle" aria-expanded=${String(visible)} onClick=${() => show(!open)} title=${visible ? 'Hide what the feeds carry' : 'Show what the feeds carry'}>
            <span>Feed items</span><${Icon} name="down" small class="chev" />
          </button>
        </div>
        <p class="page-sub feeds-hint">Drag to set the feed order. Use Profiles to filter releases for individual shows.</p>
        <div class="card feeds-card">${data ? html`<${FeedsTable} feeds=${data} selected=${visible ? selected : null} onSelect=${pickRow} />` : error ? html`<${LoadError} what="the feeds" error=${error} reload=${reload} />` : null}</div>
      </div>
      ${data && mounted ? html`<div class="feeds-side"><${FeedItems} feeds=${data} selected=${selected} onSelect=${pick} /></div>` : null}
    </div>
  </div>`;
}
