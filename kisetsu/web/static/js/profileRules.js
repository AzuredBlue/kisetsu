const savedTerms = (value) => value.split(',').filter(term => term.trim()).join(',').trim();

// Keep preview and save compatible with servers predating the optional any-of filter.
export function savedRule({ feed, release_group, trusted, include, include_any = '', exclude }) {
  const rule = { feed, release_group: savedTerms(release_group), trusted, include: savedTerms(include), exclude: savedTerms(exclude) };
  const any = savedTerms(include_any);
  if (any) rule.include_any = any;
  return rule;
}

// Count coverage before narrowing to one show, search term or verdict.
export function showCoverage(shows, rows, feed) {
  const counts = new Map(shows.map(([id, name]) => [id, { id, name, total: 0, matched: 0 }]));
  for (const row of rows) {
    if (feed && row.feed !== feed) continue;
    for (const id of row.show_ids) {
      const show = counts.get(id);
      if (!show) continue;
      show.total++;
      if (row.rank !== null) show.matched++;
    }
  }
  return [...counts.values()].sort((a, b) => a.name.localeCompare(b.name));
}

// Count the same listings the user is searching, before selecting a verdict.
export function previewResults(rows, ruleCount, { listOnly, feed, query, filter, showId }) {
  const needle = query.trim().toLowerCase();
  const counts = Array(ruleCount).fill(0);
  const shown = [];
  let total = 0;
  let matched = 0;
  for (const row of rows) {
    if (listOnly && !row.on_list) continue;
    if (showId && !row.show_ids.includes(showId)) continue;
    if (feed && row.feed !== feed) continue;
    if (needle && !row.title.toLowerCase().includes(needle) && !row.group?.toLowerCase().includes(needle)) continue;
    total++;
    if (row.rank !== null) {
      counts[row.rank]++;
      matched++;
    }
    if (filter === 'all' || (filter === 'matched' ? row.rank !== null : filter === String(row.rank))) shown.push(row);
  }
  return { counts, matched, total, shown };
}

// These are advisory. A locked show still evaluates its own rule in isolation.
export function ruleWarnings(rules) {
  const warnings = [];
  const terms = value => (value || '').split(',').map(s => s.trim()).filter(Boolean);
  const broad = new Map();
  rules.forEach((rule, index) => {
    const number = index + 1;
    const required = terms(rule.include);
    const alternatives = terms(rule.include_any);
    const excluded = terms(rule.exclude).map(s => s.toLowerCase());
    const blocked = term => excluded.some(fragment => term.toLowerCase().includes(fragment));
    const conflict = required.find(blocked);
    if (conflict) {
      warnings.push(`Rule ${number} requires “${conflict}” but excludes part or all of it.`);
    } else if (alternatives.length && alternatives.every(blocked)) {
      warnings.push(`Rule ${number} excludes every option in “Title has any of”.`);
    }
    const earlier = broad.get(rule.feed) || broad.get(0);
    if (earlier) {
      warnings.push(`Rule ${earlier} checks every listing that could reach rule ${number}. Only shows already locked to rule ${number} can use it.`);
    } else if (!terms(rule.release_group).length && !required.length && !alternatives.length && !excluded.length) {
      // A failed trust check stops evaluation too.
      broad.set(rule.feed, number);
    }
  });
  return warnings;
}
