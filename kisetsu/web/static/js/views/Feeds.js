import { reviewFeedMerge } from '../components/FeedMerge.js';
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
import { MenuButton } from '../m3/Menu.js';

const KEY = 'kisetsu.feeds.releases';
const saved = () => { try { return localStorage.getItem(KEY) === '1'; } catch (err) { return false; } };
const save = (on) => { try { localStorage.setItem(KEY, on ? '1' : '0'); } catch (err) { /* only a convenience */ } };

const clearPicked = async () => {
  const ok = await confirmDialog({
    title: 'Clear the feeds you picked?',
    body: html`<p>Shows where you picked a feed find one through their profile again. Locked and completed shows keep their feed.</p>`,
    confirm: 'Clear',
  });
  if (!ok) return;
  try {
    const { released } = await apiFetch('/api/shows/auto-discover-all', { method: 'POST' });
    toast(released ? `Cleared the feed you picked for ${released} show${released === 1 ? '' : 's'}.` : 'No show had a feed picked by you.', 'success');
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
          <button type="button" class="btn sm primary" onClick=${() => openFeedDialog()}><${Icon} name="plus" />Add feed</button>
          ${data && !data.length ? html`<button type="button" class="btn sm" onClick=${importFromQbit}>Import from qBittorrent</button>` : html`<${MenuButton} label="More feed actions" groups=${[
            [['download', 'Import from qBittorrent', importFromQbit]],
            [['refresh', 'Clear picked feeds', clearPicked]],
          ]} />`}
          ${data?.length > 1 ? html`<button type="button" class="btn sm" onClick=${() => reviewFeedMerge(() => { setPicked(null); reload(); })}>Combine into one feed</button>` : null}
          <button type="button" class="btn sm feeds-toggle" aria-expanded=${String(visible)} onClick=${() => show(!open)} title=${visible ? 'Hide what the feeds carry' : 'Show what the feeds carry'}>
            <span>Feed items</span><${Icon} name="down" small class="chev" />
          </button>
        </div>
        <div class="card feeds-card">${data ? html`<${FeedsTable} feeds=${data} selected=${visible ? selected : null} onSelect=${pickRow} />` : error ? html`<${LoadError} what="the feeds" error=${error} reload=${reload} />` : null}</div>
      </div>
      ${data && mounted ? html`<div class="feeds-side"><${FeedItems} feeds=${data} selected=${selected} onSelect=${pick} /></div>` : null}
    </div>
  </div>`;
}
