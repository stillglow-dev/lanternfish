# Reference configuration

Every key of the `lanternfish-daemon` TOML config (`crates/lanternfish-daemon/src/config.rs`). The daemon reads one file, given with `--config`. Validate it with:

```
lanternfish-daemon check-config --config /etc/lanternfish/lanternfish.toml
```

Run it as the user the daemon runs as, never as root: as root it can pass a config whose secrets the daemon cannot read. Under systemd the unit runs it as that user before every start; `journalctl -u lanternfish` shows a refusal ([operator guide §1.2](operator-guide.md#12-systemd-the-reference-shape)).

**Rules that hold everywhere:**
- **Unknown keys are errors** at every level, so a typo fails `check-config`, never silently.
- **Secrets are handles, never values.** A secret is `"file:/abs/path"` (preferred) or `"env:NAME"`. A secret file must be a regular file owned by the daemon's user or root, with no group or other permission bits (`0600` or `0400`; group read only with `[secrets] allow_group_read`). Under systemd, keep it root's and hand it over with `LoadCredential`: the daemon reads systemd's copy (operator guide §1.2). Every directory on its path, and on the path of any symlink it goes through, must be owned by the daemon's user or root and not writable by group or others, unless it is sticky (like `/tmp`) and the entry in it is owned by the daemon's user or root. The file is checked again at every read, and a file swapped between the check and the read is refused. The token file of static mode and `[serve.tls] key_file` are checked the same way. Certificates and CA bundles (`cert_file`, `client_ca_file`, both `ca_file` keys) follow the same owner and directory rules, and may be readable by anyone but writable only by their owner.
- **Durations** are whole seconds (`_s`) or milliseconds (`_ms`) as the key name says.
- **[T]** marks a tunable default: a starting value to be re-measured, not a constant.
- **Restart to apply.** There is no config reload. SIGHUP only reopens `[log] file` (when set).

This file is checked by `crates/lanternfish-daemon/tests/reference_config.rs`. A config key that is missing here, a key documented here that does not exist, an enum value that is not listed, or an example below that does not parse fails `cargo test`.

---

## Top level

Read by: every role.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `data_dir` | path | required | Absolute. Holds `scm/state.sqlite`, `mirrors/` and `index/`. Give it its own volume. It must be a directory owned by the daemon's user with mode `0700` (no group or other bits): `run` and `check-config` refuse anything else, and `run` creates it `0700` when it is absent. On a Kubernetes volume with `fsGroup`, point it at a subdirectory of the volume. |
| `roles` | array of strings | `["sync", "index", "serve"]` | Which roles this process runs. Values: `"sync"`, `"index"`, `"serve"`. Unique and non-empty. A serve-only process needs no host credentials and reads permissions through a read-only connection; only a process with the `sync` role writes the config's operator links and explicit grants to the store (others only register hosts), so a link or grant takes effect, or is removed, when a sync-role process starts or runs a round with the new config. |
| `log` | table | see `[log]` | Logging. |
| `serve` | table | required | The query listener. |
| `ops` | table | absent | The operator listener (`/healthz`, `/readyz`, `/metrics`). Absent: none. The container `HEALTHCHECK` needs it. |
| `receiver` | table | absent | The webhook receiver listener. |
| `auth` | table | required | How bearer tokens become principals. |
| `perms` | table | see `[perms]` | Permission freshness and sweeps. |
| `index` | table | absent (all defaults) | The index role. |
| `sync` | table | see `[sync]` | The sync role's scheduler. |
| `host` | array of tables | `[]` | Code hosts, `[[host]]`. |
| `principal` | array of tables | `[]` | Configured principals and operator links, `[[principal]]`. |
| `grant` | array of tables | `[]` | Explicit plain-git grants, `[[grant]]`. |
| `secrets` | table | see `[secrets]` | How secret files are checked. |
| `history` | table | see `[history]` | The history tools (off by default). |
| `deps` | table | see `[deps]` | The dependency graph of the indexed repositories (not available in this version). |
| `scip` | table | absent (off) | Precise navigation data from an index store; see `[scip]`. Nothing serves it yet. |
| `quickstart` | table | absent | Written by the quick start's `init` only, when its scan skipped something. See `[quickstart]`. |

## `[log]`

Logs are written to stderr, one line per event, or with `file` to a file the daemon owns.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `format` | string | `"json"` | `"json"` (one JSON object per line) or `"text"`. |
| `level` | string | `"info"` | `"error"`, `"warn"`, `"info"` or `"debug"`. |
| `file` | path | absent | Read by: `run`. An absolute path. `run` opens it for appending at start and makes it the process's stderr, so log lines, panics and anything a child process writes to stderr go there. The file is created `0600` (under the umask), never through a link and never blocking on a FIFO. An existing file must be a regular file with one name (a hard link is refused), the daemon user's, not group- or other-writable and not other-readable (`0600` or `0640`: a log names repos, refs and principals). Its directory follows the secret-directory rule above (owned by the daemon's user or root; others may write it only if it is sticky). **SIGHUP reopens the path**: rotate by renaming the file, then signal (`log_reopened`). A rotator must leave the new file to the daemon (create none) or create it as the daemon's user with mode `0600` or `0640`; anything else makes the reopen fail (`log_reopen_failed`, written to the old file and to the stderr the daemon was started with; the old file stays in use). What is written before `run` opens the file (a config error) goes to the original stderr. `check-config` checks the directory and an existing file. Absent: stderr. For systemd and containers leave it absent (the journal and the container log rotate themselves); it is for installs with no log collector, such as launchd on macOS. |
| `pid_file` | path | absent | Read by: `run`. An absolute path, never the log file (another spelling of the same path, or the same file, is refused). `run` writes its pid there (one line) once it holds its `data_dir` locks, keeps an exclusive lock on it (a second daemon configured with the same file refuses to start), and removes it when it stops. For a rotator that signals by pid file (newsyslog). The same rules as `file`, except that it may be readable by anyone. After a hard crash the file stays until the next start rewrites it; a rotator that runs meanwhile signals whatever process has that pid (a limitation of pid files). |

## `[serve]`

Read by: serve.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `listen` | socket address | required | The query listener (HTTP JSON at `/v1/tools/<name>` and MCP). Off loopback it needs `transport = "tls"` or `"tls_proxy"` (or, for a single-user evaluation only, `"published_loopback"`). |
| `transport` | string | `"loopback"` | How bearer tokens reach this listener (threat model G1). `"loopback"`: plaintext, `listen` must be loopback. `"tls"`: the daemon terminates TLS with `[serve.tls]`, on any address. `"tls_proxy"`: a reverse proxy terminates TLS; `listen` must be loopback or private (RFC 1918, IPv6 ULA; never `0.0.0.0`, `::`, link-local, CGNAT or public), and `trusted_proxy_note` must name the proxy. `"published_loopback"`: **single-user evaluation only** (the 0.1.0 quick start generated it; the quick start now serves `"tls"`): plaintext inside a container whose port is published on the host's `127.0.0.1` only. The daemon cannot see how its port is published, so `check-config` accepts it only when all of these hold: `[auth] mode = "static"`; `allow_dev_tokens_on_network = true`; `listen` is loopback or unspecified (`0.0.0.0`, `[::]`), never a specific other address; `published_loopback_note` is set; with the UI on, `[serve.ui] public_url` is `http://` on a loopback host; `allowed_hosts` is empty. `check-config` prints a warning and the daemon logs `published_loopback` at `warn` on every start. `check-config` and `run` refuse the config the 0.1.0 quick start generated for a solo project, recognised by its first line (`` # Generated by `lanternfish-daemon quickstart init`. Single-user evaluation ``): run `up` with the quick start script of the image's version instead. Use `"tls"` for anything shared. |
| `trusted_proxy_note` | string | absent | With `transport = "tls_proxy"` only (refused otherwise): which proxy terminates TLS in front of this listener, for the next reviewer. |
| `published_loopback_note` | string | absent | With `transport = "published_loopback"` only, and then required and not blank (refused under every other transport): who publishes this container's port, and that it is published on the host's loopback only. |
| `allowed_hosts` | array of strings | `[]` | `Host` values every route of the query listener but `/healthz` and the RFC 9728 document accepts, besides `localhost`, `127.0.0.1`, `::1` and the UI's `public_url` authority (DNS-rebinding defense, R128): the name agents and `lfrg` use. Any other `Host` is `403 forbidden_host` before authentication. A bare name (`search.example.test`) matches any port; `search.example.test:8443` matches that port only. A port must be decimal digits; an absolute-form request target's authority must be allowed as well. A `public_url` that writes out its default port (`https://x.test:443`) also accepts the portless `Host: x.test`. `check-config` warns when `transport` is `tls` or `tls_proxy`, this list is empty and the UI is off, and prints the line to add. |
| `arm` | string | `"default"` | The toolset arm passed to the query server: `default`, `search`, `deps`, `deps_where`, `full`, or one of the frozen evaluation arms `deps1`, `deps_where1`, `deps1_union`, `deps1_followup`, `deps1_verify`, `search_ranked1`, `search1`, `full1`. Frozen arms are for reproducing evaluations, not for serving users: later tool-description fixes never reach them (operator guide §3.5). `lean` is opt-in: a short tool list (no `explain_query`, `where_else`, `compare_revisions`, `list_tree`, `lf_nav_outline`, history or dependency tools) with short descriptions and instructions, for agents that pay for every byte of them; its answers are those of `default` in a shorter, grouped text, with five matching lines per file unless a call asks for more, a cursor on `glob`, and error hints that name only tools the arm lists (operator guide §3.5). `[history] enabled = true` and `[deps] enabled = true` are refused with it, as with every arm but `default`. |
| `allowed_origins` | array of strings | `[]` | Browser `Origin` values the listener accepts. Empty: requests carrying an `Origin` header are refused. |
| `watch_current_s` | integer | `5` | How often the serve role polls for a newly published index generation. At least 1. |
| `index_lag_bound_s` | integer | `30` | How long a served branch or tag may trail the commit lanternfish fetched for it, counted from when lanternfish fetched the first commit newer than the served one (recorded in the store, so restarts and later pushes do not reset it), before an answer over that ref is incomplete (`skipped[]` reason `ref_stale`, and `/api/search` answers 422). Below the bound only `index_lag_s` moves. Only refs the answer is over count (D37). 0 to 86400; 0 makes any trailing ref a shortfall at once. |
| `allow_dev_tokens_on_network` | bool | `false` | Static tokens are refused on a non-loopback `listen` unless this is set, **in addition to** `transport = "tls"` or `"tls_proxy"`. Static tokens never expire; prefer OIDC for anything shared. |
| `ui` | table | absent | The browser UI; see `[serve.ui]`. |
| `tls` | table | absent | `[serve.tls]`, below. |
| `limits` | table | defaults | `[serve.limits]`, below. |
| `api_search` | table | defaults | `[serve.api_search]`, below: whether `/api/search` may answer disclosed partial results. |
| `tools` | table | defaults | `[serve.tools]`, below: whether the agent tools answer an incomplete result or refuse it (`on_incomplete`). |
| `in_flight` | table | defaults (on) | `[serve.in_flight]`, below: how many calls one principal may have running at once. |
| `rank` | table | defaults | `[serve.rank]`, below: ranked order of `search_code`. |

`lanternfish-daemon openapi --config <file>` prints the OpenAPI 3.1 description of the query listener these settings serve; the standalone `lanternfish-server openapi --arm <arm> [--nav]` prints the same API for the same arm and nav.

### `[serve.api_search]`

Read by: serve. Read at start (a change needs a restart). How `POST /api/search`, the Zoekt-shaped endpoint, answers when some of what the caller can see is not searchable right now (a repo or ref not indexed yet, held, stale past the bound, a sync error, `perm_stale`; only states in the query's scope count, D37). Its response shape has no `complete` flag, so by default every such answer is a 422 naming the skips. A caller may ask per request with `Opts.Lanternfish.Partial` or `?partial=` (`"error"` or `"disclose"`; both present must agree). A request may always be stricter than this default. A `budget` stop (the verification budget or the caller's `MaxWallTime`) is a 422 in both modes. The web UI is not affected: it always shows `complete` and `skipped[]`. The agent tools have their own setting, `[serve.tools]`.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `on_incomplete` | string | `"error"` | The mode when the request names none. `"error"`: 422 for every shortfall. `"disclose"`: 200 with the results that exist, `Lanternfish.complete: false`, every skip listed in `Lanternfish.skipped` and `Result.ShardsSkipped` set to the number of distinct skipped repos the caller can see. Choose `"error"` when anything consumes `/api/search` that must never act on a short list (a compliance sweep, a migration check). `"disclose"` applies to every request that names no mode, including clients that never asked for it. Only set it when every `/api/search` client reads `Lanternfish.complete`: a stock Zoekt client reads only `Result` and can take a short list for the whole answer, because a `perm_stale`-only shortfall has `ShardsSkipped` 0, and a requested `MaxDocDisplayCount` stop looks like an ordinary top-k answer even when a skip is disclosed. |
| `allow_partial_request` | bool | `true` | Whether a request may ask for `"disclose"` while `on_incomplete = "error"`. `false`: such a request is refused with 400 (never silently answered in error mode). Has no effect with `on_incomplete = "disclose"`, and `check-config` warns about that combination. |

The standalone `lanternfish-server serve` takes the same two settings as `--api-search-on-incomplete error|disclose` and `--api-search-allow-partial-request true|false`.

### `[serve.tools]`

Read by: serve. Read at start (a change needs a restart). How the agent tools (`/mcp` and `/v1/tools/<name>`) answer when a result would be incomplete and the call names no `on_incomplete` (R92). The same rule as `[serve.api_search]`, with the opposite default. `"disclose"` answers with `complete: false` and `skipped[]`, as the tools always have. `"error"` refuses the answer with the tool error `incomplete` (HTTP 422). The error names the skips with the answer's own `skipped[]` and carries no result row. A page is not a shortfall and is answered in both modes: a stop at the caller's own `k` or `per_repo_limit`, a response-size cut that returns its continuation (a cursor, `next_after` or `next_offset`), or a history search page whose unwalked repositories its cursor walks next (R130). Everything else is refused in `"error"` mode, including a budget stop, the response-size cap without a next page, and any skip that is not classified as describing the scope. A call may always ask for `"error"` with `on_incomplete`. Only the `default` arm offers the argument and applies this table; the evaluation arms answer as they were measured (`check-config` warns when this table is set with another `arm`). The web UI is not affected.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `on_incomplete` | string | `"disclose"` | The mode when the call names none. `"disclose"`: the answer with `complete: false`, `truncation_reason` and `skipped[]`. `"error"`: an `incomplete` error naming the skips instead of any partial answer. Choose `"error"` when the deployment's agents run audits, migrations or clean-ups that act on what is absent, and you cannot rely on every agent reading `complete`. Every fleet-wide call then fails while any repository in its scope is held, not indexed yet or stale (only states in the call's scope count, D37). |
| `allow_partial_request` | bool | `true` | Whether a call may ask for `on_incomplete: "disclose"` while `on_incomplete = "error"`. `false`: such a call is refused with `invalid_argument` (never silently answered in error mode). Has no effect with `on_incomplete = "disclose"`, and `check-config` warns about that combination. |

The standalone `lanternfish-server serve` takes the same two settings as `--tools-on-incomplete disclose|error` and `--tools-allow-partial-request true|false`.

### `[serve.in_flight]`

Read by: serve. Read at start (a change needs a restart). A per-principal cap on running calls, per class (D46 item 1). Every tool call (`/v1/tools/<name>`, MCP and the web UI's pages) and every `/api/search` request is admitted before any index work. One that would take its principal past the cap of its class is refused at once with error code `overloaded`: HTTP `429` with `Retry-After: 1` and `retry_after_ms: 1000` in the error (MCP: the same tool error), `/api/search`: `429` with `{"Error": "overloaded: …"}`. It is never queued, and nothing of it was run, so it is always safe to retry. The refusal depends only on the caller's own running calls: there is no global pool, and another principal's calls never cause one.

- **Who is one principal:** the principal id, whatever the token or agent transport. In static mode that is the token file's `principal.id` (several tokens of one id share a cap); in OIDC mode `principal_prefix` + the principal claim. Service principals (`kind: service`) get the same caps as users. There is no unauthenticated access to count.
- **The web UI counts apart.** The UI's calls count under their own key, the signed-in principal plus a UI marker that cannot collide with any principal id, with the same caps. Every UI session of one principal shares that key; the principal's `/v1`, MCP and `/api/search` calls share the other. So a person browsing cannot starve their own agents, and a cross-site link to a page that runs batch work cannot use up their agents' batch slots (or the reverse). Metrics show only `transport="ui"`; neither the principal nor the key appears in any label. Anyone with a token can also sign in to the web UI, so one principal can hold at most twice the caps in all.
- **Classes**, from the tool and its arguments alone: **batch** is `search_code` with `k: null` or `repo_counts` (`mode`, or `select:repo` in a `syntax: "zoekt"` query), `list_refs` with `contains_commit`, `compare_revisions`, `where_else` with a `snippet` target or `mode: "near"`, `verify_claims`, `search_sets`, the `lf_deps_*` tools, the `lf_nav_*` tools other than `lf_nav_outline`, and every `/api/search` request; **interactive** is everything else.
- **A call that runs several searches** (`verify_claims`, `search_sets`, a `where_else` or nav call) holds one batch slot for the whole call: its searches run one after another on that call's thread.
- **A slot is released when the call's work ends**, on every path (an answer, an error, a deadline, a panic). A client that hangs up cancels its call, and the slot is released when the cancelled work stops, not before, so hanging up cannot start more than the cap.
- Refusals are counted in `lf_tool_in_flight_refused_total{tool, transport, class}` and as `outcome="overloaded"` in `lf_tool_calls_total` (operator guide §9.2). They are not timed in `lf_tool_call_duration_seconds`: nothing was run. (Large searches that found no room in the server's memory, and pages of `list_commits` that waited until their time was over for another page of the same listing, operator guide §5, are counted in the same places, and ran in part.) The standalone server's query log records a refusal with `class` set to the class whose cap was hit.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `enabled` | bool | `true` | `false` turns the caps off: any number of calls per principal run at once, bounded only by `[serve.limits] max_connections` and the blocking thread pool. `check-config` warns. |
| `interactive` | integer | `16` [T] | Interactive calls one principal may have running at once. 1 to 1024. `0` is refused (it would refuse every call); use `enabled = false` to turn the caps off. An agent fires about 8 calls per turn (§8.1). |
| `batch` | integer | `2` [T] | Batch calls (and `/api/search` requests) one principal may have running at once. 1 to 1024; `0` is refused as for `interactive`. |

The daemon applies the caps to whatever arm `serve.arm` names, the evaluation arms included. The standalone `lanternfish-server serve` has the caps off unless it is given both `--in-flight-interactive N` and `--in-flight-batch N`: it serves the evaluation arms and parity runs, whose answers must not change.

### `[serve.rank]`

Read by: serve. Read at start (a change needs a restart). Ranked order of `search_code` and `explain_query` (phases R1 and R2; D50, D53). A request asks for it with `order: "rank"`; the answer then names `order: "rank"` and `rank: {profile, version}`, on the `default` arm each row carries a `category` label (`source`, `test`, `docs`, `generated` or `vendored`; never on the evaluation arms, `search_ranked1` included), and no score is ever returned. Ranked order scores every visible match before it answers, so a broad ranked search reaches the verification budget where a canonical one stops at the first k; the budget hint then suggests narrowing or `order: "canonical"`. Canonical answers are unchanged and carry no `rank` field. `order` is offered on the `default` arm only; the evaluation arms strip it from their schemas and refuse it, except `search_ranked1`, whose answers are always ranked. Ranked order is refused on an alt backend (`--backend`).

| Key | Type | Default | Meaning |
|---|---|---|---|
| `enabled` | bool | `true` | Whether `order: "rank"` is accepted. `false` refuses it with `invalid_argument` (a canonical request is never refused), and with it the exposure of the profile name (below). `--arm search_ranked1` refuses to start with `false`. |
| `default_order` | string | `"canonical"` | The order of a request that names none, on the `default` arm (the evaluation arms keep their own). `"rank"` needs `enabled = true`; `check-config` prints a notice when it is set, because ranked order has not yet passed the gates that would make it a default (D50). |
| `profile` | string | `"auto"` | `"auto"`: per request, `open` when the caller's view is every live ref of the pinned generation with no shortfall (no `perm_stale`, sync error, `index_stale`, ref being indexed, unindexed or held repo, or `ref_stale`), else `strict`; anything unknown is `strict`. `"strict"`: always `strict`. `"open"`: the operator opt-in, always `open`. In R1 the two profiles score identically (no `open`-only signal is built yet); the name is still reported. |
| `open_note` | string | absent | Required and not blank with `profile = "open"`, refused otherwise: who decided to accept the exposure (operator guide, "Ranked order"). Logged at every start (`rank_profile_open`). |
| `eval_variants` | bool | `false` | An evaluation facility, not an agent feature. `true`: `search_code` on the `default` arm, from `/v1` and MCP, accepts `rank_eval: {"weights", "score", "profile"}`, which ranks with a whole table named by version (`"weights": "r1"`, the table `search_ranked1` serves, or `"r2"`, the current table pinned by name; combines with the others), with BM25 alone (`"score": "bm25"`), with one term of the weight table zeroed (`"no_word"`, `"no_filename"`, …), or under a forced profile (`"profile": "strict"` always; `"open"` only under `profile = "auto"` for a caller from whom nothing indexed is hidden). The answer's `rank.eval` names the variant. `false`, the web UI and `explain_query` refuse `rank_eval` as an unknown argument; it is in no schema. Needs `enabled = true`; refused with any `arm` but `default`. `check-config` prints a notice when it is on. |

**The profile name is an accepted exposure (D53).** Under `auto`, `rank.profile: "strict"` on a ranked answer tells the caller that something indexed is hidden from them or that their own view has a shortfall, and its change over calls tells them when that became true. It never says which ref, how many, or any name. Set `profile = "strict"` (the profile is then constant) or `enabled = false` to remove it.

The standalone `lanternfish-server serve` takes the same settings as `--rank-enabled true|false`, `--rank-default-order canonical|rank`, `--rank-profile auto|strict|open`, `--rank-open-note` and `--rank-eval-variants true|false`.

### `[serve.tls]`

Read by: serve (and the ops listener with `[ops] transport = "tls"`). In-process TLS on rustls with the ring provider, **TLS 1.3 only**, ALPN `http/1.1`. Read at start: replacing a certificate needs a restart. `check-config` loads all of it, so a bad PEM or a key that is not the certificate's fails there. A `[serve.tls]` table that no listener uses is refused.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `cert_file` | path | required | PEM certificate chain, leaf first. Absolute; a regular file not writable by group or others. |
| `key_file` | path | required | PEM private key (PKCS#8, PKCS#1 or SEC1) of the leaf. Absolute; a secret file (mode 0600 or stricter). |
| `client_ca_file` | path | absent | PEM CA certificates. When set, every client must present a certificate that chains to one of them (mTLS from a proxy); there is no optional mode. `healthcheck` cannot probe an operator listener that requires client certificates. |

### `[serve.limits]`

Read by: serve. Connection hardening of the query listener (threat model G2). Every value is **[T]** (to be tuned on Linux); every key is optional and must be greater than 0.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `max_connections` | integer | `1024` | Open connections at once. Over the cap, new connections wait in the kernel's accept backlog; they are not answered with an error. A closed connection counts until its client has what the system still holds of its reply, for `idle_timeout_s` at the longest. The system holds up to 416 KiB of replies and about 128 KiB of requests for each connection, so plan that much memory times this number, and 16 MiB for connections that wait. At most 65,536. |
| `header_read_timeout_s` | integer | `10` | Time to receive a request head, counted from when the connection waits for one. With TLS the handshake gets its own budget of the same length before it, so a new TLS connection may take up to twice this before its first request head. Must not exceed `request_timeout_s`. |
| `request_timeout_s` | integer | `120` | Time from a request head to its response head. On expiry the call is cancelled and the client gets `503` with error code `timeout`. There is no server-side wall deadline to derive it from, so it is a fixed default. |
| `idle_timeout_s` | integer | `60` | A connection with no request in flight and no traffic for this long is closed; it also closes a client that stops reading a response, and is the time such a client then has for the rest that the system holds (at most 416 KiB, for a few connections more) before it is dropped. Between requests on a kept-alive connection the header-read timeout also runs, so with the defaults an idle keep-alive connection closes after 10 s. |
| `max_request_bytes` | integer | `65536` | Largest request body (REST, `/api/search` and MCP). A larger declared body gets `413` (error code `cap`) before it is read. At most 1 MiB (1,048,576). |
| `max_connection_age_s` | integer | `60` | Age of a connection, from accept, after which it is not kept alive: an idle connection closes at once, one with a request in flight after its response (the response carries `Connection: close`). The other timeouts restart with every request, so without this a client sending a cheap request (even an unauthenticated `/healthz`) every few seconds could keep a slot forever. A connection still open `request_timeout_s + idle_timeout_s` after this (a client reading a response slowly) is closed, and the response is cut short; its place is free `idle_timeout_s` later at the latest. Clients reconnect; a freed slot goes to the oldest connection in the backlog. At most 86,400. |

### `[serve.ui]`

Read by: serve. The browser UI (search, file view, permalinks, sign-in), served on the query listener. Off unless `enabled`. Pages call the same tools as the API, as the signed-in principal. In static mode the UI signs in with a static token; in OIDC mode with the authorization-code flow of `[serve.ui.oidc]`.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `enabled` | bool | `false` | Serve the UI routes (`/`, `/search`, `/file`, `/login`, `/logout`, `/auth/callback` in OIDC mode, `/assets/…`). |
| `public_url` | string | required when enabled | The origin browsers use: `https://host[:port]`, or `http://` on a loopback host in static mode (development). No path, query, fragment or userinfo. Redirect URI, cookie names, and the `Origin` and `Host` checks come from it; no `X-Forwarded-*` header is read. A request whose `Host` is not this authority gets a fixed 400, so a proxy must pass `Host` through. The authority is also added to the hosts `/mcp` accepts. OIDC mode requires https. |
| `session_idle_s` | integer | `28800` [T] | A session unused this long ends. At least 1 and at most `session_max_s`. |
| `session_max_s` | integer | `86400` [T] | A session ends this long after sign-in. In OIDC mode it also ends as soon as its access token is refused (expired, key withdrawn, key set stale). |
| `oidc` | table | absent | OIDC mode: see `[serve.ui.oidc]`. Required in OIDC mode, refused in static mode. |

#### `[serve.ui.oidc]`

Read by: serve. The UI's OAuth client (a confidential web client, separate from the agents' clients). The UI keeps the provider's **access token** in a server-side session and authenticates it on every request exactly as a bearer call, so the token must pass `[auth.oidc]`: its `aud` must contain `auth.oidc.audience`, and with a non-empty `azp_allowlist` this `client_id` must be in it. No refresh token is kept. An ID token is requested only when `scopes` contains `openid` (any other returned ID token is dropped unparsed); then a `nonce` is sent, the ID token is required and checked, it proves the re-prompt after a sign-out (`auth_time`), and it is kept in memory with the session only for the provider sign-out form's `id_token_hint` (D39, operator guide §4.5). `check-config` warns when `auth.oidc.principal_claim = "sub"` (on Entra the access token's `sub` differs per client application: use `"oid"`).

| Key | Type | Default | Meaning |
|---|---|---|---|
| `client_id` | string | required | The UI's OAuth client id. |
| `client_secret` | secret | absent | `file:` or `env:` handle of the client secret. Required unless `token_endpoint_auth = "none"`. |
| `token_endpoint_auth` | string | `"client_secret_basic"` with a secret, else `"none"` | `"client_secret_basic"` (HTTP Basic, id and secret form-encoded first), `"client_secret_post"` (in the body) or `"none"` (public client: `client_id` only). |
| `scopes` | array of strings | required, non-empty | Requested scopes. Must yield an access token for the lanternfish audience (Entra: `["profile", "api://<app id>/<scope>"]`; Dex: `["openid", "profile", "audience:server:client_id:<audience client>"]`). lanternfish does not need `openid`, but some providers refuse a request without it: Dex answers `error=invalid_scope` (the log shows `ui_login_failed outcome=idp_error detail=invalid_scope`); add it then. With `openid`, lanternfish sends a `nonce`, requires and checks the ID token, verifies the re-prompt after a sign-out by its `auth_time`, and can send the provider sign-out its `id_token_hint` (Okta's logout needs it): see the table's introduction and operator guide §4.5. |
| `authorization_endpoint` | string | discovery | Explicit `https://` URL. Set it together with `token_endpoint`, or neither. Required when `auth.oidc.jwks_uri` is set (discovery does not run then). |
| `token_endpoint` | string | discovery | Explicit `https://` URL; see `authorization_endpoint`. |
| `endpoints_cross_origin` | bool | `false` | Allow endpoints on another origin than `auth.oidc.issuer`. |
| `pkce_s256_confirmed` | bool | `false` | Confirms that the provider enforces PKCE `S256`. Required with explicit endpoints, and when the discovery document does not list `S256` in `code_challenge_methods_supported` (Entra's does not). Without it the UI does not start a sign-in (a fixed 503 and `ui_login_pkce_unconfirmed` in the log). |
| `max_concurrent_exchanges` | integer | `16` [T] | Code exchanges (token requests at the end of a sign-in) running at once. A callback past it gets the usual "Sign-in did not complete" page at once (`lf_ui_login_total{outcome="exchange"}`, and `lf_ui_login_exchange_bound_full_total` with a `ui_login_exchange_bound_full` log event) instead of holding a blocking thread for up to the 10 s token timeout while the provider is slow, so unauthenticated callbacks cannot stall tool calls. 1 to 256. |

## `[secrets]`

Read by: every role (each secret read).

| Key | Type | Default | Meaning |
|---|---|---|---|
| `allow_group_read` | bool | `false` | Accept group read (`0640` or `0440`) on a secret file whose group is the daemon's effective group: the Kubernetes `fsGroup` case (set `runAsGroup` equal to `fsGroup`). Group write and any other bit stay refused. |

## `[ops]`

Read by: every role (one listener per process).

| Key | Type | Default | Meaning |
|---|---|---|---|
| `listen` | socket address | required | The operator listener. Must differ from the other listeners. `healthcheck` needs a fixed port (not 0); `0.0.0.0` is probed on `127.0.0.1`. |
| `token` | secret | absent | A bearer token for `/readyz` and `/metrics`. Required when `listen` is not loopback. At least 32 bytes (after a trailing newline is trimmed); `check-config` refuses a shorter one. `/healthz` never needs it. Without a token (R129), `/readyz`, `/metrics` and unknown paths accept only the `Host` values `localhost`, `127.0.0.1`, `::1` and `listen`'s own address (any port), and answer anything else `403 {"error":{"code":"forbidden_host"}}`: the DNS-rebinding defence of the query listener (threat model N15). With a token there is no `Host` check, so a scraper may use any name. |
| `transport` | string | `"loopback"` | `"loopback"`, `"tls"` or `"tls_proxy"`, with the same rules as `[serve] transport` (they apply when `listen` is not loopback, which also needs `token`). `"tls"` reuses `[serve.tls]`; `healthcheck` then speaks TLS and trusts exactly the leaf certificate of `cert_file`. `"published_loopback"` is refused here: the operator listener stays on loopback inside the container. |
| `trusted_proxy_note` | string | absent | With `transport = "tls_proxy"` only: which proxy terminates TLS in front of this listener. |
| `limits` | table | defaults | `[ops.limits]`, below. |

### `[ops.limits]`

Read by: every role. The keys of `[serve.limits]`, for the operator listener; the defaults are the same except `max_connections`, which is `64`.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `max_connections` | integer | `64` | As in `[serve.limits]`. A full operator listener can make `healthcheck` fail. |
| `header_read_timeout_s` | integer | `10` | As in `[serve.limits]`. |
| `request_timeout_s` | integer | `120` | As in `[serve.limits]`. |
| `idle_timeout_s` | integer | `60` | As in `[serve.limits]`. |
| `max_request_bytes` | integer | `65536` | As in `[serve.limits]` (the operator endpoints read no body). |
| `max_connection_age_s` | integer | `60` | As in `[serve.limits]`. |

## `[receiver]`

Read by: sync. Webhooks only wake the scheduler; they are never trusted as permission evidence.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `listen` | socket address | required | The webhook listener. Always answers 204 and never accepts a bearer token. |
| `public_base_url` | string | required | The `http(s)://` URL hosts deliver webhooks to (the listener as seen from the host). |

## `[auth]`

Read by: serve. With `mode = "static"`, `run` in every role and `check-config` also parse the token file at start.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `mode` | string | required | `"static"` (a token file) or `"oidc"` (bearer JWTs from an OIDC IdP). |
| `static_tokens` | path | absent | `static`: the token file, `{"tokens": [{"blake3": "<hex>", "principal": {"id": "…", "display": "…"}}]}`. Mode `0600` or stricter. Hash a token with `lanternfish-daemon token-hash` (reads stdin). Required in static mode. Unknown keys are refused; `blake3` is 64 lowercase hex, a hash appears once, and a principal id is 1 to 256 bytes with no whitespace or control character. `check-config` parses it as `run` does; errors give a line and column or an entry index, never the file's content. |
| `oidc` | table | absent | `oidc`: see `[auth.oidc]`. Refused in static mode. |
| `enrollment_key` | secret | absent | `static`: turns on enrolled principals (`eval:<name>`, `lanternfish-daemon principal`). A `file:` secret of exactly 32 bytes, read like every secret file (owner and mode checked), outside `data_dir`. Its id is pinned in the store at the first `principal add`; a daemon or CLI with another key refuses enrolled tokens and writes. Refused with `mode = "oidc"` and under `transport = "published_loopback"`. Create one with `head -c 32 /dev/urandom`, or replace it with `lanternfish-daemon rotate-enrollment-key`, which suspends every enrolled principal until `principal rotate`. |
| `trial_ends` | date | absent | `YYYY-MM-DD`: the evaluation's last day (UTC, to the end of the day). Required with `enrollment_key` and refused without it; at most 90 days ahead. Every `principal add` and `rotate` expires at the earlier of `--until` and this date. |

## `[auth.oidc]`

Read by: serve. Every authentication failure is the same 401; nothing falls back to a weaker mode.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `issuer` | string | required | The exact `iss` value, `https://`. |
| `audience` | string | required | Must appear in the token's `aud`. The lanternfish resource, not an OAuth client id. |
| `resource` | string | absent | The public `https://` URL MCP clients use for this server, usually the `/mcp` endpoint behind your proxy or TLS name (for example `"https://search.example.com/mcp"`); no userinfo, query, fragment or percent-encoding; the host is a DNS name (labels of 1 to 63 bytes, not starting or ending with `-`, at most 253 bytes), an IPv4 address or a bracketed IPv6 address. Set, the query listener serves RFC 9728 protected resource metadata, `{"resource": <this>, "authorization_servers": [<issuer>]}`, without authentication at `/.well-known/oauth-protected-resource<path>` (for the example, `/.well-known/oauth-protected-resource/mcp`; only there, the root path belongs to the bare origin), and every 401 carries `WWW-Authenticate: Bearer resource_metadata="https://<host>/.well-known/oauth-protected-resource<path>"`, which MCP clients follow to find the IdP. The document is fixed at start from this key and `issuer`, never from request headers. It does not change token checks: `aud` must still contain `audience`. Absent: no document, and the challenge is plain `Bearer`. Static mode never serves one. The document answers `GET` (and `HEAD`) with `Access-Control-Allow-Origin: *` and answers an `OPTIONS` preflight with 204 (`Access-Control-Allow-Origin: *`, methods `GET, HEAD, OPTIONS`, headers `Authorization, Content-Type, MCP-Protocol-Version`, max age 86400); no credentials are allowed and no other route has CORS headers. `scopes_supported` is not published. Optional (D54), but `check-config` warns when OIDC is on without it, when it differs from `audience` (compared byte for byte, including a trailing `/`), and when its host differs from the host of `serve.ui.public_url` (compared only when the web UI is enabled; `receiver.public_base_url` is the webhook receiver's and is not compared). |
| `jwks_uri` | string | discovery | Explicit key set URL (`https://`). Absent: read from the issuer's discovery document. |
| `jwks_cross_origin` | bool | `false` | Allow a `jwks_uri` on another origin than `issuer`. |
| `algorithms` | array of strings | `["RS256", "ES256"]` | A subset of `RS256`, `ES256`. |
| `principal_claim` | string | `"sub"` | The claim the principal id comes from. It keys every link and grant, so it must be immutable and never reassigned: `check-config` refuses the user-editable standard claims (`email`, `preferred_username`, `name`, other profile claims), Entra's renamable `upn` / `unique_name`, and `login`. Use the provider's immutable user id: `sub` on Keycloak and Dex, `oid` on Entra, **`uid` on an Okta custom authorization server** (whose access-token `sub` is the user's login, a renameable and reusable username). Operator guide §4.3 has the table. **At run time, a token whose value looks like a reusable login is refused** (D39), on agent calls and UI sign-ins alike, with the same 401 or sign-in failure page as any other refusal: the value contains `@`; or it equals the token's `email`, `preferred_username`, `upn`, `unique_name` or `login` claim (case-insensitively); or the token has Okta's shape (`uid` and `cid` present) and this key is `sub`. The operator sees `lf_auth_failures_total{reason="reusable_login"}`, `lf_oidc_reusable_login_total{cause}` and one `oidc_principal_looks_like_login` warning per cause per minute, naming the claim, the cause, which of `uid` / `oid` / `sub` the token carries, and the fix (never the value). `check-config` warns when the issuer is on an Okta domain with `sub`, and when a `[[principal]] id` contains `@`. A login without `@` that equals no other claim is not detected: choosing the immutable claim is the defence. |
| `principal_claim_is_stable` | string | absent | Your statement that `principal_claim`'s values are never renamed or reused, which turns the run-time login refusal off, except for Okta's access-token shape (`uid` and `cid` present with `principal_claim = "sub"`), which stays refused because its immutable `uid` is always there. Its value is the claim's name again and must equal `principal_claim` (`check-config` refuses a mismatch, so changing `principal_claim` drops the statement). It never admits a claim `check-config` refuses. Set it only when the provider documents the claim as immutable and never reassigned and its values may contain `@` (some service-account or workload ids); `check-config` then warns, every time, that a renamed or reused value inherits everything granted to it. |
| `principal_prefix` | string | required | Non-empty (for example `"oidc:"`). Prefixes every OIDC principal id, so an IdP user never collides with a configured principal; configured principals must carry it too. |
| `display_claim` | string | absent | A claim used only for display: in logs, and as the name in the web UI's header (`[serve.ui]`). Absent: the principal id (`oidc:<sub>`) is shown. Never an identity, never a key for links or grants; a user-editable claim such as `preferred_username` is acceptable here, but the signed-in person can then choose the name shown to them. `[[principal]] display` is not used for OIDC callers. |
| `leeway_s` | integer | `60` | Clock skew allowed on `exp`, `nbf` and `iat`, and (UI, D39) on an ID token's `auth_time` against a sign-out: an IdP clock further behind refuses re-authenticated sign-ins (operator guide §4.5). At most 300. |
| `max_token_age_s` | integer | absent | Refuse tokens whose `iat` is older than this. |
| `require_at_jwt` | bool | `false` | Require the `at+jwt` token type (RFC 9068 access tokens). |
| `azp_allowlist` | array of strings | `[]` | When non-empty, `azp` must be one of these; a token without `azp` is refused. Only `azp` is read, not `cid` or `client_id`: Okta access tokens carry no `azp` unless you add a custom `azp` claim (`app.clientId`) on the authorization server. Empty: any client the IdP issues the audience to is accepted. Whether `cid` / `client_id` should also be read is an open question. |
| `require_claims` | table | `{}` | Extra claims a token must carry; see `[auth.oidc.require_claims]`. |
| `ca_file` | path | built-in roots | Absolute PEM CA bundle for the IdP's TLS. Absent: the Mozilla root set compiled into the binary (`webpki-roots`), not the operating system's trust store, which is enough for a public IdP such as Okta. Set, it **replaces** the built-in roots, so it must hold every CA the IdP's chain needs. To keep the public roots as well, start from the system list: `cat /etc/ssl/certs/ca-certificates.crt company-ca.pem > /etc/lanternfish/oidc-ca.pem` (Debian and Ubuntu). |
| `jwks_refresh_max_s` | integer | `3600` [T] | Upper bound of the key set refresh interval. |
| `jwks_min_refresh_interval_s` | integer | `60` [T] | A token with an unknown key id triggers at most one refetch per this interval. |
| `jwks_max_stale_s` | integer | `86400` [T] | Past this age of the last successful key set fetch, every token is refused and `/readyz` reports not ready. |
| `idp_link_ttl_s` | integer | `86400` [T] | An IdP link expires this long after the token's `exp`. |
| `link_claims` | table | `{}` | IdP link claims per host; see `[auth.oidc.link_claims.<host id>]`. |

### `[auth.oidc.require_claims.<claim>]`

Each entry is `<claim> = "value"` (the claim must equal the value) or `<claim> = { contains = "value" }`:

| Key | Type | Default | Meaning |
|---|---|---|---|
| `contains` | string | required | The claim (a string or an array of strings) must contain this value. |

### `[auth.oidc.link_claims.<host id>]`

A claim that carries the user's stable account id on that host. It must be a claim the IdP admin controls: user-editable claims such as `email` or `preferred_username` are refused by `check-config`. An operator link to the same account wins over an IdP link.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `claim` | string | required | The claim name. |
| `form` | string | `"id"` | Only `"id"` (the host's stable account id). |

## `[perms]`

Read by: sync (sweeps) and serve (freshness).

| Key | Type | Default | Meaning |
|---|---|---|---|
| `max_staleness_s` | integer | `86400` [T] | Past this age of their permission evidence, repos are denied (D4), public ones included: a public repo's evidence is the last permission read that saw it public; a permission derived from stored facts (GitLab internal projects, Gerrit cached probe answers, Gitea site admins) counts from the read it was derived from. Age is judged at the store's clock high-water mark when this machine's clock is behind it (`reset-clock-mark`, operator guide §10). Greater than 0. |
| `active_window_s` | integer | `604800` [T] | The activity window of principals for user-centric sync. Accepted and validated, but not read by this build (the active-principals set is not built). |
| `public_visible_to_all` | bool | `true` | Public (anonymous) grants apply to every authenticated principal, not only to principals linked on that host. |
| `repo_sweep_interval_s` | integer | `900` [T] | Interval of the repo-centric permission sweep. |
| `user_sync_interval_s` | integer | `900` [T] | Interval of the user-centric permission sync. |
| `view_cache_ttl_s` | integer | `30` [T] | Age bound of a cached per-principal view; a backstop to the store's epoch key. |

## `[sync]`

Read by: sync. All [T].

| Key | Type | Default | Meaning |
|---|---|---|---|
| `min_interval_s` | float | `45.0` | Scheduler floor between polls of one repo. |
| `max_interval_s` | float | `28800.0` | Scheduler ceiling between polls of one repo. |
| `tick_ms` | integer | `1000` | Longest sleep of a host's sync loop between ticks. |
| `stale_lock_age_s` | integer | `120` | Git lock files older than this are treated as left by a killed writer and removed. |
| `location_max_age_s` | integer | `1800` | Bitbucket Cloud: how long a complete repository listing confirms each repository's clone URL. Within it, a poll of a repository that has not failed since its last success skips the location read before its advertisement; every check after the advertisement still runs. Aged from the listing's start. At most `3600`; `0` turns the skip off. Other hosts read the location at every poll. |
| `confirm_lag_max_s` | integer | `3600` | The longest a poll may rely on a listing confirmation instead of a location read of its own. Past it the read runs anyway, so the time an answer reports as checked never trails the poll by more. At most `14400`. |
| `fsck_objects` | bool | `true` | git checks every object it receives before any ref moves (`transfer.fsckObjects`, `fetch.fsckObjects`; threat model G8). A fetch git refuses changes nothing: the repo keeps serving its previous content, answers carry a `sync_error` entry in `skipped[]` with `complete: false` for callers who can see the repo, and the fetch is retried with backoff. Malformed identity and date lines of commits and tags, and zero-padded tree modes, are accepted (warnings). Turning it off accepts any object the host sends. |

## `[index]`

Read by: index. All [T].

| Key | Type | Default | Meaning |
|---|---|---|---|
| `debounce_ms` | integer | `2000` | Wait this long after a change before indexing. |
| `max_delay_s` | integer | `10` | Index at the latest this long after the first pending change. |
| `resync_s` | integer | `300` | Full desired-state check interval, even without a wake-up. |
| `disk_floor_gb` | integer | `70` | Free space the index role keeps on the data volume. A build that would cross it fails and says so. |
| `compact` | table | see `[index.compact]` | When overlays are merged into a fresh base. |
| `nav` | table | see `[index.nav]` | Syntactic navigation sidecars and the `lf_nav_*` tools. |
| `scrub` | table | see `[index.scrub]` | Background re-check of every served document's checksum. |
| `content_verify` | string | `"first-read"` | Checksum checks on the serve role's reads. `"first-read"`: each document is checked the first time it is read after its index files are opened (a corrupt document then fails every query that reads it, never answering without it), and `[index.scrub]` re-checks. `"off"`: never checked and no scrub; **a corrupt byte in the index's content can then give a wrong answer marked complete**, as before per-document checksums. Checksums are written at index time either way, so switching back needs no rebuild. `check-config` prints a notice when off; the daemon logs the mode at start (`content_verify`) and reports it in `/readyz` and `/metrics`. Read by the serve role. |
| `max_content_bytes` | integer | `2097152` | Files larger than this many bytes (2 MiB by default; 1 to 16,777,216, the 16 MiB content ceiling) are searchable by path only, and every answer that covers one lists it in `skipped[]` as `file_too_large` (D42). The index records the value it was built with. Changing it, or upgrading from a version with the fixed 1 MiB cap, makes the index role run **one full rebuild**; meanwhile the old generation keeps answering, and updating, under its own cap (`/readyz` `content_rules.rebuild_pending`, `/metrics` `lf_content_rules_rebuild_pending`; log `content_rules_rebuild`). The rebuild needs disk for a second base, like a compaction: without it, it is deferred (`content_rules.rebuild_deferred`, log `content_rules_rebuild_deferred`). A larger cap costs build time, disk and verification time roughly in proportion to the extra bytes. Read by the index and serve roles. |
| `always_index_content` | array of strings | `[]` | Path globs (the `glob` tool's syntax; at most 256) whose files have their content indexed even when larger than `max_content_bytes`, up to the 16 MiB content ceiling (16,777,216 bytes, the upper bound of `max_content_bytes` too). Upgrading from a version whose ceiling was 2 MiB rebuilds an index with globs once. Always globs never index binary files, LFS pointers, symlinks or submodules. Globs match the repo-relative path in every repo. Changing the list rebuilds the index once, as for `max_content_bytes`. Read by the index role. |
| `never_index_content` | array of strings | `[]` | Path globs (at most 256) whose files are searchable by path only, listed in `skipped[]` and tree listings as `excluded_by_config` (the pattern is never shown). Beats `always_index_content`. Every tool treats an excluded file exactly as it treats a file over the cap (`file_too_large`), with this reason instead: `read_file` answers `not_text`, `compare_revisions` leaves its patch out with the reason on the row and in `skipped[]`. **These globs control what is indexed and searched. They are not an access control and must not be used to hide secrets**: the file's path, size and existence stay visible to everyone who sees the repository, and its content stays readable wherever the repository is (its code host, any clone). The alt search backends (`serve --backend rg|zoekt`, `lanternfish-rg-checkouts`) refuse an index built with either glob list. A blob also present at a path no glob excludes is searchable there. Changing the list rebuilds the index once. Read by the index role. |
| `on_format_mismatch` | string | `"rebuild"` | What happens when the index on disk has another format (after an upgrade; it fails to open with "rebuild the index"). `"rebuild"`: the index role moves `index/` aside to `index.old-<ms>` (only when the free space holds a second copy above `disk_floor_gb`; otherwise it retries and says so), builds a fresh index from the store and the mirrors, and deletes the old directory after the first publish (only the one it moved aside; when the refused bytes cannot be told from damage it keeps it and logs `index_rebuild_kept_old` at error, for the operator to check and delete); meanwhile the query listener answers every authenticated request `503 not_ready` and `/readyz` says `rebuilding`. `"fail"`: the process exits with the index's error. Read by the index and serve roles. |

### `[index.compact]`

| Key | Type | Default | Meaning |
|---|---|---|---|
| `overlay_doc_ratio` | float | `0.05` | Compact when overlay documents exceed this fraction of the base's. |
| `overlay_byte_ratio` | float | `0.10` | Compact when overlay bytes exceed this fraction of the base's. |
| `min_interval_s` | integer | `3600` | Minimum time between compactions. |
| `update_cost_ratio` | float | `0.25` | Compact when the last update took longer than this fraction of the last full build. |

### `[index.scrub]`

Read by the serve role. A document's checksum is checked the first time it is read after its index files are opened; the scrub re-hashes every served document so that a byte going bad later is caught within one interval plus one pass, or two passes when a pass outlasts the interval (a warning is logged when a pass overruns). On a mismatch the document fails every later read, the daemon logs it (once a minute at most) and, when the index role runs in the same process, compacts.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `interval_hours` | float | `24` | Time between the starts of two full passes; the first starts one interval after the serve role starts. `0` disables the scrub. |
| `max_mib_per_s` | integer | `32` | At most this many MiB hashed per second. `0` disables the scrub. |

### `[index.nav]`

Read by: index (sidecar builds), serve (the `lf_nav_definitions`, `lf_nav_references` and, on the `default` arm, `lf_nav_outline` tools). Off by default. The parse workers are this binary re-run as the hidden `lanternfish-daemon __nav-worker`, with a cleared environment and resource limits.

The limits are part of the nav scheme. Turning nav on, or changing a limit, leaves the current generation nav-unavailable (every row answers at the search tier, `nav: "unavailable"`) until a compaction rebuilds it. The index role schedules that compaction on its own (reason `nav_unavailable`) at a fixed slot: `min_interval_s` of `[index.compact]` after the daemon starts (or after its first build), then every `resync_s` of `[index]` while the worker pool cannot start or the disk headroom of `[index.compact]` refuses it. Ref changes never move or trigger it.

If the worker pool cannot start (the executable cannot be spawned, or no worker completes its handshake): a first build publishes without nav; an update or compaction of a nav generation publishes nothing, logs `nav_infrastructure`, counts `lf_index_nav_infra_skips_total`, and is retried with backoff, like a disk-floor refusal. The old generation keeps serving. `enabled = false` is the escape.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `enabled` | bool | `false` | Build nav sidecars and serve the `lf_nav_*` tools: three on the `default` arm, two on `lean`, `search`, `deps`, `deps_where` and `full` (the frozen arms refuse nav). Read by the index and serve roles; set it the same for both. |
| `workers` | integer | half the cores, 1 to 4 | Parse worker processes (1–64). |
| `timeout_ms` | integer | `10000` | Wall-clock backstop per file parse (1–600000); a file over it is recorded as `timeout` and answers at the search tier. |
| `worker_memory_mb` | integer | `1024` | Address-space limit of each worker process. |
| `max_file_bytes` | integer | `1048576` | Larger files are not parsed (`too_large`); at most 67108864. |
| `max_line_bytes` | integer | `65536` | A file with a longer line is not parsed (`long_lines`). |
| `max_nesting` | integer | `1024` | Deeper nesting is not parsed (`too_deep`). |

## `[scip]`

Read by: index. Off by default. The index role looks through a store of [SCIP](https://github.com/sourcegraph/scip) indexes that something else has made (a CI job, for example), every five minutes, and keeps prepared data for the served commits beside the index. **Nothing serves that data in this version**: no tool and no answer depends on it. It needs `[index.nav]` with `enabled = true`; without it `check-config` and `run` refuse the section. Whatever is wrong with the store or with an index costs no update of the index, and is told in the log (`scip_*`, operator guide §9).

A store is a directory with an empty file `.lanternfish-store` in it, and a directory `<repo id>/<commit>/` for each indexed commit, where `%` and `/` in the repository's id are written `%25` and `%2F`. It holds the `.scip` files and, written last, `index.json`, which names each with its size, its SHA-256 and the directory it was made in. What is filed under a commit is disclosed to every reader of that commit, as a checked-in file would be. The daemon only reads the store.

**Withdrawing an index.** Have its `index.json` list no index: that takes the data away with the next look that is published. Or delete the `index.json` or the commit's directory: that takes it away once it was found gone in two looks running. An empty or unavailable store withdraws nothing. Anything else keeps the data that is there, for as long as it lasts:

- an `index.json` that cannot be parsed, is too large, or names another repository or commit;
- files that are not those that the `index.json` lists, or too many of them;
- a read of the commit that fails or takes too long each time;
- a commit whose tree has a path twice (only with `fsck_objects = false` or an `fsck_skip`);
- a daemon that cannot find out what is served (`scip_pass_skipped`): then nothing at all is withdrawn.

The log names the commit and the reason (`scip_refused`), or why the look led to nothing. With an `[ops] token`, `/metrics` has counts (`lf_scip_*`, operator guide §9.2).

| Key | Type | Default | Meaning |
|---|---|---|---|
| `store` | path | absent (off) | Absolute path of the store. It may be missing for a while: what was prepared stays. |
| `refs` | array of strings, 1 to 256 | absent (each repository's default branch) | Globs over the full ref name, each under `refs/heads/` or `refs/tags/`. Only a commit that such a ref serves has data. They replace the default: a default branch that no pattern takes has none. `*` stops at a `/`, `**` is any number of segments. |

**Taking the section out.** Without the section, or without `store` in it, all SCIP work stops at the next start. Nothing is cleaned up. Tables that were already written stay in their index segments until those segments are replaced, and are not read while the section is absent. The directory `scip-staging` in the index directory stays too; you may delete it while the daemon is stopped.

## `[history]`

Read by: serve (the `file_history`, `blame`, `line_history`, `list_commits` and `read_commit` tools). Off by default. Served on the default arm only: `enabled = true` with any other `serve.arm` fails `check-config`. The tools walk the bare mirrors read-only, starting only from the pinned commits of refs the caller can see; no lock is taken and nothing is written.

`line_history` follows every parent of a merge. It may list a commit that only deletes lines next to or inside the requested range, and the commits that wrote the deleted lines. This happens where merged branches each carry a different part of the range. `git log -L` along any one of those branches would not list these commits.

When the web UI serves history, **Commits** on a repository tree opens the commit list for that ref. Filter by author, date or changed path. Select a commit to see its message, parents and changed files. **Show patches** requests the diff against its first parent, or against the empty tree for a root commit. If a page reaches a budget, the completeness panel gives the reason and a continuation link appears when one is available.

The table lists the supported settings for the history tools.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `enabled` | bool | `false` | Serve the history tools and their web pages. |
| `content_search` | bool | `false` | Search over diffs and messages (slice S5). Only `false` is accepted. |
| `show_emails` | bool | `true` | Serve commit emails. `false` serves every email as the empty string, replaces a name that contains an at sign (`@`, `﹫`, `＠` or the tag character U+E0040) with `(redacted)`, and drops the `<…>` part of every trailer (`Signed-off-by:` and the like) in subjects, redacting a trailer value that still holds an at sign. |
| `cursor_max_age_idle_s` | positive integer | `3600` [T] | Seconds a history cursor chain can go without another page. Each page renews the chain's idle time. |
| `cursor_max_age_abs_s` | positive integer, at least `cursor_max_age_idle_s` | `21600` [T] | Maximum seconds from the chain's first request. At either age limit the server returns `snapshot_expired` and the client can start a new search. |
| `blame_max_lines` | integer | `500` [T] | Most lines one `blame` call serves (1–10000). |
| `spill_max_bytes` | positive integer | `2147483648` | Total bytes of retained history keys per serve process. |
| `spill_max_chains` | positive integer | `64` | Maximum searches holding retained keys across all principals on the server. |

With `enabled = true` on a serve role, `check-config` and `run` also refuse an existing `data_dir/history-spill` that is not a private directory (a symlink, or any group or other permission bit): the server would refuse every spill in it. An absent directory is fine; the server creates it with mode 0700.

## `[deps]`

Read by: index (builds the graph), serve (will serve it). The daemon is to build a dependency graph of the indexed repositories by itself, from their default and release branches. This version has no builder and serves nothing from a graph, so `check-config` and `run` refuse `enabled = true`. The other keys are checked now and have no effect yet. With `enabled = false` the index role removes `data_dir/deps/` at start when a build of lanternfish made it (its file `lock` says so; any other `deps/` stays as it is): nothing reads it then, and it can always be built again. With `enabled = true` a build makes that directory, or takes one that is empty (but for an empty `lost+found` of root) and belongs to the daemon's user; any other that no build of lanternfish made is refused and stays as it is, and the log says so.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `enabled` | bool | `false` | Build the graph (index role) and serve its tools and pages (serve role). Only `false` is accepted in this version. With any other `serve.arm` than `default` (`lean` included), `true` is refused as well. |
| `build_memory_mb` | integer, at least 512 | `1024` [T] | Memory of one build in MiB. Above it a build ends itself, and the previous graph stays. |
| `release_files` | integer, at least 1 | `1000` [T] | Dependency files read in release branches, per repository. |
| `release_names` | array of strings | absent (the built-in rule) | Path globs over the branch name after `refs/heads/`. They replace the built-in rule for release branches as a whole. `*` stops at a `/`, and case counts. `[]` reads default branches only. |

The built-in rule takes these branches as release branches and ignores case:
- `release` and `stable`;
- a name that starts with `release`, `releases`, `rel`, `hotfix`, `support`, `maintenance`, `stable` or `unmaintained`, followed by `/`, `-` or `_` (`release/2026.1`);
- a name without a `/` that ends in `-stable` or `.x` (`3.2.x`);
- a version with at least one dot, with or without `v` (`2.8`, `v0.13`);
- `branch-` or `branch_` and a number (`branch_10_2`).

It never takes a name that starts with `release-please--` or has the form `backport-<number>-to-...`. The default branch is always read, whatever its name. Tags are not read.

## `[quickstart]`

Read by: serve. The quick start's `init` writes it when its scan counted something it could not search: a repository or directory that may hold one, or a checked-out commit that is not indexed (the operator guide's "What the scan skips" lists what counts: shallow and partial clones, names it cannot index, a detached checkout on no local branch or tag, a symlink to a repository the scan did not take, and others; a symlink to anything else never counts). Do not write it by hand. While it is present, every answer to `principal` is incomplete (`complete: false`) with one `setup_skipped` entry in `skipped[]`: an empty scope, the count, and a hint that names no directory. No other principal's answers change. With the default `[serve.api_search]`, `/api/search` answers 422 for that principal. Fix the skipped directories and run `up` again; `init` leaves the table out when nothing is skipped.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `skipped` | integer | required | How many of the scan's skipped entries may hide a repository. At least 1. |
| `principal` | string | required | The one principal told. Must be a configured `[[principal]]`. |

## `[[host]]`

Read by: sync (talks to the host), serve (display prefix, staleness). One table per code host.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `id` | string | required | Stable host id, unique. Used by links, grants and `link_claims`. Never change it after the first sync. |
| `kind` | string | required | `"plain_git"`, `"gitea"`, `"forgejo"`, `"gerrit"`, `"bbc"` (Bitbucket Cloud), `"github"` (GitHub.com organisations or GitHub Enterprise Server), `"gitlab"` (self-managed GitLab, minimum 17.4, tested live on CE 19.6.2), `"ado_services"` (Azure DevOps Services) or `"ado_server"` (Azure DevOps Server). |
| `display` | string | `id` | The `repo_id` prefix agents see. |
| `base_url` | string | required | The host's origin. `https://` for every kind except `plain_git`, whose remotes are listed per repo. GitLab: the bare origin, no path and no trailing slash (instances under a relative URL root are not supported). A `git://` `base_url` needs `allow_insecure_git_protocol`. |
| `ca_file` | path | default roots | Absolute PEM CA bundle for the host's TLS. Absent: REST calls trust the Mozilla root set compiled into the binary (not the operating system's trust store), and git uses its own TLS defaults. Set, it is the only CA both trust (git gets it as `http.sslCAInfo`). |
| `sync_identity` | table | absent | The host credential; see `[host.sync_identity]`. Required by the sync role for API hosts. |
| `policy_file` | path | every branch and tag | A TOML branch policy: which refs are indexed. On a `gerrit` host, `refs.max_refs` and `refs.max_tags` are refused by `check-config` and at start, in any `[[policy]]` and in `[default]` (D78): Gerrit can let a reader see some refs of a repo and not others, and a cap counts every ref, so refs a reader cannot see would decide which of theirs are indexed (threat model P24). Bound the index with `refs.include`, `refs.exclude` or `refs.active_within` instead. |
| `webhooks` | bool | `false` | Requests webhook registration. GitLab refuses `true` because the daemon has no GitLab receiver. Leave it `false` for polling. |
| `max_staleness_s` | integer | `perms.max_staleness_s` | Per-host override of the D4 bound. Greater than 0. |
| `anonymous_public` | bool | unset (closed) | Gitea, Forgejo and GitHub Enterprise Server (`github` with `deployment = "server"`) only: the instance lets anyone read public repos without signing in (on GHES: it is not in private mode). Unset, public repos are treated as sign-in only. Refused on a GitHub.com (`cloud`) host, where public is always anonymous. |
| `ado` | table | absent | Azure DevOps only; see `[host.ado]`. |
| `repo` | array of tables | `[]` | Plain git only: the inventory, `[[host.repo]]`. |
| `bbc` | table | absent | Bitbucket Cloud only; see `[host.bbc]`. |
| `github` | table | absent | GitHub only, and required there; see `[host.github]`. |
| `gitlab` | table | absent | GitLab only; see `[host.gitlab]`. Optional: every key has a default. |
| `fsck_skip` | array of tables | `[]` | Object checks downgraded to warnings for matching repos: `[{ repo = "<repo path glob>", ids = ["duplicateEntries"] }]`. `repo` is matched against the repo path (the repo id without its `<host>/` prefix), with policy-glob syntax. `ids` are git fsck msg-ids from a closed list: `duplicateEntries`, `badFilemode`, `treeNotSorted`, and the ids that are always downgraded (identity and date lines, and `zeroPaddedFilemode`). Ids that protect checkout or path safety (`hasDotgit`, `hasDotdot`, `hasDot`, `fullPathname`, `nulInHeader`, `badTree`, `badObjectSha1`, every `gitmodules*` and `*Symlink` id) are refused by `check-config`. Use it only for a repo whose history git refuses (`object_check_failed` in the log names the msg-id). |
| `allow_insecure_git_protocol` | bool | `false` | Plain git only: allow `git://` repo URLs. `git://` is plaintext and unauthenticated, so anyone on the network path can change the content and refs that get indexed (threat model G11). Without it, `check-config` refuses `git://` URLs and every git command of the host runs with `protocol.git.allow=never`. Prefer `https://`. |

### `[host.sync_identity]`

The same keys apply to `[host.bbc.inventory_identity]`, `[host.bbc.hooks_identity]` and `[host.github.hooks_identity]`.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `cred_kind` | string | required | What the secret is. Bitbucket Cloud: `"api_token"` or `"access_token"` (`"app_password"` is refused). Azure DevOps Services: `"scoped_pat"`; Server: `"pat"`. GitHub: `"github_app"` (recommended; the secret is the App's PEM private key), `"pat"` (classic) or `"fine_grained_pat"` (`"oauth_app"`, `"password"`, `"basic"` and `"deploy_key"` are refused). GitLab: `"pat"` (an administrator's personal access token; deploy, group, project and service-account tokens are refused). Gitea, Forgejo, Gerrit: a label for the token. |
| `secret` | secret | required | `file:` or `env:` handle of the credential. |
| `username` | string | absent | Gerrit: the account name for HTTP Basic (required there). |
| `scopes` | array of strings | `[]` | The token's declared scopes. Gitea: `"all"` = full scope, which user-centric sync needs. GitLab: `"sudo"`, `"read_api"` (or `"api"`) and `"read_repository"` (or `"api"`) are required; add `"admin_mode"` when the instance has Admin Mode on. The adapter checks the declaration against the token. |
| `expires_at` | string | absent | Bitbucket Cloud only (refused on every other kind): the token's expiry as chosen when it was created, `YYYY-MM-DD` (read as 00:00 UTC that day) or an RFC 3339 time. Bitbucket does not report an API or access token's expiry over REST, so this is the only way the daemon knows it. The sync role validates each Bitbucket identity (`perms`, `inventory`, `hooks`) at its first permission round and daily: `bbc_credential_check` in the log (warnings at 30, 7 and 1 days; an expired token is rejected), and `lf_bbc_token_days_left{host,role}` and `lf_bbc_credential_ok{host,role}` on the operator listener. Undeclared, the check warns "expiry unknown" and days left is −1. |

### `[[host.repo]]`

Plain git has no listing API, so the inventory is configured.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `path` | string | required | The repo's path under the host's display prefix: agents see `<display>/<path>`. |
| `url` | string | required | The remote: `https://`, or `git://` when the host sets `allow_insecure_git_protocol` (never `file://`). Also the repo's stable id, which `[[grant]]` refers to. |
| `default_branch` | string | remote `HEAD` | Full `refs/heads/…` name. |
| `visibility` | string | `"private"` | `"private"` (only `[[grant]]` principals) or `"public"` (every authenticated principal). |

### `[host.bbc]`

Bitbucket Cloud (`kind = "bbc"`). `base_url` is the REST origin (`https://api.bitbucket.org`); `sync_identity` is the permissions identity, an `api_token` of a dedicated workspace-admin account.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `workspaces` | array of strings | required | Workspace slugs to index; never discovered. |
| `workspace_uuids` | table | `{}` | Pins, slug → uuid (`acme = "{…}"`; take it signed in as a workspace owner, for example `GET /2.0/user/workspaces`, operator guide §2.2). A pinned workspace is read by its uuid and its slug is never resolved. Without a pin, the slug's first resolution is pinned in the store. A pin that differs from the stored one confirms a change (logged as `bbc_workspace_repinned`). Each key must be a configured workspace. |
| `git_base` | string | `https://bitbucket.org` | The git origin clone URLs are built on. |
| `inventory_identity` | table | `sync_identity` | A separate inventory identity (an `access_token` or another `api_token`). |
| `hooks_identity` | table | absent | The webhook identity (an owner's `api_token`). |
| `scaled_rest_per_hour` | float | absent | Scaled REST limit of an access-token inventory identity, 1000 to 10000 per hour. |
| `perms_rest_per_hour` | float | `1000` | The REST calls per hour the daemon allows the permissions identity (`sync_identity`): its permission sweeps, per-repo permission reads and credential checks, metered at 80 %. 1 to 10000. The default is an inference: Bitbucket documents 1000 per hour for `/2.0/repositories/*`, not for the permission endpoints. Lower it if the host throttles the sweep; limits learned from response headers lower it further. With no `inventory_identity`, the one token's bucket uses this limit, but never more than 1000 per hour: that token's listings and per-poll repository reads (`/2.0/repositories/*`, documented at 1000 per hour) spend the same bucket, and every one of those calls is metered. The same cap applies when the permissions token shares its secret with the hooks token, and when another sync token (inventory or hooks) belongs to the same Bitbucket account: Bitbucket counts the REST allowance per account, so those tokens share one bucket of 1000 per hour (800 used), whatever this is set to. |
| `user_listing_denies` | bool | `true` | A complete user listing that omits a repo is deny evidence (fail closed). |
| `user_calls_per_hour` | integer | `50` | The adapter's cap on each user's hourly REST allowance. |
| `page_len` | integer | `100` | Rows per REST page, 1 to 100. |
| `user_token` | array of tables | `[]` | Delegated user tokens, `[[host.bbc.user_token]]`. |

### `[[host.bbc.user_token]]`

One delegated OAuth access token per linked account. The secret is re-read on every use, so an external refresher can rotate the file in place.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `account` | string | required | The Bitbucket account uuid (`{…}`, lowercase). It must also be a principal's link on this host. |
| `secret` | secret | required | The token handle. |
| `scopes` | array of strings | `["repository"]` | The token's declared OAuth scopes; `repository` is required. |

### `[host.github]`

GitHub (`kind = "github"`), GitHub.com organisations or GitHub Enterprise Server. `base_url` is the REST origin: `https://api.github.com`, or the GHES instance origin (without `/api/v3`). `sync_identity` is the GitHub App (or PAT) that lists the organisations' repositories, reads their collaborators and fetches them.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `app_id` | string | absent | `cred_kind = "github_app"` only, and required there: the App's client id or numeric app id. |
| `deployment` | string | `"cloud"` for `https://api.github.com`, else required | `"cloud"` (GitHub.com, or a GHE.com origin given explicitly) or `"server"` (GitHub Enterprise Server). |
| `git_base` | string | `https://github.com` (cloud on `api.github.com`), the instance origin (server) | The git origin clone URLs are built on, a bare https origin. Required for a `cloud` deployment on any other origin. |
| `internal_audience` | string | `"owning_org"` | Who reads an internal repository: `"owning_org"` (the rows GitHub lists plus every member of the owning organisation) or `"listed"` (only the rows GitHub lists). Members of the enterprise's other organisations are never granted (an under-grant, disclosed). |
| `rest_per_hour` | float | `5000` | The sync identity's hourly REST limit, 60 to 15000 (GHEC App installations: 15000). Metered at 80 %. |
| `downscope_token` | bool | `true` | `github_app` only: mint read-only installation tokens. Set `false` if registration says the narrowed token cannot read collaborators. |
| `user_listing_denies` | bool | `false` | A complete user listing that omits a private repo is deny evidence (a suspension). Off until a live run confirms the listing includes base-permission access. |
| `user_calls_per_hour` | integer | `50` | The adapter's cap on each delegated user's hourly REST calls. |
| `page_len` | integer | `100` | Rows per REST page, 1 to 100. |
| `hooks_identity` | table | absent | Organisation hook management (keys of `[host.sync_identity]`). Webhooks are not wired in the daemon yet. |
| `org` | array of tables | required | The organisations to index, `[[host.github.org]]`; never discovered. |
| `user_token` | array of tables | `[]` | Delegated user tokens, `[[host.github.user_token]]`. |

### `[[host.github.org]]`

| Key | Type | Default | Meaning |
|---|---|---|---|
| `login` | string | required | The organisation's login. |
| `id` | integer | required | The organisation's numeric id (`GET /orgs/<login>` → `id`), for every `cred_kind`. A login that answers with another id fails the listing (a renamed login can be registered by someone else). |

### `[[host.github.user_token]]`

One delegated token per linked account: with a GitHub App sync identity, a user access token of the same App; with a PAT, the user's own token. The secret is re-read on every use, so an external refresher can rotate the file in place.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `account` | string | required | The GitHub numeric user id (canonical decimal, never a login). It should also be a principal's link on this host. |
| `secret` | secret | required | The token handle. |

### `[host.gitlab]`

Self-managed GitLab (`kind = "gitlab"`). The adapter requires 17.4 or later. Live verification covers CE 19.6.2. `sync_identity` is a personal access token of a dedicated administrator account with no project or group memberships (see the operator guide). The documented API rate limits are metered client-side even when the instance has them off; raise them here if you raised them on the instance.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `user_listing_denies` | bool | `true` | A complete user listing (Sudo) of an active account that omits a repo the members listing grants is deny evidence: the grant is suspended until the account's listing names it again (fail closed). Off: a membership removal, an expired share or a role lowered below the read threshold waits for that repo's next members sweep. Either way, an account GitLab reports blocked, deactivated, banned, locked or deleted loses its member grants at its next user round. |
| `members_per_minute` | float | `200` | `members/all` calls per minute. Greater than 0. |
| `projects_per_10min` | float | `2000` | `GET /projects` calls per 10 minutes (inventory and Sudo listings). Greater than 0. |
| `project_gets_per_minute` | float | `400` | `GET /projects/:id` calls per minute. Greater than 0. |
| `api_per_hour` | float | `36000` | Every REST call, per hour. Greater than 0. |
| `page_size` | integer | `100` | `per_page` of every listing, 1 to 100. |

### `[host.ado]`

Azure DevOps (`ado_services`, `ado_server`).

| Key | Type | Default | Meaning |
|---|---|---|---|
| `tenant_id` | string | absent | Services with Entra service principals: the tenant. |
| `client_id` | string | absent | Services with Entra service principals: the application (client) id. |
| `server_access_levels` | string or table | absent | Server: how access levels are known. `"operator_attests_basic"`, or `{ stakeholder_groups = ["…"] }` (see below). |
| `complete_groups` | array of strings | `[]` | Group descriptors the operator declares complete. |
| `host_effective_includes_groups` | bool | `false` | The host's effective permissions already include group grants (this only ever removes grants). |
| `pr_events` | bool | `false` | Subscribe to pull request events. |

#### `[host.ado.server_access_levels]`

| Key | Type | Default | Meaning |
|---|---|---|---|
| `stakeholder_groups` | array of strings | required | Groups whose members have Stakeholder access (no code read). |

## `[[principal]]`

Read by: sync (operator links into the store) and serve.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `id` | string | required | The principal id tokens resolve to. In OIDC mode it must start with `principal_prefix`. Ids starting `eval:` are reserved for enrolled principals and refused here and in the token file. |
| `display` | string | absent | For logs. |
| `kind` | string | `"user"` | `"user"` or `"service"`. |
| `links` | table | `{}` | Operator links, `<host id> = { id = "…" }` (see below). An operator link wins over an IdP link to the same account. |

### `[principal.links.<host id>]`

| Key | Type | Default | Meaning |
|---|---|---|---|
| `id` | string | required | The host's stable account id (Gitea user id, Gerrit `_account_id`, GitHub numeric user id, GitLab numeric user id, Bitbucket uuid, Azure DevOps descriptor). A bare string (a username) is refused: the daemon has no username resolver. |

## `[[grant]]`

Read by: sync. Plain git only: plain git has no permission API, so access is configured.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `host` | string | required | A `plain_git` host id. |
| `repo` | string | required | The repo's stable id: its configured `url`, never its display path. |
| `principals` | array of strings | required | Principal ids that may read the repo. |

---

## Example: one plain-git host, static tokens

```toml
data_dir = "/var/lib/lanternfish"
roles = ["sync", "index", "serve"]

[log]
format = "json"
level = "info"

[serve]
listen = "127.0.0.1:18765"

[ops]
listen = "127.0.0.1:18766"

[auth]
mode = "static"
static_tokens = "/etc/lanternfish/secrets/tokens.json"

[[host]]
id = "local"
kind = "plain_git"
display = "git"
base_url = "https://git.example.test"

[[host.repo]]
path = "platform/api"
url = "https://git.example.test/platform/api.git"

[[host.repo]]
path = "docs"
url = "https://git.example.test/docs.git"
visibility = "public"

[[principal]]
id = "alice"
display = "alice@example.test"

[[grant]]
host = "local"
repo = "https://git.example.test/platform/api.git"
principals = ["alice"]
```

## Example: the quick start (single-user evaluation)

What `lanternfish-daemon quickstart init --conf /var/lib/lanternfish --port 8765 --repos-from - --tls-clients` writes for one working copy (`quickstart.sh` passes `--tls-clients`, which says that it writes `lfrg`'s files pinned to this certificate; a solo `init` without it writes nothing). The daemon's container mounts this volume read-only at `/etc/lanternfish` and publishes its `18765` on `127.0.0.1:8765` (and on `[::1]:8765` where the host and its engine allow it) only. It serves TLS with the quick start's own self-signed certificate for `127.0.0.1` and `localhost`, which `init` makes in `secrets/` and renews when fewer than 30 days are left. Every repository is granted to the one principal by an explicit `[[grant]]`; nothing is public. Not a deployment.

```toml
data_dir = "/var/lib/lanternfish"
roles = ["sync", "index", "serve"]

[serve]
listen = "0.0.0.0:18765"
transport = "tls"
allow_dev_tokens_on_network = true
allowed_hosts = ["127.0.0.1"]

[serve.tls]
cert_file = "/etc/lanternfish/secrets/tls.crt"
key_file = "/etc/lanternfish/secrets/tls.key"

[serve.ui]
enabled = true
public_url = "https://127.0.0.1:8765"

[ops]
listen = "127.0.0.1:18766"
token = "file:/etc/lanternfish/secrets/ops.token"

[auth]
mode = "static"
static_tokens = "/etc/lanternfish/secrets/tokens.json"

[index]
disk_floor_gb = 5

[sync]
min_interval_s = 10
max_interval_s = 300

[perms]
repo_sweep_interval_s = 60

[[host]]
id = "local"
kind = "plain_git"
display = "local"
base_url = "git://127.0.0.1:9418"
# The git sidecar listens on the loopback of this container's own network
# namespace; nothing else can reach it (TM G11 is about on-path tampering).
allow_insecure_git_protocol = true

[[host.repo]]
path = "api"
url = "git://127.0.0.1:9418/api/.git"

[[principal]]
id = "evaluator"
display = "evaluator"

[[grant]]
host = "local"
repo = "git://127.0.0.1:9418/api/.git"
principals = ["evaluator"]
```

## Example: OIDC and an API host

```toml
data_dir = "/var/lib/lanternfish"

[serve]
listen = "0.0.0.0:18765"
transport = "tls"
allowed_hosts = ["search.example.test"]

[serve.tls]
cert_file = "/etc/lanternfish/tls/search.example.test.pem"
key_file = "/run/credentials/lanternfish.service/tls.key"

[ops]
listen = "0.0.0.0:18766"
token = "file:/run/credentials/lanternfish.service/ops.token"
transport = "tls"

[auth]
mode = "oidc"

[auth.oidc]
issuer = "https://idp.example.test/realms/eng"
audience = "lanternfish"
principal_prefix = "oidc:"
azp_allowlist = ["claude-code"]
require_claims = { groups = { contains = "code-search" } }
link_claims = { gitea = { claim = "gitea_uid" } }

[perms]
max_staleness_s = 86400

[index]
disk_floor_gb = 70

[index.compact]
overlay_doc_ratio = 0.05

[[host]]
id = "gitea"
kind = "gitea"
base_url = "https://gitea.example.test"

[host.sync_identity]
cred_kind = "token"
secret = "file:/run/credentials/lanternfish.service/gitea.token"
scopes = ["all"]

[[principal]]
id = "oidc:ci-bot"
kind = "service"
links = { gitea = { id = "42" } }
```

## Example: a GitHub App on GitHub.com

```toml
data_dir = "/var/lib/lanternfish"

[serve]
listen = "127.0.0.1:18765"

[auth]
mode = "static"
static_tokens = "/run/credentials/lanternfish.service/tokens.json"

[[host]]
id = "github"
kind = "github"
base_url = "https://api.github.com"

[host.sync_identity]
cred_kind = "github_app"
secret = "file:/run/credentials/lanternfish.service/github-app.pem"

[host.github]
app_id = "Iv23liEXAMPLE"

[[host.github.org]]
login = "acme"
id = 1234567

[[principal]]
id = "alice"
links = { github = { id = "583231" } }
```
