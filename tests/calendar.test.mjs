import assert from 'node:assert/strict';
import test from 'node:test';

globalThis.window = Object.assign(new EventTarget(), { matchMedia: () => new EventTarget() });
globalThis.document = new EventTarget();
globalThis.localStorage = { getItem: () => null };
const { buildWeek } = await import('../kisetsu/web/static/js/views/Calendar.js');

test('calendar keeps real gaps, sorts shared slots and only predicts after the last known airing', () => {
  const local = (day, hour = 12) => new Date(2026, 8, day, hour);
  const airing = (episode, day, hour) => ({ episode, at: local(day, hour).toISOString() });
  const first = {
    id: 1, airings: [airing(1, 7), airing(2, 21)], next_airing: airing(2, 21), progress: { total: 3 },
  };
  const second = { id: 2, airings: [airing(5, 21), airing(6, 21, 14)] };
  const monday = offset => buildWeek([first, second], local(21, 13), offset).days[0].slots;
  assert.equal(monday(-1).length, 0);
  const slots = monday(0);
  assert.deepEqual(slots.map(slot => slot.passed), [true, false]);
  assert.deepEqual(slots[0].items.map(item => item.episode), [2, 5]);
  assert.equal(monday(1)[0].items[0].episode, 3);
  assert.equal(monday(2).length, 0);
});
