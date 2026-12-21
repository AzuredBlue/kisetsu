import assert from 'node:assert/strict';
import test from 'node:test';
import { previewResults, ruleWarnings, savedRule, showCoverage } from '../kisetsu/web/static/js/profileRules.js';

const rows = [
  { title: 'Show HEVC', feed: 1, on_list: true, rank: 0 },
  { title: 'Show x265', feed: 1, on_list: true, rank: 1 },
  { title: 'Show AVC', feed: 1, on_list: true, rank: null },
  { title: 'Show HEVC', feed: 2, on_list: true, rank: 0 },
  { title: 'Other', feed: 1, on_list: false, rank: 1 },
];

test('preview counts follow feed, list and search before filtering by verdict', () => {
  const options = { listOnly: true, feed: 1, query: ' SHOW ', filter: 'matched' };
  const result = previewResults(rows, 2, options);
  assert.deepEqual(result, { total: 3, matched: 2, counts: [1, 1], shown: rows.slice(0, 2) });
  for (const [filter, index] of [['0', 0], ['1', 1], ['null', 2]]) {
    assert.deepEqual(previewResults(rows, 2, { ...options, filter }).shown, [rows[index]]);
  }
  assert.equal(previewResults(rows, 2, { ...options, query: '', feed: 0 }).total, 4);
  assert.deepEqual(previewResults(rows, 2, { ...options, query: 'hevc', feed: 0 }).counts, [2, 0]);
  assert.deepEqual(previewResults(rows, 2, { ...options, query: '', feed: 0, listOnly: false, filter: 'all' }).shown, rows);
});

test('editor warns about contradictory fragments and unreachable rules on the same feed', () => {
  const rule = { feed: 1, trusted: true };
  assert.deepEqual(ruleWarnings([rule, { feed: 2 }, { feed: 0 }]), []);
  assert.match(ruleWarnings([rule, { feed: 1, include: 'WEB' }])[0], /Rule 1.*rule 2/);
  assert.match(ruleWarnings([{ feed: 0 }, rule])[0], /Rule 1.*rule 2/);
  assert.match(ruleWarnings([{ include: 'WEB-DL', exclude: 'web' }])[0], /WEB-DL/);
  assert.match(ruleWarnings([{ include_any: 'HEVC, x265', exclude: 'hevc, 265' }])[0], /every option/);
  assert.deepEqual(ruleWarnings([{ include_any: 'HEVC, x265', exclude: 'hevc' }, rule]), []);
});

test('preview and save omit an empty optional filter and keep entered alternatives', () => {
  const rule = { feed: 7, release_group: 'SubsPlease', trusted: false, include: '', exclude: '' };
  for (const include_any of [undefined, '', ' , ,']) {
    assert.deepEqual(savedRule({ ...rule, include_any }), rule);
  }
  assert.deepEqual(savedRule({ ...rule, include_any: 'HEVC,x265,' }), { ...rule, include_any: 'HEVC,x265' });
});

test('preview distinguishes absent shows from rejected releases and filters by show identity', () => {
  const shows = [[1, 'Season one'], [2, 'Season two'], [3, 'Upcoming']];
  const releases = [
    { ...rows[0], show_ids: [1] },
    { ...rows[2], show_ids: [1, 2] },
    { ...rows[3], show_ids: [2] },
  ];
  assert.deepEqual(showCoverage(shows, releases, 1), [
    { id: 1, name: 'Season one', total: 2, matched: 1 },
    { id: 2, name: 'Season two', total: 1, matched: 0 },
    { id: 3, name: 'Upcoming', total: 0, matched: 0 },
  ]);
  assert.equal(showCoverage(shows, releases, 0)[1].matched, 1);
  const options = { listOnly: true, feed: 1, showId: 2, query: '', filter: 'all' };
  assert.deepEqual(previewResults(releases, 2, options).shown, [releases[1]]);
});

test('a broad uploader search covers a later rule with additional exclusions', () => {
  const broad = { feed: 0, release_group: 'Team, TeamRaws', include: 'NF', exclude: 'REPACK' };
  const narrow = { feed: 7, release_group: 'team', include: 'nf', exclude: 'REPACK, Dual-Audio' };
  assert.match(ruleWarnings([broad, narrow])[0], /Rule 1.*rule 2/);
  assert.deepEqual(ruleWarnings([narrow, broad]), []);
  assert.deepEqual(ruleWarnings([broad, { ...narrow, release_group: 'Other' }]), []);
});
