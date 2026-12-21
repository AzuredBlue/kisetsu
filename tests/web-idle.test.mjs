import assert from 'node:assert/strict';
import test from 'node:test';

// Use a deterministic clock and a stand-in for the browser's event stream.
test('short tab switches coalesce updates, long absences release unused data and reconnect', async t => {
  t.mock.timers.enable({ apis: ['Date', 'setTimeout'], now: 10000 });
  globalThis.window = new EventTarget();
  globalThis.document = Object.assign(new EventTarget(), { hidden: false });
  const visibility = hidden => {
    document.hidden = hidden;
    document.dispatchEvent(new Event('visibilitychange'));
  };
  const streams = [];
  globalThis.EventSource = class {
    constructor() { streams.push(this); }
    close() { this.closed = true; }
    send(changed) { this.onmessage({ data: JSON.stringify({ changed }) }); }
  };
  const reads = [];
  globalThis.fetch = async path => {
    reads.push(path);
    return { ok: true, headers: new Headers(), json: async () => ({ path }) };
  };
  const { connect, resource } = await import('../kisetsu/web/static/js/store.js');
  const current = resource('/current', ['shows']);
  const unused = resource('/unused', ['history']);
  current.users = 1;
  unused.data = { old: true };
  connect();
  streams[0].onopen();
  streams[0].send(['*']);
  await current.inflight;
  visibility(true);
  streams[0].send(['shows']);
  streams[0].send(['shows']);
  t.mock.timers.tick(5000);
  assert.deepEqual(reads, ['/current']);
  visibility(false);
  await current.inflight;
  assert.deepEqual(reads, ['/current', '/current']);
  t.mock.timers.tick(30000);
  assert.equal(streams[0].closed, undefined);
  visibility(true);
  t.mock.timers.tick(30000);
  assert.equal(streams[0].closed, true);
  assert.equal(unused.data, null);
  assert.equal(current.data.path, '/current');
  visibility(false);
  assert.equal(streams.length, 2);
  streams[1].onopen();
  streams[1].send(['*']);
  await current.inflight;
  assert.deepEqual(reads, ['/current', '/current', '/current']);
});
