# lanternfish

Open-source code search for organisations with code on more than one host
(Bitbucket Cloud, self-managed GitLab, Gerrit, plain git, not only GitHub).
It indexes every branch and tag and syncs permissions from the code host.

An answer is never shorter than what the engine found without saying so:
anything not searched is disclosed (`complete: false`, with the skipped
parts listed). Permissions that are unknown, stale or unreadable deny
access. The server speaks HTTP/JSON, a Zoekt-shaped `/api/search`, and MCP,
and `lfrg` is an rg-compatible client. The code is Apache-2.0.

## Quick start

On a Mac with Apple silicon, or on Linux (x86-64 or arm64), with Docker
(Docker Desktop, or Docker Engine 28.0 or later that you can use without
sudo, with Compose 2.20.2 or later):

```bash
curl -fsSL https://lanternfish.io/install.sh | sh -s -- --try ~/code
```

It checks the signed release, installs `lfrg`, builds the server's image on
your Docker engine and starts a single-user quick start on the git
repositories in `~/code`. It prints the address to open, a sign-in token and
a line that adds the server to Claude Code. Then follow
[the quick start page](https://lanternfish.io/docs/quick-start.html).
To read the script before you run it, see
[the install page](https://lanternfish.io/docs/install.html).

- Only the client: `brew install stillglow-dev/tap/lfrg`.
- From a checkout, an air-gapped machine, or the image archive:
  [operator guide §1.0](docs/operator-guide.md#10-quick-start-evaluation) and
  [§1.1 Release files](docs/operator-guide.md#11-release-files).
- For a team (OIDC sign-in, permissions synced from your code host):
  [Run it for a team](https://lanternfish.io/docs/team.html) on systemd, the
  reference shape. Choose the container deployment
  ([§1.5](docs/operator-guide.md#15-from-the-quick-start-to-a-deployment))
  only if you run containers already.
- For coding agents: [Agents](https://lanternfish.io/docs/agents.html) on the site,
  and the instructions kit in [docs/agents/](docs/agents/).

The quick start listens on this machine's loopback only, serves TLS with its own
certificate, and uses one generated token that can read every repository it
was given. It is an evaluation mode, not a deployment.

## Status

Early software. Interfaces and on-disk formats may change.

lanternfish is written by an AI and directed by a person. How it is checked:
[Nobody has read all of this code](https://lanternfish.io/blog/nobody-has-read-all-of-this-code).

Ids such as D42 or R73 in code and docs refer to the project's decision log
and backlog, which are not published.

## Layout

| Path | What |
|---|---|
| `crates/lanternfish-core` | Shared contracts: blob ids, manifests, skip rules, queries, hits, the `Engine` trait, hardened git access |
| `crates/lanternfish-index` | The search engine: a trigram index, the query planner and the verifier |
| `crates/lanternfish-server` | The query server: HTTP/JSON, a Zoekt-shaped `/api/search`, and MCP |
| `crates/lanternfish-scm` | Code-host sync and permissions: adapters, the reconciler, permission snapshots |
| `crates/lanternfish-daemon` | The deployable binary: wires sync and the server together |
| `crates/lanternfish-client` | `lfrg`: an rg-compatible command-line client for a lanternfish server |
| `crates/lanternfish-nav` | Syntactic code navigation (tree-sitter extraction in a worker process) |
| `crates/lanternfish-deps` | A static cross-repo dependency graph over a corpus manifest |
| `crates/lanternfish-mcp` | An experimental single-user stdio MCP server over a local index. Agents use `lfrg mcp` against a server. |
| `crates/lanternfish-corpus` | Test and benchmark support: corpus selection, mirroring and manifests |
| `crates/lanternfish-oracle` | Test and benchmark support: rg and `grep -P` oracles the engine is checked against |
| `crates/lanternfish-queries` | Test and benchmark support: query generators and the dialect validator |
| `crates/lanternfish-harness` | `lanternfish-bench`: runs engines, diffs results against the oracles, writes reports |
| `fixtures/` | `make_fixtures.sh` (synthetic bare repos) and `golden.json` (golden queries) |
| `corpus/tiers/` | Corpus tier definitions (`t0`, `t1`, `t1-refs`, `train`) |
| `ops/` | Operator scripts: the quick start, release builds, `e2e/` and `stand/` (code-host test stands), macOS and Linux install files |
| `docs/` | `operator-guide.md`, `reference-config.md`, `agents/`, `design/threat-model.md`, `releasing.md`, `maintainers.md` |

Server and operator steps are in [docs/operator-guide.md](docs/operator-guide.md);
[Run it for a team](https://lanternfish.io/docs/team.html) is the short path.

## Building and testing

```bash
export LANTERNFISH_DATA="$HOME/lanternfish-data"   # any directory outside the repo
fixtures/make_fixtures.sh            # once; writes $LANTERNFISH_DATA/fixtures
cargo build --workspace
cargo test --workspace
```

The tests also need git 2.46 or later, ripgrep and GNU grep.
[CONTRIBUTING.md](CONTRIBUTING.md) lists what to install, on macOS and on
Linux, and the three checks a change must pass.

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
