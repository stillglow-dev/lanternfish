# lanternfish-server: operator notes

`lanternfish-server` is the P5 query server. It serves one index over two transports, plus one harness endpoint:

- HTTP/JSON at `/v1/tools/<tool>`;
- MCP Streamable HTTP at `/mcp`. It is stateless: there are no sessions and no SSE;
- a Zoekt-shaped `POST /api/search` for harness parity runs (§7).

Every request needs a bearer token. This page covers running it on the T0 corpus on a development machine and connecting Claude Code to it.

This is a dev-mode server:
- tokens come from a static file;
- visibility is "everything" unless you pass an allowlist file;
- there are no admission pools yet (S8).

Keep it on loopback.

## 1. Build

```bash
export PATH="/opt/homebrew/opt/rustup/bin:$HOME/.cargo/bin:$HOME/go/bin:/opt/homebrew/bin:$PATH"
export CARGO_TARGET_DIR=$LANTERNFISH_DATA/tmp/server-target
cd <repo>
cargo build --release -p lanternfish-server -p lanternfish-index
B=$CARGO_TARGET_DIR/release
```

## 2. Index T0

The server opens an existing index. It never builds one.

```bash
$B/lanternfish index --manifest $LANTERNFISH_DATA/manifests/T0.json
# -> $LANTERNFISH_DATA/indexes/lanternfish/T0
```

- **Build the index with the default trigram scheme, or the sparse scheme with the shipped table.** A sparse table trained on the deployment's own corpus (`lanternfish index --weights <table>`) makes query plans depend on private content (design §14). The server refuses to open such an index: only trigram, the shipped default table and the hashed control table are accepted, at any `max_ngram_len`.
- **Update while serving; stop the server to reindex.** The server pins the generation it serves (and every generation a live snapshot token holds), so `lanternfish update` and `lanternfish compact` run while it serves and their GC leaves pinned segments alone. `lanternfish index` rewrites the in-place base, so on a served directory it is refused ("a reader pins the in-place base") rather than rewriting files under the server's mmaps. An index from before snapshots (no `CURRENT`) is held under a shared lease instead, as before.
- **The manifest.** An index written since generations carry their manifest (`CURRENT` names `manifests/m-<gen>.json`) needs no `--manifest`. When one is given it must be the one the current generation answers for; the server refuses any other. An older index needs `--manifest`.
- **New generations.** `SIGHUP` makes the server pick up the generation `CURRENT` names; `--watch-current <secs>` polls for it. A failed refresh keeps the old generation, is logged on stderr, and turns `/healthz` to `503 refresh_failing` until a refresh succeeds. Snapshot tokens keep answering from their generation until they expire (30 min idle); expired ones are swept every minute.

## 3. Make a token

```bash
D=$LANTERNFISH_DATA/ops/server   # anywhere private, outside any git repo
mkdir -p $D && chmod 700 $D
TOKEN=$(head -c 24 /dev/urandom | base64 | tr '+/' '-_' | tr -d '=')
HASH=$(printf '%s' "$TOKEN" | $B/lanternfish-server token-hash)
cat > $D/tokens.json <<EOF
{"tokens":[{"blake3":"$HASH","principal":{"id":"operator@example.test","display":"Operator","kind":"user"}}]}
EOF
chmod 600 $D/tokens.json
echo "$TOKEN" > $D/token && chmod 600 $D/token   # the client side; never commit it
```

- The file holds only BLAKE3 hashes.
- The server refuses a token file that group or others can read.
- An error about the file never quotes it: it gives a line and column, or an entry's index (R46).
- `token-hash` reads the token from stdin and never echoes it.
- Use a synthetic principal id like the one above, never a real email address.

### Optional: restricted visibility

Without `--visibility`, every authenticated principal sees every ref. To test a restricted principal, add a second token and a visibility file:

```json
{"principals": {
  "operator@example.test": ["**"],
  "reader@example.test":   ["github.com/*/*", "!github.com/*/*@refs/tags/*"]
}}
```

- **Entries:**
  - `repo`;
  - a repo glob, where `*` does not cross `/`;
  - `repo@refs/<glob>`.
- A leading `!` denies, and a deny always wins.
- A principal with no entry sees nothing.
- Invisible repos and refs answer exactly as nonexistent ones do.

## 4. Serve

```bash
$B/lanternfish-server serve \
  --manifest $LANTERNFISH_DATA/manifests/T0.json \
  --index    $LANTERNFISH_DATA/indexes/lanternfish/T0 \
  --tokens   $D/tokens.json \
  --listen   127.0.0.1:8765
# listening on http://127.0.0.1:8765
```

Check it:

```bash
curl -s http://127.0.0.1:8765/healthz        # ok (503 refresh_failing while refreshes fail)
printf 'header = "Authorization: Bearer %s"\n' "$(cat $D/token)" |
  curl -s -K - -H 'Content-Type: application/json' \
  -d '{"query":"func main","k":3}' http://127.0.0.1:8765/v1/tools/search_code
printf 'header = "Authorization: Bearer %s"\n' "$(cat $D/token)" |
  curl -s -K - http://127.0.0.1:8765/v1/identity
```

The token reaches curl on stdin (`-K -`) from the shell's builtin `printf`, never on a command line, where another local user could read it from `ps` or `/proc/<pid>/cmdline`.

`GET /v1/identity` is for the eval harness. It is authenticated, it is not an MCP tool, and it names no repo or ref. It reports:
- the SHA-256 of the `--manifest` file bytes (`null` without `--manifest`);
- `catalog_refs_digest`, the SHA-256 over the sorted `repo\tref\tcommit\n` lines of the served pins;
- `engine_refs_digest` and `engine_refs_missing`, the same digest over what the engine itself serves (Zoekt's `/api/list`, the rg checkout sidecar) and the count of catalog refs it lacks;
- the build (`binary_sha256`) and the backend configuration.

A server started with `--visibility` answers `404 identity_unavailable`, because the digests derive from every ref. The daemon does not serve the route.

**Responses:**
- A missing, malformed or unknown token always gets the same 401.
- A request with an `Origin` header not in `--allowed-origin` gets 403.
- Every response carries `complete`, `skipped[]` and a `snapshot` token. Pass the snapshot token back to read the same index state across calls.

**Flags:**

| Flag | Meaning |
|---|---|
| `--visibility FILE` | The per-principal allowlist above |
| `--listen ADDR` | Port `0` picks a free port. A non-loopback address is refused unless `--allow-dev-tokens-on-network` is passed |
| `--allowed-host H` | An extra `Host` value `/mcp` accepts. Loopback names are always accepted. Needed when clients reach the server by another name |
| `--allowed-origin O` | A browser origin allowed to call |
| `--budget-profile P` | `default`; `parity`: verification is unbounded, for harness runs against `/api/search`; or `eval`: the default byte budgets without the wall clock, for evaluation pools (D81; every successful tool answer then names it in `budget_profile`). `parity` and `eval`: loopback `--listen` only (127.0.0.0/8 or `::1`) |
| `--query-log FILE` | Turn on the opt-in query log (§8). Needs `--query-log-key` |
| `--query-log-key FILE` | The 32-byte key that hashes principal ids in the log |
| `--query-log-max-bytes N` | Stop logging past N bytes (default 256 MiB) |
| `--api-search-on-incomplete MODE` | `/api/search` when a request names no mode: `error` (default, 422 for any shortfall) or `disclose` (200 with `Lanternfish.complete: false`); see §7. `disclose` reaches every client that names no mode: use it only when every client reads `Lanternfish.complete` (a stock Zoekt client can see a `perm_stale`-only short list with `ShardsSkipped` 0) |
| `--api-search-allow-partial-request BOOL` | `true` (default) or `false`: whether a request may ask for `disclose` while the default is `error` (if not, 400) |
| `--tools-on-incomplete MODE` | The default arm's agent tools when a call names no `on_incomplete` (R92): `disclose` (default: the answer with `complete: false` and `skipped[]`) or `error` (the tool error `incomplete`, 422, naming the skips). Evaluation arms ignore it |
| `--tools-allow-partial-request BOOL` | `true` (default) or `false`: whether a call may ask for `on_incomplete: "disclose"` while the default is `error` (if not, `invalid_argument`) |
| `--ui` | Also serve the browser UI: sign in with a static token, search, sign out. Off by default |
| `--ui-public-url URL` | The UI's browser-facing origin (`https://host[:port]`, or `http://` on a loopback host). Default: `http://<the bound address>`. The UI refuses any other `Host`, so open exactly this URL |

**Try the UI on the fixtures:** `scripts/ui-dev.sh` builds the fixtures and an index in a private temp directory, starts `serve --ui` on `127.0.0.1`, and prints the URL and two dev tokens (alice sees every ref, bob a restricted view). Everything is removed on exit. `scripts/ui-dev.sh --smoke` signs in, searches and signs out with curl, then stops.

**From another machine:** prefer an SSH tunnel (`ssh -L 8765:127.0.0.1:8765 <box>`) over exposing dev tokens on the network.

## 5. Connect Claude Code

```bash
claude mcp add --transport http lanternfish http://127.0.0.1:8765/mcp \
  --header "Authorization: Bearer $(cat $D/token)"
claude mcp list          # lanternfish ... connected
```

Inside a session, `/mcp` shows the server and its tools. The default toolset is `TOOL_NAMES` in `src/tools.rs` (nine tools at the time of writing). All of them are read-only:

- `search_code`: on the default arm an answer cut by `k` or the response caps carries `cursor` (in the envelope, beside `snapshot`), and the same call with `cursor` set returns the next page (lease-bound and bound to the caller and the arguments; the evaluation arms neither offer nor accept it).
- `glob`
- `list_tree`
- `read_file`
- `list_refs`
- `list_repos`: the repos you can read, each with its default branch and state; `host`, `match` and `prefix` filter, and `next_after` pages (pass it back as `after`)
- `explain_query`
- `where_else`: where else a blob, a file's exact content or a snippet occurs; `mode: "near"` lists near copies of a file
- `compare_revisions`: the files changed between two refs or commits of one repo (a commit must be reachable from a ref you can see); `patch: true` adds unified diffs, and `results.cursor` continues a long list

The navigation tools are listed in addition only when navigation is on (`--nav` here, `[index.nav]` in the daemon): `lf_nav_definitions` and `lf_nav_references` (where a name occurs, labelled from a syntax parse) and `lf_nav_outline` (one file's syntactic definitions). `--arm` picks one of the evaluation toolsets (`src/toolset.rs`); the default arm is the one described above. The evaluation arms that allow navigation list only the first two. On the default arm the three page: a cut answer carries `results.cursor`, and the same call with `cursor` set returns the next page (lease-bound and bound to the caller, the tool and its arguments, like `compare_revisions`'s; the evaluation arms neither offer nor accept it). `docs/design/nav.md` §19.

**Scope.** The default scope is `local`: the entry, token included, is stored in your user config for this project only.
- **Do not use `--scope project`** with a literal token. It writes `.mcp.json` into the repo, and the token would be committed.
- If a shared `.mcp.json` is wanted and your Claude Code version expands environment variables in it, reference one instead of the token: `"headers": {"Authorization": "Bearer ${LANTERNFISH_TOKEN}"}`. Each user then exports their own token. Check with `claude mcp list` that the header resolved; otherwise keep the entry in `local` scope.

**Remove it** with `claude mcp remove lanternfish`. **Rotate a token** by replacing its hash in `tokens.json` and restarting the server.

## 6. What to expect

- **Defaults.**
  - With no `refs` (and no `rev:` term in a `syntax: "zoekt"` query), a search covers each repo's default branch. Pass `refs: ["refs/**"]` for every indexed ref. A glob needs its namespace: `refs: ["*"]` is refused, with a hint that names `refs/**`.
  - `k` defaults to 50. `k: null` is exhaustive and runs in the batch class.
- **Results are never short without saying so.** A budget, cap or `k` cut sets `complete: false` with a `truncation_reason`. Anything not searched is listed in `skipped[]`. Binary, oversized, LFS-pointer, symlink and submodule entries are listed by `glob` and `list_tree` with a reason, not dropped.
- **Ordering is canonical** (`order: "canonical"`): repo, then ref, then path. There is no relevance ranking yet.
- **`syntax: "zoekt"`** accepts the D8 query-string subset. Unsupported Zoekt operators, and the search-context and commit-search terms of other products, are refused with a suggested rewrite (the refusal names the rewrite); a field or reserved name in another case with a value, one-letter aliases included (`Repo:x`, `Author:alice`, `R:x`), is refused too, with the lower-case name in the hint; an upper-case one-letter name before a Windows drive path (`C:/Windows`, `C:\Users`; not `F:\.go$`) stays text.
- **The toolset is frozen** for P6. `tools/list` and the `initialize` instructions are compared byte for byte with `tests/golden/` in the test suite. Changing a tool's name, description or schema needs `LANTERNFISH_BLESS=1` and a recorded decision.

## 7. Harness parity endpoint (`/api/search`)

`POST /api/search` takes the body `lanternfish-harness`'s Zoekt adapter sends, `{"Q": "<query string>", "Opts": {...}}`, and answers in Zoekt's JSON shape (`Result.Files[].LineMatches[]`, lines base64).

- It needs the same bearer token as every other route.
- `Q` is the D8 query-string subset. It runs over **every ref you can see**, one file entry per `(repo, ref, path)`.
- From `Opts`, only `MaxDocDisplayCount` (0 is exhaustive, n is the first n files), `MaxWallTime` (nanoseconds) and `NumContextLines` are used. `ChunkMatches: true` and `select:` are refused with 400. Other fields are ignored.
- **Context lines** (`NumContextLines`, D47): 0 to 5, the bound of `search_code`'s `context`; any other value is refused with 400, never clamped. With n above 0 each `LineMatch` also has Zoekt's own `Before` and `After`: base64 of the n whole lines before and after the matching line, each ending in a newline like `Line`, fewer at the start or end of the file, and possibly holding other matching lines (Zoekt's meaning, which its clients parse; `search_code`'s `context` leaves matched lines out and cuts long lines). With 0 or no `NumContextLines` the reply is exactly as before. A deadline while reading the context lines is the usual `budget` 422.
- **By default it never returns a short list.** Zoekt's reply has no `complete`, so a budget cut, a deadline or any skipped ref is HTTP 422 with `{"Error": "incomplete: …", "Lanternfish": {"complete", "truncation", "skipped": […]}}`. A stop at the `MaxDocDisplayCount` you asked for is a 200 with `FileCount` one more than the files listed.
- **Disclosed partial results are opt-in** (D41). Ask with `"Opts": {"Lanternfish": {"Partial": "disclose"}}` or `?partial=disclose` (values `"error"` or `"disclose"`, lowercase). Then a request whose only shortfalls are skipped refs or repos (not indexed, held, stale, sync errors, `perm_stale`) answers **200** with the files that exist and a `Lanternfish` block: `complete` (`false` whenever anything that would make the default answer 422 is skipped), `truncation` (`null` or `"k_limit"`), `skipped` (every skip with its cause) and `index_lag_s` where the index is tracked. `Result.ShardsSkipped` is the number of distinct skipped repos you can see (`perm_stale` adds 0; key on `Lanternfish.complete`, not on this count); `FilesSkipped` stays 0. In disclose mode every 200 carries the `Lanternfish` block, complete or not.
  - A budget cut or `MaxWallTime` deadline is still the same 422 in disclose mode: it is not a state of the deployment, and the answer would be an arbitrary prefix.
  - Refused with 400 `invalid_argument`: any other value (other case, empty, `null`, not a string), a repeated `?partial`, an unknown key inside `Opts.Lanternfish`, body and query that disagree (if they agree, that value is used), and `"disclose"` when the server's default is `error` and requests may not relax it. A request may always ask for `"error"`.
  - The server's default comes from `--api-search-on-incomplete error|disclose` (default `error`) and `--api-search-allow-partial-request true|false` (default `true`); the daemon reads `[serve.api_search]` (`docs/reference-config.md`). The query log records the effective mode as `args.Partial`.
- Serve with `--budget-profile parity` for exhaustive runs, or large answers come back 422 `budget`.

```bash
printf 'header = "Authorization: Bearer %s"\n' "$(cat $D/token)" |
  curl -s -K - -H 'Content-Type: application/json' \
  -d '{"Q":"case:yes content:\"func main\"","Opts":{"MaxDocDisplayCount":5}}' \
  http://127.0.0.1:8765/api/search
```

The harness cannot drive it yet: its HTTP client sends no `Authorization` header, and there is no `lanternfish-server` engine. Both are listed for the harness lane in the design doc (§17.8, item 4).

## 8. Query log (opt-in, off by default)

The query log records how the server is used, to re-weight the query classes. It is not an audit trail.

```bash
head -c 32 /dev/urandom > $D/query-log.key && chmod 600 $D/query-log.key
$B/lanternfish-server serve ... \
  --query-log $D/queries.jsonl --query-log-key $D/query-log.key
```

- **Files.** Both must be readable by you only (mode 600); the server refuses to start otherwise. It creates the log 0600 and appends to it. The key is 32 raw bytes or 64 hex characters. Keep it: with a new key, the same person hashes differently.
- **One JSON line per call**, on all three surfaces: `ts`, `principal`, `transport` (`http`, `mcp`, `api_search`), `tool`, `class`, `args`, `complete`, `truncation`, `rows`, `error`, `elapsed_ms` (non-gating).
- **`principal`** is a keyed hash of the principal id. Without the key it cannot be reversed by guessing ids.
- **What it holds that you should know about.** `args` are logged as sent, so **query strings and argument paths are in the log**. That is the caller's own input, but it can be sensitive, which is why the log is opt-in. `snapshot` and `cursor` values are replaced by `true`, and a `where_else` snippet by its length.
- **What it never holds:** tokens, result rows or paths, file content, display names or the index `generation`. Calls refused with 401 are not logged.
- **Size.** Past `--query-log-max-bytes` it writes one `{"log_full": true}` line and stops. It does not rotate; move the file and restart to start a new one. A write error never fails a request.

## 9. OpenAPI description

```bash
$B/lanternfish-server openapi > openapi.json                 # the default arm
$B/lanternfish-server openapi --nav > openapi-nav.json       # with the lf_nav_* tools
$B/lanternfish-server openapi --arm deps1 --deps-db deps.db  # a deps arm needs its graph
```

Prints the OpenAPI 3.1 description (JSON, stdout) of the HTTP API that
`serve` with the same `--arm`, `--deps-db`, `--nav` and `--rank-*` flags
would serve, generated from that toolset; it refuses what `serve` would
refuse for those flags, and takes none of `serve`'s other flags. It
documents `order: "rank"` whatever `--rank-enabled` is; the operation's
`x-lanternfish-conditional-arguments` says a server with `--rank-enabled
false` refuses it. Not
served on a route. A daemon deployment prints its own with `lanternfish-daemon openapi
--config <file>`.

A graph given with `--deps-db` must be built by a `lanternfish-deps` with the
same version of the rules. The server and `lanternfish-mcp` refuse any other
when they start, and say so: run `lanternfish-deps build` again after an
upgrade that changes the rules. The `lanternfish-deps` tool itself warns and
reads it.
