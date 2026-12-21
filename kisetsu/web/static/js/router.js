// Hash routing: #shows, #calendar, #history, #feeds, #profiles, #logs, #settings, #add, #add/<anilist id> and #show/<id>.
import { useEffect, useState } from './ui.js';
import { feedMatches, feeds, showPage } from './data.js';
import { dropUnused } from './store.js';
import { coverSet, SHOW_POSTER_SIZES } from './covers.js';

export const TABS = ['shows', 'calendar', 'history', 'feeds', 'profiles', 'logs', 'settings', 'add'];

export function parseHash(hash = window.location.hash) {
  const value = hash.replace(/^#\/?/, '');
  const show = /^show\/(\d+)$/.exec(value);
  if (show) return { name: 'show', id: Number(show[1]), tab: null };
  const add = /^add\/(\d+)$/.exec(value);
  if (add) return { name: 'add', id: Number(add[1]), tab: null };
  return { name: TABS.includes(value) ? value : 'shows', id: null, tab: null };
}

const reduceMotion = () => window.matchMedia('(prefers-reduced-motion: reduce)').matches;
const CARD_POSTER = (id) => `.show-grid [data-poster-id="${id}"], .show-list [data-poster-id="${id}"]`;
const POSTER_NAME = 'show-poster';
let transition = null;
let returnScroll = 0;
let navigation = null;
let returnTab = 'shows';

// Where Back and Escape go: the tab the show was opened from.
export const leaveTarget = () => returnTab;

// A show's page can stop the user leaving it (unsaved changes); the title's way back asks it first.
let leaveHandler = null;
export function onLeave(fn) {
  leaveHandler = fn;
  return () => { if (leaveHandler === fn) leaveHandler = null; };
}
export const requestLeave = (target = returnTab) => (leaveHandler ? leaveHandler(target) : go(target));

// Resolves once `find()` returns an element, or after a short wait. Frames are not drawn while a view transition waits for this, so it polls on a timer.
function appear(find, limit = 250) {
  return new Promise(resolve => {
    const started = performance.now();
    const look = () => {
      const el = find();
      if (el || performance.now() - started > limit) resolve(el);
      else setTimeout(look, 4);
    };
    look();
  });
}

// Resolves when the element's picture can be drawn, or after a short wait; an undecoded picture is captured as an empty box.
// A lazy picture does not start loading while a view transition holds rendering, so one being waited for is made eager:
// otherwise every open and close sat out the whole wait.
function decoded(scope, limit = 300, loading = false) {
  // A grid can have hundreds of covers whose decoded pixels have been evicted.
  // Only the visible ones contribute to the transition snapshot.
  const bounds = scope && !loading ? scope.getBoundingClientRect() : null;
  const pictures = [...(scope ? scope.querySelectorAll('img') : [])].filter(img => {
    if (!img.src || (img.complete && !img.naturalWidth)) return false;
    if (loading) return true;
    if (!img.complete) return false;
    const rect = img.getBoundingClientRect();
    return rect.bottom > bounds.top && rect.top < bounds.bottom;
  });
  if (loading) pictures.forEach(img => { if (img.loading === 'lazy') img.loading = 'eager'; });
  return Promise.race([Promise.all(pictures.map(img => img.decode().catch(() => {}))), new Promise(done => setTimeout(done, limit))]);
}

// The poster frame on the show page carries the border and shadow, so it is the element that moves.
const visible = (el) => {
  const frame = el && (el.closest('.show-poster') || el);
  return frame && frame.getClientRects().length ? frame : null;
};

// The corner radius and shadow the poster is drawn with: its own, or those of the frame around it.
const styleOf = (el, prop, none) => [el, el.parentElement].map(e => e ? getComputedStyle(e)[prop] : none).find(v => v !== none && v !== '0px') || none;
// Both are read before either is written: a property set on the root restyles the whole page on the next read.
const shape = (el, end) => {
  const radius = styleOf(el, 'borderTopLeftRadius', '0px');
  const shadow = styleOf(el, 'boxShadow', 'none');
  document.documentElement.style.setProperty(`--vt-r-${end}`, radius);
  document.documentElement.style.setProperty(`--vt-s-${end}`, shadow);
};

// Starts loading a show's page, so that opening it can start at once: its data, the feed list it shows, and the
// pictures it draws: its poster's cover and its banner. A picture that arrived during the opening animation was
// decoded and uploaded in the middle of it, which dropped frames.
const artWarmed = new Set();
let prefetched = [];
export function prefetch(id, element) {
  // Crossing the grid should not fetch two resources and artwork for every card on the way.
  setTimeout(() => {
    if (element.isConnected && element.matches(':hover') && !document.hidden) warmShow(id);
  }, 100);
}

function warmShow(id) {
  const page = showPage(id);
  // A page hovered but never opened has no view to release its data on unmount.
  if (prefetched[0] !== page) {
    prefetched.forEach(dropUnused);
    prefetched = [page, feedMatches(id)];
  }
  [...prefetched, feeds].filter(r => r.stale && !r.inflight).forEach(r => r.load());
  Promise.resolve(page.inflight).then(() => {
    const data = page.data;
    if (!data || prefetched[0] !== page || document.hidden) return;
    warm(data.cover, true);
    warm(data.banner, false);
  });
}

// Asked for the way the page asks (a cover with CORS, so its pixels can be read, and at the size its poster takes),
// so the page finds it cached.
function warm(art, cors) {
  if (!art || artWarmed.has(art)) return;
  if (artWarmed.size >= 128) artWarmed.delete(artWarmed.values().next().value);
  artWarmed.add(art);
  const img = new Image();
  if (cors) {
    img.crossOrigin = 'anonymous';
    const set = coverSet(art);
    if (set) { img.sizes = SHOW_POSTER_SIZES; img.srcset = set; }
  }
  img.src = art;
  img.decode().catch(() => { artWarmed.delete(art); });
}

// Opening or closing a show page morphs the poster between the card and the page while the content rises.
export async function go(target) {
  const hash = typeof target === 'number' ? `#show/${target}` : `#${target}`;
  const origin = window.location.hash;
  const next = { hash };
  navigation = next;
  if (origin === hash) return;
  const route = parseHash(origin);
  const opening = typeof target === 'number' && route.name !== 'show';
  const closing = typeof target !== 'number' && route.name === 'show';
  const backTab = showOrigin(route);
  if (!(opening || closing) || reduceMotion() || !document.startViewTransition) {
    if (opening) returnTab = backTab;
    window.location.hash = hash;
    return;
  }
  if (transition) transition.skipTransition();
  const id = opening ? target : route.id;
  const preload = opening ? [showPage(id), feedMatches(id)] : [];
  const superseded = () => {
    if (navigation === next && window.location.hash === origin) return false;
    const stillNeeded = window.location.hash === hash || (navigation !== next && navigation.hash === hash);
    if (!stillNeeded) preload.filter(r => !prefetched.includes(r)).forEach(dropUnused);
    return true;
  };
  if (opening) {
    const pending = preload.filter(r => r.data === null).map(r => r.inflight || r.load());
    if (pending.length) await Promise.race([Promise.all(pending), new Promise(done => setTimeout(done, 400))]);
    if (superseded()) return;
    await decoded(document.querySelector('.content'));
    if (superseded()) return;
  }
  const kind = opening ? 'open' : 'close';
  const root = document.documentElement;
  const toGrid = closing && target === 'shows';
  const from = opening || toGrid ? visible(document.querySelector(opening ? CARD_POSTER(id) : `.show-poster [data-poster-id="${id}"]`)) : null;
  let to = null;
  const scroller = document.querySelector('.content');
  if (from) {
    from.style.viewTransitionName = POSTER_NAME;
    shape(from, 'from');
  }
  root.classList.add(`vt-${kind}`);
  const current = document.startViewTransition(async () => {
    if (from) from.style.viewTransitionName = '';
    if (superseded()) return;
    if (opening) {
      returnTab = backTab;
      returnScroll = scroller.scrollTop;
    }
    window.location.hash = hash;
    if (toGrid) {
      await appear(() => document.querySelector(CARD_POSTER(id)));
      scroller.scrollTop = returnScroll;
    }
    to = from ? await appear(() => visible(document.querySelector(opening ? `.show-poster [data-poster-id="${id}"]` : CARD_POSTER(id)))) : null;
    if (to) {
      await decoded(to, opening ? 200 : 60, true);
      to.style.viewTransitionName = POSTER_NAME;
      shape(to, 'to');
    } else await appear(() => document.querySelector('.content > *'), 120);
  });
  current.ready.catch(() => {});
  current.updateCallbackDone.catch(() => {});
  transition = current;
  // The page has no key handler until it has drawn, so Escape is listened for here while it opens.
  const onKey = (e) => { if (e.key === 'Escape' && navigation === next) go(backTab); };
  if (opening) window.addEventListener('keydown', onKey);
  current.finished.catch(() => {}).then(() => {
    window.removeEventListener('keydown', onKey);
    root.classList.remove(`vt-${kind}`);
    if (transition !== current) return;
    transition = null;
    if (from) from.style.viewTransitionName = '';
    if (to) to.style.viewTransitionName = '';
    ['--vt-r-from', '--vt-r-to', '--vt-s-from', '--vt-s-to'].forEach(v => root.style.removeProperty(v));
  });
}

// The click handler of a link to a show: a click that asks for a new tab or window is left to the browser.
export const openShow = (id) => (e) => {
  if (e.ctrlKey || e.metaKey || e.shiftKey || e.altKey) return;
  e.preventDefault();
  go(id);
};

function showOrigin(route) {
  return ['history', 'feeds', 'calendar'].includes(route.name) ? route.name : 'shows';
}

export function useRoute() {
  const [route, setRoute] = useState(() => parseHash());
  useEffect(() => {
    // Ordinary links and browser history bypass go(), including links from Downloads.
    const fn = (event) => {
      const next = parseHash(new URL(event.newURL).hash);
      const previous = parseHash(new URL(event.oldURL).hash);
      if (next.name === 'show' && previous.name !== 'show') returnTab = showOrigin(previous);
      setRoute(next);
    };
    window.addEventListener('hashchange', fn);
    return () => window.removeEventListener('hashchange', fn);
  }, []);
  return route;
}

// Wake at the next displayed time boundary, only while visible.
export function useNow(step = 1000, until = Infinity) {
  const [now, setNow] = useState(Date.now);
  useEffect(() => {
    let timer;
    function update() {
      clearTimeout(timer);
      if (document.hidden) return;
      const at = Date.now();
      setNow(held => Math.floor(held / step) === Math.floor(at / step) && (held < until) === (at < until) ? held : at);
      if (at < until) timer = setTimeout(update, Math.min(step - at % step, until - at));
    }
    document.addEventListener('visibilitychange', update);
    update();
    return () => {
      clearTimeout(timer);
      document.removeEventListener('visibilitychange', update);
    };
  }, [step, until]);
  return now;
}
