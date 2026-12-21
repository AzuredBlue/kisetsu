// Server data lives here. A resource is fetched when a view first uses it and again whenever the
// server says (over the event stream) that its topic changed. Only the downloads under way are polled (data.js).
import { useLayoutEffect, useState } from './ui.js';
import { apiAnswer, earlyAt } from './api.js';

// Components that show the connection state; each resource keeps its own listeners.
const connectionListeners = new Set();
let connection = { online: true };
// A resource the stream marks stale this soon after its last fetch waits out the rest, so a run of changes costs one fetch.
const MIN_REFETCH_MS = 1000;

// What happened while the page was hidden is fetched as soon as it is shown again, so a change within this long of that is old news.
const CATCH_UP_MS = 3000;
let shownAt = -Infinity;
export const catchingUp = () => document.hidden || performance.now() - shownAt < CATCH_UP_MS;

export class Resource {
  // `topics` are the stream topics that make the data stale; a function gives them for a keyed resource.
  constructor(path, topics) {
    this.path = path;
    this.topics = topics;
    this.data = null;
    this.at = 0;
    this.stale = true;
    this.users = 0;
    this.inflight = null;
    this.again = false;
    this.started = 0;
    this.state = null;
    this.timer = null;
    this.listeners = new Set();
  }

  notify() { this.listeners.forEach(fn => fn()); }

  // What a fetch asks for, and how its answer becomes the data: a resource that fetches only what is new overrides both.
  url() { return this.path; }
  take(answer) { return answer; }

  async load() {
    if (this.inflight) { this.again = true; return this.inflight; }
    this.stale = false;
    // An answer the page asked for before the scripts ran holds the data of that moment.
    this.started = earlyAt(this.url()) ?? Date.now();
    this.state = null;
    this.inflight = apiAnswer(this.url())
      .then(({ data, state }) => { this.data = this.take(data); this.state = state; this.at = Date.now(); this.error = null; })
      .catch((err) => { this.error = err; this.stale = true; })
      .finally(() => {
        this.inflight = null;
        this.notify();
        if (this.again) { this.again = false; this.invalidate(); }
      });
    return this.inflight;
  }

  invalidate() {
    this.stale = true;
    this.refresh();
  }

  // Refetch unless the data, or the answer on its way, was made in this state of the server.
  invalidateUnless(state) {
    if (this.inflight) this.inflight.then(() => { if (this.state !== state) this.invalidate(); });
    else if (this.state !== state) this.invalidate();
  }

  // Refetch stale data that is in use: not while the page is hidden (it is refetched once shown), and at most once per MIN_REFETCH_MS.
  refresh() {
    if (!this.stale || this.users === 0 || document.hidden || this.timer) return;
    const wait = this.started + MIN_REFETCH_MS - Date.now();
    if (wait <= 0) { this.load(); return; }
    this.timer = setTimeout(() => { this.timer = null; this.refresh(); }, wait);
  }
}

const resources = new Set();
const keyed = new Map();

export function resource(path, topics, Kind = Resource) {
  const r = new Kind(path, topics);
  resources.add(r);
  return r;
}

// One resource per key (a show's id, say); dropped from the cache when nobody uses it any more.
export function keyedResource(path, topics) {
  const key = path;
  let r = keyed.get(key);
  if (!r) {
    r = new Resource(path, topics);
    keyed.set(key, r);
    resources.add(r);
  }
  return r;
}

export function dropUnused(r) {
  if (r.users === 0 && keyed.get(r.path) === r) { keyed.delete(r.path); resources.delete(r); }
}

function notifyConnection() { connectionListeners.forEach(fn => fn()); }

export function useResource(r) {
  const [, rerender] = useState(0);
  useLayoutEffect(() => {
    const fn = () => rerender(n => n + 1);
    r.listeners.add(fn);
    r.users += 1;
    if (r.stale && !document.hidden) r.load();
    return () => {
      r.listeners.delete(fn);
      r.users -= 1;
      dropUnused(r);
    };
  }, [r]);
  return { data: r.data, at: r.at, loading: r.data === null && !r.error, error: r.error || null, reload: () => r.load() };
}

export function useConnection() {
  const [, rerender] = useState(0);
  useLayoutEffect(() => {
    const fn = () => rerender(n => n + 1);
    connectionListeners.add(fn);
    return () => connectionListeners.delete(fn);
  }, []);
  return connection;
}

function matches(r, topics) {
  if (topics.includes('*')) return true;
  const mine = typeof r.topics === 'function' ? r.topics() : r.topics;
  return mine.some(t => topics.includes(t));
}

// `since`: only data fetched before then is stale. `state`: nor is data the server answered in that state.
export function invalidate(topics, since = Infinity, state = undefined) {
  resources.forEach(r => {
    if (r.started >= since || !matches(r, topics)) return;
    if (state) r.invalidateUnless(state); else r.invalidate();
  });
}

// Opens the event stream. The server sends "*" and its state first on every (re)connect, which refetches whatever is
// in use, was fetched before the stream opened and was answered in another state. The rest already holds every change
// the stream has not told of yet, so neither a page that has just loaded nor one shown again fetches it twice.
export function connect() {
  let source = document.hidden ? null : openStream();
  let idle;
  document.addEventListener('visibilitychange', () => {
    clearTimeout(idle);
    if (document.hidden) {
      // Brief tab switches keep topic-specific updates. Longer absences free the server stream.
      idle = setTimeout(() => {
        source?.close();
        source = null;
        // A reconnect invalidates these anyway. Keep mounted views and drafts intact.
        for (const r of resources) {
          if (r.users || r.inflight) continue;
          r.data = null;
          r.error = null;
          r.stale = true;
        }
      }, 30000);
      return;
    }
    shownAt = performance.now();
    // The first message on reconnect invalidates everything missed while away.
    if (!source) source = openStream();
    resources.forEach(r => r.refresh());
  });
}

function openStream() {
  const source = new EventSource('/api/stream');
  let opened = null;
  source.onopen = () => { opened = Date.now(); };
  source.onmessage = (event) => {
    let message;
    try { message = JSON.parse(event.data); } catch (err) { return; }
    if (!connection.online) { connection = { online: true }; notifyConnection(); }
    invalidate(message.changed || ['*'], opened === null ? Infinity : opened, message.state);
    opened = null;
  };
  source.onerror = () => {
    if (connection.online) { connection = { online: false }; notifyConnection(); }
  };
  return source;
}
