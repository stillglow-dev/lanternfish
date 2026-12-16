# Differential fixture (development-time tools)

Nothing in this directory is part of the build. The Rust tests read only
`differential.tsv` (through `include_str!` in
`tests/sb_import_differential.rs`); Node and npm are needed only to
regenerate it or to run the end-to-end check.

- `generate.js` writes `differential.tsv`: for every generated pattern and
  pattern list, which candidate names `micromatch.isMatch(name, list)`
  matches with no options (the call Sourcebot v5.1.16 makes for exclusion
  lists and revision filters; see `../README.md` for the provenance of
  that claim), or `error` when the call throws.
- `e2e.js` runs the same patterns end to end through the built
  `lanternfish-daemon import-sourcebot` binary, with micromatch deciding the
  source side and a port of the policy matcher the lanternfish side, over
  its own candidate names. A list on which micromatch throws must refuse
  its connection at the empty entry; a list with a non-string entry must
  make the binary exit 1 (the source's schema rejects it). It exits 1 on
  any disagreement.

## Regenerate

Install micromatch 4.0.8 (with picomatch 2.3.2 and braces 3.0.3, as
Sourcebot's lockfile pins them) in an empty directory outside the repository,
with `npm install --ignore-scripts micromatch@4.0.8`, then:

```text
node generate.js <dir>/node_modules/micromatch > differential.tsv
```

`generate.js` refuses any other micromatch version. It is deterministic
(a fixed seed), so the same library gives the same file.

## End to end

```text
cargo build -p lanternfish-daemon
node e2e.js <dir>/node_modules/micromatch <repo>/target/debug/lanternfish-daemon <empty work dir>
```

The whole run takes about 40 minutes on a 12-core arm64 laptop. Set `ONLY` to one part
(`github-repos`, `gitea-repos`, `gitlab-projects`, `gerrit-projects`,
`bbc-repos`, `ado-repos`, `ado-projects`, `refs` or `schema`) to run it
alone; the script prints a JSON summary and exits 1 on any disagreement.

## What the fixture covers

Enumeration bounds:

- repository names: 380 (1 to 4 segments, dot-leading, upper-case, `.git`
  and key-like segments; every source-string shape of every host kind;
  round 7: 16 odd names, non-ASCII of one and two UTF-16 units, a
  combining mark, 120-character segments, and spaces inside and at the
  ends);
- ref short names: 133 (1 to 3 segments; none starts with `.`; round 7:
  non-ASCII and 120- and 151-character names);
- repository patterns: 7,690; ref patterns: 4,067. A systematic part (every
  one-segment pattern of up to two tokens of a 13-token alphabet, and the
  full products of reduced segment sets for 2 to 4 segments) and a seeded
  random part (up to 4 segments of up to 3 tokens, `**` one segment in
  five), a share of which mixes in constructs the grammar refuses; plus
  the empty pattern alone (an `error` row);
- lists (round 6): 1,500 repository and 600 ref lists of two or three
  entries drawn from the patterns above, accepted and refused alike; every
  fourth list has an empty entry, first, in the middle or last (375 and
  150 `error` rows).

Not covered: names outside the candidate lists (braces, other scripts,
longer names), more than four segments, longer patterns, and the ref
residuals the report names (`heads/X`, the 64 cut).

## Format

`#` lines are headers; `#names<TAB>repo|ref<TAB>name…` lists the names in
bit order. A row is `repo|ref<TAB>pattern<TAB>mask` or
`repolist|reflist<TAB>JSON array<TAB>mask`, where `mask` is hex,
name `i` being bit `8 >> (i % 4)` of hex digit `i / 4`, or `error` when the
call threw. The bitmask is the only compression; it is lossless.
