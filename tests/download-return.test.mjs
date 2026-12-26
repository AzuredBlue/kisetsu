import assert from 'node:assert/strict';
import test from 'node:test';

globalThis.window = new EventTarget();
globalThis.document = new EventTarget();
const { completionMessage } = await import('../kisetsu/web/static/js/downloads.js');

test('return notice groups episodes and counts additional releases', () => {
  const batch = { show_id: 1, show: 'Winter', title: 'Batch', kind: 'done' };
  const rows = [{ ...batch, id: 5, episode: 3 }, { ...batch, id: 4, episode: 2 }, { ...batch, id: 3, episode: 1, title: 'Other' }];
  assert.equal(completionMessage(rows, [5, 3]), 'Downloaded Winter · Ep 2–3 +1 more');
  for (const change of [{ feed: 'other' }, { at: 'another day' }]) {
    assert.equal(completionMessage([rows[0], { ...rows[1], ...change }], [5]), 'Downloaded Winter · Ep 3');
  }
  assert.equal(completionMessage([], [5]), '1 download ready');
});

test('the same batch, reloads and live completions do not replay the notice', async () => {
  const { downloads } = await import('../kisetsu/web/static/js/data.js');
  let scheduled = 0;
  let stored = null;
  globalThis.localStorage = { getItem: () => stored, setItem: (_, id) => { stored = String(id); } };
  globalThis.requestAnimationFrame = () => { scheduled++; };
  downloads.data = { items: [], unseen_completed: [5, 3] };
  downloads.notify();
  assert.equal(scheduled, 1);
  downloads.data = { ...downloads.data };
  downloads.notify();
  await import('../kisetsu/web/static/js/downloads.js?reload');
  downloads.notify();
  downloads.data = { items: [], unseen_completed: [6, 5, 3] };
  downloads.notify();
  assert.equal(scheduled, 1);
  assert.equal(stored, '6');
});
