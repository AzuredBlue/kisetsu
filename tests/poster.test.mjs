import assert from 'node:assert/strict';
import test from 'node:test';

test('poster retries without CORS, then falls back only for the failed cover', async () => {
  globalThis.window = Object.assign(new EventTarget(), { matchMedia: () => new EventTarget() });
  globalThis.document = new EventTarget();
  Object.defineProperty(globalThis, 'localStorage', { value: { getItem: () => null }, configurable: true });
  const { html, render } = await import('../kisetsu/web/static/js/ui.js');
  const { Poster } = await import('../kisetsu/web/static/js/components/ShowSummary.js');
  const root = { childNodes: [] };
  let art;
  function Probe({ cover }) {
    art = Poster({ show: { id: 1, title: 'Winter', cover }, dim: false }).props.children;
    return null;
  }
  render(html`<${Probe} cover="old.jpg" />`, root);
  assert.equal(art.props.crossorigin, 'anonymous');
  art.props.onError();
  await Promise.resolve();
  assert.equal(art.props.crossorigin, undefined);
  art.props.onError();
  await Promise.resolve();
  assert.equal(art.type, 'div');
  render(html`<${Probe} cover="new.jpg" />`, root);
  assert.equal(art.props.src, 'new.jpg');
  assert.equal(art.props.crossorigin, 'anonymous');
  render(null, root);
});
