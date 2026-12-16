// End-to-end differential through the built binary (development-time; see
// README.md). Usage:
//
//   node e2e.js <micromatch package dir> <lanternfish-daemon binary> <work dir> [fixture]
//
// Every repo pattern and pattern list of the fixture (and a hand list)
// becomes its own connection on each host kind; the binary writes the
// policies and the report; micromatch decides the source side and a port of
// the policy matcher (lanternfish-scm policy.rs: `*` within a segment, `**`
// zero or more segments, ASCII case folding when ignore_case) the
// lanternfish side. A list on which micromatch throws (an empty entry) must
// refuse its connection at that entry; a list the schema rejects (a
// non-string entry) must make the binary exit 1. Exit 1 on any
// disagreement. Branch and tag patterns and lists are run the same way.
'use strict';
const fs = require('fs');
const path = require('path');
const { spawnSync } = require('child_process');
const [mmPath, BIN, WORK, FIX] = process.argv.slice(2);
if (!WORK) {
  console.error('usage: node e2e.js <micromatch dir> <binary> <work dir> [fixture]');
  process.exit(2);
}
const mm = require(mmPath);
const fixture = FIX || path.join(__dirname, 'differential.tsv');

// ---- the policy matcher, ported ----
function matchStar(p, s) {
  let pi = 0, si = 0, star = -1, mark = 0;
  while (si < s.length) {
    if (pi < p.length && p[pi] === '*') { star = pi; mark = si; pi++; }
    else if (pi < p.length && p[pi] === s[si]) { pi++; si++; }
    else if (star >= 0) { pi = star + 1; mark++; si = mark; }
    else return false;
  }
  while (pi < p.length) { if (p[pi] !== '*') return false; pi++; }
  return true;
}
function matchSegs(pat, parts) {
  if (pat.length === 0) return parts.length === 0;
  const [h, ...rest] = pat;
  if (h === '**') { for (let i = 0; i <= parts.length; i++) if (matchSegs(rest, parts.slice(i))) return true; return false; }
  const b = (x) => [...Buffer.from(x)].map((c) => String.fromCharCode(c));
  return parts.length > 0 && matchStar(b(h), b(parts[0])) && matchSegs(rest, parts.slice(1));
}
function policyMatch(glob, p, ic) {
  if (ic) { glob = glob.replace(/[A-Z]/g, (c) => c.toLowerCase()); p = p.replace(/[A-Z]/g, (c) => c.toLowerCase()); }
  return matchSegs(glob.split('/'), p.split('/'));
}

// ---- patterns ----
const HAND = ['acme/*', 'acme/**', '**', '*/*', '**/*', '*/**', '**/x', 'a/{*,x}', 'a/[.]a', 'a/.*', 'a/*/*', 'a/**/x',
  '**/**', 'a/x/**', '*/K/*', 'a/K/x', 'a/[K]/*', 'a/?/*', 'a/**/*', 'a/K*/**', '**/K/**', 'a/**/K/x', '*', 'a', 'x*',
  '?', '[a-c]', 'a/x*', '.a/*', 'a/.github', 'A/x', '**/.a', 'a/**/.a', 'a/{**,x}', '{**,x}', 'platform/{**,x}',
  'acme/{*,x}*', 'a/b/c/d', '*/*/*/*', 'P/x', 'Q*', 'a/x.git', 'a/*.git', 'a/?*', 'a/[ab]*', 'infra/*-old', 'x/*-a'];
const FIXLINES = fs.readFileSync(fixture, 'utf8').split('\n');
function lists(single, multi) {
  const out = [];
  for (const l of FIXLINES) {
    const v = l.split('\t');
    if (v[0] === single) out.push([v[1]]);
    else if (v[0] === multi) out.push(JSON.parse(v[1]));
  }
  return out;
}
const seenRepo = new Set();
const pats = [...HAND.map((p) => [p]), ...lists('repo', 'repolist')].filter((l) => {
  const k = JSON.stringify(l);
  return !seenRepo.has(k) && seenRepo.add(k);
});
function throws(list) {
  try { mm.isMatch('x', list); return false; } catch (e) { return true; }
}

// ---- candidates per kind: [source string, lanternfish path] ----
const VOC = ['a', 'b', 'x', 'ab', '.a', '.github', 'a.b', 'xa', 'a-b', 'a_b', 'x.git', 'K', 'A', 'X', '1', 'ba', 'axb', 'x-old', '.x-old'];
const OWN = ['a', 'b', 'x'];
function cands(kind) {
  const out = [];
  if (kind === 'github' || kind === 'gitea') {
    for (const o of OWN) for (const n of VOC) {
      out.push([`${o}/${n}`, `${o}/${n}`]);
      if (kind === 'github') out.push([`${o.toUpperCase()}/${n}`, `${o}/${n}`]);
    }
  } else if (kind === 'gitlab') {
    for (const o of OWN) for (const n of VOC) { out.push([`${o}/${n}`, `${o}/${n}`]); for (const m of VOC) out.push([`${o}/${n}/${m}`, `${o}/${n}/${m}`]); }
  } else if (kind === 'gerrit') {
    for (const n of VOC) { out.push([n, n]); for (const m of VOC) { out.push([`${n}/${m}`, `${n}/${m}`]); for (const l of ['a', '.a', 'x']) out.push([`${n}/${m}/${l}`, `${n}/${m}/${l}`]); } }
    for (const n of ['{a,b}', 'a{x,y}', '{*,x}', 'a?b', '[a-c]', 'a*b']) { out.push([n, n]); out.push([`a/${n}`, `a/${n}`]); }
  } else if (kind === 'bbc') {
    for (const o of OWN) for (const k of ['K', 'KEY', 'P', 'A', 'X', 'undefined']) for (const n of VOC) {
      out.push([`${o}/${k}/${n}`, `${o}/${n}`]);
      out.push([`${o.toUpperCase()}/${k}/${n}`, `${o}/${n}`]);
    }
  } else if (kind === 'ado') {
    for (const p of ['P', 'Q', 'a', 'x', 'Qa', 'a b', '{a,b}', 'a{x,y}', 'P1']) for (const n of VOC.concat(['{a,b}', 'a{x,y}', 'r s'])) {
      if (p.startsWith('.') || n.startsWith('.')) continue; // never fetched by lanternfish
      out.push([`${p}/${n}`, `${p}/${n}`]);
    }
  }
  return out;
}
function conn(kind, field, list) {
  const p = list;
  switch (kind) {
    case 'github': return [{ type: 'github', token: { env: 'T' }, orgs: OWN, exclude: { repos: p } }, (n) => `[github.${n}]\naccept_wider_listing = true\norgs = { a = 1, b = 2, x = 3 }\n`];
    case 'gitea': return [{ type: 'gitea', url: 'https://gitea.example.test', token: { env: 'T' }, orgs: OWN, exclude: { repos: p } }, (n) => `[gitea.${n}]\naccept_wider_listing = true\n`];
    case 'gitlab': return [{ type: 'gitlab', url: 'https://gitlab.example.test', token: { env: 'T' }, groups: OWN, exclude: { projects: p } }, (n) => `[gitlab.${n}]\naccept_wider_listing = true\n`];
    case 'gerrit': return [{ type: 'gerrit', url: 'https://review.example.test', exclude: { projects: p } }, (n) => `[gerrit.${n}]\naccept_wider_listing = true\nusername = "lf"\n`];
    case 'bbc': return [{ type: 'bitbucket', deploymentType: 'cloud', token: { env: 'T' }, workspaces: OWN, exclude: { repos: p } }, (n) => `[bitbucket.${n}]\naccept_wider_listing = true\n`];
    case 'ado': return [{ type: 'azuredevops', deploymentType: 'cloud', token: { env: 'T' }, orgs: ['contoso'], exclude: field === 'projects' ? { projects: p } : { repos: p } }, (n) => `[azuredevops.${n}]\naccept_wider_listing = true\n`];
  }
}
function spawn(dir, conns, ans) {
  fs.rmSync(dir, { recursive: true, force: true });
  fs.mkdirSync(dir, { recursive: true });
  fs.writeFileSync(path.join(dir, 'in.json'), JSON.stringify({ connections: conns }));
  fs.writeFileSync(path.join(dir, 'ans.toml'), ans);
  return spawnSync(BIN, ['import-sourcebot', '--input', path.join(dir, 'in.json'), '--answers', path.join(dir, 'ans.toml'), '--out', path.join(dir, 'out')], { encoding: 'utf8', maxBuffer: 1 << 28 });
}
function run(dir, conns, ans) {
  const r = spawn(dir, conns, ans);
  if (r.status === 1) throw new Error(`exit 1: ${r.stderr.slice(0, 400)}`);
  return [r, fs.readFileSync(path.join(dir, 'out', 'import-report.md'), 'utf8')];
}

const problems = [];
const stats = { patterns: pats.length, lists: pats.filter((l) => l.length > 1).length, runs: 0, accepted: 0, refused: 0, throwing: 0, dead: 0, pairs: 0, sourceMatches: 0, overNamed: 0 };
const BATCH = 500;
// ONLY=<kind>-<field> or ONLY=refs restricts the run to one part (each part
// then fits a short foreground run); unset runs everything.
const ONLY = process.env.ONLY || '';
for (const [kind, field] of [['github', 'repos'], ['gitea', 'repos'], ['gitlab', 'projects'], ['gerrit', 'projects'], ['bbc', 'repos'], ['ado', 'repos'], ['ado', 'projects']]) {
  if (ONLY && ONLY !== `${kind}-${field}`) continue;
  const cs = cands(kind);
  for (let b = 0; b < pats.length; b += BATCH) {
    const chunk = pats.slice(b, b + BATCH);
    const conns = {}; let ans = '';
    chunk.forEach((p, i) => { const [c, a] = conn(kind, field, p); conns[`c${i}`] = c; ans += a(`c${i}`); });
    const dir = path.join(WORK, `${kind}-${field}-${b}`);
    const [r, report] = run(dir, conns, ans);
    stats.runs++;
    const lines = report.split('\n');
    chunk.forEach((list, i) => {
      const p = JSON.stringify(list);
      const name = `c${i}`;
      const ptrs = list.map((_, j) => `/connections/${name}/exclude/${field}/${j}`);
      const ptr = ptrs[0];
      const item = lines.filter((l) => ptrs.some((q) => l.includes('`' + q + '`')));
      const hostItems = lines.filter((l) => l.includes('`/connections/' + name + '/exclude`'));
      const status = (r.stdout.match(new RegExp(`^${name}: (.*)$`, 'm')) || [])[1];
      const noPolicy = !fs.existsSync(path.join(dir, 'out', 'policy', kind === 'ado' ? `${name}-contoso.toml` : `${name}.toml`));
      if (throws(list)) {
        // The source's sync fails: refused at the empty entry, never dropped.
        stats.throwing++;
        const at = `/connections/${name}/exclude/${field}/${list.indexOf('')}`;
        const named = lines.some((l) => l.includes('`' + at + '`') && l.includes('an empty string in'));
        if (status !== 'refused' || !noPolicy || !named) problems.push(`THROW-NOT-REFUSED ${kind}/${field} ${p}`);
        return;
      }
      if (status === 'refused' && noPolicy) {
        stats.refused++;
        if (!item.length && !hostItems.length) problems.push(`${kind}/${field} ${p}: refused without an item`);
        return;
      }
      stats.accepted++;
      // A dead item speaks for its own entry; only a one-entry list is dead.
      const dead = list.length === 1 && item.some((l) => l.includes('dead pattern'));
      if (dead) stats.dead++;
      const exact = ptrs.every((q) => lines.some((l) => l.includes('`' + q + '`') && l.includes('exclusion translated exactly:')));
      const caseText = item.some((l) => l.includes('except for letter case'));
      const dotText = item.some((l) => l.includes('names starting with a dot'));
      const named = item.some((l) => /possible false negative|definite false negative|false negative:|refused/i.test(l) && !l.includes('exclusion translated exactly'));
      const caseHost = hostItems.some((l) => l.includes('letter case') && ptrs.some((q) => l.includes(q)));
      const dotHost = hostItems.some((l) => l.includes('starts with a dot') && ptrs.some((q) => l.includes(q)));
      const pf = path.join(dir, 'out', 'policy', kind === 'ado' ? `${name}-contoso.toml` : `${name}.toml`);
      const pol = fs.existsSync(pf) ? fs.readFileSync(pf, 'utf8') : '';
      const m = pol.match(/name = "sb-excluded"[\s\S]*?repos = \[(.*?)\][\s\S]*?ignore_case = (true|false)/);
      const globs = m ? [...m[1].matchAll(/"([^"]*)"/g)].map((x) => x[1].replace(/^[^:]*:/, '')) : [];
      const ic = m ? m[2] === 'true' : false;
      if (dead && globs.length) problems.push(`${kind}/${field} ${p}: dead but globs ${globs}`);
      for (const [src, lf] of cs) {
        const srcText = field === 'projects' && kind === 'ado' ? src.split('/')[0] : src;
        const s = mm.isMatch(srcText, list);
        const l = globs.some((g) => policyMatch(g, lf, ic));
        stats.pairs++;
        if (s === true) stats.sourceMatches++;
        if (s === true && dead) problems.push(`DEAD-MATCHES ${kind}/${field} ${p} ${srcText}`);
        if (s === true && !l) problems.push(`WIDEN ${kind}/${field} pattern=${p} source=${srcText} lf=${lf} globs=${JSON.stringify(globs)}`);
        if (s !== true && l) {
          stats.overNamed++;
          if (exact) { problems.push(`SILENT(exact) ${kind}/${field} pattern=${p} source=${srcText} lf=${lf}`); continue; }
          if (named) continue;
          const caseOk = caseText && caseHost && mm.isMatch(srcText, list, { nocase: true });
          const dotOk = dotText && dotHost && lf.split('/').some((x) => x.startsWith('.'));
          if (!caseOk && !dotOk) problems.push(`SILENT ${kind}/${field} pattern=${p} source=${srcText} lf=${lf} item=${item.join(' ').slice(0, 160)}`);
        }
      }
    });
  }
}

// ---- refs ----
const seenRef = new Set();
const refPats = [...['*/**', 'v*/**', 'release-*/**', 'release/**', '**', '*', 'release/*', '**/x', 'a/**/b', '{x,**}', 'release/{x,**}', '{*,x}*/main', '*{*,x}'].map((p) => [p]), ...lists('ref', 'reflist')].filter((l) => {
  const k = JSON.stringify(l);
  return !seenRef.has(k) && seenRef.add(k);
});
const SEGS = ['main', 'release', 'v1', 'v1.2', 'x', 'a', 'b', 'feat', 'release-1', 'v', 'mainx', 'tags', 'heads'];
const refNames = [];
for (const a of SEGS) { refNames.push(a); for (const b of SEGS) { refNames.push(`${a}/${b}`); for (const c of ['x', 'b', 'v1']) refNames.push(`${a}/${b}/${c}`); } }
const rstats = { patterns: refPats.length, lists: refPats.filter((l) => l.length > 1).length, throwing: 0, pairs: 0, sourceMatches: 0 };
for (let b = 0; b < (ONLY && ONLY !== 'refs' ? 0 : refPats.length); b += BATCH) {
  const chunk = refPats.slice(b, b + BATCH);
  const conns = {}; let ans = '';
  // One instance per connection (different revisions on one instance are refused).
  chunk.forEach((list, i) => { conns[`c${i}`] = { type: 'gitea', url: `https://c${i}.gitea.example.test`, token: { env: 'T' }, orgs: ['acme'], revisions: { branches: list, tags: list } }; ans += `[gitea.c${i}]\naccept_wider_listing = true\n`; });
  const dir = path.join(WORK, `refs-${b}`);
  const [, report] = run(dir, conns, ans);
  const lines = report.split('\n');
  chunk.forEach((list, i) => {
    const p = JSON.stringify(list);
    const pf = path.join(dir, 'out', 'policy', `c${i}.toml`);
    if (throws(list)) {
      // Every repository's index job fails in the source: refused at the
      // empty branch entry.
      rstats.throwing++;
      const at = `/connections/c${i}/revisions/branches/${list.indexOf('')}`;
      const named = lines.some((l) => l.includes('`' + at + '`') && l.includes('an empty string in revisions.branches'));
      if (fs.existsSync(pf) || !named) problems.push(`REF-THROW-NOT-REFUSED ${p}`);
      return;
    }
    if (!fs.existsSync(pf)) { problems.push(`refs ${p}: no policy`); return; }
    const pol = fs.readFileSync(pf, 'utf8');
    const m = pol.match(/name = "sb-selected"[\s\S]*?include = \[(.*?)\]/);
    const inc = [...m[1].matchAll(/"([^"]*)"/g)].map((x) => x[1]).filter((x) => x !== '@default');
    for (const [field, prefix] of [['branches', 'refs/heads/'], ['tags', 'refs/tags/']]) {
      const ptrs = list.map((_, j) => `/connections/c${i}/revisions/${field}/${j}`);
      const dropped = lines.some((l) => ptrs.some((q) => l.includes('`' + q + '`')) && /not indexed|false negative|dropped/i.test(l));
      const globs = inc.filter((g) => g.startsWith(prefix));
      for (const n of refNames) {
        const s = mm.isMatch(n, list);
        const l = globs.some((g) => matchSegs(g.split('/'), `${prefix}${n}`.split('/')));
        rstats.pairs++; if (s) rstats.sourceMatches++;
        if (l && !s) problems.push(`REF-WIDEN ${field} ${p} ${n}`);
        if (s && !l && !dropped) problems.push(`REF-SILENT ${field} ${p} ${n}`);
      }
    }
  });
}
// ---- schema-invalid lists: exit 1, nothing written ----
const sstats = { files: 0 };
if (!ONLY || ONLY === 'schema') {
  const sample = pats.filter((l, i) => i % 50 === 0 && l.length === 1);
  for (const [i, [p]] of sample.entries()) {
    const bad = [1, null, {}, [], true][i % 5];
    const list = i % 2 ? [p, bad] : [bad, p];
    const dir = path.join(WORK, `schema-${i}`);
    const r = spawn(dir, { c: { type: 'gitlab', url: 'https://gitlab.example.test', token: { env: 'T' }, groups: OWN, exclude: { projects: list } } }, '');
    sstats.files++;
    if (r.status !== 1 || fs.existsSync(path.join(dir, 'out', 'lanternfish.toml')) || !r.stderr.includes("Sourcebot's configuration schema")) problems.push(`SCHEMA-NOT-REFUSED ${JSON.stringify(list)} exit ${r.status}`);
  }
}
const uniq = [...new Set(problems)];
console.log(JSON.stringify({ exclusions: stats, refs: rstats, schema: sstats, disagreements: uniq.length }));
for (const q of uniq.slice(0, 60)) console.log(q);
process.exit(uniq.length ? 1 : 0);
