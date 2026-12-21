import { toast } from './components/Toast.js';

// A new listing in the cache need not pass the show's release rules.
export function searchFeedback({ missing, remaining, incomplete }, paused = false) {
  if (missing == null) return toast('No searchable feed or title is available for this show.', 'info');
  if (!missing) return toast('No episodes are missing.', 'info');
  const matched = Math.max(0, missing - remaining);
  const parts = [];
  if (matched) parts.push(`Found releases for ${matched} ${matched === 1 ? 'episode' : 'episodes'}.`);
  if (remaining) parts.push(`${remaining} ${remaining === 1 ? 'episode still needs' : 'episodes still need'} a matching release.`);
  if (incomplete) parts.push('Search incomplete. Try again later.');
  if (matched && paused) parts.push('Resume the show to download.');
  toast(parts.join(' '), incomplete || remaining ? 'info' : 'success');
}
