import assert from 'node:assert/strict';
import test from 'node:test';
import { setImmediate } from 'node:timers/promises';

globalThis.window = Object.assign(new EventTarget(), { matchMedia: () => new EventTarget() });
globalThis.document = new EventTarget();
globalThis.localStorage = { getItem: () => null };
const { html, render } = await import('../kisetsu/web/static/js/ui.js');
const { useFirstDownloads } = await import('../kisetsu/web/static/js/components/FirstDownloads.js');

test('only a successful final review can enable the first downloads', async () => {
  const requests = [];
  globalThis.fetch = () => new Promise(resolve => requests.push(resolve));
  let review;
  function Probe({ done }) {
    review = useFirstDownloads({ searched: 1, done });
    return null;
  }
  const root = { childNodes: [] };
  const paint = done => {
    render(html`<${Probe} done=${done} />`, root);
    render(html`<${Probe} done=${done} />`, root);
  };
  paint(false);
  requests.shift()({ ok: true, json: async () => ({ shows: [1] }) });
  await setImmediate();
  assert.deepEqual(review.shows, [1]);
  paint(true);
  assert.ok(!review.shows);
  requests.shift()({ ok: true, json: async () => { throw new SyntaxError('invalid JSON'); } });
  await setImmediate();
  assert.ok(!review.shows);
  assert.match(review.error.message, /invalid JSON/);
  review.reload();
  await setImmediate();
  paint(true);
  requests.shift()({ ok: true, json: async () => ({ shows: [1, 2] }) });
  await setImmediate();
  assert.deepEqual(review.shows, [1, 2]);
  assert.ok(!review.error);
  render(null, root);
});
