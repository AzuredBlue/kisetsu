import assert from 'node:assert/strict';
import test from 'node:test';

test('show links return to the page that opened them, including browser navigation', async () => {
  globalThis.window = Object.assign(new EventTarget(), { location: { hash: '#history' } });
  globalThis.document = new EventTarget();
  const { html, render } = await import('../kisetsu/web/static/js/ui.js');
  const { useRoute, leaveTarget } = await import('../kisetsu/web/static/js/router.js');
  const root = { childNodes: [] };
  let route;
  function Probe() {
    route = useRoute();
    return null;
  }
  render(html`<${Probe} />`, root);
  // Flush the passive subscription before sending a hash change.
  render(html`<${Probe} />`, root);
  const visit = async hash => {
    const oldURL = 'http://localhost/' + window.location.hash;
    window.location.hash = hash;
    window.dispatchEvent(Object.assign(new Event('hashchange'), { oldURL, newURL: 'http://localhost/' + hash }));
    await Promise.resolve();
  };
  for (const origin of ['history', 'feeds', 'calendar', 'shows']) {
    await visit('#' + origin);
    await visit('#show/2');
    assert.equal(route.id, 2);
    assert.equal(leaveTarget(), origin);
  }
  render(null, root);
});
