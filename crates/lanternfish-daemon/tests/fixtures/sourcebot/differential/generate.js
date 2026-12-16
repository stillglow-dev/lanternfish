// Development-time generator of the differential fixture (not part of the
// build; see README.md in this directory). Usage:
//
//   node generate.js <path to micromatch 4.0.8 package> > differential.tsv
//
// It enumerates patterns of the importer's accepted grammar (and a seeded
// sample of refused ones), crosses them with a fixed list of candidate
// names, and records for each (pattern, name) whether
// micromatch.isMatch(name, [pattern]) is true, with no options: the call
// Sourcebot v5.1.16 makes for exclusion lists and revision filters.
// Round 6: also whole lists (isMatch(name, list)), a quarter of them with
// an empty entry first, in the middle or last, and the empty pattern
// alone; a list on which isMatch throws is an `error` row.
'use strict';

const mmPath = process.argv[2];
if (!mmPath) {
  console.error('usage: node generate.js <micromatch package dir>');
  process.exit(2);
}
const mm = require(mmPath);
const mmVersion = require(require('path').join(mmPath, 'package.json')).version;
if (mmVersion !== '4.0.8') {
  console.error(`micromatch ${mmVersion}; the fixture is defined for 4.0.8`);
  process.exit(2);
}

// ---- candidate names ---------------------------------------------------
// Repository names: every source-string shape of every host kind (1 to 4
// segments; Bitbucket Cloud's workspace/KEY/slug is a 3-segment name),
// with dot-leading segments, letter-case variants and `.git` suffixes.
const S1 = ['a', 'b', 'x', 'A', 'X', 'ab', 'ba', '.a', '.github', 'a.b', 'x.git', 'a-b', 'K', 'KEY', '1'];
const L3 = [['a', 'A', 'x', '.a'], ['K', 'a', '.a', 'A', 'x'], ['a', '.a', 'x', 'ab', 'A']];
const L4 = [['a', 'x'], ['a', '.a'], ['a', 'x'], ['a', '.a', 'b']];
function product(lists) {
  return lists.reduce((acc, l) => acc.flatMap((p) => l.map((s) => [...p, s])), [[]]).map((v) => v.join('/'));
}
// Round 7 (review 6): names the shapes above leave out: non-ASCII (one
// and two UTF-16 units, precomposed and combining), long segments, and
// spaces (Azure DevOps project names may hold them).
const LONG = 'a'.repeat(120);
const ODD = ['\u00e9', 'a/\u00e9', 'caf\u00e9/x', '\u65e5\u672c/a', 'a/\u{1d49c}', 'a/e\u0301', '\u00c9/a',
  LONG, `a/${LONG}`, `${LONG}/x`, `a/b${LONG}`, 'a b', 'a/a b', 'x/my repo', ' a/x', 'a/x '];
const repoNames = [...S1, ...product([S1, S1]), ...product(L3), ...product(L4), ...ODD];

// Ref short names (valid git ref components: none starts with `.`).
const R1 = ['main', 'v1', 'v1.2', 'release', 'a', 'x', 'feat-1', 'tags', 'heads', 'V1'];
const REF_ODD = ['\u00e9', 'release/\u00e9', 'v\u{1d49c}', 'release/' + 'x'.repeat(120), 'v' + '1'.repeat(150)];
const refNames = [...R1, ...product([R1, R1]), ...product([['release', 'a', 'tags'], ['v1', 'a', 'x'], ['x', 'v1']]), ...REF_ODD];

// ---- patterns ----------------------------------------------------------
// Systematic part: segments built from a small token alphabet, then
// patterns of 1 to 4 segments from progressively smaller segment sets.
function segsFrom(tokens, max) {
  const out = new Set(tokens);
  if (max >= 2) for (const a of tokens) for (const b of tokens) if (!(a === '*' && b === '*')) out.add(a + b);
  return [...out];
}
function patternsFrom(segSets) {
  const out = [];
  for (const sets of segSets) out.push(...product(sets));
  return out;
}

function systematic(lit, wild) {
  const tok = [...lit, ...wild];
  const seg1 = [...segsFrom(tok, 2), '**'];
  const seg2 = [...segsFrom([...lit.slice(0, 4), ...wild], 1), ...lit.slice(0, 2).flatMap((l) => [l + '*', '*' + l]), '**'];
  const seg3 = [lit[0], lit[1], '*', '?', '**', lit[0] + '*', '*' + lit[1], '[' + lit[0] + ']'];
  const seg4 = [lit[0], '*', '**', '.' + lit[0], '?'];
  return patternsFrom([[seg1], [seg2, seg2], [seg3, seg3, seg3], [seg4, seg4, seg4, seg4]]);
}

// Seeded random part: larger patterns from the full alphabet, including
// constructs the grammar refuses (braces, negation, extglobs, ranges).
let seed = 20261203;
function rnd(n) {
  seed = (Math.imul(seed, 1103515245) + 12345) & 0x7fffffff;
  return (seed >>> 16) % n;
}
function random(lit, extra, count) {
  const tok = [...lit, '*', '?', '[ab]', '[.a]', '[A-Z]', '[0-9]', ...extra];
  const out = new Set();
  while (out.size < count) {
    const n = 1 + rnd(4);
    const segs = [];
    for (let i = 0; i < n; i++) {
      if (rnd(5) === 0) {
        segs.push('**');
        continue;
      }
      let s = '';
      const k = 1 + rnd(3);
      for (let j = 0; j < k; j++) s += tok[rnd(tok.length)];
      segs.push(s);
    }
    out.add(segs.join('/'));
  }
  return [...out];
}
const REFUSED = ['{a,b}', '{*,x}', '{x,**}', '{1..3}', '!(a)', '@(a)', '(a|b)', '\\a', ',', '{a}', '[!a]', '[^a]'];

const repoLit = ['a', 'A', '.a', 'x', 'K', 'b', '.', '-', 'git'];
const repoPatterns = [
  ...new Set([...systematic(repoLit, ['*', '?', '[ab]', '[.a]']), ...random(repoLit, [], 5000), ...random(repoLit, REFUSED, 1500)]),
];
const refLit = ['v', 'main', 'release', 'a', 'x', '1', '.', '-', 'tags'];
const refPatterns = [
  ...new Set([...systematic(refLit, ['*', '?', '[0-9]']), ...random(refLit, [], 2000), ...random(refLit, REFUSED, 800)]),
];

// Lists (round 6): two or three entries drawn from the patterns above
// (accepted and refused alike); every fourth list gets an empty entry,
// cycling first, middle and last. Drawn after every pattern above, so the
// single-pattern rows do not move.
function lists(pool, count) {
  const out = [];
  for (let i = 0; i < count; i++) {
    const n = 2 + rnd(2);
    const l = [];
    for (let j = 0; j < n; j++) l.push(pool[rnd(pool.length)]);
    if (i % 4 === 0) l.splice([0, 1, n][(i / 4) % 3], 0, '');
    out.push(l);
  }
  return out;
}
const repoLists = lists(repoPatterns, 1500);
const refLists = lists(refPatterns, 600);

// ---- output --------------------------------------------------------------
// Header lines start with `#`. Row: kind TAB pattern TAB result, where
// result is the matched-name bitmask over that kind's name list (name i is
// bit i: hex digit i/4 from the left, value 8 >> (i % 4)), or `error`
// when isMatch threw.
function mask(list, names) {
  const bits = new Array(Math.ceil(names.length / 4)).fill(0);
  for (let i = 0; i < names.length; i++) {
    if (mm.isMatch(names[i], list)) bits[i >> 2] |= 8 >> (i & 3);
  }
  return bits.map((b) => b.toString(16)).join('');
}
function result(list, names) {
  try {
    return mask(list, names);
  } catch (e) {
    return 'error';
  }
}
const lines = [];
lines.push('# Differential fixture: micromatch 4.0.8 isMatch(name, list), no options (Sourcebot v5.1.16).');
lines.push('# Generated by generate.js in this directory; see README.md. Do not edit by hand.');
lines.push(`#names\trepo\t${repoNames.join('\t')}`);
lines.push(`#names\tref\t${refNames.join('\t')}`);
for (const [kind, pats, names] of [['repo', [...repoPatterns, ''], repoNames], ['ref', [...refPatterns, ''], refNames]]) {
  for (const p of pats) {
    if (p.includes('\t') || p.includes('\n')) continue;
    lines.push(`${kind}\t${p}\t${result([p], names)}`);
  }
}
// List rows: kind TAB the list as JSON TAB result.
for (const [kind, ls, names] of [['repolist', repoLists, repoNames], ['reflist', refLists, refNames]]) {
  for (const l of ls) lines.push(`${kind}\t${JSON.stringify(l)}\t${result(l, names)}`);
}
process.stdout.write(lines.join('\n') + '\n');
console.error(`repo names ${repoNames.length}, ref names ${refNames.length}, repo patterns ${repoPatterns.length} (+ ""), ref patterns ${refPatterns.length} (+ ""), repo lists ${repoLists.length}, ref lists ${refLists.length}`);
