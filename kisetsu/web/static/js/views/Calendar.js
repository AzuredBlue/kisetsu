import { html, useMemo, useState } from '../ui.js';
import { useResource } from '../store.js';
import { openShow, prefetch, useNow } from '../router.js';
import { shows as showsData } from '../data.js';
import { Icon } from '../components/Icon.js';
import { LoadError } from '../components/LoadError.js';
import { EmptyState } from '../components/EmptyState.js';
import { Poster, posterVars, StatusTag, whenClass } from '../components/ShowSummary.js';
import { useEdges } from '../edges.js';
import { useTheme } from '../theme.js';
import { capitalize, formatDate, localTime, releaseState, shownExpected } from '../format.js';

const WEEK = 7 * 86400000;
const WEEKDAY = { weekday: 'short' };
const DAY = { month: 'short', day: 'numeric' };
const ZONED_TIME = { hour: '2-digit', minute: '2-digit', hourCycle: 'h23', timeZoneName: 'shortOffset' };
const rangeFormat = new Intl.DateTimeFormat([], { month: 'short', day: 'numeric', year: 'numeric' });
const time = (date) => localTime(date.toISOString());
const span = (minutes) => minutes >= 60 ? `${Math.floor(minutes / 60)}h ${minutes % 60}m` : `${minutes} min`;

// Air times are Japanese and never move for daylight saving, so a guessed week is exactly 7 days of time on.
const airsWeeksAfter = (date, weeks) => new Date(date.getTime() + weeks * WEEK);

// A show's episodes airing between `from` and `to`. Known air dates are used as they are, so a break week stays empty.
// Past the last known date (or with none at all) a still-airing show is assumed weekly, up to its last episode.
function airingsBetween(show, from, to) {
  const total = show.progress && show.progress.total;
  const found = [];
  let anchor;
  const start = from.getTime(), end = to.getTime();
  for (const airing of show.airings || []) {
    const at = Date.parse(airing.at);
    if (!Number.isFinite(at)) continue;
    anchor = airing;
    if (at >= start && at <= end) found.push({ ...airing, at: new Date(at) });
  }
  if (!show.next_airing) return found;
  if (anchor) anchor = { episode: anchor.episode, at: new Date(anchor.at) };
  if (!anchor) {
    const at = new Date(show.next_airing.at);
    if (isNaN(at)) return found;
    anchor = { episode: show.next_airing.episode || (show.last_done || 0) + 1, at };
    // With no schedule, weeks before the next episode are guesses too.
    for (let k = Math.ceil((from - at) / WEEK) - 1; k < 0; k++) {
      const guess = { episode: anchor.episode + k, at: airsWeeksAfter(at, k) };
      if (guess.episode >= 1 && guess.at >= from && guess.at <= to) found.push(guess);
    }
    if (anchor.at >= from && anchor.at <= to) found.push(anchor);
  }
  for (let k = Math.max(1, Math.floor((from - anchor.at) / WEEK)); ; k++) {
    const guess = { episode: anchor.episode + k, at: airsWeeksAfter(anchor.at, k) };
    if (guess.at > to || (total && guess.episode > total)) break;
    if (guess.at >= from) found.push(guess);
  }
  return found;
}

// A week Monday to Sunday, `offset` weeks from the current one.
// The week's schedule only changes with the data or the chosen week.
function schedule(shows, today, offset) {
  const dayIndex = (today.getDay() + 6) % 7;
  const monday = new Date(today.getFullYear(), today.getMonth(), today.getDate() - dayIndex + 7 * offset);
  const sunday = new Date(monday.getFullYear(), monday.getMonth(), monday.getDate() + 6, 23, 59, 59, 999);
  const entries = shows.flatMap(show => airingsBetween(show, monday, sunday).map(a => ({
    show, at: a.at, episode: a.episode, status: a.status,
    done: a.done ?? (show.last_done || 0) >= a.episode,
    expected: shownExpected(a.at, show.release_delay_minutes),
    minutes: Math.floor(a.at.getTime() / 60000),
  })));
  entries.sort((a, b) => a.minutes - b.minutes);
  return { monday, entries, range: rangeFormat.formatRange(monday, sunday) };
}

function atTime({ monday, entries: airing, range }, today) {
  const startOfToday = new Date(today.getFullYear(), today.getMonth(), today.getDate());
  const days = [];
  for (let d = 0; d < 7; d++) {
    const date = new Date(monday.getFullYear(), monday.getMonth(), monday.getDate() + d);
    // On a clock-change day two distinct airings can have the same local time.
    const tomorrow = new Date(date.getFullYear(), date.getMonth(), date.getDate() + 1);
    const changes = date.getTimezoneOffset() !== tomorrow.getTimezoneOffset();

    const slots = [];
    airing.forEach(item => {
      if (item.at < date || item.at >= tomorrow) return;
      const entry = { ...item, passed: item.at <= today, release: releaseState(item.at, item.show.release_delay_minutes, today) };
      const last = slots[slots.length - 1];
      if (last && last.minutes === entry.minutes) last.items.push(entry);
      else slots.push({ minutes: entry.minutes, label: changes ? formatDate(entry.at, ZONED_TIME) : time(entry.at), passed: entry.passed, items: [entry] });
    });
    days.push({
      date, slots, today: date.getTime() === startOfToday.getTime(), past: date < startOfToday,
      name: capitalize(formatDate(date, WEEKDAY)),
      label: formatDate(date, DAY),
    });
  }
  return { days, range };
}

export function buildWeek(shows, today, offset = 0) {
  return atTime(schedule(shows, today, offset), today);
}

// Where an aired episode stands, in the words the show cards use. One on disk, or watched while watched episodes are
// deleted, is settled: it dims and gets a check.
// One still being looked for stays bright, since it is the one worth a look.
// With a learned release time, one still on its way is plain "Aired" until it is "Late".
function outcome({ show, passed, done, status, release }) {
  if (!passed) return null;
  if (done) return { settled: true, text: status === 'skipped' ? 'Watched' : 'On disk' };
  if (status === 'downloading') return { text: 'Downloading', tone: 'info' };
  if (status === 'failed') return { text: 'Failed', tone: 'bad' };
  if (status === 'missed') return { text: 'Missed', tone: 'warn' };
  if (status === 'skipped') return { text: 'Skipped', tone: '' };
  if (release === 'early') return { text: 'Aired', tone: '' };
  return { text: release === 'late' ? 'Late' : 'Aired', tone: show.status !== 'waiting' ? 'warn' : '' };
}

// "out ~15:35" while a release is still to come.
function expectedTag(entry, state) {
  const { show, expected } = entry;
  if (!expected || entry.status === 'missed' || entry.status === 'skipped' || (state && (state.settled || state.tone === 'info' || state.tone === 'bad'))) return null;
  const delay = show.release_delay_minutes;
  const note = delay < 0 ? `${span(-delay)} before airing` : `${span(delay)} after airing`;
  return html`<span class="when muted" title=${`Usually out ~${time(expected)}, ${note}`}>out ~${time(expected)}</span>`;
}

const weekName = (offset) => offset === 0 ? 'This week' : offset === 1 ? 'Next week' : offset === -1 ? 'Last week'
  : offset > 0 ? `In ${offset} weeks` : `${-offset} weeks ago`;

function CalendarItem({ entry, resolved }) {
  const { show, episode } = entry;
  useEdges(show.cover);
  const state = outcome(entry);
  return html`<a class=${`cal-item${show.paused ? ' paused' : state && state.settled ? ' settled' : ''}`} href=${`#show/${show.id}`} style=${posterVars(show, resolved)} onPointerEnter=${(e) => prefetch(show.id, e.currentTarget)} onClick=${openShow(show.id)}>
    <div class="cal-poster"><${Poster} show=${show} dim=${show.paused} small /></div>
    <div class="cal-info">
      <h3 class="clamp-3" title=${show.title}>${show.title}</h3>
      <div class="row wrap"><span class="ep">Ep ${episode}</span>${!state ? null : state.settled
        ? html`<span class="ep ok" title=${state.text} aria-label=${state.text}><${Icon} name="check" small /></span>`
        : html`<span class=${whenClass(state.tone)}>${state.text}</span>`}${expectedTag(entry, state)}<${StatusTag} show=${show} /></div>
    </div>
  </a>`;
}

function Slot({ slot }) {
  const { resolved } = useTheme();
  return html`<div class="cal-slot">
    <div class=${`cal-time${slot.passed ? ' passed' : ''}`}>${slot.label}</div>
    <div class="cal-items">
      ${slot.items.map(entry => html`<${CalendarItem} key=${`${entry.show.id}:${entry.episode}`} entry=${entry} resolved=${resolved} />`)}
    </div>
  </div>`;
}

export function Calendar() {
  const { data, error, reload } = useResource(showsData);
  const now = useNow(60000);
  const minute = Math.floor(now / 60000);
  const [offset, setOffset] = useState(0);
  const today = new Date(minute * 60000);
  const day = today.toDateString();
  const selected = useMemo(() => schedule(data || [], today, offset), [data, day, offset]);
  const week = useMemo(() => atTime(selected, today), [selected, minute]);
  if (!data && error) return html`<div class="page full"><${LoadError} what="the calendar" error=${error} reload=${reload} /></div>`;
  const nowLine = html`<div class="cal-now" key="now">Now</div>`;
  // A day with nothing this week gets a narrow column, about the width of its name, so the busy days have room for
  // their titles; the grid only applies it when the week is laid out side by side.
  const cols = week.days.map(day => (day.slots.length ? '1fr' : 'minmax(5.5rem, .35fr)')).join(' ');
  return html`<div class="page full">
    <div class="cal-nav">
      <button type="button" class="btn plain icon-only sm" onClick=${() => setOffset(offset - 1)} aria-label="Previous week" title="Previous week"><${Icon} name="back" /></button>
      <button type="button" class="btn plain icon-only sm" onClick=${() => setOffset(offset + 1)} aria-label="Next week" title="Next week"><${Icon} name="forward" /></button>
      <h2 class="section-title cal-range" aria-live="polite">${week.range}</h2>
      <span class="page-sub">${weekName(offset)}</span>
      ${offset !== 0 ? html`<button type="button" class="btn sm" onClick=${() => setOffset(0)}>Today</button>` : null}
    </div>
    ${data && !data.length ? html`<${EmptyState} title="No shows yet" hint="Shows from your AniList list appear here with their air times after a sync." />`
      : data && week.days.every(day => !day.slots.length) ? html`<p class="page-sub">Nothing airs this week.</p>` : null}
    <div class="cal-wrap"><div class="cal-grid" style=${`--cols: ${cols}`}>
      ${week.days.map(day => {
        let drawn = false;
        const parts = day.slots.length ? [] : [html`<div class="cal-none" key="none">Nothing airs</div>`];
        day.slots.forEach(slot => {
          if (day.today && !drawn && !slot.passed) { parts.push(nowLine); drawn = true; }
          parts.push(html`<${Slot} slot=${slot} key=${slot.minutes} />`);
        });
        if (day.today && !drawn) parts.push(nowLine);
        return html`<div class=${`cal-day${day.past ? ' past' : ''}`} key=${day.label}>
          <div class=${`cal-head${day.today ? ' today' : ''}`}><span class="section-title">${day.name}</span><span class="muted">${day.label}</span></div>
          <div class=${`cal-rail${day.today ? ' today' : ''}`}>${parts}</div>
        </div>`;
      })}
    </div></div>
  </div>`;
}
