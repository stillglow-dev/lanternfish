# lanternfish

A Rust code search engine for large, multi-host enterprises: Bitbucket,
GitLab, Gerrit and plain git, not only GitHub. It indexes every branch and
tag, deduplicates across repositories, forks and vendored code, indexes
incrementally, and syncs permissions per ref from the code host, so a search
only returns what the caller may see.

Search answers are never silently partial. An answer is never shorter than
what the engine found without saying so: anything not searched is disclosed
(`complete: false`, with the skipped parts listed). Permissions that are
unknown, stale or unreadable deny access. The server speaks HTTP/JSON, a
Zoekt-shaped `/api/search`, and MCP, and `lfrg` is an rg-compatible client.
The code is Apache-2.0.

## Quick start

The `lfrg` client on macOS or Linux, from the Homebrew tap:

```bash
brew install stillglow-dev/tap/lfrg
```

From the next release on, the site's install script installs the client
and, with `--try DIR`, the quick start as well: it downloads the signed
release, builds the server's Docker image on your own engine from the
signed server archive, and starts it on the git repositories in `DIR`
(operator guide §1.1). Nothing is published at that address yet.

Until then, to try lanternfish on your own code, on one machine with
Docker (Docker Desktop, or Docker Engine 28.0 or later on Linux) and the
image loaded, use a `git clone` of this repository (a zip download does
not work: the build reads the commit from git):

```bash
scripts/release.sh --image                        # from a clone: build the image
ops/quickstart/quickstart.sh up --repos ~/code    # a directory of git repositories
```

or, for public repositories, `ops/quickstart/quickstart.sh up --url
https://github.com/org/repo.git`. It indexes the committed history of every
repository it finds and prints the address to open
(`https://127.0.0.1:8765/`, served with the quick start's own self-signed
certificate, whose fingerprint it prints for the browser's warning page), a
sign-in token (a new one at every start), and a line to paste into Claude
Code (`claude mcp add lanternfish -- <path>/lfrg mcp`): agents connect
through `lfrg`, so install it first (above). It also writes `lfrg`'s config,
pinned to that certificate, so `lfrg whoami` and `lfrg hello` work at once.
On a Mac, `lfrg open` opens the web page in your browser, signed in: no
certificate warning and no token to paste (the quick start names it too).
Use the quick start script of the same version as the image.
`quickstart.sh up` itself never pulls or builds an image, and downloads
only the repositories you name with `--url`. The installer's `--try` builds
the image on your own Docker engine from the signed server archive (a release
publishes no image; operator guide §1.1). An air-gapped machine puts a
carried-in image archive (with its `IMAGE-SHA256SUMS`) in
`~/.local/share/lanternfish/images` and `up` loads it after checking the sum,
instead of building. `scripts/release.sh --image-archive` writes such an
archive for an offline hand-over, loading as `lanternfish/daemon:<version>`.
Releases after 0.1.0 also carry a small quick-start archive
(`lanternfish-quickstart-<version>.tar.gz`: the script, its compose files and
the operator guide), which the install script uses; 0.1.0 has none. No
release carries an image archive.

`scripts/release.sh --image` needs Docker with buildx and network access (the
pinned base images, rustup, apt and crates.io), and takes some minutes. It
refuses a tree with uncommitted changes unless you pass `--allow-dirty`.

The `lfrg` client and server tarballs are on the project's Releases page
(https://github.com/stillglow-dev/lanternfish/releases).

This is a single-user evaluation mode. It listens on 127.0.0.1 only (and on
[::1] where the machine and its Docker engine allow it), serves TLS with its own
certificate, uses one generated token, new at every start, and lets that
token read every repository it was given. Other commands: `token`,
`rotate-token`, `status`, `logs`, `stop`, `start`, `down` and `destroy`.
For a team (OIDC sign-in, permissions synced from your code host), see the
operator guide:
[§1.0 Quick start](docs/operator-guide.md#10-quick-start-evaluation) and
[§1.5 From the quick start to a deployment](docs/operator-guide.md#15-from-the-quick-start-to-a-deployment).

## Status

Early software. No stable release yet; interfaces and on-disk formats may change.

Ids such as D42, R73 or TM-G9 in code and docs refer to the project's internal decision log and backlog, which are not published.

## Layout

| Path | What |
|---|---|
| `crates/lanternfish-core` | Frozen shared contracts: blob ids, manifests, skip rules, queries, hits, the `Engine` trait, hardened git access |
| `crates/lanternfish-corpus` | `lanternfish-corpus`: corpus selection, mirroring and manifests |
| `crates/lanternfish-oracle` | `lanternfish-oracle`: blob materializer, rg and grep -P oracles |
| `crates/lanternfish-queries` | `lanternfish-queries`: query generators and the dialect validator |
| `crates/lanternfish-harness` | `lanternfish-bench`: runs engines, diffs results against oracles, writes reports |
| `crates/lanternfish-index` | `lanternfish`: the P1 spike engine |
| `crates/lanternfish-deps` | `lanternfish-deps`: static cross-repo dependency graph over a corpus manifest |
| `crates/lanternfish-scm` | P7 sync layer: code-host adapters, reconciler, permission snapshots |
| `crates/lanternfish-server` | `lanternfish-server`: P5 query server (HTTP/JSON, Zoekt-shaped `/api/search`, and MCP; the default toolset is the read-only tools of `tools::TOOL_NAMES`, plus the two `lf_nav_*` tools when navigation is on; `--arm` adds `lf_deps_*` and the agent tools such as `verify_claims` and `search_sets`) |
| `crates/lanternfish-daemon` | `lanternfish-daemon`: wires sync and the server into one deployable binary |
| `crates/lanternfish-client` | `lfrg`: an rg-compatible command-line client for a lanternfish server |
| `crates/lanternfish-nav` | Syntactic code navigation (tree-sitter extraction in a worker process) |
| `crates/lanternfish-mcp` | `lanternfish-mcp`: single-user stdio MCP server used for the agent-slice experiments |
| `fixtures/` | `make_fixtures.sh` (synthetic bare repos) and `golden.json` (golden queries) |
| `corpus/tiers/` | Corpus tier definitions (`t0`, `t1`, `t1-refs`, `train`) |
| `ops/` | Operator scripts: the quick start, release builds, `e2e/` and `stand/` (code-host test stands), macOS and Linux install files |
| `docs/` | `operator-guide.md`, `reference-config.md`, `agents/`, `design/threat-model.md` |

Server and operator steps are in
[crates/lanternfish-server/README.md](crates/lanternfish-server/README.md).

Corpus data never lives in this repo. It lives in `$LANTERNFISH_DATA`. Set
it before running anything; if it is unset the default is
`$HOME/lanternfish-data` (`default_data_root` in
`crates/lanternfish-core/src/layout.rs`).

## Running

```bash
export PATH="/opt/homebrew/opt/rustup/bin:$HOME/.cargo/bin:/opt/homebrew/bin:$PATH"
export LANTERNFISH_DATA="$HOME/lanternfish-data"   # outside the repo
fixtures/make_fixtures.sh            # writes $LANTERNFISH_DATA/fixtures
cargo build --workspace
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all --check
```

To re-bless the golden expectations after an intentional fixture change, run
`LANTERNFISH_BLESS=1 cargo test -p lanternfish-core --test fixtures`. Review the
diff by hand before committing it.

## Contributing and security

- How to contribute, the licence of contributions (Apache-2.0, no CLA) and
  the gates a change must pass:
  [CONTRIBUTING.md](CONTRIBUTING.md).
- How to report a vulnerability privately, and where fixes are announced:
  [SECURITY.md](SECURITY.md). lanternfish never checks for updates itself.

## License

Apache-2.0. See [LICENSE](LICENSE) and [NOTICE](NOTICE). Third-party
crates in the release binaries keep their own licences:
[THIRD-PARTY-LICENSES.md](THIRD-PARTY-LICENSES.md).
