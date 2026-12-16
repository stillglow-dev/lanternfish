Hand-written Sourcebot configuration files (v3 schema), used by
`tests/sb_import_core.rs`. They were written from the published schema's
descriptions; nothing here is copied
from the source project. Comments (`//`, `/* */`) are deliberate: the
documented examples use them. No real host, organisation or secret appears.

## `verified-dialect.tsv`: the measured glob dialect

Measured results of the matcher Sourcebot uses for exclusion lists and
revision filters. The importer's tests take their expectations from these
rows (`tests/sb_import_exact.rs`, `tests/sb_import_v1.rs`). It replaces the
earlier `dialect.tsv`, whose rows were assumptions.

Provenance:

- **Sourcebot version:** v5.1.16, commit
  `f9e1a2834192dbfb2a1b482aadc5c86342a99e1f` (2026-10-09), the last commit
  with source code. Later versions (v6.0.0 to v6.1.3) are closed source; their
  behaviour cannot be verified and is not claimed here.
- **Library:** micromatch 4.0.8 with picomatch 2.3.2 and braces 3.0.3, the
  versions Sourcebot's lockfile pins at that commit, from the public npm
  registry. picomatch 2.3.1, the only other version the declared ranges allow,
  gives identical results on every row.
- **Call:** `micromatch.isMatch(text, [pattern])` with no options object, the
  way Sourcebot's backend calls it at every exclusion and revision call site
  (read in the source at that commit; no source text is copied here). A pattern
  written `json:[...]` is a whole config list passed as one array.
- **Measured:** 2026-12-03, Node 24, each row in its own process with a 10 s
  timeout.

Columns, tab-separated: `kind`, `pattern`, `text`, `result`, `library`,
`version`, `options`, `category`.

- `kind`: `repo` (repository and project names), `ref` (branch and tag short
  names), or `repo:<host>` for rows whose text has the exact shape the host
  code builds (`repo:bitbucket-cloud` is `workspace/PROJECTKEY/slug`,
  `repo:bitbucket-dc` is `PROJECTKEY/slug`, `repo:ado` is `project/repo`,
  `repo:ado-project` is the project name).
- `result`: `match`, `nomatch`, `error:<message>` (the call threw) or
  `timeout>10s`.

The generator and the runner are not part of this repository or of the
build: they are a small Node script that writes the input rows and another
that runs each row through the pinned packages (installed with
`--ignore-scripts`). To regenerate, install the three pinned packages in an
empty directory, run every `(pattern, text)` pair of this file through
`isMatch(text, patterns)` with no options in a fresh process, and compare
column 4. Nothing in the build reads Node or npm.
