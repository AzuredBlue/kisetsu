import assert from 'node:assert/strict';
import test from 'node:test';

test('a failed History load leaves the unread badge until entries are available', async () => {
  globalThis.window = Object.assign(new EventTarget(), { matchMedia: () => new EventTarget() });
  globalThis.document = new EventTarget();
  Object.defineProperty(globalThis, 'localStorage', { value: { getItem: () => null }, configurable: true });
  const { html, render } = await import('../kisetsu/web/static/js/ui.js');
  const { history, downloads } = await import('../kisetsu/web/static/js/data.js');
  const { History } = await import('../kisetsu/web/static/js/views/History.js');
  Object.assign(downloads, { data: { items: [], unseen: 1 }, stale: false, watch() {} });
  Object.assign(history, { error: new Error('offline'), stale: false });
  const requests = [];
  globalThis.fetch = async (path, options) => {
    requests.push([path, JSON.parse(options.body)]);
    return { ok: true, json: async () => ({}) };
  };
  function Probe() {
    History();
    return null;
  }
  const root = { childNodes: [] };
  const paint = () => render(html`<${Probe} />`, root);
  paint();
  paint();
  assert.deepEqual(requests, []);
  Object.assign(history, { data: [{ id: 8, kind: "done", at: new Date().toISOString() }], error: null });
  paint();
  paint();
  assert.deepEqual(requests, [['/api/history/seen', { id: 8 }]]);
  render(null, root);
});
