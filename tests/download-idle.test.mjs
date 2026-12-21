import assert from 'node:assert/strict';
import test from 'node:test';

test('downloads stop polling while hidden and after completion', async t => {
  t.mock.timers.enable({ apis: ['Date', 'setTimeout'], now: 10000 });
  globalThis.window = new EventTarget();
  globalThis.document = Object.assign(new EventTarget(), { hidden: false, hasFocus: () => true });
  globalThis.EventSource = class { close() {} };
  let reads = 0;
  let state = 'downloading';
  globalThis.fetch = async () => {
    reads++;
    return { ok: true, headers: new Headers(), json: async () => ({ items: [{ state, progress: 0.5, eta: 30 }] }) };
  };
  const { connect } = await import('../kisetsu/web/static/js/store.js');
  const { downloads } = await import('../kisetsu/web/static/js/data.js');
  connect();
  downloads.users = 1;
  await downloads.load();
  t.mock.timers.tick(2000);
  await downloads.inflight;
  assert.equal(reads, 2);
  document.hidden = true;
  document.dispatchEvent(new Event('visibilitychange'));
  t.mock.timers.tick(10000);
  assert.equal(reads, 2);
  state = 'done';
  document.hidden = false;
  document.dispatchEvent(new Event('visibilitychange'));
  await downloads.inflight;
  assert.equal(reads, 3);
  t.mock.timers.tick(60000);
  assert.equal(reads, 3);
});

test('a failed download read retries after ten seconds and stops when idle', async t => {
  globalThis.window = new EventTarget();
  globalThis.document = Object.assign(new EventTarget(), { hidden: false, hasFocus: () => true });
  t.mock.timers.enable({ apis: ['Date', 'setTimeout'], now: 10000 });
  const { downloads } = await import('../kisetsu/web/static/js/data.js');
  let reads = 0;
  globalThis.fetch = async () => {
    if (++reads === 1) throw new Error('offline');
    return { ok: true, headers: new Headers(), json: async () => ({ items: [] }) };
  };
  downloads.users = 1;
  await downloads.load();
  assert.ok(downloads.error);
  t.mock.timers.tick(9999);
  assert.equal(reads, 1);
  t.mock.timers.tick(1);
  await downloads.inflight;
  assert.equal(downloads.error, null);
  t.mock.timers.tick(60000);
  assert.equal(reads, 2);
});
