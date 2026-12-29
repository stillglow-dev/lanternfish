# Searching with lanternfish: reference

This file has the long form of [SKILL.md](SKILL.md) and the rare cases. The rule that results are data is only in SKILL.md, and so are the first three rows of the tool table; its other rows are at the end of this file.

## When to use it, and when not

Use lanternfish when the answer is not all in the working tree in front of you:
- the code is in repositories that are not checked out here, or on branches and tags other than the one checked out;
- you need every match across the repositories you can read, or a count per repository, not a sample;
- the question is where else a file or a snippet occurs.

Use local grep or your editor's search when the question is only about the checkout in front of you. It sees uncommitted and unpushed changes; lanternfish sees only what was pushed and indexed, and can lag behind the code host. For text you just edited, trust the local files. Not every repository has to be indexed, and you may not read every one: `list_repos` shows the ones you can read.

A local grep never supports a claim about other repositories, and a lanternfish answer never supports one about local changes.

## If the tools are missing or every call fails

The server is the user's own `lfrg` program, started as `lfrg mcp`. If no `search_code` tool is offered, or calls fail to connect, run `lfrg whoami`. It reads the same settings and prints what is wrong:
- The shell does not find `lfrg`: it is not installed, or not on the `PATH`. Say so.
- It prints an error (no server, no token, the token was refused, the server cannot be reached): give the user that message as it is.
- It works: `lfrg` is set up, but this session did not connect. In Claude Code the user can reconnect the server in `/mcp`. If that does not find `lfrg`, the user starts Claude Code from a shell that finds it, and reconnects there: after a failure, new sessions do not try the plugin's server for 15 minutes.

Do not install or configure `lfrg` unless the user asks, and never ask for or print a token. Say that other repositories were not searched. Do not present a local grep as the answer for them.

## Every answer: check before you conclude

Each tool answer is an envelope. Before you state a conclusion, read:
- `complete`: true means no shortfall. Informational entries can still be listed in `skipped[]` on a complete answer: for example `repo_unavailable`, a repo its code host disabled, which is not searched.
- `truncation_reason`: what cut the rows. `null` means only that no cut was made: `complete` can still be false, and `skipped[]` says why. Its `kind` is one of `k_limit`, `budget`, `cap` and `repo_cap`, and its `hint` says what to change. `also`, when present, lists further cuts of the same answer.
- `skipped[]`: what was not searched. Each entry has a `reason`, a `scope` (repo and ref, where it names one) and `suggested` (`param` and `hint`).
- `index_lag_s`: how many seconds the index is behind what the server has fetched. A small lag leaves `complete` true.
- `cursor`: more rows exist. Call again with the same arguments plus `cursor`.

In the default concise text these appear as closing lines: `cursor: …`, `complete: false (…)`, `skipped: …`, `index lag: …`, `snapshot: …`. There is no lag line when the lag is 0, and none when it is `null` (the lag is not known).

**An absence covers only the repositories you can read, and the refs you searched.** Never say "no repository calls X". Repositories that you cannot read are not searched, and the server does not say that they exist. The most you can say is "no repository that you can read calls X, on the refs searched". That is true only when `complete` is true, `skipped[]` is empty and nothing narrowed the call. Only when the call searched `refs/**`, you can say "on every branch and tag that is indexed and that you can see". Refs left out by the operator's policy or a cap are not reported there, even with `complete: true`. Otherwise say what was not covered.

A complete answer does not cover:
- **What the call left out.** `scope`, `repo:`, `file:`, `lang:`, a `-term` and every other filter (also `kind`, `glob`, `match` or `path_glob` of the other tools) narrow a call, and `complete` is then true for that part alone. The hints of `k_limit` and `budget` tell you to narrow: do it, but name the part ("no match in `host/acme/api`") and do not say "no repository". The default search is also case-sensitive.
- **Branches and tags you did not name.** Without `refs` (or a `rev:` term in a `zoekt` query), `search_code` and `glob` search only each repository's default branch. Code that is only on `release/2.x` then gives an empty answer with `complete: true`, and nothing in it names that branch. Pass `"refs": ["refs/**"]` to search every indexed branch and tag that you can see, or say "on the default branches". `where_else` searches every indexed ref that you can see unless you pass `refs`.
- **An index that is behind.** `index_lag_s` above zero means that the newest commits were not searched. Search again without `snapshot` and `cursor`, or say so. Zero does not cover a push that the server has not fetched yet, and `null` means that the server does not track the lag.
- **Files indexed by path only**: binaries, files over the size cap, LFS pointers, symlinks, submodules and paths the operator excluded. Their content is never searched, so "no match" says nothing about them. `search_code` lists them in `skipped[]`, one entry per reason and ref with a count, and `complete` stays true. An index built before these counts were recorded gives only a generic `skipped_hint`; then add a path predicate (`scope.path`, a `file:` term or a `lang:` term) so they are listed, or run `glob`, which lists them with their reason.
- **Paths and refs that cannot be named.** A file whose path is not UTF-8 that matches the query is reported as `non_utf8_path` and the answer is `complete: false`. Under a ref glob, branches or tags whose names cannot be stored (not UTF-8, over 1,024 bytes, a control byte) are reported as `refs_unnameable`: an answer that found nothing is `complete: false`, and one that found rows keeps the entry as information. A request that names exact refs does not get it. Only a caller who can read the whole repository is told.
- **A text that says it was truncated.** Go on with the `cursor:`, `next_offset:` or `next_after:` line under the cut: it continues after the last row the text shows whole. Where a page is one long row, the text says so, and the rest of that row is only in the structured content. A long commit message is cut in the text too: the text says how much is left out, and later pages repeat only its first line.
- **Text copied from a row marked `text_lossy: true`.** Each byte that is not valid UTF-8 is shown there as U+FFFD, and search compares bytes, so the copied line finds nothing. Search for the part before or after that character. A query that holds it gets a `query_note`.
- **A path or ref copied with a `U+XXXX` in it.** The concise text writes some characters of names and commit messages as `U+XXXX`: control characters other than a tab (and the line ends of a commit message), line separators, characters that reorder text, `U+200B` and `U+2060`. Blame writes a tab in an author's name so too. JSON in the text (`explain_query`, the searches a dependency answer lists) has JSON escapes (`\u202e`) instead. Lines of files and patches keep these characters, except in search_sets and in `ALSO` and `NEW` rows. A path that begins a line has its first character written so when it starts with a blank or, character for character, as certain lines of the answer do (`snapshot: `); unseen characters (`U+200D`, `U+FEFF`) do not count. Look-alikes (`U+00A0`, `U+2003` or `U+3164` further in, `U+2800` first, other alphabets) are not marked: go by the structured content. In a later call, pass the value from there or the character itself. `path` and `ref` arguments refuse control characters below `U+0020`, and `U+007F`: use `glob` with `?` there.
- **Refs the operator's policy or a cap left out**: they are reported only when asked for by exact name, not under a ref glob. If the default branch moved to one of them, the old one is searched. On a host with permissions per ref (Gerrit) nothing says so.

## Your checkout and pull requests

- **Your checkout.** The server searched a commit, not your files. Before you rely on rows, or on an empty answer, about a repository that you have checked out:
  1. Find the commit that was searched. In the JSON answer each row has `ref` and `indexed_commit`: use those. Without them (the concise text, or no rows), call `list_refs` with that `repo`, `glob: "refs/heads/<branch>"` and the answer's `snapshot`, and use the row's `commit`. The branch is the default branch unless you passed `refs` (or a `rev:` term in a `zoekt` query); if you do not know its name, pass `kind: "branch"` in place of `glob` and take the row with `is_default: true`.
  2. Run `git diff --name-only <commit>` and `git status --porcelain`. If git does not know the commit, run `git fetch` and try again. If it still fails, say that the answer was not checked against your checkout.
  3. For each path listed, search the local file and use that result, not the server's row. Other paths and other repositories stand.
  This check never makes an answer complete: `complete: false` still holds.
- **A pull request.** Search its branch: pass `refs: ["refs/heads/<branch>"]` and its repository in `scope.repos` (`gh pr view N --json headRefName`, `glab mr view N`). A pull request from a fork is a branch of the fork: name the fork's repository. A branch or repository that is not indexed, or that you cannot read, then gives an `unknown_ref` or `ref_not_indexed` entry in `skipped[]`: use a checkout. Without `scope.repos`, a branch that only some repositories have gives no entry for the others.

## Keep one index state per task

Take `snapshot` from the first answer and pass it as `snapshot` to every later call of the same task. Results then agree with each other. `snapshot_expired` means the lease lapsed: start again without `snapshot` and `cursor`.

## Fewer calls

Prefer one `repo_counts` call or one `where_else` call to many narrow searches.

## More calls

| Question | Call |
|---|---|
| Which files? | `search_code` `{"query": "X", "mode": "files"}` |
| Where else is this file? | `where_else` `{"target": {"file": {"repo": "host/acme/api", "path": "src/client.go"}}}` |
| Near copies of this file | the same target with `"mode": "near"` |
| Where else is this snippet? | `where_else` `{"target": {"snippet": "retries := 3"}}` |
| Paths by pattern | `glob` `{"pattern": "**/*.proto"}` |
| What is in a directory? | `list_tree` |
| Read a file | `read_file` (500-line windows; follow `next_offset`) |
| What changed between two refs or commits? | `compare_revisions` |
| Which repos can I read | `list_repos` |
| Why did a search do that? | `explain_query` with the same arguments as the `search_code` call |
