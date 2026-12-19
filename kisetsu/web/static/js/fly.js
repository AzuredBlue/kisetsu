// A show's poster flies into the Downloads button when its download starts.
import { mediumCover } from './covers.js';

const FLIGHT_MS = 760;
// How long a page that is still being drawn is waited for, before the poster comes from the middle of the page.
const POSTER_WAIT_MS = 1500;
const END_WIDTH = 16;

const pause = (ms) => new Promise(done => setTimeout(done, ms));
const shown = (selector) => [...document.querySelectorAll(selector)].find(el => el.getClientRects().length);

// The show's poster on the page, when all of it but a little is in view and drawn.
function posterOf(id) {
  return [...document.querySelectorAll(`.content [data-poster-id="${id}"]`)].find(el => {
    const img = el.querySelector('img');
    const { top, bottom, width, height } = el.getBoundingClientRect();
    return img && img.complete && img.naturalWidth && width && top > -height / 3 && bottom < window.innerHeight + height / 3;
  });
}

async function source(id) {
  const until = performance.now() + POSTER_WAIT_MS;
  let found = posterOf(id);
  while (!found && performance.now() < until && !shown('.content .page')) { await pause(60); found = posterOf(id); }
  // The page is there; its pictures may still be on the way.
  while (!found && performance.now() < until && document.querySelector(`.content [data-poster-id="${id}"] img`)) { await pause(60); found = posterOf(id); }
  if (found) return { rect: found.getBoundingClientRect(), radius: getComputedStyle(found.closest('.poster-frame') || found).borderTopLeftRadius };
  const page = document.querySelector('.content');
  if (!page) return null;
  const { left, top, width, height } = page.getBoundingClientRect();
  return { rect: { left: left + width / 2 - 72, top: top + height / 2 - 108, width: 144, height: 216 }, radius: '1rem', appears: true };
}

function land(button) {
  button.classList.remove('landed');
  void button.offsetWidth;
  button.classList.add('landed');
  const done = (e) => {
    if (e.target !== button || e.animationName !== 'dl-land') return;
    button.classList.remove('landed');
    button.removeEventListener('animationend', done);
  };
  button.addEventListener('animationend', done);
}

async function fly(item) {
  const from = await source(item.show_id);
  const button = shown('.downloads');
  if (!from || !button || !item.cover) return;
  const img = new Image();
  img.crossOrigin = 'anonymous';
  img.src = mediumCover(item.cover);
  img.alt = '';
  await Promise.race([img.decode(), pause(POSTER_WAIT_MS)]);
  if (!img.naturalWidth) return;
  const { rect, radius } = from;
  const goal = button.getBoundingClientRect();
  const x = goal.left + goal.width / 2 - (rect.left + rect.width / 2);
  const y = goal.top + goal.height / 2 - (rect.top + rect.height / 2);
  // Sideways and downwards each have an element and an easing of their own, which bends the path.
  const outer = document.createElement('div');
  outer.className = 'flight';
  Object.assign(outer.style, { left: `${rect.left}px`, top: `${rect.top}px`, width: `${rect.width}px`, height: `${rect.height}px` });
  img.style.borderRadius = radius;
  outer.append(img);
  document.body.append(outer);
  const lift = 0.22;
  outer.animate([
    { transform: 'none' },
    { transform: 'none', offset: lift, easing: 'cubic-bezier(.3, 0, .35, 1)' },
    { transform: `translateX(${x}px)` },
  ], { duration: FLIGHT_MS, fill: 'both' });
  const scale = END_WIDTH / rect.width;
  const flight = img.animate([
    { transform: from.appears ? 'scale(.8)' : 'none', opacity: from.appears ? 0 : 1, easing: 'cubic-bezier(.2, .8, .2, 1)' },
    { transform: 'translateY(-6px) scale(1.04)', opacity: 1, offset: lift, easing: 'cubic-bezier(.5, 0, .75, .6)' },
    { transform: `translateY(${y}px) scale(${scale})`, opacity: 1 },
  ], { duration: FLIGHT_MS, fill: 'both' });
  await Promise.race([flight.finished, pause(FLIGHT_MS * 2)]).catch(() => {});
  outer.remove();
  land(button);
}

// Resolves once the poster has landed, or at once when there is nothing to show; it never fails.
export function flyIn(item) {
  if (document.hidden || window.matchMedia('(prefers-reduced-motion: reduce)').matches) return Promise.resolve();
  return fly(item).catch(() => {});
}
