# lanternfish operator guide

This guide installs, configures and runs `lanternfish-daemon`: one process that mirrors your code hosts, indexes every configured branch and tag, and answers coding agents over MCP and HTTP, showing each caller only what the code host lets that caller read.

**Status.** Early software. Adapters other than Gitea and Gerrit are checked against recorded API responses; the Bitbucket Cloud adapter has also run against a small test workspace, and the GitLab adapter against self-managed GitLab CE 19.6.2.

**Read this first.**
- **State of this build.** It describes the daemon as of the release build. Several hardening items from the security review are **not built yet**; each is named where it matters, with its gap number in [`design/threat-model.md`](design/threat-model.md) (`G1`…`G18`). §11 lists them in one place.
- **The two rules the daemon never bends.** An answer is never shorter than what the engine found without saying so (`complete: false` plus `skipped[]`), and nothing in an answer derives from content the caller cannot read on the code host. Every default below that looks conservative follows from one of them. When the daemon is unsure, it shows less and says why.
- **Every key** of the config file is documented in [`reference-config.md`](reference-config.md). This guide shows only what you need for each step.
- **Every timing and size** here is labelled with the machine it was measured on. None of them is a guarantee. §6 has the numbers.

Contents:
1. [Install](#1-install)
2. [Configure](#2-configure)
3. [First sync](#3-first-sync)
4. [Identity](#4-identity)
5. [Connecting agents](#5-connecting-agents)
6. [Sizing](#6-sizing)
7. [Backup and restore](#7-backup-and-restore)
8. [Upgrades and index rebuilds](#8-upgrades-and-index-rebuilds)
9. [Logs and metrics](#9-logs-and-metrics)
10. [Troubleshooting](#10-troubleshooting)
11. [Security notes](#11-security-notes)

---

## 0. What runs where

One `lanternfish-daemon` process runs up to three **roles**, chosen by `roles` in the config:

| Role | Does | Talks to |
|---|---|---|
| `sync` | Lists repos and refs on each code host, fetches them into bare mirrors, and reads permissions (who can read which repo and ref). | Your code hosts (https, or git for plain git). |
| `index` | Builds and updates the search index from the mirrors, and publishes a new index generation. | Local disk only. |
| `serve` | Answers search and file requests, after checking the caller's permissions for every request. | Agents (the query listener). |

It opens up to three **listeners**:

| Listener | Config | Who calls it | Carries |
|---|---|---|---|
| Query | `[serve] listen` | Agents | Source code. Every request needs a bearer token. |
| Operator | `[ops] listen` | You and your monitoring | `/healthz`, `/readyz`, `/metrics`. Names no repo, but reveals activity (§9). |
| Webhook receiver | `[receiver]` | Code hosts | Not wired into this build: freshness comes from polling. |

Everything the daemon keeps is under **`data_dir`**:

| Path | Holds | Rebuildable? |
|---|---|---|
| `scm/state.sqlite` (plus `-wal`, `-shm`) | Inventory, ref tips, permission snapshots, account links, the sync schedule | From the hosts, by a fresh first sync (§7) |
| `mirrors/` | Bare git mirrors, one per repo | Yes, by refetching |
| `index/` | Index generations (`CURRENT`, base and overlay segments) | Yes, from the mirrors |
| `deps/` | The dependency graph (`CURRENT`, `graph-<n>.db`), with `[deps] enabled` only, which this version refuses. The index role removes it when the setting is off, and `restore` always does (it refuses while a build still holds `deps/lock`); both leave what else is in there, and a volume mounted at `deps/` itself. They touch `deps/` only when its file `lock` holds the text lanternfish writes there first (`lanternfish dependency graph: ...`): without it the directory is somebody else's. A build makes `deps/`, or takes one that is empty and belongs to the daemon's user; any other without that text is refused and left as it is, and no graph is built (`deps_build_failed` in §9.1 names it). So a volume mounted at `deps/` must be empty at first and belong to that user. The file system of `data_dir` must have hard links (ext4, XFS, Btrfs and APFS do; FAT, exFAT and some network or FUSE mounts do not), or no graph is built there: the text is put in place with one, so that it is never there in part and never replaces a file. The log then says so at each try (`deps_build_failed` in §9.1), and searches go on as without a graph. An empty `lost+found` of root, which a new file system has, may stay and is never removed; when the daemon's user may not look into it, it counts as empty. A removal that was interrupted can leave `deps.removed` beside it; the next start removes that too. `check-config` counts what the next `run` removes there as free space, and says so ("up to": the space of a file that a process still has open comes back when it closes it) | Yes, from the mirrors |

**`data_dir` holds your source code and your permission data.** Protect it, and its backups, like the code hosts themselves.

---

## 1. Install

**Which path?**
- **One person trying it on their own repositories:** the quick start, §1.0. One command.
- **A small team evaluating for 30 days by default (at most 90), with no identity provider:** `up --team`, at the end of §1.0.
- **A deployment:** systemd (§1.2) is the reference shape; choose a container (§1.3, §1.5) only if you run containers already. Either way, the config is from §2.

### 1.0 Quick start (evaluation)

**In short:** `quickstart.sh up --repos ~/code` indexes your repositories and serves them, for you alone, on `https://127.0.0.1:8765/`. It has no restart policy: after a reboot or a Docker restart, run `quickstart.sh start`, which makes a new token that `lfrg` and agents read themselves; `destroy` removes it.

Installed by the site's script, the quick start's command is `lanternfish-quickstart`; in a checkout it is `ops/quickstart/quickstart.sh`. The commands are the same. This section writes `quickstart.sh`.

One command starts the daemon with the web UI on this machine and indexes your own repositories, so you can try search before you write a config. It is a **single-user evaluation mode**, not a deployment: §1.5 is the path from here to one.

**You need** Docker Desktop, or Docker Engine 28.0 or later on Linux, with the compose plugin (Docker Compose 2.20.2 or later), `lfrg` for agents (the client, §1.1), and the image `lanternfish/daemon:<version>` already loaded. The site installer's `install.sh --try DIR` builds it from the signed release and then starts the quick start (§1.1); otherwise build it from a checkout with `scripts/release.sh --image` (§1.1), or load a carried-in archive with `docker load -i lanternfish-daemon-<version>-<arch>.tar.gz` (§1.5). The quick start itself never pulls or builds an image; the only thing it downloads is a repository you name with `--url`.

```bash
ops/quickstart/quickstart.sh up --repos ~/code      # a directory of git repositories
ops/quickstart/quickstart.sh up --url https://github.com/org/repo.git --url https://…
ops/quickstart/quickstart.sh up --url-file urls.txt # one URL per line, # comments
```

`--repos` and `--url` can be combined. Options: `--port N` (default 8765), `--memory SIZE` (the daemon's limit, default `4g`) and `--disk-floor-gb N` (default 5: indexing pauses when the data volume has less free space). The script prints the address, `https://127.0.0.1:<port>/`, the certificate's fingerprint (`sha256/…`) and a sign-in token to paste into the sign-in form. The quick start serves https with a certificate of its own, for `127.0.0.1` and `localhost`, made by `init` and kept across runs. Browsers warn about it: compare the printed fingerprint on the warning page. Agents connect through `lfrg mcp`, which pins that certificate and sends the token only to a server that presents it.

`up` also prints two lines: one that adds the quick start to Claude Code, `claude mcp add lanternfish -- <path>/lfrg mcp`, and one to check it, `<path>/lfrg whoami`.

- **What `up` writes for lfrg.** `~/.config/lanternfish/client.toml` (`server = "https://127.0.0.1:<port>"`, `token_file` and `pin`) and a 0600 token file `quickstart-<project>.token` beside it, which holds the token and the server and pin it is bound to. So `lfrg whoami` and a search such as `lfrg -c main` work at once. It writes the same `client.toml` under `~/.config/lanternfish/quickstart-<project>/lanternfish/` too.
- **A `client.toml` that `up` did not write** is never touched: the agent line then sets `XDG_CONFIG_HOME` to that project directory (`claude mcp add --env XDG_CONFIG_HOME=… --transport stdio lanternfish-<project> -- … mcp`), as it does when the state directory holds more than one project. The directories are made `0700`; one that is a link, or that is not then the user's own and `0700`, is refused.
- **`destroy`** removes the token file, the project's directory and the `client.toml` it wrote (and `~/.config/lanternfish` if nothing else is left in it).
- **`lfrg login` is for OIDC servers.** Against the quick start it refuses, because `client.toml` pins the server's certificate: there is nothing to sign in to, `up` already saved the token, so try `lfrg whoami`.
- **Use the `quickstart.sh` of the image's version.** This image's `init` refuses a solo setup from another script and writes nothing ("this image's quickstart init needs the quick start script (quickstart.sh) of the same version as the image").

**The web page on a Mac: `lfrg open`.** To use the web page on a Mac, run `lfrg open`. It signs in with lfrg's own pinned connection and token, serves the page to your browser on this computer only, and keeps running until you press Ctrl-C or sign out. Your browser gets neither the token nor the server's session, and other users of the computer cannot use its address. It does not work over SSH, on Linux, or for servers that sign in through an identity provider: open the server's address there. On macOS the banner names it above the https address, with the same `lfrg` (and `XDG_CONFIG_HOME`) as the agent line, and leaves it out when that `lfrg` is refused or not found; the https address stays the way in for any other browser. After `start` or `rotate-token` the next page signs in again by itself, with the new token. `lfrg open --no-browser` prints a start link instead of starting the browser: it works once, within 2 minutes, in a browser on this computer.

**A new token at every start.** `up`, `rotate-token` and `start` of a stopped quick start make a new sign-in token (the old one stops working, and UI sessions opened with it are signed out), write it to the token file, then start the daemon. A running `lfrg mcp` reads the new token at its next `401`, so agents keep working; while `up` or `rotate-token` restarts a running quick start, one call can get a `401` in between, and `lfrg mcp` answers that one call with an error. The browser's session cookie is `__Host-lf_session`, the same name for every port: signing in to one quick start signs out of another on a different port. `init` renews the certificate when fewer than 30 days are left (or when it cannot read it), at the next `up`, `rotate-token` or `start` of a stopped quick start, which then says "the certificate was renewed (new fingerprint …): restart your Claude Code sessions and any other agent that uses lfrg; browsers warn again", since a running `lfrg mcp` keeps the pin it started with. `status` warns when fewer than 30 days are left: run `stop`, then `start`. Plain http to the port gets one TLS alert and the connection closes, never an HTTP answer.

**A quick start set up by an earlier version** (one that served http) is set up again once with this version's `up`; its data is kept. `start` and `rotate-token` refuse it, start nothing, and print that `up` command with the kept arguments (and `LF_PROJECT`, `LF_STATE_DIR` when they are not the defaults); `status` shows its http address and the same command. The daemon of this version refuses to start with the config an earlier quick start generated (`check-config` and `run`: "this config was generated by the quick start of an earlier version"). The first `up` says what changed: Claude Code still holds the old token, so in each project where you added lanternfish, run `claude mcp remove lanternfish`, then add it once with the printed line; unset `LANTERNFISH_TOKEN` or `LANTERNFISH_TOKEN_FILE` if you exported them for the quick start.

If the default image is not loaded, `up` looks in `~/.local/share/lanternfish/images` (or `LF_IMAGE_DIR`) for `lanternfish-daemon-<version>-<arch>.tar.gz` with its `IMAGE-SHA256SUMS`, and loads a private copy of it with `docker load` only when that copy's sha256 matches its line there; any other case is a refusal that says why, and nothing is pulled. The check is against the sums file, not of the sums file: compare `IMAGE-SHA256SUMS` with values you received over a separate authenticated channel first ("Hand-off" under air-gapped sites, §1, says how). No signed `MANIFEST` lists an image archive: a release publishes none. The installer's `--try` (§1.1) places no archive: it builds the image from the signed server archive before `up` runs. `up` prints the loaded image's commit, and says so when it is not the checkout's.

| Command | Does |
|---|---|
| `up …` | Checks Docker and the image, scans, generates the config, the certificate (when it has none, or it is near its end) and a new token, runs `check-config`, writes lfrg's files, starts the containers and waits for the first index generation. Run it again with the same arguments to rescan: the data and the certificate are kept, the token is new. |
| `token` | Prints the sign-in token again. |
| `rotate-token` | Generates a new token and restarts the daemon. The old token stops working, and UI sessions opened with it are signed out. |
| `status` | The address and the certificate's fingerprint, the containers, what the last `up` configured and skipped, and a warning when the certificate has fewer than 30 days left. |
| `logs [-f]` | The daemon's log (and the git sidecar's). |
| `stop`, `start` | Stop or start the containers; nothing is removed. `start` of a stopped quick start runs `init` with the kept arguments first, so it rescans (and fails as `up` does when the directory no longer holds a repository) and makes a new token; `start` of a running one changes nothing. |
| `down` | Removes the containers and keeps the data and the certificate. |
| `destroy [--yes]` | Removes the containers, the network, the data, the token, the certificate, lfrg's files for it and the kept arguments, then `~/.local/state/lanternfish-quickstart` if no other project's state is in it. |
| `principal add\|lookup\|list\|rotate\|extend\|revoke …` | Team mode only (below): runs `lanternfish-daemon principal …` in the running daemon container. |
| `fingerprint` | The certificate's pin (`sha256/…`); in team mode, for `lfrg setup --repin`. |

**For a team,** the quick start alone is not enough. A small team can evaluate with `up --team` (below) for 30 days by default (at most 90), without an identity provider. A deployment needs sign-in through your identity provider (OIDC, §4.3), permissions synced from your code host (§2.2), TLS (§4.3, "Where the query listener can listen") and your own config: see §1.5.

#### Team evaluation: `up --team`

> **For 3 to 10 colleagues, for 30 days by default (at most 90), with no identity provider.** One person, the operator, runs the quick start on a machine the team can reach. Each member gets their own token and sees only what their own account on the code host may read. The operator needs a sync identity with admin rights on one permission-aware host: a GitLab instance administrator's PAT with `read_api`, `sudo` and `read_repository` (§2.2.2), or, on Bitbucket Cloud, a permissions token (a dedicated workspace administrator's) and an inventory token (a member account's, which must read the whole workspace) (§2.2.3).
>
> ```bash
> ops/quickstart/quickstart.sh up --team --name search.corp.example \
>     --gitlab https://gitlab.corp.example --sync-token-file ./gl.token
> ops/quickstart/quickstart.sh principal add me --gitlab-login <your login>   # yourself first; confirm with y
> ops/quickstart/quickstart.sh principal add jane --gitlab-login jdoe         # one line per member
> ```
>
> `add` asks the host what the login is and prints its answer before `[y/N]` (§4.1.1). On a host that has no login lookup (Bitbucket Cloud), find the member's uuid with `quickstart.sh principal lookup bbc --workspace <W> --filter <name>` and link it with `--link bbc=<uuid>`; `--no-host-check` is for hosts this build cannot ask.
>
> - **TLS, always.** `up --team` makes a P-256 certificate in-process (no `openssl`): a leaf with `CA:FALSE`, `digitalSignature` and `serverAuth`, for `--name`, `localhost` and `127.0.0.1`, valid 825 days. It is kept across runs. `--rotate-cert` makes a new one; members then run `lfrg setup --repin sha256/…` with the pin `quickstart.sh fingerprint` prints. Browsers warn about the self-signed certificate: compare the fingerprint `up` printed on the warning page.
> - **One name.** `--name` (a DNS name or an IPv4 address) is the certificate's name, `public_url` (`https://<name>:<port>`, port 8443 by default; an explicit `--port` is kept) and `allowed_hosts`, so they always agree. `0.0.0.0` is refused; `localhost` and `127.x` are accepted with a warning, because no other machine can use a bundle that names them.
> - **Where it listens.** The port is published on the one address of this machine that `--name` resolves to. `up` refuses a name that resolves to no address of this machine, or to several; then pass `--publish ADDR`, which may be `0.0.0.0` (every interface: TLS is on). **Docker-published ports bypass host firewalls such as ufw**; members still need a token.
> - **Hosts.**
>   - GitLab: `--gitlab URL --sync-token-file FILE [--ca-file FILE]` writes §2.2.2's host.
>   - Bitbucket Cloud: `--bbc-workspace W --bbc-perms-token-file FILE --bbc-inventory-token-file FILE` writes the two identities of `ops/pilot/bitbucket-cloud.toml.example`, without `workspace_uuids`: the workspace's uuid is trusted on first use (§2.2, "Bitbucket Cloud: pin your workspaces"; `bbc_workspace_pinned` in the log). To pin it from the start, use `--host-file` with the template's `workspace_uuids`.
>   - Other kinds: `--host-file FILE` with `[[host]]` tables only, naming its secrets as `file:/etc/lanternfish/secrets/<name>` and passing each with `--host-secret-file FILE` (one per secret, under its file name). It may not name the quick start's own files (`enroll.key`, `tls.key`, `ops.token` and the like) as a host secret.
>   - The token files are read once by `up`, copied into the `conf` volume at `0600` and never kept elsewhere. `--repos` and `--url` are refused: enrolled members have no grants.
> - **The trial end.** `--trial-ends YYYY-MM-DD` (default: 30 days from the first `up`, kept by later runs; at most 90 days ahead). Every member token expires by then. A later run may move it later, never earlier: a token already issued keeps its expiry, so to end the trial sooner, `principal revoke` the members. Once the kept date has passed, `up` asks for a new `--trial-ends` instead of starting a new trial by itself. Three days before, `up`, `principal list` and every `principal` command warn, and the daemon logs `trial_ending` daily.
> - **No shared token.** The token file is empty, there is no `[[principal]]` and no grant. Everyone, the operator included, is enrolled with `quickstart.sh principal add` and sees what their own host account reads. `token` and `rotate-token` refuse in team mode.
> - **The member bundle.** `principal add` (and `rotate`) prints one line, `lfrg setup 'lfe1:<name>:<port>:sha256/<pin>:lfe_…'`, and nothing else on stdout. It is a secret shown once: send it over a channel you trust. The member runs `lfrg setup -` and pastes the whole line, `lfrg setup '…'` included (so it stays out of shell history and out of the process list), then `claude mcp add lanternfish -- "$(command -v lfrg)" mcp` (the full path, which Claude Code stores: it may start servers without your `PATH`). lfrg pins the certificate for this server only. On a terminal, `lfrg setup -` asks for the line: paste it and press Enter. To sign in to the web UI, the member pastes the same line, or only its token (the `lfe_…` part); the page uses only the token.
> - **Never** set `NODE_TLS_REJECT_UNAUTHORIZED=0`, and never point `NODE_EXTRA_CA_CERTS` or `SSL_CERT_FILE` at the quick start's certificate: agents reach the server through `lfrg mcp`, which holds the pin and the token.
> - Team mode needs Docker Compose 2.24.4 or later (`ports: !override`); `up` and `start` check it.
> - `up` waits for the TLS listener, then up to a minute (`LF_HOST_WAIT_S`) for each host's first check; the hosts sync in the background. **A host the daemon cannot use is reported** by `up` and by `quickstart.sh status` ("hosts: PROBLEM", with the event and its class, such as `gitlab_credential_check (transient)` for a host that cannot be reached, or `bbc (perms token): bbc_credential_check (credential_rejected)`); the details are in `quickstart.sh logs`. A problem clears when a later credential check of that host (and, on Bitbucket Cloud, of that token) is accepted. Hosts other than GitLab and Bitbucket Cloud (GitHub, Gitea, …) log no credential check, so a transient warning of theirs stays shown, with its time, even after the host recovers; read its time against `quickstart.sh logs`. The report reads the JSON log; with `log.format = "text"` it says it cannot tell. Until a new member is first probed their answers are incomplete: `perm_stale`, "permissions not yet probed for this principal" (`lfrg --why`), whose hint says to retry later; `add` says when. On GitLab, and on Bitbucket Cloud for an account with no delegated token (`[[host.bbc.user_token]]`), that is the sync loop's next tick (`sync.tick_ms`, 1 s by default; later while a permission round runs, and on GitLab at the next user round if the probe fails); on Azure DevOps, the next repository sweep (`perms.repo_sweep_interval_s`); on other hosts, and on Bitbucket Cloud for an account with a delegated token, their first user round (`perms.user_sync_interval_s`, 15 minutes by default).
>
> The whole member lifecycle (list, rotate, extend, revoke, restore, the key) is §4.1.1.

#### The quick start in detail

**What gets indexed.**
- **With `--repos`:** every git repository up to three directory levels below the directory you give, that directory itself if it is one, and every repository inside a working copy within the same three levels (a clone nested in another, and a checked-out submodule, which is indexed from its superproject's `.git/modules`). A bare repository counts, and so does a working copy, but only its committed history (branches, tags and what they reach). Uncommitted changes and untracked files are not indexed.
- **A checked-out commit (a detached HEAD) is searched only when a local branch or tag points at it.**
  - **What the scan does.** Every submodule is checked out this way, and so is a working copy with a tag or a commit checked out. The scan then chooses one of the repository's local branches as its default branch, which searches cover unless they name other refs: a branch that points at the checked-out commit (when several do: the branch `refs/remotes/<remote>/HEAD` names, for `origin` or else the only remote, then `main`, then `master`, then the first by name); else that remote's HEAD branch, `main`, `master` or the first branch by name.
  - **A submodule that moved.** After `git submodule update` moves a submodule to a commit its own branches do not point at (the usual case when its upstream moved), that code is in no indexed ref: the scan counts the repository (`detached_head`), takes it all the same (its branches and tags are searched), and every answer is incomplete until you make a branch there with `git -C <its directory> branch -f lanternfish-checkout HEAD` and run `up` again. Run it again after each update that moves the checkout (the `-f` moves the branch).
  - **A tag only.** A checkout that only a tag points at is indexed under that tag and not counted, but a search finds it only when it names that tag (searches without refs cover default branches only); one with no local branch at all is counted the same way.
  - **Reftable.** A repository in the reftable format is counted (`reftable`): the scan cannot read its refs; `git -C <its directory> refs migrate --ref-format=files` converts it. Use git 2.49 or later for that: an older git refuses a repository with reflogs, or loses its stashes. Git also refuses while the repository has linked worktrees.
  - **Unreadable refs.** A repository whose branches and tags the scan cannot read (`packed-refs` over 16 MiB, a symlinked ref, a damaged line) is counted (`refs_unreadable`) when its HEAD is detached: switch it to a branch with `git -C <its directory> switch -C lanternfish-checkout` (when git reports a damaged `packed-refs`, remove the line it names first).
  - **A linked worktree.** A linked worktree of an indexed repository is checked the same way by its own HEAD, against that repository's branches and tags: detached at a commit none of them points at, it is counted (`detached_head`), and its remedy, run in the worktree, makes a branch of its own, `lanternfish-checkout-<worktree>` (`<worktree>` is its entry under `.git/worktrees/`), so that two worktrees and the main checkout never move each other's branch; it never changes the repository's default branch.
  - **Switching back, and bare repositories.** When you later switch the working copy to a branch, `up` writes no default and the branch checked out is the default again. A bare repository with a detached HEAD gets a default the same way and is never counted (nothing is checked out).
- **Inside a working copy the three levels are not counted as skipped:** a repository nested in a working copy more than three levels below the directory you give is not found, not named and does not make answers incomplete, because every source tree is deeper than that. `up` and `status` say so in one line when a working copy is configured. Run `up` with `--repos` nearer to such a repository to index it. A submodule is the exception: one the scan did not reach but its superproject's `.git/modules` holds is counted (`submodule_unreached`).
- **Refs a repository hides from fetches** (`uploadpack.hideRefs` or `transfer.hideRefs` in its own config, `HEAD` included) are served anyway: with `--repos` the git sidecar overrides those settings, so such branches and tags are indexed like the others. A repository's `daemon.uploadpack=false`, which would switch off fetches from `git daemon`, is overridden too. `receive.hideRefs` only affects pushes and changes nothing here.
- **What the scan skips, and what that does to answers.** `up` and `status` name each skipped entry with its reason and what to do. Those that may hide a repository are counted as **not searched**. While any is, every answer is incomplete (`complete: false`, one `setup_skipped` entry with the count; lfrg exits 3; `/api/search` answers 422 unless it asks for `partial=disclose`), because what was searched for may be in one of them. Fix them and run `up` again.
  - **Counted** (each is named with a remedy):
    - a shallow clone (`shallow_clone`: `git fetch --unshallow`).
    - a partial clone (`partial_clone`: its config names a promisor remote; unset that remote's `promisor` and `partialclonefilter`, then `git fetch --refetch <remote>`, with the remote's own name, or the command that finds it when the name is not plain).
    - an incomplete `.git` directory.
    - a repository whose name, or a directory above it, is outside `[A-Za-z0-9._-]` or starts with `.` or `-` (`name`: rename it).
    - an unreadable directory.
    - a directory with subdirectories three levels down, outside any working copy (`depth_limit`).
    - anything past 1,000 repositories (`cap_reached`).
    - a `.git` file that is neither a linked worktree of a repository the scan indexes nor a submodule whose git directory is in the `.git/modules` of one (a worktree or submodule of a repository elsewhere: `git_file`; a worktree is believed only when its entry under `<repository>/.git/worktrees/` exists and points back at it, and a submodule only when it is below its superproject and its git directory's `core.worktree` points back at it, so a copy of a submodule's checkout counts).
    - a submodule in an indexed working copy's `.git/modules` that the scan did not reach (`submodule_unreached`: deeper than three levels, or not checked out, which `git submodule update --init --recursive` fixes; `submodule deinit` leaves one, and removing that directory under `.git/modules` clears it).
    - a symlink to a repository in the folder that the scan did not take (`symlink_to_repo`).
    - a checked-out commit no local branch or tag points at, or a `HEAD` the scan cannot read, in a working copy or a linked worktree (`detached_head`, above).
    - a detached checkout whose repository's refs the scan cannot read (`refs_unreadable`, above).
    - a repository in the reftable format (`reftable`, above).
    - a submodule whose name in `.gitmodules` (its directory under `.git/modules`) the quick start cannot index (`submodule_name`: renaming its directory does not help; clone the repository beside the others).
    - a submodule of a repository the scan skipped (`submodule_of_skipped`: that repository's remedy fixes both).
    - two directories that give the same name (`path_collision`).
  - **Not counted:**
    - a symlink to something that is not a directory (it cannot hide a repository: never listed).
    - a symlink whose target is a directory the scan looked into or a repository it took (it is searched there, and not listed).
    - outside a working copy, a symlink that points out of the folder, cannot be resolved, or points to a directory the scan did not look into (named, not counted).
    - inside a working copy, such a symlink is the project's own content and is not listed.
    - a directory whose name the scan refuses but that holds no repository (it is looked into under the same rules and not listed).
    - a linked worktree of a repository the scan indexes, on a branch or detached at a commit a branch or tag points at (its branches are that repository's; a detached one on no branch or tag is counted, above).
  - Targets and worktree paths are resolved by their text only, nothing is followed; a symlink met on the way to a target is resolved the same way, up to 16 of them, left to right (a `..` after a symlink applies to its target, as the system does). An absolute path counts as under the folder when it starts with the folder's path on the host or in the container.
  - The remedies name the folder's path on the host, quoted for the shell, so they work from any directory. When that path cannot be printed safely, they say where to run them instead.
  - **Known limit:** the partial-clone check reads the repository's own `config` and does not follow `[include]` files. A partial clone configured only through an included file is taken; its fetch then fails, and `up` names it `NOT INDEXED` with the fetch error, as before.
- **A repository with no commits** is not indexed. `up` names it as not indexed (below). The search page does not list it (a known gap).
- **With `--url`:** public `https://` repositories only, without credentials. Private repositories need the deployment path (§2.2). Only the branches and tags the server advertises are indexed: refs a server hides from fetches (for example with `uploadpack.hideRefs`) never reach lanternfish, which cannot know they exist and so cannot say they are missing (§3.1).
- **What `up` checks, on every run** (a first start, and a restart over an existing index after `start`, `rotate-token` or `up` with other arguments). It waits for the daemon's own report on this start (`startup_indexed`). That report comes after every host's first sync round since the start, and after an index run that began once the round was over. It reflects what this start serves, not what the old index served when it answered at once.
  - **Which repositories that round fetches:** every repository that is due, and every new one. A repository whose last fetch failed waits out its backoff (10–300 s), with one exception for the quick start: on a `plain_git` host, up to 16 repositories that have never been fetched successfully are retried at once at each start. Every other repository is not fetched again by this round. A failing one is reported with its stored error, marked as from before this start, with the time until its next try.
  - **Nothing served for this configuration:** `up` names each repository with the reason, stops the containers and exits non-zero without printing the token. Its last line follows the reasons: every fetch failed, every repository is quarantined, none has anything to index, or every repository was fetched after the index run began (run `up` again). A mix is listed with a count for each.
  - **Some not served:** `up` names each one as `NOT INDEXED` with the reason, says `indexed: K of N configured repositories`, and goes on. The reason is one of: the fetch error (this start's, or the stored one from before this start, with when it is tried again); "nothing to index", only when a fetch before this start's index run worked and gave no commits, branch or tag; "fetched, but after this index run began", when the next index run adds it; "quarantined", for a repository over the size cap, with what to do; "not fetched yet".
  - **Served only from the previous index** (its last fetch failed, before or during this start, or it is quarantined): `up` names each one as `STALE` with the error. The count line says how many of the indexed repositories answer only from the previous index.
  - **Repositories from an earlier `up`** that are no longer configured are not served. If the daemon still serves one, `up` says so.
- **After `up`.** A fetch that fails later is in `quickstart.sh logs` (`reconcile_failed`). The search page names such a repository (`sync_error`) only if it was indexed before; one that was never indexed is not listed there (a known gap). Text from the repositories is printed as printable ASCII only. A failed git command is reported as a fixed category, never git's own message (see `reconcile_failed`, §9.1).

**How it runs.** The files are in `ops/quickstart/` (in the release tarball, too): `quickstart.sh`, `compose.yaml` and, for `--repos`, `compose.repos.yaml`. A release build also writes them as a small archive of their own, `lanternfish-quickstart-<version>.tar.gz` (§1.1): unpack it and run `lanternfish-quickstart-<version>/quickstart.sh`, which defaults to the image of that version and finds this guide beside it. The compose project is `lanternfish-quickstart` (`LF_PROJECT` changes it).
- **Volumes.** `conf` holds the config and the tokens. It is written once by a one-shot `init` container as uid 10001 and mounted read-only into the daemon at `/etc/lanternfish`. `data` holds the `data_dir`.
- **The git sidecar.** With `--repos`, it serves your directory over `git://` on `127.0.0.1` inside the daemon's own network namespace, which a small `net` container holds. It runs as your uid, with the directory mounted read-only. Nothing outside that namespace reaches it.
- **Hardening.** Every container runs with a read-only root, no capabilities, `no-new-privileges` and a `noexec` `/tmp`, and never as root. One-shots run with `--no-deps`. Every service has `pull_policy: never`, and no service has a restart policy: after a Docker restart, run `quickstart.sh start`.
- **Kept arguments.** The arguments of `up`, and no secret, are kept in `~/.local/state/lanternfish-quickstart/<project>/` (`LF_STATE_DIR` changes it), so the other commands use the same files.
- **Environment.** `LF_IMAGE` names another image tag. Without it, `up` uses `lanternfish/daemon:<version>`; if only `lanternfish/daemon:<version>-dirty` is loaded (what `scripts/release.sh --image --allow-dirty` tags in a checkout with any uncommitted or untracked file), it uses that and prints a note. `LF_WAIT_S` (default 900) is how long `up` waits for the first generation.
- **Which `lfrg` the path names.** `LF_LFRG`, else the first `lfrg` in an absolute directory of `PATH`, else `~/.local/bin/lfrg`. It is taken only if it is an executable file that, like its directory, you or root own, and that, by its mode bits, neither others nor a group other than root's, your own private group or, on macOS, admin can write (access control lists are not read). The path is printed as found, since Claude Code's `PATH` may lack its directory. `lanternfish-quickstart`, which the site installer writes, sets `LF_LFRG` to the `lfrg` it installed.
- **An `lfrg` found but refused** is named in the banner with the reason and what to do: `chmod go-w` on the file or directory when it is yours and not a sticky shared directory (for example `chmod go-w ~/.local/bin` for a `0775` directory with a shared group), otherwise use an `lfrg` that you or root own. The banner then prints no line to paste, since the name `lfrg` alone could run the refused one; once that is done, `rotate-token` prints the line (with a new sign-in token). With no `lfrg` found at all, the line names `lfrg` and says how to install it. No line carries the token.

The generated config, for one working copy called `api` (every key is in [`reference-config.md`](reference-config.md)):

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

**The defaults that keep it single-user.**
- **The port is published on `127.0.0.1`, and on `[::1]` where the host has an IPv6 loopback, only.** Inside the container the query listener binds `0.0.0.0`, because a published port must, and serves TLS (`transport = "tls"`) with the quick start's own certificate. Where the engine cannot publish on `[::1]`, the script says so once ("this Docker engine cannot publish on [::1]; the quick start listens on 127.0.0.1 only") and goes on with `127.0.0.1`, and later starts keep to it. It decides that from the starts themselves, not from the engine's words: a start that fails with `[::1]` is tried on `127.0.0.1` alone and then with `[::1]` once more, and `[::1]` is dropped only when the first works and the second fails again. A start that fails for another reason (for example a container that is not healthy in time) is reported as it is and changes nothing. `up` always tries `[::1]` again, so after an engine upgrade, or if `[::1]` was dropped by mistake, run `up` with the same arguments. A port held by another program on either address stops `up` and `start` before anything runs, naming the address ("port <port> on 127.0.0.1 is held by another program, so the quick start cannot start"); lfrg sends nothing to a server whose certificate is not the pinned one.
- **The token is generated at every start.** It is 32 random bytes, kept at `0600` in a `0700` directory owned by uid 10001 in the `conf` volume, never in the environment, a command line or a container log. `init` and `token` print through `docker compose run --rm` with the log driver `none`.
- **Nothing is public.** One principal, `evaluator`, has an explicit grant for each repository. There is no anonymous access.
- **Use the printed address.** The UI's pages answer only the `Host` of `public_url`. Opening `https://localhost:<port>/` in a browser (a `GET` or `HEAD`, the same port) is redirected (`302`) to the same path on `https://127.0.0.1:<port>/`; any other request to `localhost`, such as a form `POST`, answers `400`; on the same port the page names the address to use.

**What it does not protect against** (§11, the quick start row).
- **The daemon cannot see how its port is published.** Publishing `18765` to anything but the loopback addresses by hand would offer the sign-in form and the API, guarded by one static token, to a network. Do not change the `ports:` lines.
- **Local access.** Any local process can connect to the port, and probably so can other containers on this machine (on Docker Desktop through `host.docker.internal`). They need the token. Anyone who can read Docker volumes (root, or the `docker` group) can read the token and every mirrored repository.
- **Old Docker Engines.** On Linux before Docker Engine 28.0, hosts on the same network segment could reach ports published on `127.0.0.1`. The script refuses such an engine, but running `docker compose` by hand does not.
- **Direct routing.** An engine-wide direct-routing setting, or a `routed` or `nat-unprotected` gateway mode, lets a host with a route to the bridge subnet reach the container's `18765` directly. The compose file pins its own network to `nat`; the engine-wide setting is not visible to the script.

### 1.1 Release files

Release files are built in a pinned container, so two builds of one commit give byte-identical binaries. On a machine with Docker and buildx, from a clean checkout:

```bash
scripts/release.sh                         # -> dist/<version>/linux-<arch>/
scripts/release.sh --image                 # also loads lanternfish/daemon:<version>
scripts/release.sh --check-reproducible    # builds twice, requires identical SHA256SUMS
scripts/release.sh --platform linux/amd64 --image --tag lanternfish/daemon:<version>-amd64
                                           # another platform: --image needs a -<arch> --tag
```

- **The architecture is checked.** After every build the script requires `BUILDINFO.json`'s `target`, the tarball's triple and the ELF header of both binaries to match `--platform` (`x86_64-unknown-linux-gnu` for `linux/amd64`, `aarch64-unknown-linux-gnu` for `linux/arm64`). With `--image` the loaded image's platform is checked from its metadata only; the smoke test below reads its binary. With `--image-archive` the archive itself is read: it must hold exactly one image, named exactly `lanternfish/daemon:<version>` wherever a loader reads a name, and that image's platform and the ELF header of its daemon binary (as its layers leave it, deletions applied) must match. Any mismatch stops it with `ARCH MISMATCH`. Only `linux/amd64` and `linux/arm64` are accepted (`linux/arm64/v8`, `linux/aarch64` and `linux/x86_64` are taken as those, and the output directory is named for the normalised platform: `linux-arm64`, where `linux/arm64/v8` used to give `linux-arm64-v8`); any other platform, which was passed to buildx before, is refused.
- **Tags.** `--image` on the engine's own platform loads `lanternfish/daemon:<version>` and `:<version>-<commit12>`, as before. `--tag NAME` (`lanternfish/<name>:<tag>`) loads that tag only. For a platform that is not the engine's own, `--image` and `--image-archive` need `--tag`, and the tag must end in `-<arch>` (`lanternfish/daemon:<version>-amd64`); a name the native release or the quick start uses (`<version>`, `<version>-dirty`, `<version>-<commit12>`) is refused. So a foreign image never moves a tag of the engine's own image, and nothing started from those tags later runs under emulation by surprise.
- **Every image archive loads as `lanternfish/daemon:<version>`.** The archive is saved from the local tag and renamed in the file (`ops/release/image-name.py`: the names in `manifest.json`, `index.json` and `repositories`; every layer and the image ID unchanged), so a foreign or `--tag` build's archive loads on the site under the name the quick start runs, while the build machine's own `lanternfish/daemon:<version>` is never moved. The checks above run on the renamed file, which must name that image and nothing else. The image is built without a provenance or SBOM attestation, which a containerd image store would otherwise save into the archive with the local tag and the build's times.
- **Another platform runs emulated.** On an arm64 machine, `--platform linux/amd64` runs the amd64 builder under Docker's emulation (qemu or Rosetta): the same pinned compilers on the same inputs, much slower. Whether such a build is byte-identical to one on an amd64 host is not yet shown.
- **A failed run leaves no release.** The script builds into `<dir>.partial` and renames it `<dir>` only when every check has passed; after a failure, or if Docker goes away mid-run (a Docker Desktop restart, for one: it says `docker went away`), `<dir>.partial` is left and is not a result, and running the script again removes it. The build step itself has no time limit: a docker CLI that never returns is not stopped.
- **The output directory is replaced only when the new release is ready, and only when that is safe.** `--out` is checked before the build and replaced after every check passed, so a failed run leaves the previous release in place. It must not be the root, the home directory, the repository or a directory that holds it, or a link. A non-empty `--out` must be a previous output: it holds `BUILDINFO.json` and nothing but the files a release makes. Only those files are removed; anything else is refused and nothing is removed. A native `--tag` may not end in the other architecture's suffix.
- **The container smoke test** (`ops/release/smoke.sh --image <tag> [--expect-arch amd64|arm64]`) checks that the image's architecture and its binary's agree, and prints `emulated by rosetta` (Rosetta's runtime is mapped into the emulated process) or `emulated by an emulator (not rosetta)` (qemu hides itself, so it is not named) in its verdict when the image is not the engine's architecture; timing failures in such a run are not findings. It runs the image only with `--platform linux/<its arch> --pull never`, and refuses to start (exit 2) while another smoke's `lf-smoke-*` container is running. Its waits stretch with `LF_SMOKE_ANSWER_TRIES` (120), `LF_SMOKE_HEALTH_TRIES` (30) and `LF_SMOKE_HEALTH_TIMEOUT_S`.

The output directory holds:
- `lanternfish-quickstart-<version>.tar.gz`: one directory, `lanternfish-quickstart-<version>/`, with `quickstart.sh` (its default image stamped with the version), its five compose files, `operator-guide.md` (this file), `LICENSE` and `NOTICE`. It is the same for every platform: both Linux builds write the same bytes (sorted names, fixed times and owners, in the pinned builder), `BUILDINFO.json` records it under `quickstart`, and the script checks its files, modes and stamp. Like `quickstart.sh` itself, it holds no image and downloads nothing;
- `lanternfish-<version>-<target>.tar.gz`, with `lanternfish-daemon` (the daemon), `lanternfish` (the index CLI, for offline rebuilds and checks), `LICENSE`, `NOTICE`, `THIRD-PARTY-LICENSES.md` (every crate the binaries use and its licence), `THIRD-PARTY-LICENSE-TEXTS.txt` (the licence texts of the linked crates), `reference-config.md`, `operator-guide.md` (this file), `lanternfish.service`, `gitconfig` and `Dockerfile` (the release image's runtime stage, `ops/release/runtime.Dockerfile`, stamped with the version, commit and build time: `install.sh --try` builds the image from this directory, §1.1);
- the two binaries, loose;
- `SHA256SUMS` and `BUILDINFO.json` (commit, toolchain, builder image digest, `Cargo.lock` hash);
- with `--image-archive`, `lanternfish-daemon-<version>-<arch>.tar.gz` (loads as `lanternfish/daemon:<version>`) and `IMAGE-SHA256SUMS`, for an offline hand-over (step 9 of §1.5). A public release publishes no image archive.

**The release MANIFEST** over several outputs is `scripts/release-manifest.sh assemble --out DIR <outputs>…` (and `verify DIR`). It lists each archive once with its sha256: the quick-start archive, which every Linux build writes, is taken once when the copies are identical and refused when they differ. Each image archive is read: one image, named `lanternfish/daemon:<version>`, of the architecture its name says. When any image archive is listed, one is required for every Linux architecture built. `--complete` checks a public release: it requires every file of one (both Linux targets' server and client archives, the arm64 macOS client and the quick-start archive) and refuses any image archive; without it, one build's output, or an offline hand-over with its image archives, verifies on its own.

**The Debian packages in the image.** The image is Debian's `trixie-slim` with `git`, `ca-certificates` and `tini` added (an image `install.sh --try` builds gets Debian's versions of the day it is built, §1.1), and holds their libraries, some of them under the GPL. `scripts/release-image-sources.sh list <image archive>…` lists every package in an image archive, read from the archive itself: architecture, version, source package and version, and the copyright file that gives its licence. `collect --version <version> --out DIR <image archives>…` fetches the exact source package of each from snapshot.debian.org, checks every file against its sha1 there and the sha256 in its `.dsc`, and writes them, with the list, to `lanternfish-image-sources-<version>.tar`. It stops without writing anything if a source cannot be found or checked. Both are for an offline hand-over only, where an image archive is given to a site directly: a public release carries no image archive and so no image sources.

**Verify before installing.** Compare `SHA256SUMS` with the value published with the release, then:

```bash
sha256sum -c SHA256SUMS
```

**The signed MANIFEST.** A release lists its files in `MANIFEST` (first line `lanternfish-release <version>`, then one `<sha256>  <name>` line per file) and signs that one file: `MANIFEST.sig` is an SSH signature (`ssh-keygen -Y`, OpenSSH 8.1 or newer, already on macOS and most Linux systems) by `release@lanternfish.io` in the namespace `lanternfish-release`, made by hand with a key that is never in the repository, on the site or on a build machine of the release workflow (`scripts/release-sign.sh`). The release key is the one key line of `ops/release/allowed_signers`, `SHA256:DqxgfkxkJVZil4CZNExQBJ4tzcrjduLJ/G8QbC3Ltlo`; a second may be added later. Release 0.2.0 was signed with another key, `SHA256:35mqPHLS4chvbgl4SSaoH40HgHmTB3Gv0EPh5W+teqU`, which is no longer in that file: check 0.2.0 against the file as it is at the tag `v0.2.0`. Each release's own `install.sh` carries the keys of its own release commit. **Release 0.1.0 was made before the keys and is not signed: comparing checksums with published values is the only integrity check for it.** Take the key line from a source other than the one that gave you the files (this repository, the release notes, the project's site) and compare its fingerprint (`ssh-keygen -l -f` of the key) in two of them. Then, online or air-gapped, in the directory that holds the files:

```bash
# allowed_signers holds the published line, such as:
# release@lanternfish.io namespaces="lanternfish-release,lanternfish-installer" ssh-ed25519 AAAA...
ssh-keygen -Y verify -f allowed_signers -I release@lanternfish.io \
  -n lanternfish-release -s MANIFEST.sig < MANIFEST
head -1 MANIFEST                                  # lanternfish-release <the version you expect>
sed 1d MANIFEST | sha256sum -c --ignore-missing   # macOS: shasum -a 256 -c --ignore-missing
```

`Good "lanternfish-release" signature for release@lanternfish.io` and `OK` for each file you carry mean those files are the release's. Read the version line yourself: an older release's manifest verifies too. (busybox `sha256sum` has no `--ignore-missing`: keep only the lines of the files you have, `sed 1d MANIFEST | grep -E '  (file1|file2)$' | sha256sum -c`.)

**The installer.** `ops/install/install.sh.in` is the template of the release's `install.sh`; `scripts/release-installer.sh --version <version> --out install.sh` fills it for one release (the version, the release's download URL, the keys of `ops/release/allowed_signers` with their fingerprints, and the client binary `lfrg`) and refuses a missing or malformed value. The unfilled template refuses to run.

```bash
sh install.sh                    # the client: lfrg, for this user
sh install.sh --try ~/code       # the client, the image (built here), then the quick start (§1.0) on ~/code
sh install.sh --dry-run --try ~/code   # what it would download, check and write
sh install.sh --uninstall
```

Piped from a download (`... | sh -s -- --try ~/code`) it behaves the same: it reads nothing from its input and asks nothing. It downloads `MANIFEST` and `MANIFEST.sig` over HTTPS only, verifies the signature with the keys written into the script, requires the manifest's version line to be the script's own version, then downloads each archive it needs and requires its sha256 to be the manifest's. An archive it extracts (the client, the quick start, the server) must list only plain files and directories under its one top directory (no absolute path, no `..`, no link or device) before it is extracted, and it is checked again after. Nothing is installed until every download has passed; there is no unsigned fallback and no flag that skips a check. It runs as you, never as root (`--allow-root` overrides that refusal, and nothing needs it), uses no `sudo`, edits no shell start-up file, and makes no other network call: no update check, no reporting.

**To read the script before running it,** download it, compare it with the copy published for the release, and read it. A release made with the release steps (`docs/releasing.md`) publishes `install.sh` and `install.sh.sig` among its files (signed in the separate namespace `lanternfish-installer`, so a script signature can never pass as a manifest signature or the reverse); check it with the same `allowed_signers` line:

```bash
ssh-keygen -Y verify -f allowed_signers -I release@lanternfish.io \
  -n lanternfish-installer -s install.sh.sig < install.sh
sh install.sh --dry-run --try ~/code
```

A script piped straight from a web page is only as trustworthy as that page: the signature protects every file the script downloads, not the script itself.

**Requirements on the host:**
- Linux, x86-64 or arm64. The release build runs natively per platform (`--platform`); it has been exercised on linux/arm64 only so far.
- **glibc 2.39 or newer** for `lanternfish-daemon` and `lanternfish` (Debian 13 and Ubuntu 24.04 have it; Ubuntu 22.04, Debian 12 and RHEL 9 do not). The release's binaries need `GLIBC_2.39` (`ops/release/build-inner.sh`). `lfrg` is static and has no floor. On an older system, use the container (§1.3).
- **git 2.46 or newer** on the host for the systemd shape (the image ships 2.47). Mirrors whose ref names collide on a case-insensitive filesystem use reftable (2.45) and convert existing mirrors with `git refs migrate` (2.46); history uses changed-path Bloom filters v2 (2.46). `check-config` and `run` choose it once: `LANTERNFISH_GIT` when set (an absolute path; the unit and the image set it, and a git it names that fails a check is refused, never passed over); otherwise the first `git` on `PATH` (only absolute `PATH` entries are searched: an empty or relative entry, which would mean the working directory, is skipped); if that git passes the owner and mode checks but reports a version below 2.46 (macOS's `/usr/bin/git`; its helpers are not examined, since it is not used), `/opt/homebrew/bin/git` instead when it passes; if `PATH` has no git, `/opt/homebrew/bin/git`. A `PATH` git that fails any other check (owner, mode, helpers) is refused, not passed over. `check-config` prints the choice on stderr (`note: git_selected path=… version=… source=env|path|homebrew`, or `pinned` when a git was already pinned earlier in the same process, which only tests do) and `run` logs it at start (`git_selected`, level info, with `path`, `version`, `source`); `path` is the git as found (for example `/opt/homebrew/bin/git`, a link), which is pinned. The chosen git must be owned by the daemon's user or root, not writable by group or others, and report 2.46 or newer. The directory `git --exec-path` reports, and `git` and `git-remote-https` in it (a link is followed; git starts its helpers through `<exec-path>/git`), must pass the same owner and mode rule. Every directory the kernel passes through to reach the chosen git (from `/` down, including the `PATH` entry or the directory of `LANTERNFISH_GIT`, and the directory of each link and of its target) must be owned by root or the daemon's user and not writable by others (the sticky bit does not make a directory such as `/tmp` acceptable); it may be group-writable only when its group is root's (gid 0), or on macOS `admin` (gid 80, as `/opt/homebrew/bin` is). A git under any other directory is refused, naming the directory, and is not passed over for another git. Anything else is refused at startup. The daemon selects git once at start and runs that path afterwards; the kernel follows its links on each call, so after a `brew upgrade` the new version runs, without the start checks, until a restart. Every directory above git's exec-path, and those a helper link passes through, must pass the same directory rule as git's own. The libraries git loads are the install's to keep root-owned; the daemon does not check them.
- Outbound https to your code hosts and to your IdP (OIDC mode).

#### How `install.sh` works, in detail

What the installer writes, builds and removes, for anyone who reads it before running it.

- **The client** goes to `~/.local/share/lanternfish/client/<version>/`, with links in `~/.local/bin` (`--bin-dir DIR` for another place). An existing file or a link it did not make is refused, never replaced. A newer installed version is refused (`--allow-downgrade`).
- **`--try DIR`** also installs the quick start (`~/.local/share/lanternfish/quickstart/<version>/`), builds the image `lanternfish/daemon:<version>` on your Docker engine, writes the command `~/.local/bin/lanternfish-quickstart` (a small script that runs the installed `quickstart.sh`, with `LF_LFRG` set to the `lfrg` installed beside it, so the agent line names that `lfrg` when the quick start accepts it, §1.0), and runs `lanternfish-quickstart up --repos DIR` (`--port N` to choose the port). Before any download it checks Docker (the compose plugin; Docker Desktop, or Engine 28.0 or later), the engine's architecture (not the shell's), the builder, `bash`, `DIR`, free space (1 GB in your home and temporary directories, and 8 GB in a local engine's data directory; on Docker Desktop the quick start checks that when it starts) and the port, and it says what it will build, from where, and which hosts the engine will contact.
- **The image build.**
  - **What it builds from.** No release publishes a Docker image. `--try` downloads the server archive for the engine's architecture (`lanternfish-<version>-x86_64-unknown-linux-gnu.tar.gz` or `-aarch64-…`), checks it against the signed `MANIFEST` and the archive rules like the others, and builds from a context of eight of its verified files only: the two binaries, `gitconfig`, the four licence files and its `Dockerfile` (the release image's runtime stage, held equal to `ops/release/Dockerfile` by a test; the installer requires its version, its base image line and a 40-hex commit to be the expected ones).
  - **The base image and the network.** That `Dockerfile` starts from the Debian image `debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0`, pinned by digest (the same pin as the release build, `ops/release/runtime.digest`; an index with images for amd64 and arm64), and installs `git`, `ca-certificates` and `tini` with `apt-get` from Debian's signed repositories; nothing is compiled. So the engine contacts Docker Hub (`registry-1.docker.io`, `auth.docker.io` and its download servers) for the base image, unless it is already there, and Debian (`deb.debian.org`) for the packages, or the registry mirror and proxy it is set up with. Debian's package versions are those of the day of the build, so two machines can get different versions of `git`, `ca-certificates`, `tini` and their libraries, and they can differ from the release's own image; a `git` below the daemon's minimum (2.46) fails the build.
  - **The builder.** The build runs on the engine's own builder for `linux/<engine arch>` with the output loaded into the engine: buildx's builder named after the current context (driver `docker`), or, without buildx, the classic builder (`docker build`). A selected builder of another driver is refused (it would build outside the engine).
  - **The environment docker gets.** The installer runs every docker command with a cleared environment that keeps only what chooses and reaches the engine: `HOME`, `DOCKER_CONFIG`, `DOCKER_HOST`, `DOCKER_CONTEXT`, `DOCKER_CERT_PATH`, `DOCKER_TLS`, `DOCKER_TLS_VERIFY`, `DOCKER_API_VERSION`, `SSH_AUTH_SOCK` (an `ssh://` engine), `XDG_RUNTIME_DIR` (a rootless engine), the proxy variables (`http_proxy`, `https_proxy`, `no_proxy`, `all_proxy`, in either case) and `TMPDIR`, with `PATH` set to the system directories and docker's own, and `BUILDX_CONFIG` set to a temporary directory of its own (removed on exit), so buildx keeps its state (builder records, build history) there, not in your `~/.docker`. The one thing Docker still writes there is BuildKit's registry token seed (`~/.docker/.token_seed` and `.token_seed.lock`), made the first time a buildx build pulls from a registry; its place is docker's configuration directory, and the installer does not replace your docker configuration to move it. So the caller's `SOURCE_DATE_EPOCH`, `BUILDX_*` (such as `BUILDX_GIT_LABELS`), `BUILDKIT_*`, `DOCKER_BUILDKIT` and `DOCKER_DEFAULT_PLATFORM` do not reach the build, and `DOCKER_DEFAULT_PLATFORM` is unset for the quick start too.
  - **The check of `DIR`.** Before anything is built or installed, the installer checks that the engine lists the same entries in `DIR` as this machine does: an engine in a virtual machine (Docker Desktop, Colima and others) sees only the folders shared with it (with Colima, a path the virtual machine does not have is refused, and a path it has is its own folder, empty or another one), and an engine on another machine (`DOCKER_HOST`, a remote context) sees that machine's folders. Only `DIR`'s own entries are compared: a link in `DIR` to a folder the engine does not see lists the same, and the repository behind it is not seen in the container. When it builds, it pulls the Debian base image if the engine does not hold it (the build starts from it anyway), then runs one container of it; when `lanternfish/daemon:<version>` is already in the engine, it runs that image instead, by its id, and pulls nothing. The container, `lf-try-check-<16 hex>`, with no network, as you, read-only and removed when it ends, lists `DIR` (`--mount type=bind,…,readonly`); the list must be the one this machine gives, or nothing is built and the message says how to share the folder (Docker Desktop: Settings, Resources, File sharing; Colima: only your home folder unless `colima start --mount` or its `colima.yaml` mounts more).
  - **Names and the image id.** The image is built under a temporary name of its own, `lanternfish/daemon:<version>-try.<16 hex>` (random, checked free first). The engine's id for that name is the image's id: with the classic image store it is the config digest the build reports (`--iidfile`); with the containerd image store (Docker Desktop's and Colima's default) it is the manifest digest, which buildx reports as `containerimage.digest` in `--metadata-file` while `--iidfile` holds the config digest, and the installer requires that pair. Any other answer stops the run. The installer checks that image's platform, user (`10001:10001`), version and commit labels, its created label (the `Dockerfile`'s source date), its label names (the release image's seven, no more: the six `org.opencontainers.image.*` ones and `dev.lanternfish.quickstart-tls`, which the quick start reads) and its created date (the day it was built, not before the source date), and only then names it `lanternfish/daemon:<version>`, after checking again that the name is free and then reading it back, and removes the temporary name (docker then removes only the name). The engine's image ids are listed before the build: if the build gives back an image the engine already held (under another name), it is never removed.
  - **A failed build.** A build that fails (Docker Hub or Debian unreachable, a rate limit, a full disk, a `git` too old, a check of the image, an interrupt) names the cause and, when the output shows it, the host; nothing is installed or started. The installer removes its own images: the image the build made, by its temporary name (unless the engine held it before the build, or something else names it by then: then only the temporary name goes; an image the engine held before with no name keeps the temporary name, which the message names, since removing an image's only name removes it), and the step images the classic builder keeps (its cache, untagged; only those of this build that were not there before, that nothing names and that are not the Debian base image, one at a time with `--no-prune`, since docker would otherwise also remove the untagged step images a removed one builds on, which may be older); the message says what was removed, and if docker refuses a removal, docker's answer and the command that does it.
  - **What can stay in Docker.** Three cases can leave one of its images in Docker. When docker cannot say which image is the Debian base image (its `image inspect` fails other than with "No such image"), no step image is removed, since the base must never be (pulled by digest, an engine without the containerd image store keeps it untagged, like a step), and the message says so. When a signal stops a classic build, the engine can still finish a step after the removal ran; that untagged step image stays (`docker image ls --all` shows it). And two installers building the same version on one engine at once with the classic builder share their step images: one's removal can take a step the other just made, and that build then fails; a re-run builds it again. **The Debian base image and Docker's build cache stay,** after a failure as after a success, and a failure or a signal after the build (while installing, or a quick start that does not start) names them too: a re-run needs them, and another project may use the same base. The installer never removes them; the message names them where they can be there, each with the command that removes it: the base image when this run pulled it (it is there now and was not before: the check of `DIR` and the classic builder keep it as an image, `docker image rm debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0` removes it), and buildx's build cache, which holds the base and the steps that ran (`docker builder du` shows it, `docker builder prune` removes it, and with it the build cache of every project on this Docker engine, not only lanternfish's).
  - **Stopping the installer.** Stopping the installer stops the build. Stopped by a signal, the installer stops the docker command it is running (the base image's pull, the check of `DIR`, the build): it sends TERM to that docker process and to its own child processes (buildx runs as one, and docker cannot pass a stop on to it when the path of the socket it makes in `TMPDIR` is too long), then waits for them to end, for 60 s at most (a second Ctrl-C ends the wait), so that nothing the build loads arrives after the cleanup has looked. A process that has docker's process id but not its arguments is another one, and is left alone. A docker command that was only just being started does not run at all. Should the build not have ended, or should the installer not know that it has, the message names its temporary name and `docker image rm` with it: a buildx build can go on without docker (docker was killed, or ended with the process group), so the installer also looks for that name, which is random, among the arguments of the running processes (`ps`), and a `ps` that does not answer counts as not known; should the pull not have ended, it says that the base image may be in Docker. Each docker command of the cleanup that follows ends within 20 s (it then gets a TERM) or at a second Ctrl-C; once one did not finish, no further one is run, and the last line says that what the message names as removed or left may not be so, with `docker image ls --all` and `docker ps --all` to look. The check's container is named with `docker rm -f <name>` when its removal did not finish. It then removes its temporary files and what the build made, and says what is in place at that moment, checked then rather than assumed: nothing before anything is installed, or else what is really there (the image once the name took, the files and links placed; and, while the quick start starts, that it may be partly started), what of the build stays, and that a re-run continues. It exits 130 for INT (Ctrl-C), 143 for TERM and 129 for HUP. It cleans up in the same way when its output is gone, although nothing can then be said: with `2>&1 | tee log`, a Ctrl-C also ends `tee` (`tee -i` lives on, and shows the last message); or the terminal was closed. When only the reader of its output ends (`| head`), it stops at its next message, cleans up, and exits 141.
- **An image already there.** If an image named `lanternfish/daemon:<version>` is already in the engine (built from a checkout, loaded by hand, or by an earlier `--try`), the installer says so with its id, platform, user, version and commit, and whether its platform, user and version are this release's (naming each that differs; the commit is not compared, as that needs the server archive). It builds nothing and downloads no server archive, and the quick start runs that image, even when its labels cannot be read. An image of that name whose labels lack `dev.lanternfish.quickstart-tls` (an earlier version's image, for which this release's quick start has no use) is refused before any download, with its version and commit and `docker image rm lanternfish/daemon:<version>`; nothing is installed or changed. Whether the name is taken is asked on its own (`docker image inspect` of the id): only docker's "No such image" counts as free, and any other failure (no engine, no permission) stops the installer before it downloads anything. It never replaces, renames or removes an image it did not make, with one window it cannot close: docker has no "tag if free", so the name is checked again just before `docker tag` and read back after it, and an image given that name by something else in the moment between the check and the tag (two docker calls) loses the name to the installer's image (one given the name just after the tag is found by the read-back: the installer then stops and leaves that image as it is). To build from the release instead, run `docker image rm lanternfish/daemon:<version>`, then the installer again. If the name appears during the build, the installer leaves that image as it is, removes its own, and says so.
- **Which docker.** The installer resets `PATH` to the system directories for everything it runs, except docker: it takes the first `docker` in an absolute directory of your own `PATH` (an empty or relative entry, which would mean the current directory, is skipped), refuses it if the mode bits of it or its directory let other users write it, or a group other than root's (gid 0), your own private group (named after you, as Debian and Ubuntu make one per user), or, on macOS, `admin` (gid 80, as `/opt/homebrew/bin` is), and prints its path. Only the mode bits are read: not the owner (a docker or a directory owned by another user, who can change its mode) and not an access control list (macOS `chmod +a`, Linux `setfacl`); check those yourself on a machine you share. The quick start gets that docker through a link of its own placed before the system directories, and docker's directory last on its `PATH`, after the system directories, for the programs docker itself runs (Docker Desktop's credential helpers sit beside it). Your docker is the one you already run; no other directory outside the system ones is added. The temporary directory (`TMPDIR`, made absolute) must not contain `:`.
- **Re-running** is safe: what is installed and matches is kept, the image built before is used and not built again, and `up` runs again. A run that stops part way leaves a temporary directory that is removed on exit, or (if killed outright) staging directories (the names begin with `.staging.`, and beside the links `.lanternfish-install.`) that `--uninstall`, and the next run, remove (the next run leaves those of a run still going alone); each file is put in place by one rename.
- **`--uninstall`** removes the links, `lanternfish-quickstart`, `~/.local/share/lanternfish/client` and `quickstart`. It runs no docker command to uninstall. While a quick start is still set up it removes nothing: its containers, index and token live in Docker, and `lanternfish-quickstart destroy --yes` is what removes them, so run that first. To find one, it looks in `~/.local/state/lanternfish-quickstart`, in the `XDG_STATE_HOME` and `LF_STATE_DIR` of its own run, and in every state directory `lanternfish-quickstart` has noted (each time it runs, it notes the one it uses, whatever `XDG_STATE_HOME` or `LF_STATE_DIR` it was given, in `~/.local/share/lanternfish/quickstart/.state-dirs`, one per line); a directory it cannot read, or a path it cannot examine (a directory on the way to it, or to where a link it is leads, cannot be searched), stops it, and for a noted one the message names that file: make the path readable, or remove its line if no quick start keeps its state there. A path that can be examined and is not a directory (a file; a path, or a link's target, that is gone) holds no quick start and is passed over. A quick start started by running the installed `quickstart.sh` directly, not through `lanternfish-quickstart`, with another state directory, is not seen. The image stays in Docker, and it says so (`docker image rm lanternfish/daemon:<version>`), as do the Debian base image the build pulled and the build cache (`docker image ls`, `docker builder du`; `docker image rm debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0` removes the base image; `docker builder prune` removes the cache, for every project on this Docker engine, not only lanternfish), and that BuildKit's registry token seed (`.token_seed` and `.token_seed.lock` in docker's configuration directory, `~/.docker` unless `DOCKER_CONFIG` says otherwise) stays: it is docker's own, and other builds use it. Older installers placed image archives in `~/.local/share/lanternfish/images`; this one neither places nor removes them.

### 1.2 systemd (the reference shape)

```bash
tar -xzf lanternfish-<version>-<target>.tar.gz && cd lanternfish-<version>-<target>
install -m 0755 lanternfish-daemon lanternfish /usr/local/bin/
install -m 0644 lanternfish.service /etc/systemd/system/
install -d /usr/share/doc/lanternfish
install -m 0644 operator-guide.md reference-config.md /usr/share/doc/lanternfish/
useradd --system --no-create-home --shell /usr/sbin/nologin lanternfish
install -d -m 0755 /etc/lanternfish
install -d -m 0700 /etc/lanternfish/secrets
# write /etc/lanternfish/lanternfish.toml (§2), naming secrets as below, then:
systemctl daemon-reload && systemctl enable --now lanternfish
systemctl status lanternfish    # journalctl -u lanternfish shows a refused config
```

What the unit does for you:
- runs as `lanternfish`, with `data_dir = "/var/lib/lanternfish"` created `0700` (`StateDirectory`);
- runs `check-config` before every start (`ExecStartPre`), so a bad config never starts (a config that does not parse is reported by line, column, key path and a fixed reason; the line itself is not quoted);
- sets `LANTERNFISH_GIT=/usr/bin/git`, so git is never looked up on `PATH`;
- makes everything read-only except `/var/lib/lanternfish` and a private `/tmp`, drops every capability, and hides other processes (`ProtectProc=invisible`), which keeps a git child's credential out of other users' reach. `systemd-analyze security` scores it 1.2.

**Secrets with systemd.** Keep secret files in `/etc/lanternfish/secrets/` (root, `0600`). For each one, add a `LoadCredential=<name>:/etc/lanternfish/secrets/<name>` line to a drop-in, `/etc/systemd/system/lanternfish.service.d/credentials.conf`, under `[Service]`. Do not edit the unit: an upgrade replaces it (§8). Name each secret in the config as `file:/run/credentials/lanternfish.service/<name>`. The static token file works the same way, but its key takes a plain path: `static_tokens = "/run/credentials/lanternfish.service/tokens.json"`. The examples of §2 name secrets by their `/etc/lanternfish/secrets/` paths, which the service user cannot read: under systemd, change every one of them (the token file, `ops.token`, each host's secret) to its credential path. systemd hands the service a private copy readable only by it.

Do not judge a config by running `check-config` as root: the copies exist only while the service runs, and a pass as root does not show that the service user can read the secrets. The unit's own `check-config` runs as the service user before every start.

**What has been run.** On 2026-12-18 the unit ran with systemd 257 as PID 1 in a container on Debian 13, with the configuration of the site's "Run it for a team" (Keycloak 26.5.2, GitLab CE 19.6.2). The sign-in pages were driven by a script, not a browser. It has not yet run on a host of its own. If git fails under the sandbox on your host, the likeliest lines are `MemoryDenyWriteExecute=yes` and `SystemCallFilter=~@privileged @resources`; remove one at a time and report it.

There is no reload: **restart to apply a config change** (`systemctl restart lanternfish`).

### 1.3 Container

The image `lanternfish/daemon:<version>` (Debian trixie, 76 MB) runs as uid 10001 with `tini` as init, and expects:

| Path | Mount | Owner and mode |
|---|---|---|
| `/etc/lanternfish/lanternfish.toml` | config, read-only | any, `0644` |
| `/run/secrets/` | secret files, read-only | **uid 10001 (or root), `0600`**, on the host side; the directory not writable by group or others |
| `/var/lib/lanternfish` | data volume, read-write | uid 10001, `0700` (the image's volume is) |

These are the run flags the release smoke test uses (`ops/release/smoke.sh`):

```bash
docker run -d --name lanternfish \
  --read-only --tmpfs /tmp:rw,nosuid,nodev,noexec,size=256m \
  --cap-drop ALL --security-opt no-new-privileges --user 10001:10001 \
  --pids-limit 4096 --memory 8g \
  -v lf-data:/var/lib/lanternfish \
  -v /etc/lanternfish/lanternfish.toml:/etc/lanternfish/lanternfish.toml:ro \
  -v /etc/lanternfish/secrets:/run/secrets:ro \
  -p 127.0.0.1:18765:18765 \
  lanternfish/daemon:<version>
```

- Size `--memory` from §6.
- **Paths in the config are the container's.** With the mounts above, `data_dir = "/var/lib/lanternfish"` and secrets are `file:/run/secrets/<name>` (the static token file: `/run/secrets/tokens.json`), not the host paths of §2.
- **The listener inside the container is not loopback, so it terminates TLS.** To be published, `[serve] listen` must be `0.0.0.0:18765`, and a bearer-token listener off loopback needs `transport = "tls"` (the container network is a real network; `G1`). Mount a certificate and its key and set:

  ```toml
  [serve]
  listen = "0.0.0.0:18765"
  transport = "tls"
  allowed_hosts = ["search.example.test"]   # the name agents and lfrg use

  [serve.tls]
  cert_file = "/etc/lanternfish/tls/server.pem"   # readable, not group/other-writable
  key_file = "/run/secrets/tls.key"               # uid 10001, 0600
  ```

  Static tokens additionally need `allow_dev_tokens_on_network = true`. OIDC needs nothing more. `transport = "tls_proxy"` (a proxy terminates TLS) is refused on `0.0.0.0`; use it only with a proxy in the same network namespace and `listen = "127.0.0.1:18765"` (§4.3).
- **The operator listener.** Off loopback it needs a token and, like the query listener, `[ops] transport = "tls"` (it reuses `[serve.tls]`). The image's `HEALTHCHECK` runs `lanternfish-daemon healthcheck`, which needs an `[ops]` listener on a fixed port; over TLS it trusts exactly the leaf certificate of `cert_file`. Alternatively keep `[ops] listen = "127.0.0.1:18766"` without a token: the `HEALTHCHECK` runs inside the container and still reaches it, but nothing outside can scrape `/metrics`. Without a token, `/readyz` and `/metrics` accept only a loopback `Host` (`localhost`, `127.0.0.1`, `::1`, or the listen address), so a web page cannot read them by rebinding its name to `127.0.0.1`; any other `Host` gets `403 forbidden_host`. `/healthz` answers any `Host`. With a token there is no `Host` check.
- Check a config without starting anything: `docker run --rm <same mounts> lanternfish/daemon:<version> check-config --config /etc/lanternfish/lanternfish.toml`.

A compose file with the same settings:

```yaml
services:
  lanternfish:
    image: lanternfish/daemon:<version>
    read_only: true
    tmpfs: ["/tmp:rw,nosuid,nodev,noexec,size=256m"]
    cap_drop: [ALL]
    security_opt: ["no-new-privileges:true"]
    user: "10001:10001"
    pids_limit: 4096
    mem_limit: 8g
    volumes:
      - lf-data:/var/lib/lanternfish
      - /etc/lanternfish/lanternfish.toml:/etc/lanternfish/lanternfish.toml:ro
      - /etc/lanternfish/secrets:/run/secrets:ro
    ports: ["127.0.0.1:18765:18765"]
    stop_grace_period: 45s
volumes:
  lf-data: {}
```

**Kubernetes.** Secret volumes are root-owned, with group access through `fsGroup`. Two shapes pass the secret-file check (`G6`):

- **Group read (the documented safe `fsGroup` mode).** Set `[secrets] allow_group_read = true`, run the pod with `runAsUser: 10001`, `runAsGroup: 10001` and `fsGroup: 10001`, and mount the secret with `defaultMode: 0440`. Group read is accepted only when the file's group is the daemon's effective group, so `runAsGroup` must equal `fsGroup`; group write and any other bit stay refused. The volume's `..data` symlinks are followed: the files and links are root-owned, and a volume root that is world-writable must be sticky.
- **Owner only.** Mount with `defaultMode: 0400` and run as uid 10001 with no `fsGroup`, or copy the secrets in an init container into an `emptyDir` owned by 10001 with mode `0600`.

Point `data_dir` at a `0700` subdirectory of the data volume (an `fsGroup` volume root is group-writable, which `data_dir` refuses). These modes follow the Kubernetes documentation; they were not verified on a real cluster.

### 1.4 Split roles

`sync` + `index` and `serve` can run as two processes or containers sharing one `data_dir` (same filesystem, same uid). The serve process needs no host credentials. It reads permissions through a read-only connection, but it also opens the store writable: at start it registers the config's hosts, and with OIDC link claims its link writer records IdP links. **Only the process with the `sync` role writes the config's operator links and explicit grants** (at start and every round), so a change to `[[principal]]` links or `[[grant]]` takes effect when that process runs with the new config; a serve-only process with an older config cannot write back what you removed. Until a sync-role process has run, the store has no links or grants (nothing private is visible). See the role locks below:

- process A: `roles = ["sync", "index"]`, with the `[[host]]` credentials;
- process B: `roles = ["serve"]`, with `[auth]` and the same `[[host]]` ids (it needs them for display and staleness; its `sync_identity` may be omitted).

`roles` is a top-level key: write it above the first `[section]` of the file. Written lower, TOML puts it in the section above it and the config is refused.

Each process gets its own `[ops]` listener on its own port. Every process holds a shared lock on `data_dir/.lock` while it runs, so `restore` (§7) refuses until **all** of them are stopped. A process with the `sync` role also holds `data_dir/.lock-sync`, and one with the `index` role `data_dir/.lock-index`, exclusively: a second sync (or index) process on the same `data_dir` refuses to start with `... is held: another lanternfish-daemon process with the sync role runs on this data_dir`. Two sync processes with different configs would keep re-asserting links and grants the other one's operator removed. The supported layouts are unaffected: `sync`+`index` with `serve`, `sync` / `index` / `serve` as three processes, and any number of serve-only processes. This shape is supported but not the default; one process with every role is simpler.

### 1.5 From the quick start to a deployment

A deployment uses the same image as the quick start (§1.0), with a config you write. `ops/quickstart/compose.deploy.yaml` is a starting point. It is a documented example: its syntax is checked by a test, but no automated test runs it. A GitLab test stand ran it unchanged, through its own override files, in an arm64 deploy dry run on 2026-12-08.

0. **Reserve uid 10001 on the host.** The image runs as uid and gid 10001 with no user namespace, and `LF_SECRETS` and `LF_BACKUP` must be owned by that uid. A host login that resolves to 10001 (common where LDAP or SSSD hands out uids from 10000, or a build host's first service account) would own the secrets, including the Bitbucket permission token, and the backups. Before anything else, run both of these. Each must print nothing, or only the dedicated no-login `lanternfish` user and group you create below:

   ```bash
   getent passwd 10001
   getent group 10001
   ```

   If they print nothing, create a dedicated no-login system user and group `lanternfish` with uid and gid 10001 and no other use. If either prints any other name, the uid is taken: run Docker with `userns-remap` (or rootless Docker) and chown the host directories to the remapped ids, as below. Do not change the image's uid.

   **Which directories move under a user namespace.** The daemon reads a secret, a certificate and the directories on their paths only when they are owned by its own uid or by root, as the container sees them (§2.3). Under a user namespace a host directory owned by host root appears in the container as `nobody` (65534), which is neither, so it is refused (fail closed: `check` exits and the daemon does not start). With `userns-remap`, container uid N is host uid B + N, where B is the start of the remap user's range in `/etc/subuid` (for `dockremap:100000:65536`, B is 100000; gids likewise from `/etc/subgid`). With rootless Docker, container root is your own user and container uid N (N ≥ 1) is host uid B + N − 1, B from your line in `/etc/subuid`. Then:
   - `LF_SECRETS` and `LF_BACKUP`, and every file in them: owned by container uid and gid 10001 (B + 10001 with `userns-remap`, B + 10000 rootless), modes as in step 2.
   - `LF_ETC` (the config and `tls.crt`): owned by container root (B with `userns-remap`, your own user rootless), and not writable by group or others. It cannot stay owned by host root.
   - The `data` volume is a named volume: Docker creates it inside the remapped root and copies the image's `/var/lib/lanternfish` (uid 10001) into it on first use. Nothing to chown.

   This list is read from the code's ownership rule and Docker's id mapping. No test has run the deployment under `userns-remap` or rootless Docker.
1. **Start fresh.** The quick start's store holds one principal's grants to local repositories. A deployment has other hosts, principals and links. Use new volumes, and run `quickstart.sh destroy` once you are done comparing.
2. **Write the config and the secrets** (§2).
   - Use permission-aware hosts (§2.2), and OIDC (§4.3) or, for a trial, static tokens.
   - Set `transport = "tls"` with a certificate your agents trust, or `"tls_proxy"` with a proxy in the same network namespace (§1.3, §4.3).
   - `published_loopback` is refused with OIDC and is not for deployments.
   - In the container, secrets are `file:/run/secrets/<name>`, owned by uid 10001 with mode `0600`, in a directory that group and others cannot write (§2.3). `data_dir` stays `/var/lib/lanternfish`.
3. **Run `check-config` before every start.** In `compose.deploy.yaml`, a one-shot `check` service runs it with the daemon's mounts and no network. The daemon depends on it with `condition: service_completed_successfully`, so a refused config never starts. To check by hand:

   ```bash
   docker compose -p lanternfish -f compose.deploy.yaml run --rm --no-deps check
   ```

4. **Volumes.**
   - The config directory (`LF_ETC`) and the secrets (`LF_SECRETS`, at `/run/secrets`) are read-only.
   - `data` is a named volume at `/var/lib/lanternfish`; the image creates it as uid 10001, `0700`.
   - A writable host directory (`LF_BACKUP`, owned by uid 10001, `0700`) is mounted at `/backup`. The root filesystem is read-only and `/tmp` is a tmpfs, so backups have nowhere else to go.
   - The hardening flags are those of §1.3, with `pull_policy: never`, `stop_grace_period: 45s` and core dumps off. The query port is published on one address you choose (`LF_LISTEN`).
5. **Backup** (§7), while the daemon runs:

   ```bash
   docker compose -p lanternfish -f compose.deploy.yaml exec lanternfish \
     lanternfish-daemon backup --config /etc/lanternfish/lanternfish.toml --out /backup/state-$(date +%F).sqlite
   ```

   - The file is `0600` and holds permission data: protect it like `data_dir`.
   - Back up the config and the secrets with your configuration management.
   - `mirrors/` and `index/` can be rebuilt. A snapshot of `mirrors/` taken while the daemon is stopped saves the refetch.
   - **Never restore a volume snapshot of the whole `data_dir`.** It carries no restore marker and would serve revoked permissions until they age out (R8).
6. **Restore** (§7):

   ```bash
   docker compose -p lanternfish -f compose.deploy.yaml stop lanternfish
   docker compose -p lanternfish -f compose.deploy.yaml run --rm --no-deps lanternfish \
     restore --config /etc/lanternfish/lanternfish.toml --from /backup/state-2026-12-01.sqlite
   docker compose -p lanternfish -f compose.deploy.yaml start lanternfish
   ```

   - `restore` refuses while any process holds `data_dir/.lock`, so the stop comes first.
   - `compose run` does not publish the service's ports, so the restore container exposes nothing.
   - Nothing is visible until every host has resynced. Until then `/readyz` answers `503` with `"perms": {"restore": "restored"}`.
7. **Upgrade** (§8).
   - Load the new image (step 9), take a backup, set `LF_IMAGE` to the new tag, then run `docker compose … up -d`. `check` runs first.
   - Store migrations are forward-only. Rolling back over a store the newer version migrated is refused at start; restore the backup taken before the upgrade, or start with a fresh `data_dir` (§8, "Rolling back").
   - When the index format changes, the daemon rebuilds the index itself (`on_format_mismatch = "rebuild"`) if the volume has room for a second copy above `disk_floor_gb`. Meanwhile the query listener answers `503 not_ready`.
8. **Fetched objects are checked.** git checks every fetch (`[sync] fsck_objects`, on by default). A new deployment has no mirror fetched before that check existed, so the `G8` residual of §11 does not apply to it.
9. **Air-gapped sites** carry in three things, and nothing is downloaded at run time:
   - **The image archive for the target's architecture** (an offline hand-over: a public release publishes none, and `install.sh --try` needs the network to build). `scripts/release.sh --image-archive` writes `lanternfish-daemon-<version>-<arch>.tar.gz` (`docker save`, gzip; it loads as `lanternfish/daemon:<version>` on either architecture, the image the quick start runs) and `IMAGE-SHA256SUMS` next to the release files. The archive is not claimed reproducible: the image's Debian packages are not version-pinned, and only the binaries are reproducible. linux/arm64 was built and smoke-tested first. linux/amd64 has been cross-built; it still needs a recorded smoke on the target's own architecture before it counts as tested there.
   - **The release tarball with its `SHA256SUMS`** (§1.1). It includes `ops/quickstart/`. The quick-start archive (`lanternfish-quickstart-<version>.tar.gz`, §1.1) holds the same quick-start files on their own.
   - **On the target,** Docker Engine 28.0 or later (Linux) or Docker Desktop, with the compose plugin. The files use `--wait`, `network_mode: service:`, `service_completed_successfully`, `pull_policy: never` and `healthcheck.start_interval`; they need Compose 2.20.2 or later (`up` and `start` refuse an older one by name), and with Compose 2.24 or later Docker Engine 25 or later. Compose 2.20.2 to 2.23 accept `start_interval` but ignore it, so only the first health probes come later. They were run with Compose 2.38.2 and 5.0.2. Team mode needs 2.24.4 or later.

   There, run `shasum -a 256 -c SHA256SUMS` and `shasum -a 256 -c IMAGE-SHA256SUMS` (or `sha256sum -c`), then `docker load -i lanternfish-daemon-<version>-<arch>.tar.gz`. Check `MANIFEST.sig` and the files against `MANIFEST` as §1.1 shows; that needs no network. Check the image archive against `IMAGE-SHA256SUMS` only after you have compared that file with values received over a separate channel (Hand-off, below). A sums file that travels next to the archive proves nothing: whoever can swap one can swap the other.

   **Hand-off.** The sender computes the sha256 of the image archive and of `MANIFEST` (`sha256sum <file>` on Linux, `shasum -a 256 <file>` on macOS) and sends those two values over a separate authenticated channel (a call, or a message in an account the recipient already trusts), never in the same transfer as the files. The recipient checks both values before `docker load`, then records `docker image inspect --format '{{.Id}}'` of the loaded image.
10. **Monitoring.** `/readyz` and `/metrics` on the operator listener, with a token (§3.2, §9.2).

The quick start's residuals do not carry over to a deployment with TLS and OIDC. The quick start's address caveat does: the UI answers only the `Host` of `public_url`, so give agents and browsers that name (§4.5).

---

## 2. Configure

### 2.1 A first config: one plain-git host, static tokens

Plain git has no permission API, so the repos and who may read them are listed in the config:

```toml
data_dir = "/var/lib/lanternfish"
roles = ["sync", "index", "serve"]

[serve]
listen = "127.0.0.1:18765"

[ops]
listen = "127.0.0.1:18766"
token = "file:/etc/lanternfish/secrets/ops.token"

[auth]
mode = "static"
static_tokens = "/etc/lanternfish/secrets/tokens.json"

[index]
# Free space the index role keeps on the data volume (default 70). Set it for
# your volume: a build that would cross it is skipped and reported.
disk_floor_gb = 20

[[host]]
id = "git"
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
host = "git"
repo = "https://git.example.test/platform/api.git"
principals = ["alice"]
```

- `alice` reads `git/platform/api` (granted) and `git/docs` (public: every authenticated caller). Anyone else reads `git/docs` only.
- **Use `https://` remotes.** `git://` is plaintext and unauthenticated: anyone on the path can change what you index (`G11`). It is refused unless the plain-git host sets `allow_insecure_git_protocol = true`.
- **`disk_floor_gb` defaults to 70.** On a smaller data volume the index role never builds until you lower it.
- The smoke test runs a config of this shape end to end in the container (`ops/release/smoke.sh`).

Make the static token file (each line of the `tokens` array is one caller):

```bash
TOKEN=$(head -c 24 /dev/urandom | base64 | tr '+/' '-_' | tr -d '=')
HASH=$(printf '%s' "$TOKEN" | lanternfish-daemon token-hash)
printf '{"tokens":[{"blake3":"%s","principal":{"id":"alice"}}]}\n' "$HASH" \
  > /etc/lanternfish/secrets/tokens.json
chmod 0600 /etc/lanternfish/secrets/tokens.json
head -c 32 /dev/urandom | base64 > /etc/lanternfish/secrets/ops.token
chmod 0600 /etc/lanternfish/secrets/ops.token
```

Give `$TOKEN` to alice; the file stores only its hash. The ops token must be at least 32 bytes (`check-config` refuses a shorter one); the line above makes 44. Owner: the daemon's user; under systemd, root, with a `LoadCredential` line (the config then names systemd's copy, §1.2).

`check-config` reads and parses the token file exactly as `run` does (the same function), so a malformed file is refused before the daemon starts. **After editing the token file, run `check-config` before restarting:** it is the way to validate the edit. (Under systemd the check is part of the restart, §1.2: the running daemon stops first, then the unit runs `check-config` on the new file. A refused file keeps the service down, retrying, with the reason in its journal. Keep the previous file to put back, and read `systemctl status lanternfish` after the restart.) The daemon reads the file only while starting and has no reload path; `healthcheck`, `backup`, `restore` and `reset-clock-mark` do not validate its content. Keys other than `tokens`, `blake3`, `principal`, `id`, `display`, `kind` and `restriction` are refused, not ignored; `blake3` must be 64 lowercase hex characters; a principal id must be 1 to 256 bytes with no whitespace or control character; a hash may appear once. The file is a secret, so its errors never quote it: a file that is not JSON of this shape (or is truncated, empty or not UTF-8) is reported as `token file: invalid syntax`, `invalid data` or `unexpected end of input` with a line and column, and an unusable entry as `token file: entry N: <reason>`, `N` counted from 0. Open the file and look at that place.

### 2.2 API hosts

Gitea, Forgejo, Gerrit, GitHub (GitHub.com organisations and GitHub Enterprise Server), GitLab (self-managed), Bitbucket Cloud and Azure DevOps (Services and Server) are **permission-aware**: the daemon reads which accounts can read each repo from the host, and maps your callers to host accounts through **links** (§4.4). Each needs a `sync_identity`: a credential that can list every repo you want indexed and read its permissions.

| `kind` | `sync_identity` | Callers are linked by |
|---|---|---|
| `gitea`, `forgejo` | A full-scope token of a site admin (`scopes = ["all"]`; user-centric sync reads through Sudo). | Numeric user id |
| `gerrit` | An auth token (Gerrit 3.13+; the HTTP password is deprecated) of an account allowed to run `check.access` on every project; `username` required. | `_account_id` |
| `gitlab` | A personal access token (`cred_kind = "pat"`) of a dedicated **administrator** account with the `sudo`, `read_api` and `read_repository` scopes. Self-managed GitLab. The adapter requires 17.4 or later. Live verification covers CE 19.6.2. See §2.2.2. | Numeric user id |
| `bbc` | The permissions token: an `api_token` of a dedicated workspace-admin account (`app_password` is refused), set as `sync_identity`. A separate inventory token is `inventory_identity`. See §2.2.3. | Account uuid |
| `github` | A GitHub App (`github_app`, recommended), or an organisation owner's `pat` / `fine_grained_pat`. See §2.2.1. | Numeric user id |
| `ado_services` | `scoped_pat`, or an Entra service principal (`[host.ado]`). | Descriptor |
| `ado_server` | `pat`; declare how access levels are known (`server_access_levels`). | Descriptor or SID |

**Bitbucket Cloud: pin your workspaces.** A workspace is configured by its slug, and a renamed workspace's old slug can be claimed by another account. Set `[host.bbc] workspace_uuids` to each workspace's uuid where you know it. Take the uuid while signed in as one of the workspace's owners (for example from `GET /2.0/user/workspaces` with an owner's token, field `workspace.uuid`), so it is the uuid of the workspace you administer; an anonymous lookup of the slug returns whichever workspace holds the slug now. Without a pin the daemon pins the uuid the slug has at its first listing and keeps that pin in its store, so it trusts whatever the slug names at that moment (logged at warn, `bbc_workspace_pinned`). One check guards the upgrade: if the store already holds repositories under a slug and the first listing finds none of them, the slug is not pinned and nothing on the host is listed (`bbc_workspace_first_use_refused`) until you set its uuid in `workspace_uuids`. A pinned workspace is never looked up by its slug again. If you rename one of your workspaces, replace the old slug with the new one in `workspaces`, and pin the new slug to the same uuid in `workspace_uuids`: until then its repositories fail closed. Keeping the old slug next to the new one is refused (`bbc_workspace_pin_conflict`): the old slug may now belong to another account, so it is never looked up, and nothing on the host is listed until the old slug is removed. While a workspace is refused (by either check), the user-token sync for every workspace on that host fails each round (`user_sync_failed`): no user grant is refreshed, and existing user grants age out within the permission-staleness bound, as after any failed user sync, until the configuration is fixed. To move a slug to another workspace on purpose, set its new uuid in `workspace_uuids`; the daemon logs `bbc_workspace_repinned` and lists the new workspace, and the old workspace's repositories are treated as gone.

**One-workspace Bitbucket Cloud deployment.** Save the template as `LF_ETC/lanternfish.toml`, set the deployment variables from §1.5, and choose a disk floor for the data volume. The Compose file mounts that config for both the offline check and the daemon. [Template](../ops/pilot/bitbucket-cloud.toml.example) · [macOS template](../ops/pilot/bitbucket-cloud.macos.toml.example) (native install: `/opt/lanternfish` paths, `[log] file` and `pid_file`, `expires_at` on both identities; save as `/opt/lanternfish/etc/lanternfish.toml`) · [Deployment Compose file](../ops/quickstart/compose.deploy.yaml)

1. Place the public certificate chain in `LF_ETC/tls.crt`. Put the private key, operator token, UI client secret and both Bitbucket tokens in the files named by the template under `LF_SECRETS` (uid 10001, mode 0600).
2. Register `https://<PUBLIC_HOST>/auth/callback` with the IdP. UI and agent clients must receive access tokens with the configured audience and the same stable principal claim for a given person. Keep the audience and resource identical. Repeat `[[principal]]` for each initial user, pairing the verified IdP claim value with the user's Bitbucket account UUID. The link identifies the user. The workspace permission sweep supplies repository access.
3. Use an API token belonging to a dedicated workspace administrator for the permissions role. Give it `read:workspace:bitbucket`, `read:user:bitbucket` and `read:repository:bitbucket` (verified live; §2.2.3). A non-owner administrator's token with these scopes passed the credential check and the listing; the sweep itself ran on the workspace owner's token. Use a separate inventory account with read access to every project of the workspace (§2.2.3: a repository it cannot list is never indexed). Its API token needs repository read access for listings and Git fetch; in the second live run on the Free plan it was given user and workspace read access as well, and the daily credential check accepted it (the run does not show that each scope is required). Declare each token's `expires_at` (§2.2.3). This setup uses polling and repository sweeps. On Premium, inventory can use a workspace access token. The permissions role still uses its administrator's API token. [Workspace token requirements](https://support.atlassian.com/bitbucket-cloud/docs/workspace-access-tokens/) · [Using API tokens](https://support.atlassian.com/bitbucket-cloud/docs/using-api-tokens/)
4. From the repository root, run `docker compose -f ops/quickstart/compose.deploy.yaml run --rm check` to check the config, TLS material and secret paths offline. In a test deployment, verify that inventory populates, a linked reader sees the expected repositories after the sweep, and membership removal withdraws access, and that `lf_bbc_discovery_hints{host}` reads 0 after the first passes. A value above 0 blocks the rollout: those repositories are never indexed and every answer is incomplete until the inventory account can list them (§2.2.3). It can rise again later: an indexed repository the inventory account loses read on (a group or project permission change) leaves the index after two complete listings without it (unless many vanish at once, `inventory_suspect`), and the permission rows that still name it count as hints from then on.

If inventory is empty, check the workspace UUID pin and inventory account's repository access. If repositories appear but a linked reader has no results, check their account UUID, the permissions account's workspace-admin membership, and the last successful sweep. Verify a pin conflict with the workspace owner before changing the pin. Measure revocation delay in a test deployment. The template schedules sweeps every five minutes and sets maximum permission staleness during an outage to four hours.

Rotate one role at a time. Replace its secret file with a token carrying the same scopes, preserve ownership and mode, and restart the daemon. Verify a successful listing and Git fetch for inventory, or a successful permission sweep for the permissions role, before revoking the old token.

A Gitea host, added to the config of §2.1:

```toml
data_dir = "/var/lib/lanternfish"

[serve]
listen = "127.0.0.1:18765"

[auth]
mode = "static"
static_tokens = "/etc/lanternfish/secrets/tokens.json"

[[host]]
id = "gitea"
kind = "gitea"
base_url = "https://gitea.example.test"
# ca_file = "/etc/lanternfish/gitea-ca.pem"   # a private CA: trusted for this host only

[host.sync_identity]
cred_kind = "token"
secret = "file:/etc/lanternfish/secrets/gitea.token"
scopes = ["all"]

[[principal]]
id = "alice"
links = { gitea = { id = "17" } }
```

- **Links take the host's stable account id, never a username.** A username can be renamed and reused, which would move access to someone else. Find the id in the host's admin UI or API (Gitea: `GET /api/v1/users/<name>` → `id`).
- **Bitbucket Data Center is not in this build.** Its adapter is verified against fixtures only and is not wired into the daemon.
- **Webhooks are not wired** (`[receiver]`): freshness comes from polling, at `[sync] min_interval_s` (45 s) per repo and the permission sweeps (§3.3).
- **Gerrit hosts make every answer `complete: false`** while anonymous read access on Gerrit cannot be probed. It is correct and noisy; see §10.

#### 2.2.1 GitHub

**This adapter is fixture-verified only.** It has not yet run against GitHub.com or a GitHub Enterprise Server; the list of what a live run must still confirm is an internal record, not published.

**A GitHub App is the recommended sync identity.** It is not tied to a person, it is authorised for SAML SSO automatically, it has its own rate limit, and its token is narrowed to read-only.

To set one up:
1. Register a GitHub App on the organisation that owns the repositories (organisation settings → Developer settings → GitHub Apps).
   - **Make it installable only on that account** ("Only on this account"). Otherwise, after a rename, a stranger who registers your old organisation login could install it there.
   - It needs no webhook, no callback URL and no user authorisation.
2. Give it these repository permissions, all **read-only**:
   - Metadata (collaborators and repository listings);
   - Contents (git);
   - Pull requests (only if a policy uses `open_pr_sources`).

   If `internal_audience` is `"owning_org"` (the default), it also needs the organisation permission Members (read). Nothing needs write. The daemon warns when the App holds more.
3. Install it on the organisation, on **all repositories**. With "selected repositories", the others are not indexed and the daemon warns about it.
4. Generate a private key. Store the PEM file as a `0600` secret.
5. Read the organisation's numeric id once with `GET /orgs/<login>` → `id`, and put it in the config. It is required for every credential kind: the login alone could later name another organisation.

```toml
data_dir = "/var/lib/lanternfish"

[serve]
listen = "127.0.0.1:18765"

[auth]
mode = "static"
static_tokens = "/etc/lanternfish/secrets/tokens.json"

[[host]]
id = "github"
kind = "github"
base_url = "https://api.github.com"

[host.sync_identity]
cred_kind = "github_app"
secret = "file:/etc/lanternfish/secrets/github-app.pem"

[host.github]
app_id = "Iv23liEXAMPLE"          # the App's client id (or numeric app id)

[[host.github.org]]
login = "acme"
id = 1234567

[[principal]]
id = "alice"
links = { github = { id = "583231" } }
```

At start, the daemon validates the App:
- it reads each organisation's installation and checks that its account id is the configured one;
- it mints a read-only installation token;
- it lists the collaborators of one repository with that token.

If the token is refused, the log says so (`github_credential_rejected`). If the refusal says "the narrowed token cannot read collaborators", set `downscope_token = false`: the token then carries every permission the App holds. Installation tokens expire after an hour. The daemon replaces each one when less than 30 minutes remain, before every sync tick.

**Personal access tokens** are accepted, with caveats:
- **The token's owner must be an organisation owner.** GitHub lists a repository's collaborators only to people with write, maintain or admin on it. A token that cannot read them leaves that repository unsearchable (`unsynced`); it never leaves it open.
- **A classic PAT (`cred_kind = "pat"`) must be authorised for SAML SSO** on each organisation that enforces it. An unauthorised token fails validation with "the token is not authorised for SAML SSO on this organisation".
- **A fine-grained PAT (`fine_grained_pat`) reads one organisation.** A host with more than one `[[host.github.org]]` refuses it.
- **A PAT shares its owner's 5,000 requests per hour** with everything else that owner runs.
- **A PAT's expiry cannot be read from GitHub.** Rotate it before it expires; an expired PAT fails every call, and the host's permission evidence then ages out (§10).
- The git username is the token owner's login, read when the daemon validates the token.

**GitHub Enterprise Server:**
- set `deployment = "server"`, with `base_url` the instance origin (`https://ghe.example.com`, without `/api/v3`). `git_base` defaults to the same origin;
- set `ca_file` for a private CA. It is trusted for this host's REST and git calls only;
- **public repositories are treated as sign-in only**: they are visible to linked principals, not to everyone. Set the host-level `anonymous_public = true` only if the instance is not in private mode and its public repositories really are open to the internet. The key is refused on GitHub.com;
- **a suspended GHES account is not visible to the adapter.** The documentation does not say a suspended user leaves collaborator lists, and no REST field the adapter can read shows suspension. A principal linked to a suspended account may keep reading until the account is removed from its organisations or the link goes away.
  - Prefer IdP link claims on GHES: an IdP link counts only while the principal's current token asserts it.
  - `check-config` warns for every operator link to a GHES host.

**What a GitHub host does and does not do:**
- **Repository access comes from GitHub's own collaborator listing.** That listing includes organisation owners, base-permission members, team members (child teams included), direct collaborators and outside collaborators.
- **An internal repository is granted to the owning organisation's members.** Members of the enterprise's other organisations are not granted, and the answer discloses that.
- **Permissions are re-read one repository at a time, oldest first, within the rate limit** (a "rotation"). A large organisation can take hours per rotation.
  - The rotation time bounds discovery of repository-side revocations. For a delegated GitHub token, the user round withdraws that account’s user-scope grants when GitHub rejects its credential. Rate limits and transient errors leave its last snapshot subject to `max_staleness_s`. Repository-side grants have their own evidence.
  - New and transferred repositories are read ahead of the rotation.
  - A repository turned private is narrowed at the next inventory, every `repo_sweep_interval_s`.
  - A repository turned public (or internal) is widened only once the inventory lists it so. A permission read that sees a wider visibility than the last listing is not used, and the log warns (`perm_visibility_ahead_of_listing`).
- **Every fetch is checked against the repository's id.** Clone URLs name a repository by `org/name`, and GitHub lets a name be reused. Before each git exchange, and again after each fetch, the daemon reads the repository by that name with the cached installation token (or the PAT). If the name now answers with another repository, or with an owner outside the configured organisations, nothing is fetched or committed and `reconcile_failed` names the repo. The next inventory sorts it out. Each reconcile therefore costs one REST call, or two when it fetches.
  - If a rotation takes longer than `max_staleness_s`, the log warns (`github_rotation_exceeds_staleness`). Repositories, public ones included, then drop out of results until it completes. Raise `rest_per_hour` (an App on GitHub Enterprise Cloud gets 15,000), or raise the host's `max_staleness_s`.
- **Webhooks are not wired for GitHub either.** Freshness comes from polling.
- **Pull request refs (`refs/pull/*`) and merge-queue branches are never indexed.** Disabled repositories are not fetched.

#### 2.2.2 GitLab

The adapter and a test stand have run against **self-managed GitLab CE 19.6.2**. The adapter requires at least 17.4. Other versions and EE-specific permissions still need verification on your version before rollout. The live results are an internal record, not published.

```toml
data_dir = "/var/lib/lanternfish"

[serve]
listen = "127.0.0.1:18765"

[auth]
mode = "static"
static_tokens = "/etc/lanternfish/secrets/tokens.json"

[[host]]
id = "gitlab"
kind = "gitlab"
base_url = "https://gitlab.example.test"
# ca_file = "/etc/lanternfish/gitlab-ca.pem"

[host.sync_identity]
cred_kind = "pat"
secret = "file:/etc/lanternfish/secrets/gitlab.token"
scopes = ["read_api", "sudo", "read_repository"]   # add "admin_mode" when GitLab's Admin Mode is on

[host.gitlab]                    # optional; every key has a default
# user_listing_denies = true    # off: removals wait for the repo sweep; blocked accounts are revoked either way
# members_per_minute = 200
# projects_per_10min = 2000
# project_gets_per_minute = 400
# api_per_hour = 36000
# page_size = 100

[[principal]]
id = "alice"
links = { gitlab = { id = "17" } }
```

- **Use a dedicated sync administrator with no project or group memberships.** User-centric sync reads each linked account's projects through `Sudo`; a proxy that dropped the `Sudo` header would otherwise answer with the administrator's own projects. With no memberships that can only under-grant.
- **Credential checks.** The sync role validates the PAT at startup and daily. Watch `gitlab_credential_check` for rejections and warnings, including an expiring PAT or memberships on the sync account. On the sync process’s operator listener, scrape `lf_gitlab_token_days_left`. A rejected credential stops new sync work for that host. Existing access expires under the configured staleness bound.
- **Admin Mode.** If the instance has Admin Mode on, the token also needs the `admin_mode` scope (declare it in `scopes`). Without it the per-round self-check fails and no permissions change; grants then age out at `max_staleness_s`.
- **Links are numeric user ids**, never usernames: `GET /api/v4/users?username=<name>` answers the `id`.
- **Rate limits.** The documented projects and members API limits are metered client-side even if the instance has them off (they are off after an upgrade to 18.0). If you raised them on the instance, raise them in `[host.gitlab]`.
- **Project reads around each fetch.** Before each poll of a project, and again after a fetch, lanternfish reads the project by id to confirm that its clone URL still names it. Without this, a renamed project whose old path a new project took would be served with the new project's code. These reads count against `project_gets_per_minute` (default 400), together with the permission sweeps' project reads.
  - A project polled at the shortest interval (`sync.min_interval_s`, 45 s by default) adds about 1.3 reads a minute, or about 2.7 if it changes at every poll. A project with a stored sync error or hold also pays the second read at each poll until a poll clears it.
  - After each read that allows a write, the project is advertised again over git (no API call) and the poll is retried if anything changed in between.
  - About 300 projects polled at that interval at once fill the default limit. Most projects back off towards `sync.max_interval_s`, so the steady state is far lower.
  - Over the limit, polls wait, so fetches lag. No check is ever skipped.
  - A project whose URL no longer names it keeps serving its last indexed content. It is fetched again once the next inventory listing records its new path.
- **What is not granted** (each is disclosed as incomplete permissions, never served): administrators and auditors without a membership, and custom roles that add code read below the read threshold (Reporter, or Planner from GitLab 18.7). Internal projects reach a linked account after its first user probe, and only while the host's inventory listing keeps succeeding.
- **A newly linked account is probed at the next tick.** An account first linked by an IdP claim since the last user round (a person's first sign-in) that has no user snapshot yet is probed at the sync loop's next tick (`sync.tick_ms`, 1 s by default; later while a permission round is running), not at the next user round (`perms.user_sync_interval_s`). The probe is that round's work for the account: the token is checked first, then the account's Sudo listing gives its memberships, the internal path and any deny evidence. Until the probe succeeds the person's answers are marked "permissions not yet probed for this principal" (`perm_stale`); a probe that fails grants nothing. At most 10 accounts are probed per tick, and the probe never waits for rate-limit room: when the budget has none, no request is made and a later tick tries again (`gitlab_link_probe_deferred`). An account the probe reached GitLab for is tried once between user rounds, so one it could not probe (refused, throttled, a failed token check) waits for the next user round. The log line is `gitlab_link_probe`; the probe's warnings carry its own names (`gitlab_link_probe_self_check_failed`, `gitlab_link_probe_inventory_stale`, `gitlab_link_probe_cut_short`, `gitlab_link_probe_stopped`), never the user round's. A member enrolled with `principal add` is probed the same way: the enrolment writes the account link itself, so the next tick finds it; an enrolment revoked before that tick is not probed.
- **Guests on a members-only repository** (repository set to "Only project members"). From GitLab 19.6, lanternfish grants what GitLab serves them, as measured on 19.6.2: a Guest or above reads a **public** project's code (external users too), and an **internal** project's code if the account is not external. A Guest never reads a private project, an external Guest never reads an internal project, and nobody reads a disabled repository. Guests of internal projects reach a linked account through its user round, which needs its own reading of the account's `external` flag; until that round, and for the first user round after a restart before the inventory listing has run, they are withheld and disclosed (incomplete permissions). Each user round makes one more project listing per account for this. Before 19.6, or if the version cannot be read, these Guests are not granted and the withholding is disclosed.
- **Locked, blocked and deactivated accounts.** A **blocked**, **deactivated** or deleted account loses access at its own next user round (whatever `user_listing_denies` says). Its **project memberships** (at or above the read threshold, and Guest memberships of public members-only projects) can also end sooner, at each project's next sweep, where GitLab's member listing already shows the account as not active. Access that comes from the account's user round itself (internal projects, and Guest access to internal members-only projects) is not touched by a sweep: it ends only at that user round, and if the rounds cannot run it ages out at `max_staleness_s`. There is no faster signal: GitLab webhooks are not wired. A **temporarily locked** account (GitLab locks an account after too many failed sign-ins and unlocks it by itself) has only the first path. GitLab's member listings still call it active, so it **keeps its access until its own user round** reads the lock; that round denies it, and the round after the lock lifts restores it. This is a design choice: a temporary lock is a sign-in throttle, not a removal of access. To cut a person off, block or deactivate the account rather than relying on a lock.
- **Projects narrowed mid-round.** An internal project made private, or a project that stops serving some of its Guests (public members-only made internal or private, internal members-only made private), just after a round's listing, keeps those readers until the next listing sees the change and resets the project's permissions: at most min(round duration, `max_staleness_s`). A project sweep that reads the change first ends it sooner: the sweep resets the project at once, and every reader the change removed (Guests, and access through the internal path) loses it there. A round's duration grows with the number of projects and the rate limits, and can reach hours on very large instances. Watch `age_ms` on the `gitlab_user_round` log line. If it approaches what you accept for a revocation, shorten the round: raise the instance's API rate limits and the matching `[host.gitlab]` limits, if the instance allows.
- A project whose **repository feature is disabled** is closed after the next listing, and a project **scheduled for deletion** is dropped after two listings (it comes back if restored).
- **GitLab uses polling.** Leave `webhooks = false`. Configuration refuses `true` until the daemon has a GitLab receiver. Revocation follows the user rounds and sweeps (§3.3).

##### GitLab token brief

The sync process uses an administrator’s personal access token to read repository contents and permissions across the instance. It uses `sudo` to query GitLab as each linked user. A person who obtains this token can impersonate users and read their source code.

- Create a dedicated administrator with no group or project memberships. Issue a PAT with `read_api`, `read_repository` and `sudo`. When the instance uses Admin Mode, also issue and declare `admin_mode`. Set the expiry on or before the date you plan to rotate or retire the token.
- Mount the token as a file owned by the daemon uid (10001 in the image), mode `0600` or `0400`. Put only its `file:` reference in the config. Keep the value out of images, backups and logs. Restrict access to the sync host and monitor the token’s use in GitLab’s audit log.
- To rotate, issue a replacement for the same account, atomically replace the mounted secret and restart the sync process with the replacement mounted. The running process refuses a replacement value until restart so its Git and API operations use the same credential. Verify a successful credential check and permission round for the configured host, then revoke the old PAT. If a token is compromised, revoke it immediately. During a sync outage, existing permission evidence ages out at `max_staleness_s`.

#### 2.2.3 Bitbucket Cloud

The Bitbucket Cloud adapter is verified against recorded API shapes and, on the Free plan, by two live runs against a seeded workspace (two runs; the run record is not published). Stage 1 used the workspace owner's API token. Stage 2 added a separate inventory account, a non-owner administrator and delegated users. Together they cover: the scopes below, a separate inventory account, an administrator with no direct repository grant appearing in the permission rows (B1; confounded by the admins group's project grant, see below), and a user's own listing against the permission rows (B3, with the users' API tokens; OAuth sign-in is not yet checked live). The permission endpoints' real rate limit is still unmeasured: on Free no response carried a rate-limit header, so the adapter meters on its configured budget. The one-workspace setup is in §2.2 above, and the [template](../ops/pilot/bitbucket-cloud.toml.example) is the starting config. Every key is in `docs/reference-config.md` under `[host.bbc]`.

##### Bitbucket Cloud token brief

Two dedicated Atlassian accounts, one token each, so that each token can be revoked without stopping the other's work:

| Role | Account | Token | Used for |
|---|---|---|---|
| `perms` (`[host.sync_identity]`) | a workspace **administrator**, created only for lanternfish | API token with `read:workspace:bitbucket`, `read:user:bitbucket`, `read:repository:bitbucket` | the workspace permission sweep, per-repo permission reads, its own credential check |
| `inventory` (`[host.bbc.inventory_identity]`) | a member with **read on every project** of the workspace (a group with read on every project) | API token with `read:repository:bitbucket` for listings and git fetch, plus `read:user:bitbucket` and `read:workspace:bitbucket` for its credential check; on Premium, a workspace access token instead | repository listings, git fetch, the per-poll location check |

The live runs confirmed these scopes on the Free plan with API tokens. Stage 1 verified the `perms` scopes with the workspace owner's token. In stage 2 a non-owner administrator's token passed the credential check and listing, but the sweep ran on the owner's token. Stage 2 verified the `inventory` scopes with a separate inventory account. A token missing a required scope fails its credential check. The workspace access token for inventory is not yet checked live. Git over HTTPS with an API token uses the user name `x-bitbucket-api-token-auth` (verified in stage 1).

- **What the permissions token can do.** It reads every repository's permissions in the workspace, and, as an administrator's token with `read:repository`, every repository's code. Treat it like the GitLab administrator PAT above: a file owned by the daemon uid (10001 in the image), mode `0600` or `0400`, referenced as `file:` in the config, kept out of images, backups and logs.
- **Seats.** On the Free plan each account takes one of the plan's seats.
- **The inventory account must read the whole workspace.** A repository the permissions account sees but the inventory account cannot list is never indexed. The permissions sweep sees it, so the daemon reports it: `discovery_hints` in the log (warn while the same repositories persist from one sweep to the next, info the first time, because a repository created during a sweep is listed at the next round) and `lf_bbc_discovery_hints{host}` on the operator listener (−1 until a sweep has completed). Neither names a repository. Once the same repositories persist across two finished passes, every answer on the host says so: `complete: false` with `host <id>: repositories the permission account lists are not indexed` in its `perm_stale` hint. The same clause appears when a workspace's permission listing (the sweep, or in mode R the permissions account's repository listing, its last call of a pass) has not answered for two finished passes in a row, because then nobody knows whether a repository is missing; the log says `bbc_discovery_unanswered` at warn, beside the `bbc_discovery_deferred` or `bbc_discovery_failed` lines that name the cause. The inventory account's own listing sets the clause too, at once and with no pass count: from the daemon's start until its first listing of every workspace, and after any listing attempt that left a configured workspace unlisted (`inventory_workspace_failed`, `inventory_failed`, `inventory_deferred`, or a refused pin), because a repository created there is never stored and may have no permission row to give a hint. The log says `inventory_undiscovered` at warn, naming the workspaces, when it sets, and `inventory_undiscovered_cleared` at info when the next attempt lists every workspace and clears it. A repository that was indexed and that the inventory account later loses read on is treated the same way: after two complete listings without it, it leaves the index (`not in the host listing`), the daemon forgets it, and the permission rows that still name it are hints from the next pass. Because the daemon itself just dropped it, the two-pass window does not apply: the clause appears at the first finished pass whose sweep names it. Two cases fall back to the two-pass window: a pass that started before the repository was dropped and finishes without naming it (mode R, or a bulk sweep spread over rounds), and a restart after a store fault while recording the drop. A listing that did not answer for every workspace never removes a repository, and neither does a listing that misses many repositories at once (`inventory_suspect` at warn): those stay indexed and searchable, so nothing is hidden, but no hint is given for them until a listing removes them. So what is not disclosed is the ordinary discovery lag: until the next inventory attempt ends, which is one round (`repo_sweep_interval_s`) plus any throttle wait or a long permission round in that attempt, in bulk and mode R alike. A transient listing failure puts the clause on until the next complete listing, an attempt later. An unreadable window memo in the store, or a store fault reading it (`bbc_discovery_memo_unreadable`), sets the clause too; a fault leaves the stored memo as it is, so a restart does not lose its counts. The clause is the same for every caller and every query, and names no repository or workspace, so it does not tell anyone which repositories are missing or whether they could read them. A restart keeps the clause and the two-pass window (both are in the store). It clears when both sources clear: a finished pass in which every permission listing answered with no hints (and the memo was read), and an inventory attempt that listed every workspace. Give the inventory account read on every project.
- **Expiry.** An API token's expiry is chosen when it is created, and Bitbucket does not report it over REST. Set it on or before the date you plan to rotate or retire the token, and declare it on each identity: `expires_at = "YYYY-MM-DD"` in `[host.sync_identity]` and in `[host.bbc.inventory_identity]`. Undeclared, the credential check warns "expiry unknown" and `lf_bbc_token_days_left` stays −1.
- **Rotation.** Rotate one role at a time. Create the replacement for the same account with the same scopes, replace the secret file (same owner and mode), update that identity's `expires_at`, and restart the daemon. Before revoking the old token, check `bbc_credential_check` with `accepted: true` for that `role`, and then a successful listing and git fetch (inventory) or a `perm_sweep` (perms). If a token is compromised, revoke it at once (see "When a token stops working" for what that does).

##### Credential checks

The sync role checks each Bitbucket identity (`perms`, `inventory`, and `hooks` when configured) at its first permission round, then daily. A failed check is retried about every 10 minutes; a token the host refuses in a sweep or a listing is checked at the next round, to name the reason, and then every 10 minutes while it keeps failing. The check reads `/2.0/user`, the account's workspaces (the permissions account must be an administrator of each configured workspace), one permission or listing probe per workspace, and the declared expiry.

- `bbc_credential_check` (info when accepted with no warnings, warn otherwise): `identity_role` (`perms`, `inventory`, `hooks`; the line's own `role` is `sync`), `accepted`, `days_left`, `warnings` (an expiry within 30, 7 or 1 days, or unknown) and `rejections` (an expired token, a missing workspace, a permissions account that is not an administrator). A warning that the token's account also holds another sync token ("one REST allowance") means the two share Bitbucket's per-account limit and are now metered together, once per start; one token for both roles says the same in the config. A token the host refused outright is `accepted: false` with `reason` and `error`; a check that could not reach an answer (a network error, a throttle) is `accepted: null` and is tried again in about 10 minutes.
- `bbc_credential_check_deferred` (info, `identity_role`): the check's REST calls did not fit the identity's budget this round; it is tried again in about 10 minutes.
- `lf_bbc_credential_ok{host,role}`: 1 when the token passed its last check within a day and the host has not refused it since; 0 when rejected or refused; −1 before the first check. A refused token is checked again at the round after its own calls work again (a sweep that reads without a refusal for `perms`, a listing every workspace answered for `inventory`).
- `lf_bbc_token_days_left{host,role}`: whole days to the declared `expires_at` of a token that is ok; −1 when undeclared, unchecked, stale or failing.

The check names a failing token; it does not stop sync. A dead token already fails closed on its own, as below.

##### When a token stops working

- **Permissions token refused** (expired, revoked, or its account no longer a workspace administrator): the sweep's permission endpoint answers 401 or 403, and **every active repository of that workspace becomes `unsynced` at once and serves nothing** until a sweep succeeds. The log has `perm_sweep_failed` with `identity_role: "perms"` and an `action` text (for a 401 and a 403 alike), and `lf_bbc_credential_ok{role="perms"}` drops to 0. The round does not stop there: it goes on to the next workspace, so every workspace the token cannot read is closed in the same round. When every configured workspace refused the sweep this way, the round sends no per-repo syncs (they would be refused too) and logs `perm_round_deferred` with `reason: "credential"` and `part: "repo_syncs"`; the repositories they were for stay queued for a later round. If only some workspaces refused, the per-repo syncs still run. `perm_round_deferred` with `reason: "credential"` and `part: "repo_sweep"` appears only when the workspace lookup itself is refused (a workspace with no pin yet).
- **Inventory token refused**: listings fail with `inventory_failed` carrying `identity_role: "inventory"` (or `"perms"` when no separate inventory identity is configured). Nothing new is listed or fetched; what is indexed keeps serving while its permission evidence is fresh, and every repository drops out of answers once its evidence passes `max_staleness_s` (4 h in the template). Once the token works again, the first listing that every workspace answers clears the refusal and forces a check at the same round, so `lf_bbc_credential_ok{role="inventory"}` is 1 again within one round, and only once that check passes: a check that is deferred or answers nothing leaves it 0; a listing that leaves a workspace out does not.
- `no_perms_identity` (warn) means the host has no perms identity at all: no permission round runs.

##### The permission budget and sweep length

The permission sweep reads the workspace's effective-permission listing (`/2.0/workspaces/{workspace}/permissions/repositories`), 100 rows (one repository and one reader) per page, one REST call per page. After each page past the first it reads the page before it again and requires it unchanged, so a listing of P pages costs 2P − 1 calls: Bitbucket pages by offset, and a reader removed early in the listing while another is added later would otherwise make the sweep skip a row and commit a grant short. A changed page fails that workspace's sweep for this round (`perm_sweep_failed`, a transient error), and the next round reads it again from the start. The perms identity's calls are metered against `[host.bbc] perms_rest_per_hour` (default 1000, used at 80 %, so about 800 calls an hour). The default is an inference: Bitbucket documents 1000 an hour for `/2.0/repositories/*`, not for the permission endpoints. Lower it if the host throttles the sweep; limits learned from response headers lower it further. Do not count on those headers: on the Free plan, the first live run saw no `X-RateLimit-*` or `Retry-After` header on any of its 12 responses, so the adapter learned no limit and metered on its configured budget alone. Other plans and higher call volumes were not measured. With one token for both roles (no `inventory_identity`), the shared bucket never goes above 1000 an hour, because that token's listings and per-poll repository reads spend it too. The same cap applies when the permissions token shares its secret with the hooks token, and when another sync token (the inventory or hooks token) belongs to the same Bitbucket account, which the first credential check that reads it finds: Bitbucket counts the REST allowance per account, so those tokens share one bucket of 1000 an hour (800 used), whatever `perms_rest_per_hour` says. Before that check the tokens are metered apart, so in that first window the account can be spent up to twice (each bucket stops at 80 %).

- After each sweep in which every workspace answered, the log has `bbc_sweep_cost` (info) or `bbc_sweep_over_budget` (warn), with `pages` (the calls the sweep made, re-reads included), `sweeps_per_hour_calls` (pages × 3600 / `repo_sweep_interval_s`) and `bucket_limit_per_hour` (the metered limit: 800 at the default). Over budget means the sweeps alone would spend more than the identity may: sweeps are deferred, evidence ages, and past `max_staleness_s` every repository is refused. Lengthen `repo_sweep_interval_s` until it reads `bbc_sweep_cost`. In this form (with `sweeps_per_hour_calls`) they are logged only for a sweep that completed: a sweep the budget stops logs `bbc_sweep_over_budget` with `stopped: "budget"` instead (below).
- **Every listing call is metered.** The inventory listing's pages (and the first workspace uuid lookup) are charged to the inventory token's bucket before they are sent. While that bucket is paused after a 429, the listing is not sent: the log has `inventory_deferred` (warn, `reason` `throttled`, `held`, `budget` or `shutdown`), nothing is committed, and no repository counts as missing. A listing also needs room for as many calls as the last complete listing sent before it sends its first page; without it, it is deferred at once. A deferred listing starts again from the first page next round.
- **A 429 says nothing about when to retry.** Bitbucket sends no `Retry-After` and, on Free, no rate-limit headers, so lanternfish backs off on its own: 60 s after the first 429 on a token's bucket, doubling to 15 minutes while the bucket keeps answering 429, and back to 60 s after its first success (the permission endpoints keep their own step apart from the other calls on the same token). After a 429, the permission sweep, the polls of quiet repositories and the first polls of new ones also wait until that bucket's metered use in the last hour is below half, and at most an hour after the last 429. The log marks this hold with `budget_hold_started` and `budget_hold_ended`, and a sweep it stops logs `perm_round_deferred` with `reason: "held"`: no 429 is running then, so look at what else spends the token's allowance (hot polls, hints, the listing). A restart keeps a running hold.
- **A sweep larger than a round is read in passes** (mode R). A workspace's bulk sweep is one offset-paged listing, so one the budget stops commits nothing of that workspace; the log has `bbc_sweep_over_budget` (warn) with `stopped: "budget"`, `pages` (the calls reached), `workspace` (its position in `workspaces`), `bucket_limit_per_hour` and `round_wait_max_s`. From the next round that workspace is read one repository at a time, oldest evidence first, over as many rounds as the budget needs, and each repository's snapshot is committed as it is read. A pass finishes when every live repository is settled; `perm_sweep_pass` (info) gives its `mode`, `rounds`, `calls`, `duration_s`, `repos` and `failed`, and `lf_bbc_sweep_pass_seconds{host}` its duration (D) and `lf_bbc_sweep_pass_progress{host}` the running pass's share. **How long revoked access can still be served:** in mode R, up to D + I + W + L, with D the last pass's duration, I `repo_sweep_interval_s`, W the round's 600 s wait and L the 900 s inventory interval. When that bound exceeds `max_staleness_s`, the oldest repositories go stale before their next read and are refused (fail closed): the log has `bbc_sweep_pass_over_staleness` (warn, at start, once while a pass runs, and after each pass, with `bound_s`, `pass_s`, `max_staleness_s` and `mode`) and `lf_bbc_sweep_over_budget{host}` reads 1. The daemon never raises `max_staleness_s`. **The bound has a fixed floor**, I + W + L (`repo_sweep_interval_s` + 1,500 s; 2,400 s at the 900 s default, 1,800 s at the template's 300 s): a `max_staleness_s` at or below it is over the bound at every pass, whatever the workspace's size, so `check-config` warns and the sync role logs `bbc_max_staleness_below_floor` (warn) at every start (naming the floor; not a refusal, since the daemon stays fail closed and a short bound is how a stand watches evidence age out), and the warning's `action` says the configured value is below the floor (with `floor_s`) instead of blaming the size. Raise `max_staleness_s` above the floor, or shorten `repo_sweep_interval_s`. Above the floor, a workspace of that size is outside the scope of this setup until the permission endpoint's real limit is measured (the second live run): give the perms role its own token on its own Bitbucket account, or raise `max_staleness_s` deliberately. A repository too large for one round's room is read through a reservation (`bbc_perm_repo_over_round` at warn); one too large for the account, or that failed twice in a pass, is logged at error and refused once its evidence ages out. A suspect batch's deny keys wait for two agreeing re-reads (`bbc_perm_deny_pending`, warn), with the readers suspended meanwhile.
- **A sweep that fails with "listed twice"**: `perm_sweep_failed` with an `error` saying a row was "listed twice". A page repeated a row of an earlier page, so another row was never returned, and the sweep fails rather than commit a snapshot with a reader missing. Once, it can be a concurrent change; it is retried the next round. **In every round, the cause is the host's ordering of rows, not concurrent changes:** the sweep sorts by `repository.created_on`, so all reader rows of one repository tie, and Bitbucket does not order tied rows the same way for every page request. The sweep will not complete until that is resolved: the workspace's evidence ages, and past `max_staleness_s` its repositories are refused. A sort on a field unique to each row would remove the ties, but Bitbucket sorts on one field only, and a permission row is unique only as the (repository, user) pair, so no sort can do it for the bulk sweep; the per-repository sync could sort by `user.uuid`. Whether tied rows keep their order, and whether those sorts are accepted, is not yet measured: the second live run did not cover it and it is an open follow-up of the live runs. Report it if you see it.
- `perm_round_deferred` (warn; info when `reason` is `budget`, `part` is `repo_sweep` and the round still committed repositories, because a pass that spans rounds stops at the budget as a matter of course) means a round stopped asking the host: `reason` is `budget`, `budget_refused` (the budget refused the charge outright, with `perm_round_budget_refused`: a configuration or code error, not a sweep too large), `throttled` (a 429), `held` (the hold after a 429, above), `credential` or `shutdown`, and `part` is `repo_sweep` or `repo_syncs`. A round waits for a full bucket up to 10 minutes; per-repository syncs not reached are left for the next round, and a stopped sweep starts again from its first page (above). `perm_round_budget_refused` (warn) means the budget refused the charge outright.
- `perm_sweep_uncovered` (warn, `repos`): the sweep answered but did not cover every live repository (for example after a restart, before the first listing), so the host's permission freshness does not advance.
- A new repository (or one moved between projects or workspaces) is permission-synced on its own at the first permission round after its listing, up to 32 per round, so it does not wait for the next sweep. Each such sync spends one inventory and one perms call.

**Size the sweep at intake.** Before installing, save the first page of each configured workspace's effective-permission listing and give it to the estimator; the daemon repeats the measurement when it starts.
- Save one page per workspace, with the permissions token: `printf 'user = "%s:%s"\n' "$BBC_USER" "$BBC_TOKEN" | curl -sS -K - "https://api.bitbucket.org/2.0/workspaces/<workspace>/permissions/repositories?pagelen=1"`. `printf` is the shell's builtin, so the token reaches curl on stdin and is on no command line another local user could read (`ps`, `/proc/<pid>/cmdline`). Put them in one JSON object keyed by workspace slug, `{"<workspace>": <page>, ...}`, and run `lanternfish-daemon estimate ... --perm-size perm-size.json`. Its last line is the gate for the permission sweep, `gate: pass (…)` or `gate: fail (…)`: read that line, not the verdicts' wording (below). Without `--perm-size` it never passes. That is one call per workspace; the estimator itself still contacts nothing. Give the estimator the pages exactly as `curl` saved them: it rejects a file it can tell is inconsistent, but a hand-edited file that agrees with itself is outside what it can check, and that is the operator's responsibility (see the estimator's design notes, not published).
- The page's `size` is the listing's row count, so a workspace's sweep has P = ⌈size / `page_len`⌉ pages (`page_len` is 100 by default) and costs 2P − 1 calls. The verdict is on the sum over every workspace, Σ(2Pᵢ − 1), since the workspaces share the perms bucket and one round sweeps them in turn.
- **The sweep's room** is the perms bucket (800 an hour at the default) less what other calls keep from it. On its own account that is nothing. On an account shared with the inventory it is the inventory's whole demand as the budget recorded it over the last hour: its listings, polls and post-fetch reads, each kind of call counted at no less than its reserved share, because the budget keeps an active kind's unused share from the sweep (30 % for hot polls, 10 % for the rest).
- **The margin** is the worst case of other calls in one round on that bucket: 32 targeted repository syncs (one perms call each, and one inventory read each on a shared bucket: 32, or 64 shared), plus a hooks token's credential check (2 + 2 per workspace) when the hooks token is on the same account. A repository with more readers than a page holds costs its syncs more.
- **fine:** Σ plus the margin is at most what one interval gives the sweep (room × `repo_sweep_interval_s` / 3600). On its own account at 900 s that is 200 calls, so Σ up to 168 (84 pages); at 300 s, 66, so Σ up to 34 (17 pages). Every round's sweep completes. **intermittent:** above that, up to the room: a single-round sweep completes only when the bucket is full enough at the round's start, so the workspace is read in passes that span rounds (mode R), and the revocation bound decides (`lf_bbc_sweep_over_budget`). **never:** Σ above the room (on its own account, 800: 401 pages or more), at any interval: no single round completes the bulk sweep, so the budget stops it and the workspace is read in passes across rounds (mode R), and the revocation bound decides, as for intermittent.
- Without `size`, a workspace is **unknown**, and so is the verdict: fail closed, and treat it as not fine. (The live run showed the sweep's own sorted page carries `size`; the unsorted `pagelen=1` form is not yet checked live; stage 2 did not cover it.) To count the rows instead, save every page of that workspace's listing at `pagelen=100` (an array of pages, page 1 to the page with no `next`): that is P calls, where saving it at `pagelen=1` would be one call per row. A known part that is already never stays never.
- The daemon does the same at start: in its first permission round it makes one `pagelen=1` call per workspace, charged to the perms budget like a sweep page, and logs `bbc_sweep_sizing` (info when fine, warn otherwise) with `band`, `calls`, `bucket_limit_per_hour`, `interval_s`, the workspaces by position, and an `action`. `lf_bbc_sweep_size_band{host}` reads 0 fine, 1 intermittent, 2 never, 3 unknown. After every sweep that runs to the end, the band is recomputed from the calls it counted (`source: "counted"`); after a sweep that stops (for example on the budget), from the `size` on the first page of each workspace it reached (`source: "sweep"`). Neither costs an extra call, and `bbc_sweep_sizing` is logged again when the band changes, so a workspace that grows moves the gauge, and a sweep too large to ever complete still reads never. A start-up call that fails leaves that workspace unknown until a sweep reads it; a budget stop retries it next round. A perms bucket too small for one call a workspace (for example `perms_rest_per_hour = 1`, 0.8 calls an hour metered) refuses the start-up call and the sweep's first page every round: no size is ever read, but every listing reads at least its first page, so the band reads never (`source: "sweep"`, "at least" that many calls) rather than staying absent. A sweep the budget stopped never reads fine (at best intermittent, `budget_stopped: true`), whatever its sizes say. When the permissions and inventory tokens charge one bucket (one token, or two of one account), the room is what the inventory's measured demand leaves (`other_per_hour`), so a single-token deployment can still read fine; the event has `shared_with_inventory: true` either way. That demand is measured only once a listing has completed and the budget has recorded a whole hour: until then fine or intermittent reads unknown (3), so a fresh single-token daemon reads unknown for its first hour.
- **The sizing gate rests on the revocation bound, not the band**. **Intermittent** and **never** are warnings: passes span rounds, and the workspace is in scope while a pass's bound D + I + W + L is within `max_staleness_s`. At intake the estimator gives it as `sweep_pass` (a pass of Σ(2⌈readersᵢ / 100⌉ − 1) over the repositories plus each workspace's discovery listing, at the sweep's room an hour, the room on a shared account being what the inventory's high figure and its reserves leave). It reads **within the bound** only when every repository's own readers are given (facts `[repo."<name>"] readers`) and `--perm-size` gives an exact row count for every configured workspace that agrees with them; with no row count for a workspace (no `--perm-size`, or the workspace not in the file) it reads at best **within the bound only if the facts are complete** (measure with `--perm-size`); from `readers_per_repo`, which is a mean, or from members only, it reads **within the bound only if no repository has more than 100 readers** (with a partial listing, "only if the listing is complete and …"); **over the bound** is over whatever the figure; **unknown** (treat it as over) when the room is unknown, when no readers are given, when `readers_per_repo` is above 100, or when the inputs disagree. The rule: a plain within only when the inputs fully determine every repository's cost and agree with each other. They disagree, per workspace, when the measured listing (`--perm-size`, the readers summed) has a row count other than the sum of every repository's own readers (above it, the missing rows may sit on repositories with more than 100 readers; below it, the facts are stale, high for some repositories and so possibly low for others); when, with repositories from the mean or with no figure, the rows are fewer than the readers given or more than those plus 100 (or `members`, if fewer) for each other repository (the "only if" cannot hold); when a repository's own readers exceed `members`; when the rows sit on a workspace the inventory lists no repository of; when the facts name a repository of a configured workspace that the inventory does not list; or when a `--perm-size` entry is given but yields no exact row count (no `size` and not every page, pages that disagree on `size`, keys that repeat or differ only in letter case, pages that show more rows than `size` or a complete listing that counts other than `size`, pages that lack a `pagelen` or disagree on it, a page before the last that is not full, a `size` that is not a whole number, a field a listing page does not have, an entry with no page, anything unreadable as a count; the rule is in the estimator's design notes, not published), the rows it does count being a lower bound that floors the pass. A `sweep_pass` disclosure names each. The figure is then only what holds whatever the readers (one call a repository, and the measured rows' floor of 2⌈rows / 100⌉ − N calls for N repositories): over when that alone is over, unknown otherwise. A workspace not measured is checked against the facts only, so it never reads a plain within: the measured rows are the only check on the facts. The pass is judged at no more than the documented 1,000/h metered at 80 % (800/h): a `perms_rest_per_hour` above that is unmeasured for the permission endpoint (the second live run), and a disclosure says the higher rate is not used. **Only a plain within passes the gate:** unknown and every "only if" verdict do not. A plain within starts `pass: within the bound:`, a conditional one `conditional: within the bound only if`. The estimate's last line is the gate, the line to read at intake: `gate: pass (…)` on a plain within, or, with no `sweep_pass` (the sweep fits in one round), only when `sweep_size` reads fine, that is when `--perm-size` measured it. A `sweep` verdict that reads fits on unmeasured facts (a mean, no `--perm-size`) is not enough: the gate fails, and its reason says to measure (the step above) and pass `--perm-size`. Otherwise `gate: fail (…)`, with the reason. The gate covers the permission sweep's budget and revocation bound only, not polls or the metered content budgets: read the `polls` line and each account's verdict as well. `--json` gives it as `gate.pass`, `gate.scope` and `gate.reason`. After install `bbc_sweep_pass_over_staleness` and `lf_bbc_sweep_over_budget` judge the measured pass. Over the bound, give the perms role its own account or sweep fewer workspaces on it. A longer `repo_sweep_interval_s`, fewer workspaces, or the perms role's own account can make the band fine.

**Worked example.** 3,000 repositories with 30 readers each are 90,000 rows, or 900 pages, so a bulk sweep makes 1,799 calls: more than the 800 an hour the default budget gives (80 % of Bitbucket's documented 1,000), so it cannot finish inside one round. Its first round logs `bbc_sweep_over_budget` (`stopped: "budget"`), and from the next round the workspace is read in passes, one repository at a time (above): one call for each repository with at most 100 readers, so 3,000 calls, plus the permissions account's discovery listing (2 × 30 − 1 = 59 calls), about 3,060 calls a pass. At 800 an hour the pass takes D ≈ 3.8 h, and the revocation bound D + I + W + L is about 4.5 h at the 900 s default: more than a 4 h `max_staleness_s`, so the oldest repositories are refused before their next read, `bbc_sweep_pass_over_staleness` is logged and `lf_bbc_sweep_over_budget` reads 1. At 30 readers each: 500 repositories take about 509 calls a pass, D 38 min, bound 1.3 h; 2,000 take about 2,039 calls, D 2.5 h, bound 3.2 h; 10,000 take about 10,199 calls, D 12.7 h, bound 13.4 h, out of this setup's scope. With a 4 h `max_staleness_s` a pass must fit in 800 × (4 h − 40 min), about 2,670 calls: about 2,600 repositories when none has more than 100 readers, whatever the mean. A repository with more than 100 readers costs 2⌈readers / 100⌉ − 1 calls. A workspace whose bulk sweep fits in one round is read as before, every round: a sweep of P pages (2 × P − 1 calls) fits when P ≤ 100 at the 900 s default or P ≤ 33 at the template's 300 s, and only when the bucket was not spent by other calls at the start of the round. The workspaces share the bucket, and in a pass each round starts at the workspace with the least progress, so one large workspace no longer keeps the others from being read. Leave headroom: targeted syncs (2 calls a new repository) and credential checks spend the same budget, and on a token shared with the inventory the listing alone spends 4 × (2⌈N / 100⌉ − 1) an hour at the 900 s cadence; give the perms role its own token on its own account. **Size it before rollout** from the listing's repository count and the readers per repository, then check the first passes: `perm_sweep_pass` gives each pass's `calls` and `duration_s`, `lf_bbc_sweep_pass_seconds{host}` its D, and `lf_bbc_sweep_pass_progress{host}` how far the running pass is.

##### How long revoked access can still be served

Bitbucket Cloud sends no permission events, and webhooks are not wired: the bulk sweep is the only source of private-repository access in this setup (no delegated user tokens are configured).

A permission round, and the listing that starts it, runs when `[perms] repo_sweep_interval_s` or `user_sync_interval_s` is due, whichever comes first. The bounds below are approximate: measure them in a test deployment.

- **A member removed from a repository, group or the workspace, sync healthy and every sweep completes within its round:** up to `repo_sweep_interval_s`, plus the listing, plus the length of one sweep (2 × `pages` − 1 calls at about 800 an hour at the default budget), plus up to 10 minutes a round may wait for a full budget. With the template's 300 s and a small workspace, about 5 to 10 minutes.
- **A public repository made private:** at the next listing, so up to the shorter of the two intervals above, plus the listing's length.
- **A pass longer than `max_staleness_s` allows** (`bbc_sweep_pass_over_staleness`, `lf_bbc_sweep_over_budget` at 1): a revocation is seen at the repository's next read in the pass, up to the bound above; past `max_staleness_s` the repository is refused (above).
- **Sync failing** (a throttled or unreachable host): up to `max_staleness_s` (4 h in the template) after each repository's last permission read; warned at half (`perm_sweep_stale`). A refused permissions token closes the workspace at once instead (above).
- **A deactivated Atlassian account:** whether it leaves the permission rows while its workspace membership remains is not known yet. Neither live run tested it (an open follow-up of the live runs). A person who cannot sign in to the identity provider gets no token for lanternfish, so deactivate leavers there too.

##### Answers marked incomplete on Bitbucket Cloud

- **A private repository with no permission rows** marks every answer on the host "permission sync incomplete": the daemon cannot yet tell "no reader" from "the listing left the administrators out". In the second live run an administrator with no direct grant was listed in the rows of every private repository, in projects where the workspace's admins group holds project permission (Free). A repository with none is therefore an anomaly, not expected. This stays until that run is repeated without the admins-group grant and on other Bitbucket plans. Give such a repository a reader (for example the workspace's read group) or restore the admins group's project grant.
- **Workspace administrators whose only access is the workspace-admin role** may see less than on Bitbucket: the second live run listed an administrator in the rows only where the admins group held project permission, and could not tell the two apart (B1; to be rerun without that grant).
- A principal linked to a Bitbucket account (in the config, or through an IdP claim) whose account has no delegated token (every user in this setup) is answered from the sweep alone. It is not marked "not yet probed": a config link is probed in the sync role's first round, and an account first linked by an IdP claim later (a user's first sign-in) is probed at the sync loop's next tick after the link is written (`sync.tick_ms`, 1 s by default; later if a permission round is running when the link is written), without waiting for the next user round. A returning user whose IdP link had lapsed (`idp_link_ttl_s` after their last token's `exp`) and whose user snapshot is older than `perms.user_sync_interval_s` has it refreshed at the next tick after they sign in again, so that snapshot's age does not mark their answers "permissions older than" until the next user round (the sweep's own age still does). An account with a delegated token, or one that still holds deny evidence from a removed token, is marked "not yet probed" until the user round probes it (for a token, its first successful listing). If a delegated token is later configured for that account, the principal's answers are marked incomplete from the sync role's start until the token's first listing succeeds.
- `user_deny_evidence` and `user_grants_retracted` (warn) concern delegated user tokens only: a user's own listing omitted repositories the sweep grants them (those grants are suspended until a later snapshot), or a user's delegated token was removed from the config and the grants it gave are withdrawn.

##### Alerts

In addition to §9.2's list:

- `lf_bbc_credential_ok{host,role} == 0` (a token is rejected or refused; for `perms` the workspace serves nothing);
- `lf_bbc_token_days_left{host,role}` below 14 (rotate), or −1 for a day once the daemon has run (no `expires_at` declared, or the check keeps failing);
- `lf_bbc_discovery_hints{host} > 0` for longer than two `repo_sweep_interval_s` (repositories never indexed, and every answer on the host says it is incomplete; a repository created during a sweep reads 1 for one sweep only), or `discovery_hints` at warn in the log;
- `perm_sweep_failed` or `bbc_sweep_over_budget` in the log;
- `lf_perm_evidence_age_seconds{host}` above your revocation target (the bound you promise users), not only `lf_perm_sweep_stale_warning`. Once every repository is refused the gauge keeps counting (the age of the newest evidence), so the alert holds until a read succeeds; it reads −1 only when the host has no evidence at all. Alert on −1 too, after the first sync window: a host with no servable evidence (a fresh host whose first sweep failed, or after a restore or reset) refuses every answer while `lf_perm_evidence_aged_out_repos` stays 0, so neither age rule fires;
- `lf_perm_freshness_read_ok{host} == 0`: the store cannot report freshness, so the two age rules above have no series to fire on;
- `lf_perm_evidence_aged_out_repos{host} > 0`: some repositories are refused while others are still honoured, which the age gauge does not show (it follows the honoured evidence then, so one stuck repository does not pin it).

##### Upgrade and rollback runbook

1. Before each upgrade, take an online store backup as the service user: `runuser -u lanternfish -- lanternfish-daemon backup --config … --out …` (§7), and keep the config and secrets that went with it.
2. Read the release's notes for a store migration or an index format change (§8). Run `check-config` with the new binary against the current config.
3. Stop, replace the image tag, start. Check `/readyz`, `bbc_credential_check` for each role, then a `perm_sweep` and `bbc_sweep_cost`. `bbc_sweep_cost` is logged only after a sweep in which every workspace answered; a sweep too large for one round logs `bbc_sweep_over_budget` with `stopped: "budget"` and `perm_round_deferred` with `reason: "budget"` instead, so look for those too (§2.2.3).
4. **Rolling back to the previous release** is safe only when the newer one ran no store migration and wrote no event or index format the older one cannot read (§8, "Rolling back"). An older release also refuses config keys it does not know: remove `expires_at` and `perms_rest_per_hour` before starting a release from before they existed.
5. Otherwise roll back by restoring: stop every process, `restore` the backup from step 1 (§7), start the older release. A restored store forgets every permission and nothing is visible until the next sweep commits (§7; on Bitbucket Cloud a sweep too large for one round commits repository by repository over a pass, so most of the workspace stays invisible for up to one pass: size it first, §2.2.3), and the workspace pins come back from the backup or from `workspace_uuids` (§7, "Bitbucket Cloud workspace pins and old backups").

### 2.3 Secrets

- **A secret in the config is a handle, never the value:** `"file:/abs/path"` (preferred) or `"env:NAME"`.
  - `env:` is weaker: the environment of a process can be read by the same uid and by the container runtime. Use it only when files are not available.
- **A secret file must be a regular file owned by the daemon's user or root, with no group or other permission bits** (`0600` or `0400`), or the daemon refuses it. Root passes the check, but a daemon that is not root cannot read root's `0600` file: under systemd, keep it root's and hand it over with `LoadCredential` (§1.2), so the daemon reads systemd's copy; otherwise give it to the daemon's user. With `[secrets] allow_group_read = true`, `0640`/`0440` is accepted when the file's group is the daemon's effective group (Kubernetes `fsGroup`, §1.3). The static token file and `[serve.tls] key_file` are checked the same way.
- **The path is checked too.** Every directory on the path, and on the path of every symlink it goes through, must be owned by the daemon's user or root and not writable by group or others; a world-writable directory passes only if it is sticky (like `/tmp`) and the entry in it is owned by the daemon's user or root. systemd's credentials directory and Kubernetes' `..data` links pass.
- **Every read re-checks.** Secrets are read again on use (host credentials on every call), each time with the checks above, and the file is opened without following a symlink and compared with what was checked, so a file swapped in between is refused. A loosened mode makes the next read fail, not succeed.
- **Certificates and CA bundles** (`cert_file`, `client_ca_file`, `[auth.oidc] ca_file`, `[[host]] ca_file`) follow the same owner and path rules and may be readable by anyone, but writable only by their owner. git reads a host's `ca_file` itself at each fetch, by path: keep it in a directory only the daemon's user or root can write.
- Rotate a secret by replacing the file and restarting. Bitbucket Cloud delegated user tokens (`[[host.bbc.user_token]]`) are re-read on every use, so an external refresher can rotate them in place.

### 2.4 `data_dir`

- Give it its own volume, owned by the daemon's user, mode `0700`. `check-config` and `run` refuse a `data_dir` that is not a directory owned by the daemon's user with no group or other bits (`G7`): a world-readable `data_dir` would expose every mirrored repo to every local user. `run` creates an absent `data_dir` with mode `0700`; `check-config` creates nothing and says so.
- The systemd unit (`StateDirectoryMode=0700`) and the image (`/var/lib/lanternfish`, `0700`, uid 10001) set it correctly. On a Kubernetes `fsGroup` volume, use a `0700` subdirectory (§1.3).

### 2.5 Check the config

```bash
lanternfish-daemon check-config --config /etc/lanternfish/lanternfish.toml   # prints "ok", or why not
```

Run it as the user the daemon runs as, since it checks what that user can read. Under systemd the unit does this before every start, and a check by hand cannot rely on the service's credentials, which exist only while it runs (§1.2).

It refuses, among others: unknown keys at any level; a secret file with group or other bits, owned by another user, or reached through a directory others can write (§2.3); a `data_dir` that is not `0700` and the daemon's (§2.4); a git that is not an absolute path, is writable by others, or is older than 2.46 (§1.1); a `git://` repo URL or `base_url` on a host without `allow_insecure_git_protocol`; a `fsck_skip` id outside the downgradable list or one that protects checkout or path safety; a non-loopback listener that accepts bearer tokens without `transport = "tls"` or `"tls_proxy"` (and `tls_proxy` on anything but a loopback or private address, or without `trusted_proxy_note`); static tokens on a non-loopback listener without `allow_dev_tokens_on_network`; a `[serve.tls]` that no listener uses, a certificate file others can write, a key file with group or other bits, a key that is not the certificate's, or PEM that does not parse; `[serve.limits]`/`[ops.limits]` values of 0, a body limit over 1 MiB, or a header-read timeout longer than the request timeout; a non-loopback `[ops]` listener without a token; two listeners on one address; a username where an account id is required; OIDC misconfiguration (§4.3). Warnings (such as an OIDC `audience` equal to an `azp` entry) are printed on stderr and do not fail the check.

### 2.6 Importing an existing Sourcebot configuration

**Fixture-verified only:** the importer has been run on hand-written files, not yet on operators' real ones.

If you already run a code search deployment configured by a Sourcebot configuration file (v3 schema, JSON with comments), the importer turns it into a lanternfish config, one branch policy per host, and a report:

```bash
lanternfish-daemon import-sourcebot --input ./config.json --out ./lf-import \
    [--answers ./answers.toml] [--secrets-dir /etc/lanternfish/secrets] [--data-dir /var/lib/lanternfish]
```

- **It reads two files and nothing else.** No network, no environment variables, no secret values, no local repository paths. `--out` must be new or an empty directory; it is made `0700`, every file `0600`, nothing is overwritten. Secrets are never written: the config names `file:` handles under `--secrets-dir` (default `<out>/secrets`), and the report says which credential goes in which file.
- **Exit codes.** `0`: identical, nothing differs from the source. It is reserved: today every import has at least one difference, so expect `2`. `2`: written, differences listed. At least one host is written and the config is usable: it passes `check-config` once the secret files the report names are in place. (If every connection is only held for an answer, the config holds no host yet and nothing is indexed until you answer them.) The last lines of the output number every difference from the source, and `import-report.md` explains each; refused and held connections are differences too, and are not in the config. `1`: refused, nothing written: unreadable, oversized, malformed or schema-invalid input, the v1/v2 format, a duplicate key, an unusable `--out`, an invalid answers file, or no connection that could be translated (the reasons go to standard error). The import writes into a staging directory beside `--out` and moves it into place last, so exit 1 never leaves partial output. The directory that contains `--out` must therefore be writable, even when `--out` itself already exists and is empty. A script tells the codes apart by the code alone.
- **What differs, in both directions.** The importer carries Sourcebot's `maxFileSize` (default 2,097,152 bytes, lanternfish's default too) into `[index] max_content_bytes`, up to lanternfish's 16 MiB ceiling; above it, the content of larger files is listed as not indexed. Patterns in `ALWAYS_INDEX_FILE_PATTERNS` that lanternfish's glob syntax can express are carried into `always_index_content` (also at any depth) and indexed up to 16 MiB; any other pattern is listed by name as not carried. lanternfish has no trigram cap, so files Sourcebot skipped for too many trigrams (`maxTrigramCount`, default 20,000) are searchable in lanternfish (listed first, as "indexes more than the source"). Those Sourcebot caps are resource and noise limits, not access controls: lanternfish searching more inside repositories the same people can read is intended.
- **Read `import-report.md` first.** For each connection it lists what was translated, what was translated with a difference, what was not translated, what was refused, which repositories, refs or files the source indexed that the generated config will not (false negatives), and which secrets go where. Nothing is dropped silently.
- **It never widens.** A filter lanternfish cannot honour (topics, size, private, an unknown key) refuses the whole connection; a selection lanternfish cannot express is dropped and named; exclusions are translated to cover at least what the source excluded. Without `revisions`, only the default branch is indexed, as before; the report names the one-line policy change that indexes every branch and tag.
- **The generated config is fail-closed:** static tokens on loopback listeners, no principals, no grants, no web UI, no `anonymous_public`, plain-git repositories private. Sign-in, links, plain-git `[[grant]]`s and the web UI are yours to add (§4). Until a caller has a `[[principal]]` linked to its host accounts (§4.4), and on plain git a grant, every private repository is hidden from it: on a host that syncs permissions a search is incomplete (`not linked to an account on this host`), on plain git it is complete with no match. The report's "Permission sync and sign-in" section lists what each host needs.
- **Answers.** Some facts are not in the input and import does not fetch them: GitHub organisation ids, the Gerrit account, and your consent where lanternfish's sync identity (an owner, an App or an administrator) would list more repositories than the source's reader token did. Such connections are held (exit 2) and `answers.template.toml` lists the keys. The answers file holds no secrets; a key named like one is refused.

```text
# answers.toml: one table per connection, [<type>.<connection name>]
[github.my-github]
orgs = { acme = 1234567 }        # GET /orgs/<login> -> id
accept_wider_listing = true      # index every repository the sync identity lists in these organisations
# cred_kind = "github_app"       # or "pat" (default), "fine_grained_pat"; app_id when no apps[] entry

[gerrit.my-gerrit]
username = "lanternfish-sync"
accept_wider_listing = true

[gitea.my-gitea]
kind = "forgejo"                 # default "gitea"
```

Then place the secret files and the static token file the report lists (§2.3, §2.1). Host ids are permanent once synced; review them before the first `run`.

- **Under systemd (§1.2)** the service reads only `/etc/lanternfish/lanternfish.toml`, as the `lanternfish` user, and cannot read the `0700` output directory or anything under `/root`, `/home` or `/tmp` (`ProtectHome`, `PrivateTmp`). Each `policy_file` is an absolute path inside `--out`. Copy the config and the policies; they hold no secret, and a policy file needs only to be a file the service user can read (it is not held to the rules of §2.3):

  ```bash
  install -m 0644 lf-import/lanternfish.toml /etc/lanternfish/
  install -d -m 0755 /etc/lanternfish/policy
  install -m 0644 lf-import/policy/*.toml /etc/lanternfish/policy/
  ```

  Then change each `policy_file` in `/etc/lanternfish/lanternfish.toml` to `/etc/lanternfish/policy/<host id>.toml` (otherwise: `host <id>: policy_file <path> is not a file`), and each secret to its credential path (§1.2). Keep `data_dir` at `/var/lib/lanternfish`, the only directory the unit can write. Do not run `check-config` by hand: the unit runs it as the service user before every start (§2.5). This path has not been run.
- **Without systemd**, run the import, `check-config` (§2.5) and the daemon as one user: the output directory is `0700` and its owner's alone. Give `--out` in a directory that user can enter.

---

## 3. First sync

### 3.1 What happens

1. **Inventory.** The sync role lists each host's repos and refs (plain git: the configured `[[host.repo]]` list). The refs are the branches and tags the host advertises over git. A host can hide refs from fetches (git's `uploadpack.hideRefs` or `transfer.hideRefs` on a server you run, or a hosted service's own rules): those are never fetched or indexed, and lanternfish cannot see them to say so. If a ref you expect is missing, check what `git ls-remote <clone URL>` lists with the sync credential.
2. **Fetch.** Each repo is fetched into a bare mirror under `mirrors/`, with explicit refspecs, hooks off and only https or git allowed. A repo larger than the mirror cap or whose fetch stalls is reported, not half-stored.
3. **Permission sweep.** For every repo, the host's answer of who can read it is stored as a snapshot (plain git: the `[[grant]]` and `visibility` entries).
4. **First generation.** Each host gets its first sync attempt before the indexer builds the first generation. A GitLab credential refusal or a validation wait for API quota releases this wait so healthy hosts can be indexed. The refused host still needs a successful credential check and its first round before `startup_indexed` can be reported. The query listener binds at start (`bound` in the log) but serves nothing until then: every authenticated request gets `503` with error code `not_ready` (MCP: the same tool error; `initialize` and `tools/list` answer), and `/readyz` says `"not_ready": "waiting"`. `listening` with the generation is logged when it starts answering.

**Nothing is visible before step 3 has committed for a repo.** A repo with mirrored content but no committed permission snapshot is invisible to everyone (it reads as nonexistent). This is deliberate: unknown permissions are never treated as a grant.

### 3.2 Watching it

```bash
printf 'header = "Authorization: Bearer %s"\n' "$(cat /etc/lanternfish/secrets/ops.token)" |
  curl -s -K - http://127.0.0.1:18766/readyz
```

The token goes to curl on stdin (`-K -`) from the shell's builtin `printf`, never on a command line, where another local user could read it from `ps`. The guide's other `curl` lines pass tokens the same way.

`/readyz` answers `200` with `"ready": true` once a generation is served, the store is readable, and (OIDC) the IdP's signing keys are current. Otherwise `503`, with the reason in the body:

| Field | Meaning |
|---|---|
| `serve.serving_generation` | The generation being served (`null`: none yet). |
| `serve.refresh_failing_s` | Seconds the serve role has failed to pick up a newer generation. |
| `index.generation`, `index.index_failing_s`, `index.index_failing_reason`, `index.held_repos`, `index.withheld_repos`, `index.isolated_by_cause`, `index.compactions_over_limit` | Index role state: repos whose new state could not be indexed, carried over (held) or left out (withheld), and how many for each `cause`; which ones is in the log only (`repo_isolated`). `compactions_over_limit` counts the compactions in a row that a repository over a limit stopped (`compaction_over_limit`). `index_failing_reason` is `index_lock_held` when the index lock has stayed busy for 10 minutes of runs (each one `index_lock_busy`, retried every 5 s, never backed off; logged as `index_lock_held` from then on); `disk_floor` as soon as a run is skipped because the volume has less free space than `[index] disk_floor_gb` (the log has `disk_floor` with `free_bytes` and `floor_bytes`), until a run is not skipped (the log then has `disk_floor_cleared`); `null` for a run error. Freeing space does not wake the index role: skipped runs back off like failed ones (the failure backoff: 5 s doubling, at most 160 s), so the reason clears at the next run after that backoff, up to 160 s after you free space; `index_failing_s` clears with it unless that run fails. |
| `index.scip` | `on` when `[scip]` has a `store`, else `off`: what is configured, and nothing of how it goes. It never changes `ready`: a daemon that cannot prepare or write that data is ready all the same, and the `lf_scip_*` metrics (§9.2) and the log say so. |
| `commit_graph.writes_completed`, `commit_graph.writes_failed` | Graph-write attempts since startup across this process's sync hosts. The sync role builds incremental Git commit graphs with version 2 changed-path Bloom filters after fetching refs. A completed write requires version 2 filters in every active layer. Git can use an existing compatible graph when reading history. A failed write never fails the fetch: a graph lock younger than `sync.stale_lock_age_s`, unavailable v2 filters, a killed write, or a graph that would put the mirror over its byte cap each count as a failed write and log `mirror_commit_graph_failed`. Graph files count toward the mirror's byte cap, but when only the graph puts the mirror over, the graph is deleted instead of the repo being held. Before each fetch the sync role removes what a killed write left: graph locks older than `sync.stale_lock_age_s`, temporary layers and layers the chain does not name. The next fetch attempts the write again. A process without the sync role reports `commit_graph: null`. |
| `auth.mode`, `auth.oidc.state`, `auth.oidc.jwks_age_s`, `auth.oidc.keys` | OIDC key set state: `ok`, `never_fetched` or `stale` (§4.3). |
| `rank.enabled`, `rank.profile`, `rank.version`, `rank.served.open`, `rank.served.strict` | Ranked order (§3.5): `[serve.rank] enabled` and `profile` (`auto`, `strict` or `open`, the setting, not a per-call result), the weight table's version of the served arm (as in each ranked answer's `rank.version`: `r2` on the `default` arm, `r1` on `search_ranked1`), and how many ranked `search_code` answers were served under each profile since the process started (refused calls and `explain_query` are not counted). Under `auto`, `served.open` counts the answers to callers who see every indexed ref with no shortfall. `null` on a process without the serve role. Never changes `ready`. |
| `serve.not_ready` | Why the query listener answers `not_ready`: `waiting` (no generation yet), `disk_floor` (no generation yet, and the index role cannot build because the volume has less free space than `[index] disk_floor_gb`: free space or lower the floor; `check-config` refuses that state beforehand; after you free space it clears at the next index run, within the skip backoff of at most 160 s, and the listener serves once that run publishes), `rebuilding` (an index of another format is being rebuilt, §8) or `restored` (a restored store is not reset yet, §7); `null` while serving. |
| `perms.store_ok`, `perms.unbound_repos` | Whether the permission store can serve: it is readable and every `host` row decodes, the reads every principal's permission view makes; `false` makes `ready` false. Repos without a committed binding. |
| `perms.restore` | `restored` after a restore (§7) until every host has had a permission sweep (and, on Gitea/Forgejo, Gerrit, Bitbucket Cloud, GitHub and GitLab hosts, a user round) since; `null` otherwise. |
| `perms.freshness_read_ok` | `false` when the store answers but cannot report permission freshness (for example a `host` row this build cannot read, after a version skew or a manual edit): `perms.hosts` is then empty because the figures are unknown, not because they are fine. `lf_perm_freshness_read_ok` and `perm_freshness_unreadable` say the same. The same fault usually fails each query's permission read too (an error, never a partial answer); when the cause is a `host` row, `perms.store_ok` is `false` and so is `ready`. `freshness_read_ok` itself never changes `ready`. |
| `perms.clock_behind_mark_s` | Seconds this machine's clock is behind the store's clock high-water mark (0: not behind; `null`: no mark yet). Permission evidence is judged at the mark, so a value above a few seconds means this clock is wrong, or the mark was set by a clock that ran fast (§10, "Every repo refused, `clock_behind_mark_s` large"). Never changes `ready`. |
| `perms.clock_mark_lag_s` | Seconds the store's clock high-water mark trails this machine's clock (0: not behind; `null`: no mark yet). It grows by any time no lanternfish process ran (downtime, upgrades) and by a restored backup's age, and a clock stepped back by up to this much is not detected. After planned downtime or a restore, when the clock is known correct, run `reset-clock-mark` (§10) to bring it to 0. |
| `perms.clock_mark_failing_s` | Seconds this process has failed to raise the clock high-water mark (`clock_high_water_failed` in the log); `null` while it can. The mark stays where it was, or there is none yet, so a clock stepped back meanwhile may not be detected. Check the store's file, disk and permissions. Never changes `ready`. |
| `perms.hosts.<host id>` | Per host in the store: `sweep_age_s` (seconds since the last successful permission sweep started; `null`: none yet, or none since a restore), `evidence_age_s` (seconds since the oldest repo permission evidence still honoured was read, including the evidence a derived permission rests on (GitLab internal projects, Gerrit cached probe answers): what ages out next; judged at the same time as answers are, the clock raised to the high-water mark; a sweep can finish while this grows, for example an Azure DevOps host whose project listing keeps failing; evidence past `max_staleness_s` is not counted here, so one repo whose reads keep failing does not pin it; `null` when none is honoured, where `lf_perm_evidence_age_seconds` instead keeps counting from the newest evidence), `evidence_aged_out` (repos whose permission evidence is past `max_staleness_s`: refused until a read of them succeeds), `max_staleness_s` (permission evidence older than this is refused), `sync_heartbeat_age_s` (seconds since the sync role's loop for the host last ran, written to the store at most every 30 s, so a serve-only process sees it too; a permission round runs inside one pass, so a long round shows as an older heartbeat), `sweep_stale_warning` (`sweep_age_s` or `evidence_age_s` past half of `max_staleness_s`: a host-level condition; repos whose evidence aged out are counted in `evidence_aged_out` and warned about apart, so one stuck repo does not hold this on), `sweep_stale_reason` (`sweep_old` or `evidence_old`; `null` without a warning) and `configured` (`false`: removed from the config; its grants age out). These never change `ready`. |

`/healthz` (no token) answers `ok` while the process is up. Use it for liveness, `/readyz` for "can take traffic". The image's `HEALTHCHECK` reads `/healthz`, so a not-ready node is not restarted: route on `/readyz`.

### 3.3 How long it takes

The first sync is dominated by fetching. Measured (non-gating):

| Corpus | Fetch, 12 jobs (12-core arm64 laptop, residential network) | Fetch, 8 jobs (16-vCPU shared cloud VM (AMD EPYC), datacentre network) |
|---|---|---|
| T0: 59 repos, 3.21 GiB of mirrors | not timed | not timed separately |
| T1: 500 repos, 46.32 GiB of mirrors | 18 min | 6 min 30 s |

These were the corpus mirroring tool's fetches (the same hardened git calls), not the daemon's sync role; a full first sync of a large host by the daemon has not been timed. The daemon fetches through each host's request budget, so expect longer against a rate-limited host.

**Steady state** (measured on the end-to-end stand: Gitea and Gerrit in Docker on the dev machine, polling at 1 s and permission rounds every 5 s; non-gating):
- push → searchable: Gitea p50 1.79 s, Gerrit p50 1.91 s;
- permission revoked on the host → gone from answers: Gitea 1.66 s, Gerrit 0.82 s.

**With the production defaults it is slower by design.** A push is seen within `[sync] min_interval_s` (45 s) to `max_interval_s` (8 h; the scheduler polls busy repos more often), plus about 2 s of indexing (`[index] debounce_ms`). A revocation is seen at the next permission sweep (`[perms] repo_sweep_interval_s` and `user_sync_interval_s`, 900 s each). After `max_staleness_s` (24 h) without fresh permission evidence, repos are denied, public ones included (a public repo turned private is only seen by a permission read, so a public grant is no fresher than the last one). Lower the intervals if you need faster revocation and your hosts' rate limits allow it. On Bitbucket Cloud a sweep too large for one round is read in passes over several rounds, so a revocation is seen at the repository's next read in the pass: up to the last pass's duration plus `repo_sweep_interval_s` and 25 minutes. When that exceeds `max_staleness_s`, the oldest repositories are refused before their next read; the signs are `bbc_sweep_pass_over_staleness` and `lf_bbc_sweep_over_budget` at 1 (§2.2.3).

**How long access removed on the host can still be served** (defaults; one "round" is a permission round of the host, minutes on a large host). Full table: `docs/design/threat-model.md` §4.7.1.

| Case | Bound |
|---|---|
| Collaborator, team or group removed; sync healthy and every sweep completes | next permission sweep: up to `repo_sweep_interval_s` (900 s) plus one round |
| Bitbucket Cloud pass longer than `max_staleness_s` allows (`bbc_sweep_pass_over_staleness`, `lf_bbc_sweep_over_budget` at 1) | seen at the repository's next read in the pass; past `max_staleness_s` the repository is refused (§2.2.3) |
| Access only a user round grants (Gitea/Forgejo teams, Gerrit, Bitbucket Cloud and GitHub delegated users, GitLab internal projects) | up to `user_sync_interval_s` (900 s) plus one round |
| GitHub | one rotation (§2.2.1); past `max_staleness_s` the repo drops |
| Public repo made private; sync healthy | as the first row |
| Sync failing (host down, credential revoked, throttled) or the sync process down | `max_staleness_s` (24 h) after each repo's last permission read, public repos included; warned at half (`perm_sweep_stale`) |
| Host removed from the config | the default `max_staleness_s` after its last permission read |
| Operator link or explicit grant removed from the config | when the sync-role process next starts or runs a round with the new config (rounds every 900 s); other processes never write them. If no sync process runs it is not applied at all: `sync_heartbeat_age_s` and the `perm_sweep_stale` warning show that |
| IdP link claim removed or changed | the first request with a token issued after the change; older tokens keep it until their `exp` (restarts included) |
| `restore` from a backup | none: nothing is visible until each host resyncs (§7) |
| `data_dir` rolled back by a filesystem or VM snapshot | `max_staleness_s` after the snapshot's permission reads (§7: do not) |
| Wall clock stepped back | none beyond about a minute plus the mark's lag (`clock_mark_lag_s`): the store remembers a clock high-water mark (`clock_high_water`), and stored permission evidence, explicit grant expiry and link expiry are judged at no earlier time (a token's own expiry is judged at this clock, as when it was verified); permissions read "in the future" are refused until the clock catches up, an outage about as long as the step. The mark advances only by the real time that passes while some process runs, so it trails by all downtime since its last reset and by a restored backup's age; a step back by up to that lag goes unseen (example: after 2 days of downtime, a 1-day step back serves evidence up to 1 day past `max_staleness_s`). `clock_mark_lag_s` shows it; `reset-clock-mark` (§10) closes it. Keep NTP slewing, not stepping, where you can |
| Wall clock fast at the store's first start | no leak: the mark starts at that clock, so every permission looks stale (an outage) until the clock is fixed and the mark reset (§10). A clock that runs fast later does not move the mark |
| Permission derived from stored facts (GitLab internal projects, Gerrit cached probe answers, Gitea site admins) | `max_staleness_s` after the read the permission was derived from (the project listing or repo sweep that saw the project internal; the probe; the admin listing), not after the later round that used it |

On Bitbucket Cloud one round is the whole workspace permission sweep, whose length depends on the workspace's size and the permission budget: §2.2.3 gives the arithmetic.

**Restarts respect the hosts' limits.** The store remembers each API host's running throttles (a 429 or `Retry-After`, GitHub's reset time), the limits learned from its headers (for 24 h after they were last saved), and what each hourly bucket spent in its last hour (saved after every 20 calls, at least once a minute, and at every stop, which waits up to 10 s for each host's loop to save, logging `sync_stop_timeout` past it; a crash forgets at most about 20 calls and the one in flight), and a restarted daemon honours them instead of starting with a full budget (`budget_restored` in the log). No host can make the daemon wait longer than 1 h or a quarter of the host's `max_staleness_s`, whichever is shorter: a longer `Retry-After` is clamped and logged (`throttle_clamped`). After a restart, each API host's first round also waits a per-host fraction of 30 s (at most a tenth of the round interval), so hosts restarted together do not all list and sweep at once. A first start and plain-git hosts are not delayed. Permissions keep their own age meanwhile: nothing is served longer than `max_staleness_s`.

**Index lag is disclosed (`G10`).** Between a push being fetched and the next index generation, the newest commits of a visible repo are not served yet (about 2 s in a test deployment). Every answer of the synced view says so: `index_lag_s` is how many seconds the served generation trails what the sync role last stored for the repos in scope (0 = caught up), and a branch, tag or repo the caller can see that is fetched but not indexed yet answers `ref_not_indexed` (a `skipped[]` entry with `complete: false`, or the error code on `read_file`, `list_tree` and similar; `/api/search` answers 422). The lag is measured from when the daemon **observed** the change, not from the push: the push-to-poll interval above is not knowable without webhooks. Refs your `[policy]` drops answer `ref_not_indexed` (with the policy reason) only when asked for by exact name. A ref or repo the caller cannot see is never named and never counted.

**Repository and ref shortfalls are scoped to the query.** A state makes an answer incomplete (and `/api/search` a 422) only when its repo or ref is in that query's scope: the repos it names (`scope.repos`, `r:`), the repo a single-target tool reads, or, for the default and pattern scopes, every readable repo that matches. A query scoped to other repos is complete. Only a caller who can read the repo is told (for the repo-level states marked *whole repo*, one who can read the whole repo: on Gerrit, a repo read by ref class is not covered). A repo the caller cannot read is never named, counted or allowed to change an answer.

| What the caller sees | State | Incomplete, 422 | What you do |
|---|---|---|---|
| `repo_unavailable` "unavailable on its code host: its code host reports it disabled" (or "gives no clone URL for it"); `unknown_repo` by name | The **code host** has disabled the repo (Bitbucket DC state not `AVAILABLE`, Azure DevOps disabled, GitHub disabled, Gerrit `HIDDEN`, Bitbucket Cloud not git, GitLab repository access disabled) or lists it with no clone URL (Azure DevOps). lanternfish **serves nothing of it**, not even its last indexed content, to anyone. Shown to anyone holding a grant on it (a Gerrit ref class too). | no, no | Nothing in lanternfish: it is the host's state. It is served again at the first answer after the host re-enables it and inventory records that. |
| `repo_held` "lanternfish holds this repository: it is over an operator limit (the size cap for one repository); …" | **Quarantined** (*whole repo*). It names whether its last indexed content is served (with when the host was last checked) or nothing is. | yes, yes | Not fetched again until you act: once the content on the code host fits under the cap, run `lanternfish-daemon unquarantine` (§10.1). |
| `repo_held` "… its code host reports no default branch …", "its default branch X is excluded from the index (<reason>)" or "its default branch X has not been fetched (not fetched yet, or missing on the code host)" | The indexer **holds the repo for its default branch** (the `unknown_default_branch` / `default_branch_not_among_refs` hold): it is frozen at its last indexed content (*whole repo*). `HEAD` answers the frozen default with the hold named. | yes, yes | Excluded: include the default branch in your `[policy]` (or under the caps). Not fetched: it clears at the next reconcile; if it lasts, the host's default names a missing branch. No default: fix it on the host. |
| `repo_held` "… every branch and tag of it is excluded from the index by policy or a cap …" | Every branch and tag your `[policy]` or a cap excludes (*whole repo*). | yes, yes | Change the policy if it should be searched; else nothing (and the caller knows). |
| `repo_held` "… its code host reports it in maintenance, so lanternfish does not sync it …" | Azure DevOps reports the repository `isInMaintenance` (*whole repo*); its last indexed content is served, frozen. | yes, yes | Nothing on lanternfish's side: it clears at the first successful sync after the host ends the maintenance. If it lasts, check the repository's state in Azure DevOps. |
| `repo_held` "… its list of branches and tags is over lanternfish's limit, so new branches and tags are not indexed …" | The repository's list of branches and tags is over lanternfish's fixed limit (*whole repo*). Branches and tags already indexed keep updating; new ones are not indexed until the list fits. The `sync` log's `advert_over_cap` warning names the repo at each sync. | yes, yes | Delete branches or tags on the code host. It clears at the first sync after the list fits. |
| `repo_held` "… it is over a limit on what one repository may cost the index …" | The index role **left its new content out** for a limit on one repository (`cause` `git_limit` or `build_time`, §5) (*whole repo*). It names whether earlier indexed content is served or nothing is. A reader of some Gerrit ref classes is told `ref_not_indexed` for the refs they can see. | yes, yes | Look for the repository's `repo_isolated`, `git_limit` or `repo_build_time` event. It clears once its content fits: fewer refs (`[policy]`), or less in them. |
| `ref_not_indexed` "known on the code host, not fetched yet; retry later" | **Not fetched yet** (first fetch not run, deferred or failing; *whole repo*). | yes, yes | Wait; if it lasts, look for that repo's fetch errors. |
| `sync_error` | An **object check refused** its fetch (G8). | yes, yes | See the `object_check_failed` event. |
| `index_stale` "this repository is behind its code host" | A non-active repository, a sync hold (including `ref_cap`), a held Gerrit class structure, or more than 9 hours since its last committed reconcile. Whole-repository and Gerrit ref-class readers receive the same signal for an authorized repository. When known, the last successful sync is shown as a UTC calendar day. During a `ref_cap` or Gerrit structure hold, which keep polling, the day shown is the day the hold began, so later polls (paced partly by refs a reader may not see) do not move it. | yes, yes | Check the sync role, host budget and operator status. |
| `ref_not_indexed {repo, ref}` | A branch or tag the caller can see is fetched but **not indexed yet**. | yes, yes | Wait (about 2 s normally). |
| `index_lag_s` above 0, nothing else | A served branch or tag **trails** the commit lanternfish fetched, for at most `[serve] index_lag_bound_s` (30 s). | no, no | Nothing. |
| `ref_stale {repo, ref}` "served behind what lanternfish fetched (a newer commit, or the ref's deletion): that was fetched N s ago, past the B s bound" | The same, **past the bound**, for a ref the answer is over (other refs of the repo are not affected). Counted from when lanternfish fetched the first commit newer than the served one, as the store records it (restarts and later pushes do not reset it). A served commit the store has no record of (a store from before this record, or more than 64 moves ago) counts as past the bound, as does a time stamped ahead of the serve role's clock at all (no skew allowance: keep the sync and serve roles' clocks in step, as NTP does; roles on one host share a clock). A served ref deleted on the code host counts the same way, from the deletion. | yes, yes | Look at the index role (`disk_floor`, a long rebuild, a backlog). Raise `[serve] index_lag_bound_s` (up to 86400) if long index runs are normal for you; 0 makes any trailing ref short. |
| `setup_skipped` with a count and no repository: "the setup that configured this server skipped N directories …" | The quick start's scan **skipped directories** that may hold repositories (`[quickstart]` in the config; only the quick start's own principal is told). It is in every answer, whatever its scope. | yes, yes | `quickstart.sh status` names each with its reason and remedy. Fix them and run `up` again. |
| `no_visible_default` "no branches or tags on its code host"; `unknown_repo` by name | The repo has **no branch or tag** on the host. | no, no | Nothing. |

When a quarantine or other hold also triggers `index_stale`, a whole-repository reader keeps the separate `repo_held` reason and remedy. A reader with access through a Gerrit ref class sees only the generic repository-level signal for that hold.

Gerrit may continue serving verified incumbent classes while a structure hold prevents classification of new branches. Those readers receive the same generic signal after a successful content poll.

The 9-hour deadline is fixed across hosts, polling tiers and ACL modes. A successful no-change reconcile refreshes it. Retries, permission sweeps and budget deferrals do not. Before the first successful reconcile, an unfetched repository keeps its existing disclosure. A hold signals immediately even when no successful poll has been recorded. The default scheduler's longest healthy quiet interval was 8 hours in a local controlled run. The extra hour allows for queueing. Operators who set a longer polling interval may see this signal for healthy, infrequently polled repositories. Host-disabled repositories retain their separate unavailable status. The measurement and its limits are in an internal report that is not published.

When a repo's **default branch moved** on the host, `HEAD` and the default search scope follow the new default once it is indexed, and answer `ref_not_indexed` for it until then. `verify_claims` stops answering `contradicted` for a claim over a lagging or held ref or repo (or whose evidence cites one); other claims are unaffected.

`perm_stale` is the exception to per-query scoping: it is a fact about a host's permission evidence and is reported on every answer of a caller with an affected host.

`/api/search` is strict by default; choosing a mode is §3.4.

### 3.4 `/api/search`: strict or disclosed partial results

`POST /api/search`, the Zoekt-shaped endpoint, has no `complete` flag in its response shape. So by default every "yes" in the 422 column of the §3.3 table is a **422** there, naming the skips in `Lanternfish.skipped`: a caller can never mistake a short list for the whole answer. The web UI is not affected by anything in this section; it always shows `complete` and `skipped[]`. The agent tools answer with `complete` and `skipped[]` by default, and can refuse instead: see "Agent tools: refusing incomplete answers" below.

A caller that prefers the results that exist can ask for them per request, in the body (`"Opts": {"Lanternfish": {"Partial": "disclose"}}`) or as `?partial=disclose`. The answer is then a **200** with the files that were searched, `Lanternfish.complete: false`, every skip listed with its cause in `Lanternfish.skipped`, `Lanternfish.index_lag_s` where the index is tracked, and `Result.ShardsSkipped` set to the number of distinct repos skipped (`perm_stale` names no repo and adds 0; clients should key on `Lanternfish.complete`). Only states in the query's scope count, exactly as in error mode. A verification-budget or `MaxWallTime` stop is a 422 in both modes: narrow the query or raise the budget.

`[serve.api_search]` (reference: `docs/reference-config.md`) sets the deployment's policy:

```
[serve.api_search]
on_incomplete = "error"          # the mode when a request names none: "error" or "disclose"
allow_partial_request = true     # may a request ask for "disclose" while the default is "error"?
```

**Choosing.**
- **Keep `"error"` (the default)** when anything reads `/api/search` that acts on what is *absent* from an answer: a compliance or licence sweep ("no repo contains X"), a secret scan, a migration check ("no caller of the old API is left"), a dashboard that counts. For these a short list is a wrong answer, and a 422 makes the caller retry or fail loudly. Set **`allow_partial_request = false`** to make that a rule for every caller: a request asking for `"disclose"` is then refused with 400 (never silently answered in error mode, so a 422 always means what it says). A request may always ask for `"error"`, whatever the policy.
- **Set `on_incomplete = "disclose"`** when the callers are interactive or exploratory (code search front ends, agents) and a repo being indexed, held or failing should not turn every query over the whole fleet into a 422. Strict callers on the same deployment ask for `"Partial": "error"` per request. **This default applies to every caller that names no mode, so only set it when every `/api/search` client reads `Lanternfish.complete`.** A stock Zoekt client reads only `Result`, and two disclose-mode answers look complete there: a `perm_stale`-only shortfall (it names no repo, so `ShardsSkipped` is 0) and a `MaxDocDisplayCount` stop that also discloses a skip (it reads as an ordinary top-k answer). If any client cannot be changed, keep `"error"` and let the others ask for `"disclose"` per request.
- There is no "tolerate up to N repos" setting: a partial answer is either refused or disclosed, never quietly accepted.

The query log records the effective mode of each `/api/search` call as `args.Partial`. A change to `[serve.api_search]` needs a restart.

A query with `rev:` is refused with 400 ("rev: is not supported on /api/search"), like `select:`: Zoekt has no `rev:`, and this endpoint has no `refs` parameter and always searches every indexed ref (not a ref dropped by `[policy]`, a cap or an invalid name, which is not reported here either: `G10` residual, §11). Use `search_code` with `refs` or `rev:` (§5) to pick refs.

Zoekt's `NumContextLines` is honoured from 0 to 5 (the limit of the tools' `context`): each line match then carries Zoekt's `Before` and `After` lines. A larger value is refused with 400 rather than quietly cut to 5; clients that send Zoekt's examples (10) must lower it.

#### Agent tools: refusing incomplete answers

The agent tools (`/mcp` and `/v1/tools/<name>`) always say when an answer is short: `complete: false`, with `skipped[]` naming what was not searched. An agent that ignores both can still conclude "no caller is left" from a short list. For agents that run audits, migrations or clean-ups, the tools of the default tool set (`[serve] arm = "default"`, the default) take **`on_incomplete`**:
- `"disclose"` (the default): the answer as always, with `complete: false` and `skipped[]`.
- `"error"`: an answer with a shortfall is refused with the tool error **`incomplete`** (HTTP 422; over MCP, a tool error). The error names the shortfall and carries the answer's own `skipped[]`, `truncation` and, where the index is tracked, `index_lag_s`. It carries the answer's `query_note` too, when the query holds U+FFFD. It never carries a result row.

The rule is `/api/search`'s. A page is not a shortfall, so it is answered in both modes: a stop at the caller's own `k` or `per_repo_limit`, and a response-size cut that returns its continuation (`cursor`, `results.cursor`, `next_after` or `next_offset`; `list_repos`'s own `limit` is one). Follow the continuation or raise `k`; each page is checked on its own. Everything else is refused in `"error"` mode, whatever `complete` says:
- a repo or ref in the call's scope that is not indexed, held, stale or failing to sync;
- `perm_stale`;
- an unknown ref;
- a path the tool could not show;
- a budget stop;
- the response-size cap where there is no next page;
- a `skipped[]` list cut at 50 entries that may hide one of these (`overflow`), and any skip reason the server does not classify as describing the scope.

History search pages too: a `search_code` call with `history`, `author`, `message`, `before` or `after` lists a `budget` skip for every repository its page leaves unwalked. Where the page's cursor walks those repositories next, the page is answered in `"error"` mode, so history searches page through to the end in either mode. A repository no later page will walk (its history took longer than a whole page to list, or it hit Git's output ceiling) is a real shortfall, and the page is refused.

Skips that describe the scope are not shortfalls: files whose content is never searched (binary, too large, excluded), a repository the code host serves nothing of, refs that cannot be named, and a visible repository whose default branch is not visible (`no_visible_default`). Only states in the call's scope count.

`lfrg` against a deployment whose default is `"error"`: a refused search exits 3 (incomplete) and names the skips, as any incomplete answer does (`--why` lists them). It has no flag to ask for `"disclose"`; narrow the scope, or set `allow_partial_request = true` and have callers that want partial answers use the tools directly.

`[serve.tools]` (reference: `docs/reference-config.md`) sets the default for calls that name none:

```
[serve.tools]
on_incomplete = "disclose"       # the mode when a call names none: "disclose" or "error"
allow_partial_request = true     # may a call ask for "disclose" while the default is "error"?
```

**Choosing.** Keep `"disclose"` unless the deployment's agents act on what is absent and you cannot make each of them ask for `"error"`. An `"error"` default makes every call whose scope holds a held, unindexed or stale repository fail until it recovers, so fleet-wide calls fail often on a fleet that always has one such repository. Agents that need strictness on a `"disclose"` deployment pass `"on_incomplete": "error"` themselves; a call may always be stricter. Only the `default` arm offers the argument. The evaluation arms ignore `[serve.tools]` and answer as they were measured. Refused calls count as `outcome="incomplete"` in `lf_tool_calls_total`, not in `lf_tool_incomplete_total`.

#### CI checks: absence and ratchets

A CI job can fail a build:
- when a pattern exists anywhere it must not ("no caller of the old API is left");
- when a pattern's count rises ("deprecations may only go down").

**The job is an ordinary search, run by your CI with its own token.** The server schedules nothing and keeps no monitor. `scripts/lf-ci-check.sh` in the source tree is the recipe: copy it into the repository that runs the check. It has two forms, `lfrg` (the organisation-wide `rg`-compatible client) and `curl`/`jq` on `/api/search`, with the same exit codes:

| Exit | Means | CI step |
|---|---|---|
| 0 | the search was complete, and nothing matched (absent) or the count did not rise (ratchet) | passes |
| 1 | found, or the count rose | fails |
| 2 | **incomplete**: something in scope was not searched (held, not yet indexed, failing, stale permissions, a budget stop) | fails |
| 3 | anything else: usage, a missing tool, the request, an unexpected exit code or HTTP status, a malformed answer, a bad ratchet file | fails |

**The rule the script enforces: anything but a well-formed, complete answer is a failure, never a pass.** A check that only asks "did the search find it?" passes when a repo was not searched. For example, `lfrg PATTERN && exit 1 || exit 0` treats `lfrg`'s exit 3 (incomplete) as "not found". Map every exit code and every HTTP status yourself, or use the script.

```sh
# lfrg form: everything after `absent`, or after the ratchet file, is passed to lfrg.
scripts/lf-ci-check.sh lfrg absent  --all-refs -s 'LegacyAuthClient'
scripts/lf-ci-check.sh lfrg ratchet ci/deprecated.count --all-refs -t java '@Deprecated'
# api form: a Zoekt query string for /api/search.
scripts/lf-ci-check.sh api absent  'case:yes repo:^acme/ LegacyAuthClient'
scripts/lf-ci-check.sh api ratchet 'case:yes repo:^acme/ -file:^vendor/ "@Deprecated"' ci/deprecated.count
```

The script reads `LANTERNFISH_URL` and `LANTERNFISH_TOKEN` from its environment. `LFRG` names the `lfrg` binary (default: `lfrg` on `PATH`). `LF_TIMEOUT` sets the api form's request limit in seconds (default 300). If your CI's job timeout kills the step, the step fails: that is not a pass either.

**What the check covers.**
- **The CI token's visibility is the check's scope.** The job sees what its principal may read, and nothing more. A repo the token cannot see is not searched, and nothing reports it as missing: for the check, hidden equals absent. Use a service principal (§4.2) linked to a host account that can read every repository the check is about.
- **Scope by `context:` once search contexts exist.** A context is a saved list of repositories, so a check scoped by one cannot miss a repo that a hand-written `repo:` regex forgets. **Not available yet, in either form.**
  - Search contexts are not built. Until they are, `context:` with a value is refused on every endpoint (a 400, so the api form fails with exit 3).
  - When they land, the `context:` term and the `search_context` argument belong to `search_code`. `lfrg` sends its pattern as a regex, not a query string, so it needs a flag for this, and none exists yet.
  - `/api/search` keeps refusing `context:`.
  - Until then, scope the api form with `repo:` and `file:` terms, as in the examples, and the `lfrg` form with `--repo` (repeatable) and `-g`/`-t`.
- **Branches.**
  - The `lfrg` form searches each repository's default branch unless you pass `--all-refs` (every visible branch and tag) or `--refs`.
  - The api form always searches every visible, indexed branch and tag, and refuses `rev:`. A pushed branch that still holds the old call fails the check there.
  - A ref dropped by `[policy]`, a cap or an invalid name is not searched and not reported by the api form, and a ref whose name cannot be represented (non-UTF-8, over 1,024 bytes or with control bytes) is not indexed and never named; it is counted as `refs_unnameable` (§10).
  - A file indexed by path only (too large, binary, LFS, excluded by `[index] never_index_content` or the size cap) is not counted by a content search.
- **A repo its code host has disabled is not a shortfall.** It is not searched. `repo_unavailable` is informational (§3.3), in both forms.
  - The `lfrg` form names such repos in its footer, on stderr.
  - The api form's 200 does not name them. To list them, run the same search with `lfrg --why`.

**What each form does.**
- **`lfrg`** exits 0 for a hit, 1 for no hit with a complete search, 2 for an error and 3 for an incomplete search. No option turns an incomplete answer into 0 or 1.
  - The script passes `--why`, so stderr lists every repo and ref that was not searched.
  - `absent` prints the matching lines, escaped.
  - `ratchet` adds up the `--count-by-repo` rows. A row it cannot parse fails the step with exit 3.
- **The api form** asks for error mode in every request (`"Opts": {"Lanternfish": {"Partial": "error"}}`). A request may always ask for `"error"`, whatever `[serve.api_search]` says.
  - Every shortfall is then a 422, never a short 200, and the script prints `Lanternfish.skipped` and exits 2.
  - `"MaxDocDisplayCount": 0` makes the search exhaustive, so `Result.MatchCount` is a total.
  - A 200 must be the expected shape and not a disclosed partial answer, or the step fails.
  - Terms are regexes on this endpoint: put a backslash before regex metacharacters (§5, "Queries written for Sourcegraph, Sourcebot or Zoekt").
- **Batch calls are capped per principal** (two at once by default, §5). Parallel jobs on one token may get 429, which fails the step: run checks in sequence.

**Reading a failure.**
- **Exit 2 lists its causes.** A repo being indexed usually clears by itself: rerun the job later. A held repo needs an operator (§10.1, §10.2). Do not turn an exit 2 into a pass.
- **The ratchet counts matching lines** in the scope you searched, not uses in the code. With `--all-refs`, or in the api form, the count is summed over every visible branch and tag. A new or deleted branch then moves it with no change to the default branch. For a ratchet on default branches only, use the `lfrg` form without `--all-refs`.
- **The ratchet file holds one whole number**, committed with the code. The script never lowers it itself: a fall is reported, and a person commits the new number.
- **For other `/api/search` callers on the same deployment**, `allow_partial_request = false` (above) stops any caller from asking for `"disclose"`. The script does not depend on it.

**Tested.** `crates/lanternfish-client/tests/ci_absence.rs` runs the script, the real `lfrg` and `curl`/`jq` against the server in-process. Each form must pass when the pattern is absent, fail when it is present, and fail as incomplete when a repo in scope is held, never pass. The test also runs a naive check on the held case and confirms it passes there.

### 3.5 Ranked order

`search_code` answers in canonical order, `(repo, ref, path)` by bytes, unless a request asks for `order: "rank"` (phases R1 and R2). A ranked answer puts the files most likely to be what the caller wants first: whole-word and exact-case matches, a match in the file name, more matching lines, source files before tests, docs, generated and vendored code, the default branch, shallow paths. On the `default` arm each row carries a `category` label (never on the evaluation arms, `search_ranked1` included); no score is ever returned. Ranked order scores **every** visible match before it answers, so a broad ranked search stops at the verification budget where a canonical one stops after the first k files; the answer then says `complete: false`, `exact_topk: false` and suggests narrowing, or `order: "canonical"`.

```
[serve.rank]
enabled = true              # accept order: "rank" (the default)
default_order = "canonical" # keep: ranked order has not passed the gates that would make it a default
profile = "auto"            # "auto", "strict" or "open" (the opt-in below)
# open_note = "..."         # required with profile = "open": who accepted the exposure
eval_variants = false       # true only for a ranking evaluation run (below)
```

**The profile, and what its name tells a caller.** Every ranked answer names its profile in `rank.profile`. Under `auto`, a caller gets `open` only when their view is every live ref of the index with no shortfall (no host or repo pending a permission sync, no sync error, nothing being indexed, held or stale); anyone else gets `strict`, and so does anything the server cannot judge. Under `strict` the order, the rows that fill the top k, the caps and the budget stop are a function of what the caller can see, and nothing else. From R2 the two profiles order differently on the `default` arm: `open` also reads how many repos hold each matching file and the index's corpus statistics (how common each search term is across the whole index, and the mean file length), which `strict` never reads; in-degree and activity follow in R3. Both profiles read definitions when the index was built with nav. The corpus statistics are computed once per index generation, on the first `open` request that needs them (a scan of the live documents' line counts; it is not charged to that request's time budget). `search_ranked1` keeps the R1 table, the same in both profiles. The name itself is an **accepted exposure**: `strict` tells a caller that something indexed is hidden from them, or that their own view has a shortfall, and a change between calls tells them when that became true. It never says which ref, how many, or any name. To remove it, set `profile = "strict"` (the profile is then constant) or `enabled = false`.

**The opt-in, `profile = "open"`.** Every ranked answer is then ordered as `open`, also for callers from whom something is hidden. Set it only on a deployment where that is acceptable, and write who decided it in `open_note`; the server logs a `rank_profile_open` warning with the note at every start, `/readyz` shows `rank.profile: "open"` (§3.2), and `check-config` prints what it exposes. Once `open`-only signals ship (R2 on), code a caller cannot see can change, for them:
- the order of the visible results, and which visible results fill the top k or a page;
- whether the budget or the exactness bound is reached (`complete`, `truncation_reason`, `exact_topk`), and, from phase B on, which documents were verified before a budget stop and so the `budget` entries of `skipped[]`;
- timing.

Two consequences to know: a caller holding one snapshot token can see the order change after a push they cannot see (the token is kept across publishes that change nothing they can see, so a hidden push shows as a reorder; a ranked `search_code` cursor ordered under `open` is then refused with `snapshot_expired`, "repeat without cursor", rather than resumed in another order), and the order of two visible copies of a file can reveal how many hidden repos hold it. On a ranked `open` cursor the refusal fires whenever the caller, after a publish that changed nothing they can see, makes a call without a snapshot token and then resumes the cursor, whether or not the publish changed this query's order. A caller from whom something is hidden can repeat that at will, so on this opt-in they can tell each time that the index was republished while nothing they see changed (a push to repositories hidden from them, or a new index generation that changes nothing, such as a compaction), timed to how often they check; never which repository or what changed. That is more than the reorder the maintainers accepted, which shows a hidden push only when it moves a query's order; the maintainers have accepted it as well, as part of what this opt-in means. Under `auto` and `strict` this cannot happen for such a caller. Under `open` from R2, which visible rows fill a finite `k` or survive a `per_repo_limit` cap can change with hidden content. It never changes, in any profile: the set of rows a caller is allowed to see, paths, snippets, `match_count`, `lines_omitted`, `repo_counts`, the representative of a group, or the absence of scores.

**Order inside one token.** The profile is recomputed per call, so a caller whose permissions change can see ranked order change between two calls with the same snapshot token; the answer's `rank.profile` says which order it is.

**Evaluation arms (`serve.arm`, `--arm`).** Frozen arms (`deps1`, `deps_where1`, `deps1_union`, `deps1_followup`, `deps1_verify`, `search_ranked1`, `search1`, `full1`) are for reproducing evaluations, not for serving users: later tool-description fixes, security wording included, never reach a frozen arm. `order` is offered on the `default` arm only. Every other arm keeps canonical order and refuses `order`, even with `default_order = "rank"`; `--arm search_ranked1` answers every search ranked and refuses to start with `enabled = false`. The web UI is exempt (`call_as` in `crates/lanternfish-server/src/tools.rs`): it offers the Order link whenever ranking is on and no `--backend` is set, whatever the arm. An alt backend (`--backend zoekt|rg`) refuses ranked order.

**The lean arm (`serve.arm = "lean"`, `--arm lean`).** Opt-in, for coding agents that pay for every byte of tool definitions and instructions: it lists `search_code`, `read_file`, `glob`, `list_refs` and `list_repos` (with `[index.nav]`, also `lf_nav_definitions` and `lf_nav_references`) with short descriptions and short instructions, and leaves out `explain_query`, `where_else`, `compare_revisions`, `list_tree`, `lf_nav_outline` and the history and dependency tools. `[history] enabled = true` is refused with it, and so is `[deps] enabled = true`, as with every arm but `default`; the standalone server refuses `--deps-db` with it too. So it never has a dependency graph: the `deps_of_repo` and `dependents` scopes of its two nav tools are always refused, and their descriptions say so. Every call finds, and discloses, what it does on the `default` arm, so what this guide says of the `default` arm's arguments, defaults and answers (`on_incomplete` and `[serve.tools]`, `order`, cursors, a `rev:` term in a query string) holds on it too, for arguments its shorter schemas no longer describe as well, but for five things. (1) The text of an answer: `response_format` is `grouped` unless the call says `concise` or `detailed`, which are the `default` arm's two. The grouped text writes the rows of `search_code` and `glob` under one `repo <id>@<ref>` line per repository and ref. Files on one page of a `search_code` answer that have the same path and show the same lines, as those of forks and branches often do, are written once where that makes the text shorter, where the first of them stands, with a line `same in N more: <id>@<ref>, …` that lists the others on that page. The line reads `same in N more as far as shown: <id>@<ref>, …` when matching lines of these files were left out of the text. The counts in the `answer:` line, the page, its cursor and the JSON are those of the single files. Matching lines left out are not compared, and a file stays on its own if none of its lines is shown, its path or a line is cut, a line has bytes that are not UTF-8, context stopped at or before it, or its repository or ref has a name that such a list could not hold without doubt (one with a comma, for example). On every tool the facts begin with one `answer:` line: whether the answer is whole, and for those two tools also what was searched, what was not, and how to go on. Only a line that begins `answer: complete;`, or is just `answer: complete`, says that nothing was left out. `complete, some lines not shown` (or `some lines cut`, `text cut`) leaves out part of what was found; `complete for searchable content` did not search binary, large and other path-only files; `complete as of the index` did not search what was fetched since the index was built; `page complete, more follows`, `last page` and `incomplete (…)` are parts. A `skipped[]` entry for something that was not searched makes the line say `incomplete (see skipped)`, also where the JSON says `complete: true` (`no_visible_default`, `repo_unavailable` for want of a clone URL, `refs_unnameable`). A repository with no branch or tag, and one its code host has disabled, hold nothing to search: they are listed and leave the verdict as it is. The line counts the disabled ones after the verdict, in the words of their entries (`1 repo unavailable (its code host reports it disabled)`). `on_incomplete: "error"` goes by the JSON's `complete` and `skipped[]` as on the `default` arm, not by this line, so an answer that says `incomplete (see skipped)` over `complete: true` is served. A navigation answer from an index without navigation data says `text matches only`, or, where a `roles` filter hides every occurrence it found, that the answer cannot be given. A line break in file content other than the line's own end (a lone CR, VT, FF, NEL, U+2028 or U+2029) is written `U+XXXX` in this text, so no content starts a line; the JSON has it as it is, and a `read_file` text says how many characters were written so. The JSON of those two has `scope_repos`, the number of repositories the caller can see that the call was over. (2) `search_code` shows at most five matching lines per file unless the call gives `lines_per_file` (`null` for all of them); the lines left out are counted in `lines_omitted` and in the text. (3) `glob` pages: an answer that leaves out paths it found has a `cursor`, which the same call takes for the next page. (4) The hint of an error names only tools the arm lists. (5) The nav tools take no `from` and no `imports`, which only the `default` arm offers: a call with one is refused as one with any unknown argument. The web UI on a lean server has none of the first four. As to the hints: where the `default` arm's hint says `list_tree`, `compare_revisions` or `explain_query`, the lean arm's says what `glob` does instead, or leaves the tool out.

**Evaluation variants, `eval_variants = true`.** For a ranking evaluation run (the judged query set's pooling and the per-signal ablation), not for agents. Turn it on for the run on the server the evaluation tooling (not part of this repository) talks to, and off afterwards. With it on, `search_code` on the `default` arm, called over `/v1` or MCP, accepts one more argument, `rank_eval`:
- `"score": "bm25"` ranks by the BM25 content term alone; `"no_intrinsic"`, `"no_bm25"`, `"no_word"`, `"no_case"`, `"no_definition"`, `"no_filename"`, `"no_category"`, `"no_default_branch"`, `"no_depth"`, `"no_recency"`, `"no_duplicates"` or `"no_corpus_stats"` ranks with that one term of the weight table set to 0 (`no_corpus_stats`: `open` without corpus statistics). `no_recency` orders exactly as the full table until R3; `no_duplicates` and `no_corpus_stats` equal it under `strict`; on an index built without nav, so does `no_definition`.
- `"profile": "strict"` forces `strict`, for any caller. `"profile": "open"` forces `open` only under `profile = "auto"` and only for a caller from whom nothing indexed is hidden; anyone else gets `invalid_argument` (under `auto` that refusal tells the caller what `rank.profile` already does), and under `profile = "strict"` or the `open` opt-in every caller gets the same refusal. From R2 they differ by the `open`-only terms.
- `"weights": "r1"` ranks with the whole `r1` table, the one the `search_ranked1` arm serves, instead of the default tool set's current table; the answer's `rank.version` is then `r1`. It combines with `score` (the variant is taken over `r1`: `{"weights": "r1", "score": "bm25"}` is BM25 alone with `r1`'s fixed statistics) and with `profile` (under `r1` the two profiles order identically). It is how that tooling pools `r1` with the default tool set's paging.
- `"weights": "r2"` names the current table: today it ranks exactly as a request without `weights`, and the answer differs only in `rank.eval`. It pins the version: once a newer table is current, it still ranks with `r2` (or is refused if the server no longer has it), while a request without `weights` follows the current table. A cursor from a pinned request resumes only the pinned request, and an unpinned cursor only the unpinned one. Any other name is refused as an unknown variant.
- The answer is ranked (`order: "rank"` is needed, explicitly or through `default_order`), exact as any ranked answer, and names the variant in `rank.eval` beside `rank.profile` and `rank.version`. A cursor from a variant answer resumes that variant only.

With it off (the default), on every evaluation arm (the server then refuses to start), in the web UI and in `explain_query`, `rank_eval` is refused exactly as any unknown argument is. It is never listed in a tool schema or the instructions, so agents are not told about it; it is an operator's switch for a measuring session, and the server's `check-config` prints a notice while it is on. The standalone server's flag is `--rank-eval-variants true`.

---

## 4. Identity

Every request carries `Authorization: Bearer <token>`. The token becomes a **principal** (a caller id); the principal's **links** say which host account it is on each host; the host's permissions for that account decide what it sees. One authentication mode applies per process; there is no fallback between modes. **Every authentication failure is the same 401**, whatever the reason: the reason goes to the log and metrics only.

### 4.1 Static tokens (development and small teams)

`[auth] mode = "static"` with a token file of BLAKE3 hashes (§2.1). Tokens never expire; revoke one by deleting its line and restarting. Static tokens are refused on a non-loopback listener unless `allow_dev_tokens_on_network` is set **and** the listener uses `transport = "tls"` or `"tls_proxy"` (§1.3, §4.3): they are bearer secrets without expiry and must never cross a network in clear. TLS protects them on the wire; it does not make them expire.

#### 4.1.1 Enrolled principals (a team evaluation without SSO)

With `[auth] enrollment_key` and `trial_ends` set (reference config), the operator enrolls each evaluator from the command line instead of editing the token file. `quickstart.sh up --team` (§1.0) sets both up; there, `quickstart.sh principal add|lookup|list|rotate|extend|revoke …` runs the same commands in the daemon container (with `--config` filled in). The commands' log lines (`principal_enrolled`, `host_lookup`, …) come on stderr after their own text, never between a question and its answer. Under systemd, run them as the service user while the service runs, since they read the config's secrets: prefix `runuser -u lanternfish --`.

```sh
lanternfish-daemon principal add --config /etc/lanternfish/lanternfish.toml jane --gitlab-login jdoe
lanternfish-daemon principal lookup --config /etc/lanternfish/lanternfish.toml bbc --workspace acme --filter sam
lanternfish-daemon principal add --config /etc/lanternfish/lanternfish.toml sam --link 'bbc={uuid printed by lookup}'
lanternfish-daemon principal list --config /etc/lanternfish/lanternfish.toml
lanternfish-daemon principal rotate --config /etc/lanternfish/lanternfish.toml jane
lanternfish-daemon principal revoke --config /etc/lanternfish/lanternfish.toml jane
```

- `add` prints one line on stdout, once, and keeps only a keyed hash of the token in it. The principal is `eval:jane`, and its link is an operator link like a `[[principal]]` one. An account the store already links, by config, by another enrolled principal or by an IdP link, is refused.
- **The host check.** `add` first checks everything it can locally (the name, `--until`, the store and its enrollment key id, the certificate), then asks the host, through the host's sync identity, what each account is, and asks you on stderr:

  ```
  host gitlab: account 17, a user account
    login:        "jdoe"
    display name: Jane Doe
  Link eval:jane to it? [y/N]
  ```

  The login is always on its own `login:` line, before the display name; host text cannot add a line or a line break. Host text is cut to 64 characters and escaped: quotes, backslashes, controls, any character outside ASCII that is not a letter or a digit (Unicode quotation marks included) and the modifier letters that look like quotes (`ʺ`, `ˮ`, …) are shown as `\u{…}` escapes. Compare the **`login:` line**, not the display name: a display name is set by its owner and can imitate anyone. An organisation, team or bot account is refused. A failed check says why by class (DNS, TLS, connect, timeout, a 5xx, the host refusing the sync identity) and never prints the host's own text; a declined or unanswered question ends its line, and nothing is written. `--login <host>=<login>` (and `--gitlab-login <login>` with one GitLab host) asks the host for the login's id and stores only the id. `--yes` skips the question but not the host's answer, which is still printed; with a login it needs `--expect-id <id>`, the id you expect the login to resolve to, so a mistyped login cannot link a colleague silently. A declined question or a failed check writes nothing.
- **Bitbucket Cloud** has no login lookup: `principal lookup bbc --workspace <W> [--filter <text>]` lists the workspace's members (uuid, nickname, display name) through the perms identity, reading at most 5 pages and showing at most 50 rows; what it did not show is said on stderr. Then `add … --link bbc=<uuid>`, which confirms by uuid. If the host's member count is larger than the rows it answered, `lookup` says so. `principal lookup <host> <login>` prints what GitLab, Gitea, Forgejo or GitHub says a login is, under an `id  login  display name` header, and the `--link` that links it. `lookup` writes nothing and needs only the host's sync identity, so it also works in OIDC mode (for a config `[[principal]] links` entry). An unknown host is refused with the list of the config's hosts.
- **`--no-host-check`** links by id without asking the host, for hosts this build cannot ask (Gerrit, Azure DevOps, Bitbucket Data Center) or that the CLI cannot reach. It is loud: a warning, an `unchecked` audit row and `unchecked` in `list`. Compare the account id with the host yourself. It cannot be combined with a login.
- **The member bundle.** With in-process TLS (`serve.transport = "tls"`, `[serve.tls]`) and an `https://` `serve.ui.public_url`, that line is `lfrg setup 'lfe1:<host>:<port>:sha256/<pin>:lfe_…'`: the host and port of `public_url`, the SHA-256 of `cert_file`'s leaf certificate, and the token. The member runs `lfrg setup -` and pastes the whole line (`lfrg setup -` accepts the bundle alone or the printed `lfrg setup '…'` line); lfrg checks the pin (and refuses a CA certificate or a name the bundle does not give), saves the pin, a `0600` token file and `client.toml`, and checks `GET /v1/whoami`. The agent line is then `claude mcp add lanternfish -- "$(command -v lfrg)" mcp`. Without in-process TLS (loopback, or `tls_proxy`) there is no pin to give: the line is the raw token (`lfe_…`), with a note on stderr, and the member configures lfrg by hand (`server`, `token_file`, and `ca_file` for a private CA). A certificate that cannot be read refuses `add` before anything is written.
- **What the member sees** (lfrg):
  - `lfrg setup -` prompts on a terminal, skips blank lines before the paste, and says what is wrong with a refused line without repeating it (only the token pasted, the quotes missing, a shell prompt in front). A connection or certificate refusal says what to try next and that nothing was saved.
  - `lfrg whoami` prints the principal (`eval:jane`), its expiry and the server. Searches with an enrolled token end their footer with ` · as eval:jane, expires 2027-01-11`, and warn on stderr when 3 days or less are left. The date is the last day the token works, as `principal list` prints it; `setup` and `whoami` also give the instant access ends (`2027-01-12T00:00:00Z` for that date).
  - A revoked or expired token gets one message in searches, `lfrg mcp` and `whoami`: the access was revoked or has expired, ask the operator for a new line. Answer with `principal rotate` (or `extend`); `lfrg login` is not for enrolled members.
  - The web UI's sign-in form takes the same line (or only its `lfe_…` token); only the token is used.
  - On a Mac, `lfrg open` opens the web page in the browser, signed in with lfrg's own pinned connection and token: no certificate warning and no token to paste. The browser gets neither the token nor the server's session, and other users of the computer cannot use its address. It keeps running until Ctrl-C or a sign-out in the page. It does not work over SSH, on Linux, or for servers that sign in through an identity provider: open the server's address there.
- The bundle is a secret and is not kept: a lost one means `rotate`, which prints a new one. After the certificate changes, members re-pin with `lfrg setup --repin sha256/…`; the token stays.
- Never set `NODE_TLS_REJECT_UNAUTHORIZED=0`, and never point `NODE_EXTRA_CA_CERTS` or `SSL_CERT_FILE` at a self-signed server certificate: that would trust it for every connection the agent makes. `lfrg mcp` holds the pin for this server only.
- `revoke` and `rotate` apply at the next request in every running process, with no restart. `rotate` keeps the id and its links and ends the old token. `extend jane --until <date>` (or `--all`) keeps the token, never past 90 days from its issue.
- **Shortening.** A date earlier than a principal's current expiry is refused, and nothing changes, unless you pass `--shorten`. So is a later date that a cap brings below the current expiry (`auth.trial_ends` moved earlier, or the 90-day token life): the refusal names the cap, the date you typed and the capped date. `extend jane --until <date> --shorten` moves the expiry earlier, and a date already past ends the access at the next request (the principal shows `expired`; a later `extend` can bring it back). After a suspected leak, `revoke` (final) or `rotate` (a new token) end the leaked token at once; `--shorten` only limits it.
- Every token expires at the earlier of `--until` and `trial_ends`; three days before, `list` shows `expiring`, the commands warn and the daemon logs `trial_ending` once a day.
- Names are never reused, even after `revoke`. A config link to the same account supersedes the enrolled one for good.
- **The key.** Keep `enrollment_key` outside `data_dir` and out of store backups: with it, a store writer could mint tokens. Its id is pinned in the store, so a daemon or CLI with another key refuses enrolled tokens and writes (`enrollment_key_mismatch`). To replace it, run `lanternfish-daemon rotate-enrollment-key --config …`: every enrolled principal is suspended until `principal rotate` issues a new token. Under systemd it does not work: it needs the service stopped, and then the credential copy of the key, which it reads and replaces, is gone. With `mode = "oidc"` enrolled principals are inert, and the first sync drops their links.

### 4.2 Service principals

A principal with `kind = "service"` is a non-human caller (a CI bot). It is linked and granted exactly like a user; the kind only labels it in logs.

### 4.3 OIDC

`[auth] mode = "oidc"` accepts **access tokens** (JWTs) issued by your IdP.

```toml
data_dir = "/var/lib/lanternfish"

[serve]
listen = "127.0.0.1:18765"

[ops]
listen = "127.0.0.1:18766"
token = "file:/etc/lanternfish/secrets/ops.token"

[auth]
mode = "oidc"

[auth.oidc]
issuer = "https://idp.example.test/realms/eng"
audience = "lanternfish"
principal_prefix = "oidc:"
require_claims = { groups = { contains = "code-search" } }
link_claims = { gitea = { claim = "gitea_uid" } }

[[host]]
id = "gitea"
kind = "gitea"
base_url = "https://gitea.example.test"

[host.sync_identity]
cred_kind = "token"
secret = "file:/etc/lanternfish/secrets/gitea.token"
scopes = ["all"]

[[principal]]
id = "oidc:3f1c9a52-7d0e-4c1b-9a51-6d2f0e8b4c21"
display = "ci-bot"
kind = "service"
links = { gitea = { id = "42" } }
```

**How a token is checked** (each failure is the uniform 401):
- signature: **RS256 or ES256 only**, with a key from the IdP's published key set, chosen by the token's `kid`. Keys named inside the token (`jku`, `x5u`, `jwk`, `x5c`) are ignored; tokens with `crit` are refused;
- `iss` must equal `issuer` byte for byte (a trailing slash matters);
- `aud` must contain `audience`; with `azp_allowlist`, `azp` must be in it;
- `exp` is required; `exp`, `nbf` and `iat` are checked with `leeway_s` (60 s) of clock skew;
- each `require_claims` entry must hold. It is the tenant-wide gate: without it, every account of the IdP can authenticate (unlinked principals still see no private code, but they see public repositories, the profile signal and `whoami`). If `groups` is not in the access token, configure the claim in the IdP (a groups mapper, or another claim) and require that; never delete the line to make sign-in work;
- the principal is `principal_prefix` + the `principal_claim` (default `sub`).

**`principal_claim` must be an immutable, never-reassigned subject.** The principal id keys every `[[principal]]` operator link and `[[grant]]`, so whoever can make their token carry `alice` reads everything Alice can. `check-config` refuses `email`, `preferred_username`, `name` and the other user-editable profile claims, Entra's renamable `upn` / `unique_name`, and `login`. A readable `[[principal]] id` is not worth the risk: put the person's name in a TOML comment instead.

Use the provider's immutable user id:

| Provider | `principal_claim` | Notes |
|---|---|---|
| Keycloak | `sub` (default) | The user's UUID, the same for every client. Verified live. |
| Dex | `sub` (default) | Opaque: the base64url of the connector's user id and the connector id. Moving a user to another connector changes it, and with it every grant and link. Verified live. |
| Okta (custom authorization server) | **`uid`** | The Okta user id (`00u…`). The access token's `sub` is the **login**, which administrators can rename and give to someone else. Verified live. |
| Microsoft Entra ID | `oid` | The object id. Entra's `sub` is pairwise per client application, and `upn` is renamable. From Microsoft's documentation, not verified here. |
| Google | `sub` | A numeric id, never reused (`email` is not). From Google's documentation, not verified here. |

**A token whose principal value looks like a reusable login is refused**, on agent calls and UI sign-ins alike, with the same 401 or "Sign-in did not complete" page as any other refusal. "Looks like a login" means: the value contains `@`; or it equals the token's `email`, `preferred_username`, `upn`, `unique_name` or `login` claim, ignoring case; or the token has Okta's access-token shape (`uid` and `cid` both present) while `principal_claim = "sub"`. The rule runs after every other check, so only a token your provider signed can trigger it. You see `lf_auth_failures_total{reason="reusable_login"}`, `lf_oidc_reusable_login_total{cause}`, and an `oidc_principal_looks_like_login` warning at most once a minute per cause. The warning names the claim, the cause, which of `uid`, `oid` and `sub` the token carries, and the fix. It never contains the value: that is a refused person's login, and you do not need it to act. The rule is a backstop, not the defence. A login without `@` that equals no other claim in the token (a bare username in `sub`) is not detected: pick the immutable claim from the table.
- **False positives.** Some providers issue permanent ids that contain `@`: for example workload or service-account ids, or a CI system's `sub` that embeds a branch name. If your provider documents the claim as immutable and never reassigned, set `principal_claim_is_stable = "<the claim>"`. `check-config` then warns, every time, that a renamed or reused value inherits everything granted to it. The override does not cover Okta's access-token shape (`uid` and `cid` present with `principal_claim = "sub"`): that `sub` is the login, the immutable `uid` is always beside it, and such tokens stay refused (the `check-config` Okta-domain warning stays too).
- **Moving to the immutable claim.** Change `principal_claim`, then rename every `[[principal]] id` (and the `[[grant]]` entries naming it) to `<prefix><immutable id>`. Grants and operator links are rebuilt from the config at the next reconcile, so the old `oidc:<login>` rows go then. IdP-written links of the old principals are never refreshed (no token yields that principal any more) and expire `idp_link_ttl_s` after their token's `exp`. Until you rename them, the old principals match nobody: people see less, never more. `check-config` warns when a `[[principal]] id` contains `@`.

**`audience` is the lanternfish API, not the agent's client id.** Configure an API (resource) in the IdP whose identifier goes into access tokens' `aud`. If `audience` equals the agent's OAuth client id, you are probably accepting ID tokens; `check-config` warns when `audience` equals an `azp_allowlist` entry, and when `azp_allowlist` is empty and `audience` is `account` (Keycloak puts it in every access token of the realm), `api://default` (Okta's default authorization server puts it in every access token it mints) or equals `serve.ui.oidc.client_id`. The audience must be unique to lanternfish, such as the MCP URL: with a shared audience, a token another application received for the same user can be replayed here.

**`principal_prefix` is required**, and every `[[principal]] id` in OIDC mode must start with it. An IdP subject can then never collide with a configured principal.

**The key set.**
- Fetched over https from `jwks_uri`, or from the issuer's discovery document (`{issuer}/.well-known/openid-configuration`, whose `issuer` must match exactly). It must be on the issuer's origin unless `jwks_cross_origin = true`. Redirects are refused. A private CA goes in `ca_file` (then only that CA is trusted).
- Refreshed every `jwks_refresh_max_s` (1 h) at most, and early, at most once per `jwks_min_refresh_interval_s` (60 s) for the whole process, when a token names an unknown `kid` (key rotation). The request with the unknown `kid`, and any other one arriving while that refetch runs, waits for it (at most 3 s, holding no thread) and is checked once more. When no refetch can run (within the interval), the request is refused at once, and a retry after the next refetch succeeds.
- **The window after a rotation.** Sign-ins and agent calls with the new key may fail for up to `jwks_min_refresh_interval_s` after a rotation: every attempt fails, not only the first, until the interval since the last early refetch has passed. The interval is per process and is started by any unknown-`kid` token, authenticated or not. So an unauthenticated caller can cause that window, by sending a random `kid` just before a rotation, but cannot extend it: the next token with an unknown `kid` after the interval (theirs or anyone's) refetches and brings the new key in. Lowering `jwks_min_refresh_interval_s` shortens the window but allows that many more key-set fetches to the IdP from unauthenticated traffic (one per interval at most). Raising it does the opposite. The scheduled refresh (`jwks_refresh_max_s`, or the IdP's `max-age`) picks up the key regardless.
- **Fail closed.** Before the first successful fetch, and when the last successful fetch is older than `jwks_max_stale_s` (24 h), **every token is refused** and `/readyz` reports `never_fetched` or `stale`. The daemon keeps running and recovers by itself when the IdP is reachable again.

**Where the query listener can listen (every auth mode, `G1`).** `[serve] transport` decides:
- `"loopback"` (default): plaintext on a loopback `listen` only.
- `"tls"`: the daemon terminates TLS itself (`[serve.tls]`, TLS 1.3, rustls), on any address. Agents need to trust the certificate's CA. Replacing the certificate needs a restart. Set `allowed_hosts` to the name agents use, or every route but `/healthz` refuses their `Host` header.
- `"tls_proxy"`: a reverse proxy on the same host (systemd) or in the same network namespace (a pod sidecar, or `docker run --network container:lanternfish`) terminates TLS and forwards to a loopback or private `listen`. Write which proxy in `trusted_proxy_note`; the daemon cannot check what is in front of it, so that note is the whole guarantee. With `[serve.tls] client_ca_file`, the daemon can instead require the proxy's client certificate (mTLS) on `transport = "tls"`.

Proxy checklist:
- TLS 1.2 or 1.3 with a certificate your agents trust; no plaintext listener except a redirect;
- **the `Host` header.** Every route of the query listener (`/v1/tools/…`, `/v1/identity`, `/api/search`, `/mcp`, the UI's pages and any unknown path) accepts only `localhost`, `127.0.0.1`, `::1`, the names in `[serve] allowed_hosts` and, with the UI on, `public_url`'s authority (DNS-rebinding protection). Any other `Host` gets `403 {"error":{"code":"forbidden_host"}}` before the token is read, the same answer on every route. Only `/healthz` and the RFC 9728 metadata document answer any `Host`, so probes can reach them by IP. Without the web UI, list your public name in `allowed_hosts` and pass `Host` through unchanged: this is the preferred setup. Setting the upstream `Host` to `127.0.0.1` instead (nginx `proxy_set_header Host 127.0.0.1;`, Caddy `header_up Host 127.0.0.1`) also works, but it turns this check off for proxied traffic: every request the proxy forwards then carries an allowed `Host`, so a page on a name rebound to the proxy is no longer refused. **With the web UI on, pass `Host` through unchanged** (§4.5): the daemon accepts the UI's public authority on every route. `check-config` warns when `transport` is `tls` or `tls_proxy`, `allowed_hosts` is empty and the UI is off, and prints the line to add;
- pass `Authorization` through unchanged; do not log it;
- with `auth.oidc.resource` set, forward exactly its metadata path, `/.well-known/oauth-protected-resource<path of resource>` (for `https://search.example.test/mcp`, `/.well-known/oauth-protected-resource/mcp`), to the daemon unchanged (MCP clients fetch the metadata there, unauthenticated). Do not forward the whole `/.well-known/oauth-protected-resource` prefix when the origin hosts other protected resources: their metadata paths would reach lanternfish, which serves nothing there;
- do not cache responses;
- keep the request body limit at or above 64 KiB and the read timeout above a minute (exhaustive searches run in the batch class).

**IdP setup.**
- **Keycloak:** create a client scope with an *Audience* mapper adding `lanternfish` to access tokens, and attach it to the agents' clients. Map the link claim from a user attribute that the user profile marks as editable by admins only (with unmanaged attributes disabled). Put the link-claim mapper on every client whose tokens reach lanternfish, the UI's client included: the newest token wins, so a client whose tokens lack the claim unlinks the user at each sign-in or refresh, and the next agent token links them again. Their answers then alternate between their grants and "not linked to an account on this host". `principal_claim = "sub"`.
- **Dex:** Dex has no audience mapper. Register a client whose id is the `audience` (for example `lanternfish`, never used to sign in) and list the agents' and the UI's clients in its `trustedPeers`. The clients then request `openid audience:server:client_id:lanternfish`, and their tokens carry `aud: ["lanternfish", "<client>"]` and `azp: "<client>"`. **Set `azp_allowlist`**: a token minted by the audience client itself carries no `azp` and is otherwise accepted. Dex's access tokens are ID-token-shaped, and an ID token that carries the audience was accepted too; `require_at_jwt` cannot be used. `principal_claim = "sub"` (Dex's `sub` is the same for every client). It is not a user id, though: it is the unpadded base64url of a protobuf of the connector's user id and the connector id. Read it from the UI header after a first sign-in (`oidc:<sub>`) or from a token. Changing a user's connector (for example the password DB to LDAP) changes it, and with it every grant and link. Dex can add no administrator-controlled custom claim, so use operator links, not `link_claims`. Dex's documented default token lifetime is 24 h (`expiry.idTokens`, which covers access tokens): shorten it, because a removed user keeps access that long.
- **Microsoft Entra ID:** register an app that exposes an API; its Application ID URI (`api://…`) is the `audience`. Request v2 access tokens (`accessTokenAcceptedVersion = 2`), whose `iss` is `https://login.microsoftonline.com/<tenant>/v2.0`. Map the link claim from a directory extension attribute; for Azure DevOps Server, the on-premises SID. `lfrg`'s `client.toml` needs `scope = "api://…/<scope>"` (one string, not a list): without it `lfrg login` asks for `openid` alone, and the token is not for this audience.
- **Okta:** use a custom authorization server (not the org server), **`principal_claim = "uid"`** (Okta's access-token `sub` is the login), and add an `azp` claim if you set `azp_allowlist`. See §4.6.
- **Clock.** Keep the daemon host on NTP. A skew beyond `leeway_s` refuses every token as `expired` or `not_yet_valid`.

**MCP clients that discover the IdP themselves (`resource`).** MCP clients that follow the MCP authorization specification start from the 401: its `WWW-Authenticate` header names a protected resource metadata document (RFC 9728), and that document names the authorization server. lanternfish publishes it only when you set `resource` to the URL agents use for MCP:

```toml
data_dir = "/var/lib/lanternfish"

[serve]
listen = "127.0.0.1:18765"

[auth]
mode = "oidc"

[auth.oidc]
issuer = "https://idp.example.test/realms/eng"
audience = "lanternfish"
resource = "https://search.example.test/mcp"
principal_prefix = "oidc:"
```

- The query listener then answers `GET /.well-known/oauth-protected-resource/mcp` without a token, with `{"authorization_servers":["<issuer>"],"resource":"<resource>"}`, and every 401 carries `WWW-Authenticate: Bearer resource_metadata="https://search.example.test/.well-known/oauth-protected-resource/mcp"`. Both come from the config alone, so they are the same for every caller and need `resource` to be the public name, not the address the daemon listens on. `check-config` checks only the form of `resource` (an `https://` URL with a valid host name or address); it cannot tell a stale or mistyped host, so check that the name is yours: every 401 sends MCP clients there.
- Only the RFC 9728 path-inserted location is served. The root `/.well-known/oauth-protected-resource` is the metadata location of the bare origin (`https://search.example.test`), a different resource, so it answers as any unknown path unless `resource` itself has no path.
- lanternfish stays a resource server. It does not register clients and mints no token: the agent's MCP client needs a client at your IdP (pre-registered, or whatever registration your IdP offers) and gets its token there.
- **The audience still decides.** A spec-following client asks the IdP for a token for `resource` (the RFC 8707 `resource` parameter). The token is accepted only if its `aud` contains `audience`, as always. If your IdP puts the requested resource URL into `aud`, set `audience` to the same URL; if it ignores the parameter (Entra, for example, issues its `api://…` audience), configure it so that the agents' tokens carry `audience` anyway. A token for another resource is refused like any other bad token.
- Behind a proxy, forward the well-known paths (proxy checklist above). Without `resource`, nothing is published and the challenge is plain `Bearer`; agents then need their token configured by hand, as before. Static-token mode never publishes a document.
- **CORS.** The document, and only the document, answers browser clients: `GET` (and `HEAD`) carry `Access-Control-Allow-Origin: *`, and an `OPTIONS` preflight gets 204 with methods `GET, HEAD, OPTIONS`, headers `Authorization, Content-Type, MCP-Protocol-Version` and a 24 h max age. No credentials are allowed (`Access-Control-Allow-Credentials` is never sent), the document is public and fixed, and no other route sends CORS headers. If a proxy in front adds its own CORS headers, check they do not duplicate these. `scopes_supported` is not published.
- **`check-config` warnings.** `resource` is optional, but `check-config` warns (it does not refuse) when OIDC is on without it, when it differs from `audience`, and when its host differs from the host of `serve.ui.public_url` (compared only with the web UI enabled; a separate MCP host name is legitimate, so read the warning, do not just silence it).

### 4.4 Links: which host account a principal is

A principal sees a permission-aware host's repos only through a link to an account on that host. Without one, the host's private repos are invisible and answers say `host <id>: not linked to an account on this host`.

**Operator links** are configured: `[[principal]] links = { <host id> = { id = "<stable account id>" } }`. They work in both modes.

**GitHub accounts are linked by their numeric user id**, never by login: logins are renamed and reused. Find it once with `GET /users/<login>` → `id`, checked by a person, and keep the mapping in the IdP attribute or the config. That mapping is the security boundary: whoever it names reads what that GitHub account reads. For an IdP link claim, use an attribute only IdP administrators can set (a Keycloak user attribute users cannot edit, an Entra extension attribute), filled with that id at onboarding.

**Bitbucket Cloud accounts are linked by their account uuid**, in the form the API returns it: braced and lower case, `{e0000000-0000-4000-8000-000000000003}`. Any other form (upper case, without braces, padded) is refused, in an operator link by `check-config` and in an IdP link claim per token: the caller is then not linked to that host. In Keycloak, declare the attribute (for example `bbc_uuid`) admin-only in the user profile with the pattern validator `^\{[0-9a-f]{8}-([0-9a-f]{4}-){3}[0-9a-f]{12}\}$`, and map it into access tokens only with a user-attribute mapper, on every client whose tokens reach lanternfish, the UI's included (otherwise the link flaps, §4.3 "IdP setup"); then `link_claims = { bbc = { claim = "bbc_uuid" } }`.

**IdP link claims** (OIDC only): `[auth.oidc.link_claims] <host id> = { claim = "<claim>" }`. The token's claim carries the caller's stable account id on that host.
- **The claim must be one only IdP administrators can set.** Whoever can edit it can claim another person's host account and read what that account reads. `check-config` refuses the standard user-editable claims (`email`, `preferred_username`, `name` and the other profile claims), but it cannot see whether a custom claim is editable: that is yours to ensure in the IdP.
- A link is written in the background after the token is accepted, usually within a second or two. Until it is written, the host grants that caller nothing (fail closed): the first request of a new caller may see less, and the next one sees it all. Meanwhile, for up to 15 seconds after a token first names the account, answers say `host <id>: linking to an account on this host` and to retry later. If the link is refused (`idp_link_conflict`), the words are the same during those seconds and `not linked to an account on this host` after them.
- **If the claim changes or disappears from a newer token, the host is unlinked on that very request.** An older token cannot restore it, after a restart either: the store keeps, per caller and host, the `iat` of the newest token applied, and refuses older ones (`idp_link_older_token` in the log).
- **Tokens are ordered by `iat`.** With `link_claims` configured, **a token without `iat` is refused** (`lf_auth_failures_total{reason="claims"}`): RFC 9068 access tokens and OIDC ID tokens always carry it, so a conformant IdP is unaffected. Two tokens with the same `iat` naming different accounts unlink the host until the next token (a later `iat`, at the next refresh); it is never permanent.
- **An operator link wins.** If an account is operator-linked to another principal, the IdP claim is refused (`idp_link_conflict` in the log, `lf_oidc_link_conflicts_total`). An account claimed by a live IdP link of one principal is not handed to another principal until that link expires or the operator releases it. **One account per principal per host:** a principal with an operator link on a host keeps that account only. Its claim to another account there is refused (`idp_link_conflict` with `with = operator_host`), and an IdP link it already had there is dropped when the config adds the operator link. A changed claim replaces the old IdP link; it never adds to it.
- An IdP link expires `idp_link_ttl_s` (24 h) after its token's `exp`, unless refreshed by a newer token.
- After a restart, IdP links count again only once each caller's next token is seen.

**When the IdP changes a subject.** Verify the original principal id (including its original prefix), the configured host id, and the stable account id on that host. A local operator with access to the deployment config and its referenced files, and write access to the daemon's data directory, can permanently retire this exact IdP mapping while all roles run:

```sh
runuser -u lanternfish -- lanternfish-daemon remove-idp-link --config /etc/lanternfish/lanternfish.toml \
  --principal oidc:old-subject --host gitlab --account 17
```

Every successful invocation records the retirement, even when the link does not currently exist. The JSON result and the structured stderr event `operator_idp_link_removal` report `retired: true` and whether a live row was removed (`removed`). Capture stderr in the operator log. The event omits principal, account, claims and credentials. Repeating the command preserves the replacement principal's link. Only removal of an IdP link advances the ACL epoch. Configured operator links and account-level permission evidence remain independently administered.

The old principal can no longer claim this account through the IdP, including with a queued, replayed or newly issued token. Its other host accounts follow normal link processing. The replacement principal can present its valid token with the correct account claim immediately, including a token that previously encountered the old link. The usual background link write and user-round timing apply. No role needs a restart.

**Recovery.** Store backups include retirements. The local `restore` command also carries forward retirements from the store it replaces. If that store was lost, or a backup was manually copied over it, a backup predating a retirement cannot supply it. Keep a protected operator record of retired tuples. After the configured `restore` (or with no usable backup, §7), start with the sync role alone (`roles = ["sync"]`, §1.4): the command refuses a restored or missing store until a role has started on it. Repeat the command for retirements made since the surviving backup, even when restore has already cleared the old links, then put the serve role back.

### 4.5 The web UI

`[serve.ui] enabled = true` serves a browser UI on the query listener: a search page, a file view with line links and a ref switcher, commit-pinned permalinks, and sign-in. Every page calls the same tools as the API as the signed-in principal, so what a person sees in the browser is exactly what their agent sees with the same identity. It is **off by default** and has no admin screens. Reference: `[serve.ui]` and `[serve.ui.oidc]` in `reference-config.md`.

**Static mode** (development, small teams): sign in by pasting a static token into the form. `public_url` may be `http://127.0.0.1:<port>` on loopback; anything reachable from another machine must be https behind a proxy. For a quick look at the UI without a daemon, `scripts/ui-dev.sh` builds the fixture corpus and starts `lanternfish-server serve --ui`.

**Pages added in v4.** "Find file" (`/find`, or the `t` key) finds files by name or path glob. "How this query is read" (`/explain`, linked from every search) shows how a query was parsed, which refs it will search and its work estimate. Every page that made a tool call has a "Tool call" block with the exact arguments, to copy into an agent or a script; the file view also gives a citation pinned to the commit shown. Each is the same tool call an agent makes, as the signed-in person. No `Server-Timing` header is sent: the code measures it, but it stays off until its timing exposure is decided (threat model U22).

**Ranked order on the search page** (§3.5). A search with no order in its address uses the server's default order: `default_order` on the `default` arm with no `--backend` (so with `default_order = "rank"` every search from the box is ranked there), canonical on the frozen arms and with a `--backend`, and ranked on `search_ranked1`. Repo counts (`select:repo`) are always canonical; an order in their address is kept there and not sent. The page always says which order its answer is in, taken from the answer, not from the address. The completeness panel reads "best k files, ranked (strict, weights r2)" or "ranked (open, weights r2)", the answer's profile and weight table, or "not the exact best k, ranked (…): a larger k can change these" when the answer is not exact. A canonical answer reads "first k files in canonical order". Under `[serve.rank] profile = "auto"`, the strict/open label on ranked pages (and the same bit in API answers) can change when a repository the reader cannot see becomes searchable. Set `profile = "strict"` to remove this signal. Next to "Context lines", "Order: canonical · ranked" marks the answer's order and links to the other one, starting again from the first page with the same k. That link appears only where the server serves ranked order to the page (`[serve.rank] enabled`, no `--backend`). The search box at the top never carries an order: a new search starts in the server's default. No score is shown, and the per-file category is not shown: it is an input to the ranking, shown through the order, and a label would read as a verdict on the file. On a server started with a non-default `--budget-profile`, every panel adds a line "budget: eval" or "budget: parity". The query help page names the order as a fact, "ranked (strict profile, weights r2)" or "canonical", and under ranked order a "Weights" fact with the score bound (`d_max`) and every constant of the weight table (where the table reads the open corpus, "avgdl 200 (strict; open uses the corpus's own)": the constant orders `strict` only); its terms table has a "grams" column on the index backend.

**OIDC mode** signs people in with the authorization-code flow and PKCE against the `[auth.oidc]` issuer:

```toml
data_dir = "/var/lib/lanternfish"

[serve]
listen = "127.0.0.1:18765"

[serve.ui]
enabled = true
public_url = "https://search.example.test"

[serve.ui.oidc]
client_id = "lanternfish-ui"
client_secret = "file:/etc/lanternfish/secrets/ui-client.secret"
scopes = ["profile", "api://lanternfish/search"]
pkce_s256_confirmed = true   # Entra's discovery does not list S256

[auth]
mode = "oidc"

[auth.oidc]
issuer = "https://login.microsoftonline.com/00000000-0000-0000-0000-000000000000/v2.0"
audience = "api://lanternfish"
principal_claim = "oid"
principal_prefix = "oidc:"

[[host]]
id = "gitea"
kind = "gitea"
base_url = "https://gitea.example.test"

[host.sync_identity]
cred_kind = "token"
secret = "file:/etc/lanternfish/secrets/gitea.token"
scopes = ["all"]
```

**How it works, and what follows from it.**
- The browser holds only an opaque session cookie (`__Host-lf_session`: `Secure`, `HttpOnly`, `SameSite=Lax`). The session holds the provider's **access token**, and every page request authenticates that token exactly as a bearer call. A session therefore ends when its token expires, when the IdP withdraws the signing key, or when the key set goes stale; the next page goes back through the IdP (silently while the IdP session lives). No refresh token is kept.
- **The audience requirement is the agents' requirement.** The UI's access token must carry `aud` = `auth.oidc.audience`, and with a non-empty `azp_allowlist` the UI's `client_id` must be listed (`check-config` refuses the config otherwise). An ID token or an opaque access token fails sign-in.
- **The principal comes only from the access token**, through the same `principal_claim` and `principal_prefix` as agents. The ID token never names it.
- **ID tokens: with `openid` in `scopes` only, and for sign-out only**. Without `openid`, no ID token is requested and any returned one is dropped unparsed; some IdPs refuse a request without it (Dex: `error=invalid_scope`, logged as `ui_login_failed outcome=idp_error detail=invalid_scope`). **With `openid`** (recommended where the IdP has an `end_session_endpoint`):
  - every sign-in sends a `nonce`, and the token response must carry an ID token. It is checked after the access token: signature (same key set), `iss`, `aud` = the UI's `client_id`, `azp`, `exp`, `iat`, the `nonce`, a non-empty `sub` (OpenID Connect requires it), and the subject where both tokens name it comparably (the same claim in both, or Okta's ID-token `sub` against the access token's `uid`). A failure is the usual "Sign-in did not complete" page with `outcome="id_token"` and a `detail` (`missing`, `size`, `signature`, `claims`, `nonce`, `subject`, `auth_time`);
  - after a sign-out, the next sign-in's ID token must show a fresh sign-in (below);
  - the ID token is kept **in memory, with the session**, only to send as `id_token_hint` when the person signs out of the IdP. It is never written to disk, logged or put in a cookie, URL or header; it goes when the session goes. It is not kept when the IdP has no `end_session_endpoint`, nor when its `aud` contains `auth.oidc.audience` (an IdP that puts the lanternfish audience into ID tokens, such as Dex with the cross-client audience scope), whatever its times: it is, or may become, a lanternfish credential, and the sign-out form would put it in a page (`ui_id_token_not_kept`, `lf_ui_id_token_not_kept_total`). It is at most 16 KiB; a larger one refuses the sign-in.
- **PKCE `S256` is required.** The discovery document must list `S256` in `code_challenge_methods_supported`, or you set `pkce_s256_confirmed = true` after checking that the client requires it. Without either, sign-in is not started: the page says sign-in is unavailable and the log has `ui_login_pkce_unconfirmed`.
- **Sign-out is local** (the IdP session stays). After a sign-out, the next sign-in from that browser (including one started by the Back button) sends `prompt=login`, so the IdP asks for the password again; a completed sign-in ends that, and it lapses after 24 hours. Keycloak 26.5.2 (checked live 2026-12-03) and Okta (2026-12-04, §4.6) honour it with or without `openid`; Entra and others are unverified.
  - **With `openid`, lanternfish checks it**, and not only in the browser that signed out: lanternfish also remembers, in memory for 24 hours, **who** signed out and when. Any sign-in by that principal, from any browser (one whose cookies were cleared, another person at the same shared computer), must then carry an ID token whose `auth_time` is no earlier than the later of the sign-out and, after a `prompt=login`, the sign-in's start, less `auth.oidc.leeway_s`. An older one means the IdP signed the person in silently: the sign-in is refused (`detail=auth_time`, `lf_ui_reprompt_total{result="refused"}`, and a `ui_login_reprompt_refused` warning with the gap in seconds). A refusal for this reason marks the browser (unless it already is), so "Try again" sends `prompt=login`; retries never renew the mark. A fresh, verified sign-in clears the record; it also lapses after 24 hours and on a restart. Other principals are not affected.
  - **What remains.** An ID token **without** `auth_time` is accepted and counted as `unverified`, with a `ui_login_reprompt_unverified` warning at most every 10 minutes: lanternfish does not lock out an IdP that cannot send it, so such an IdP can still sign the next person in silently. Without `openid` nothing can be checked (also `unverified`). A restart forgets every sign-out (and every session). At most 100,000 principals' sign-outs are remembered; past that the oldest is forgotten, and that principal is protected by the browser's marker alone.
  - **Clock skew and ignored prompts.** The bound uses lanternfish's clock and `auth_time` uses the IdP's. If the IdP's clock is more than `leeway_s` behind, every sign-in after a sign-out is refused for that principal until the record lapses (24 hours); `ui_login_reprompt_refused`'s `auth_time_behind_s` is then small and steady (just above `leeway_s`). If the IdP ignores `prompt=login`, it is large (the age of the IdP session). Fix the clock (or raise `auth.oidc.leeway_s`, at most 300), or fix the IdP.
  - **The IdP's sign-out.** When discovery names an `end_session_endpoint`, the signed-out page offers "Sign out of your identity provider". With a kept ID token it is a **form POST** to that endpoint with `id_token_hint`, `client_id` and `post_logout_redirect_uri=<public_url>/login?signed_out=1` (OpenID Connect RP-Initiated Logout allows POST); the hint is then in that one page's HTML and the POST body to the IdP, never in a URL. The page gets it from a single-use, 10-minute logout ticket on the server, referenced by an opaque cookie (`__Host-lf_logout`): only the browser that signed out sees it, and only once; a reload shows the plain link. Without a kept ID token it is a link with `client_id` and the same return address. Without an `end_session_endpoint`, the page says the IdP session may still be active and must be ended at the IdP. On a shared machine, tell people to use the button as well.
- **The name in the page header** is `auth.oidc.display_claim` when set (for example `preferred_username`), otherwise the principal id (`oidc:<uuid>`). It is display only.
- Endpoints come from the issuer's discovery document, or from `authorization_endpoint` / `token_endpoint` (required when `jwks_uri` is explicit). They must be https and on the issuer's origin unless `endpoints_cross_origin = true`. The token request uses `auth.oidc.ca_file`, refuses redirects and reads at most 64 KiB.

**IdP setup for the UI.**
- Register the UI as a **confidential web client** with the redirect URI exactly `<public_url>/auth/callback`, the authorization-code grant, and PKCE `S256` required. Register exactly `<public_url>/login?signed_out=1` as a **valid post-logout redirect URI** of the UI's client (Keycloak: *Valid post logout redirect URIs*, attribute `post.logout.redirect.uris`; Okta: *Sign-out redirect URIs*; Entra: as one of the app's redirect URIs, unverified here). If it is missing, the IdP refuses the sign-out link (Keycloak: 400 "Invalid redirect uri"), leaves the person on its error page and **does not sign them out of the IdP**. `check-config` cannot detect this; follow the link once after setup.
- **Microsoft Entra ID:** a web app registration with a client secret; grant it the delegated scope of the lanternfish API app (`api://…/<scope>`) and request `profile` with it (`scopes = ["profile", "api://…/<scope>"]`; Entra allows scopes of one resource per request, and `profile` is needed for the `oid` claim). **Use `principal_claim = "oid"`**: Entra's `sub` is pairwise per client application, so with `sub` one person is one principal in the UI and another through an agent (it fails closed, but they see less); `check-config` warns about `sub` with the UI on. The API app must issue **v2 access tokens** (`accessTokenAcceptedVersion = 2`) so `iss` matches `auth.oidc.issuer`. Entra's discovery document has no `code_challenge_methods_supported` (read 2026-12-02), so set `pkce_s256_confirmed = true`.
- **Keycloak:** a confidential client with *Standard flow*, the redirect URI, *Valid post logout redirect URIs* set to exactly `<public_url>/login?signed_out=1` (Keycloak's `+` shorthand does not cover it: it copies the redirect URIs, which hold only `/auth/callback`), and *PKCE method* `S256`; attach the client scope with the `lanternfish` *Audience* mapper (§4.3). Keycloak's `sub` is the user id for every client (seen with Keycloak 26.5.2: the UI and `lfrg` give the same principal); `principal_claim = "sub"` then works, and the warning can be ignored. If your Keycloak's discovery document does not list `S256`, set `pkce_s256_confirmed = true`.
- **Dex:** a static client (or one made through Dex's API) with `secret` and `redirectURIs: ["<public_url>/auth/callback"]`, listed in the audience client's `trustedPeers` (§4.3).
  - Use `scopes = ["openid", "profile", "audience:server:client_id:<audience client>"]`, and set `display_claim = "name"`: Dex's local password connector sends no `preferred_username`, so without it the header shows the opaque `sub`.
  - Dex publishes no `end_session_endpoint`, so the signed-out page has no IdP link. With the password connector, Dex keeps no login session at all, and every sign-in asks for the password.
  - Dex cannot require PKCE per client. lanternfish always sends `S256`, and discovery lists it, so nothing needs setting.
  - Dex rotates its signing key on a timer (`signer.config.keysRotationPeriod`, documented default 6 h), and on every restart with `memory` storage. A token signed by the new key makes lanternfish refetch the key set and check the token again (one wait of at most 3 s), so the first sign-in after a rotation completes. If the previous early refetch was less than `jwks_min_refresh_interval_s` (60 s) ago, every sign-in with the new key fails until that interval has passed (§4.3). Persistent storage should stop restarts from rotating the key (unverified).

**Tested identity providers** (live, in a real browser, with agent tokens from the same IdP):

| Provider | Version | Date | Result | Notes |
|---|---|---|---|---|
| Keycloak | 26.5.2 | 2026-12-03 | works | Audience mapper, `prompt=login` honoured, post-logout redirect URI must be registered. |
| Dex | v2.46.1 | 2026-12-03 | works, with the setup above | Needs `openid` and the cross-client audience scope; RS256 and ES256 both accepted; a token from a just-rotated key triggers one key-set refetch and is accepted, except that sign-ins and agent calls with the new key may fail for up to `jwks_min_refresh_interval_s` after a rotation (§4.3). |
| Okta (Identity Engine, custom authorization server) | hosted | 2026-12-04 | works, with the setup in §4.6 | `principal_claim = "uid"` (with `sub`, tokens are now refused as reusable logins); an `azp` claim for `azp_allowlist`; the org authorization server cannot be used. The IdP sign-out needs `id_token_hint`: with `openid`, lanternfish now sends it by form POST, not yet verified against Okta. |

Entra ID, Auth0 and others are documented from their specifications only, untested. The sign-in changes (reusable-login refusal, ID token for sign-out, `auth_time` check) are fixture-verified only.

**Proxy checklist for the UI** (in addition to §4.3):
- **Pass `Host` through unchanged** (nginx `proxy_set_header Host $host;`, Caddy's default). A `Host` outside the allowlist (§4.3) gets the listener's `403 forbidden_host`; an allowed name that is not `public_url`'s authority (`localhost`, another `allowed_hosts` name) gets the UI's fixed 400 on its pages (DNS-rebinding protection for the cookie routes). The one exception is a loopback `public_url`: there a `GET` or `HEAD` of a page with `Host: localhost` on the same port is redirected (`302`) to the same path and query on `public_url`, without reading or setting a cookie. The API routes and `/mcp` accept that authority as well, so one proxy rule serves both.
- Serve `public_url` over https only; do not strip `Set-Cookie`, `Content-Security-Policy` or `Cache-Control: no-store`; do not cache pages.
- **Rate-limit `GET /login` and `GET /auth/callback`** per client address. Pending sign-ins are capped (10,000, oldest evicted), so a flood cannot exhaust memory but can make real sign-ins fail while it lasts. Code exchanges are capped too (`serve.ui.oidc.max_concurrent_exchanges`, 16): while the IdP is slow, a flood of callbacks holds at most that many token requests (each up to 10 s), and callbacks past it fail at once with `outcome="exchange"`. So agents' tool calls are not stalled, but real sign-ins can fail while the flood and the slow IdP last.
- **Treat the proxy's access log like query data.** UI URLs carry queries, repo names and paths (they are permalinks). Do not log `Cookie`.
- The daemon reads no `X-Forwarded-*` header; nothing needs to be set for it.

### 4.6 Okta (verified live)

Verified on 2026-12-04 against an Okta Identity Engine org with a real browser and agent tokens. The evidence is an internal record that is not published. It works with the setup below. Two things do not:
- the default `principal_claim`;
- the IdP sign-out link.

**Use a custom authorization server** (Okta API Access Management; the `default` server is one).
- `issuer` is `https://<org>.okta.com/oauth2/<server id>` (or `…/oauth2/default`), and `audience` is the server's audience (for example `api://lanternfish`).
- **The org authorization server (`issuer = https://<org>.okta.com`) cannot be used.** Its access tokens are for Okta's own APIs: `aud` is the org URL for every app in the org, and the header type is `application/okta-internal-at+jwt`. lanternfish refuses them (`auth_refused reason=header`), so every sign-in fails.

**On the authorization server:**
- **An access policy** listing only the lanternfish UI app and the agents' apps. That client list is Okta's real client restriction: any other app gets `access_denied` at the token endpoint.
  - Add a rule with the grant types your clients use (`authorization_code` for the UI), the people or groups, and the scopes.
  - Set an access-token lifetime between 5 min and 1 day. That lifetime, plus `leeway_s`, is how long a user removed or deactivated in Okta keeps access.
- **A claim `azp` = `app.clientId`** (access token, always included), if you set `azp_allowlist`. Okta's access tokens name the client only in `cid`, and lanternfish reads only `azp`: without that claim, the allowlist refuses every token.
- **A link claim**, if you use `[auth.oidc.link_claims]`: an access-token claim whose value is an **app-user profile attribute** (`appuser.<attribute>`, set by administrators on the app assignment). Do not use `login`, `email` or any attribute users can edit.
- Optionally, a `groups` claim with a filter, for `require_claims = { groups = { contains = "…" } }`.
- Optionally, a custom scope (for example `lanternfish.read`) for the UI to request instead of `openid`.

**The UI app:** an OIDC **Web Application**.
- Grant type *Authorization Code* only.
- Client authentication *Client secret*. `client_secret_basic` (the default) and `client_secret_post` both work; lanternfish does not support `private_key_jwt`.
- *Require PKCE* on.
- Sign-in redirect URI exactly `<public_url>/auth/callback`.
- Assign the people or groups who may sign in.
- Use the authentication policy your org requires. MFA happens at Okta; lanternfish only sees the token.

**The lanternfish keys:**
- `[auth.oidc]`:
  - `issuer` and `audience` as above.
  - **`principal_claim = "uid"`.** On a custom server the access token's `sub` is the user's **login**, a username administrators can rename and give to someone else. With `sub`, whoever gets a former user's login inherits that user's grants and links (shown live); lanternfish now refuses such tokens (`reason=reusable_login`, cause `okta_sub`, also on a custom Okta domain), so `sub` does not work at all. `uid` is the immutable Okta user id (`00u…`, the id in the Admin console's user URL). Name principals `"oidc:00u…"`.
  - `display_claim = "sub"` shows the login in the header (display only).
  - `azp_allowlist = ["<UI client id>", "<agent client ids>"]` with the `azp` claim above; or leave it empty and rely on the server's access-policy client list.
  - **No `ca_file`:** Okta's certificate chains to the built-in roots.
- `[serve.ui.oidc]`:
  - `scopes = ["lanternfish.read"]` (your custom scope) or `["openid", "profile"]`. Okta refuses `profile` without `openid`.
  - No `pkce_s256_confirmed` is needed: Okta's discovery lists `S256`.

**What to expect:**
- **Some errors stay on Okta's page.** Okta shows its own "400 Bad Request" and does not return to lanternfish for:
  - a scope error;
  - a user not assigned to the app;
  - a missing PKCE challenge.

  Nothing appears in lanternfish's log then; check Okta's System Log.
- **Sign-out.** The next sign-in after a lanternfish sign-out sends `prompt=login`, and Okta asks for the password again (verified, with and without `openid`). Okta's logout endpoint requires an `id_token_hint` and answers 400 to `client_id` alone (verified live). So, for a working "Sign out of your identity provider" button:
  - request `openid`: `scopes = ["openid", "profile"]` (verified live for sign-in) or `["openid", "<your custom scope>"]` (not tried live). lanternfish then keeps the ID token server-side and sends it as `id_token_hint`; with `openid`, the ID token's `auth_time` also proves the re-prompt;
  - register `<public_url>/login?signed_out=1` as a **Sign-out redirect URI** on the UI app;
  - **not yet verified live:** lanternfish sends the hint as a form POST, which the OpenID Connect logout specification allows; whether Okta's `/v1/logout` accepts POST was not checked (a live re-check is still open). Until then, follow the button once after setup. If Okta refuses it, people must sign out of Okta themselves (in the Okta dashboard).

  Without `openid`, the button is a link with `client_id` only, which Okta refuses with 400; the Okta session stays alive.
- **Key rotation.** Okta rotates a custom server's signing key automatically (every few months), or on demand. It signs with the new key at once, and the first token after a rotation names a key lanternfish has not fetched yet. Agents' retries succeed; a person's first sign-in after a rotation can fail once with "Sign-in did not complete", and "Try again" works.
- **No `typ: at+jwt`** in Okta's access tokens, so leave `require_at_jwt` off.

---

## 5. Connecting agents

The query listener serves MCP (Streamable HTTP, stateless) at `/mcp` and the same tools as HTTP JSON at `/v1/tools/<tool>`. All the tools are read-only.

Give your agent `lfrg mcp` as its server command: it reads the server and the token from `client.toml`, keeps the token off every command line, and checks the certificate. These are the recipes of the agent kit ([`agents/mcp-clients.md`](agents/mcp-clients.md)); for the quick start, run the line `up` prints (§1.0). The examples assume a proxy serves the name on port 443 (§4.3); otherwise the port is part of the address, for example `https://search.example.test:18765`.

With sign-in through your identity provider (§4.3):

```bash
(umask 077 && mkdir -p ~/.config/lanternfish &&
 printf 'server = "https://search.example.test"\nclient_id = "<id your operator registered for lfrg>"\n' > ~/.config/lanternfish/client.toml)
lfrg login
claude mcp add lanternfish -- "$(command -v lfrg)" mcp
```

With a static token (§4.1). The first command names the server and the token file in `client.toml`. The second saves the token in a file only you can read: it waits for you to paste the token, press Enter, then Ctrl-D.

```bash
(umask 077 && mkdir -p ~/.config/lanternfish &&
 printf 'server = "https://search.example.test"\ntoken_file = "%s"\n' "$HOME/.lanternfish-token" > ~/.config/lanternfish/client.toml)
(umask 077 && cat > "$HOME/.lanternfish-token")   # paste the token, Enter, Ctrl-D
lfrg whoami
claude mcp add lanternfish -- "$(command -v lfrg)" mcp
```

- **Each block replaces any `client.toml` you have.** `umask 077` keeps the folder and the file closed to others: `lfrg` refuses a `client.toml` that others can write. With `XDG_CONFIG_HOME` set, `lfrg` reads `$XDG_CONFIG_HOME/lanternfish/client.toml`: write the file there.
- **`"$(command -v lfrg)"` puts in `lfrg`'s full path**, which Claude Code stores: it may start servers without your `PATH`.
- **A client that starts stdio servers from a configuration file** takes the same command, as one entry in your client's list of servers: `{"command": "<absolute path to lfrg>", "args": ["mcp"]}`. The file runs no shell, so paste the path `command -v lfrg` prints.
- **With OIDC, `lfrg login` must find the provider.** Unless `auth.oidc.resource` is set (§4.3), the daemon does not publish OAuth discovery metadata (no `resource_metadata` in the `WWW-Authenticate` challenge, no protected-resource document), so an MCP client's built-in OAuth sign-in will not start by itself, and `lfrg login` needs `--issuer` (or `issuer` in `client.toml`). `lfrg` needs its own public client at the provider, with the device grant or the redirect `http://127.0.0.1:<any port>/callback`. `lfrg mcp` sends the saved token and refreshes it once after a `401`; a test covers this with a stand-in identity provider; it has not been run against a real one. A request after `exp` is refused whatever MCP session it belongs to.
- **`lfrg whoami` with OIDC** prints the access token's own expiry, the verified `exp` claim, as an instant: `expires: 2027-01-11T09:30:00Z (renewed automatically)` when the sign-in `lfrg login` saved has a refresh token, ``(then run `lfrg login` again)`` when it has none, and the instant alone for a token from `token_file` or `LANTERNFISH_TOKEN`. It comes from `GET /v1/whoami`, which answers `principal`, `kind`, `expires_at` (the principal's end of access, as enrolled tokens have) and `token_expires_at` (the presented token's own `exp`, as an identity provider's token has), each unix ms or `null`. For static and enrolled tokens `token_expires_at` is `null`. When the server gives `expires_at`, `whoami` prints that instead. An expiry already past is printed as `expired <instant> (renewed on the next request)` with a refresh token, ``expired <instant> (run `lfrg login` again)`` without one.
- **The search footer with OIDC.** A search with the sign-in `lfrg login` saved ends its footer with the token's expiry in `whoami`'s words, for example ` · expires 2027-01-11T09:30:00Z (renewed automatically)`, or ` · expired …` once past, without a request to `/v1/whoami`. That instant is computed by `lfrg` when it saves the sign-in (the time of the login or renewal plus the identity provider's `expires_in`), not the server's verified `exp` that `whoami` prints, so the two can differ by the reply's delay and any clock difference. After a renewal during the search, the footer shows the renewed token's expiry. Without `expires_in` from the provider, and for an identity provider's token from `token_file` or `LANTERNFISH_TOKEN`, the footer names no expiry (an enrolled token's footer is described under enrolment).
- **`lfrg setup` with an identity provider's token** prints `lfrg: signed in as oidc:alice (user), expires 2027-01-11T09:30:00Z`: the server's `token_expires_at`, as an instant alone, since a pinned configuration takes its token from a file and no sign-in renews it. With neither `expires_at` nor `token_expires_at` it says `no expiry`.

For a client that cannot run `lfrg`, send the bearer header. Claude Code, with the token from the file above:

```bash
claude mcp add --transport http lanternfish https://search.example.test/mcp \
  --header "Authorization: Bearer $(head -n 1 "$HOME/.lanternfish-token")"
claude mcp list
```

- **`claude mcp add` takes the header on its command line**, so while it runs another local user can read the token from `ps`. Run it on a workstation you do not share, not on the server.
- **Never put a literal token in a project-scoped config** (`--scope project` writes `.mcp.json` into the repo, and the token would be committed). Keep the entry in the default `local` scope, or reference an environment variable if your client expands it.
- With OIDC and no `lfrg`, obtain the token from your IdP (a token helper, or the client's header configuration) and send it as the bearer header.
- A quick check without an agent (the loopback config of §2.1; with TLS, use the https address, as in [`agents/mcp-clients.md`](agents/mcp-clients.md#check-without-an-agent)):

```bash
printf 'header = "Authorization: Bearer %s"\n' "$TOKEN" |
  curl -s -K - -H 'Content-Type: application/json' \
  -d '{"query": "func main", "k": 3}' http://127.0.0.1:18765/v1/tools/search_code
```

**Tools and paging.** The default toolset is `TOOL_NAMES` in `crates/lanternfish-server/src/tools.rs`: `search_code`, `glob`, `list_tree`, `read_file`, `list_refs`, `list_repos`, `compare_revisions`, `where_else` and `explain_query`. With `[index.nav]` enabled (`reference-config.md`), `lf_nav_definitions`, `lf_nav_references` and `lf_nav_outline` (one file's syntactic definitions) are listed as well, 12 tools in all.

- **Which tools page.** The three navigation tools page: an answer cut by its row limit or the response caps carries `results.cursor`, which the same call takes as `cursor` for the next page; cursors live with their snapshot lease (30 minutes idle) and work only for the caller who received them, so a stale one answers `snapshot_expired` and the caller starts again from the first page. The web UI's `/symbol` page links its next page the same way. `search_code` pages the same way on the default tool set (`[serve] arm = "default"`, the default): an answer cut by `k` or the response caps carries `cursor` beside `snapshot` (its `results` is a list). On the default tool set `list_tree` pages too: a listing cut by its 1,000 entries or the response caps carries `results.cursor`, and `search_code` with `spans: true` adds where each match falls in each shown line. On the lean arm `glob` pages as `search_code` does. The pages of either follow the caller's view as it is at each call, so the last page says that it is the last (`answer: last page` in the grouped text) and never that the whole is complete: a repository or ref that came into view after the first page and sorts before the cursor is on no page.
- **The size of a page.** On the agent transports of every tool set that is not a frozen copy, one page of `search_code` (a search over commits too), `glob`, `list_tree`, `read_file`, `list_refs`, `list_repos`, `compare_revisions` and `where_else` holds at most 28,000 bytes of text, and at most 28,000 bytes of JSON where the JSON is sent.
  - **`/v1/tools/<tool>` is fitted to the same page.** It sends the JSON alone, and its body is the JSON that `/mcp` sends for the same call without the `Lanternfish-Answer` header: the same rows, at most 28,000 bytes.
  - **The hint names the way on.** A page that leaves rows out says `complete: false` with the truncation `cap`. Its hint names `cursor` only where the tool has one: `search_code`, `list_tree` and `compare_revisions` on the default tool set, `compare_revisions` on every tool set that is fitted, and `search_code` and `glob` on the lean arm. `read_file` names `next_offset` and `list_repos` names `next_after`. Otherwise the hint names what to narrow: the pattern, the scope or `k` for `glob` on the other tool sets, `glob` or `kind` for `list_refs`, the scope, the refs or `k` for `where_else`, and, where they have no cursor, `k`, `lines_per_file`, the mode or the scope for `search_code` and a deeper path for `list_tree`.
  - **A lone row.** A page keeps one row whatever its size. That row is sent whole only up to the limits a row and a text already have: 64 KiB of lines in one `search_code` row, and 48 KiB of text, past which the text is cut and says so while the JSON has the row.
  - **What is not fitted.** The frozen evaluation tool sets, which answer as they did when they were frozen, the navigation and dependency tools, the history tools other than a search over commits, `explain_query` and the web UI. Their text is cut at 48 KiB as before.
- **When there is no cursor.** A navigation tool's answer cut by the occurrence budget or the classification deadline has no cursor (narrow the scope). A `search_code` stop on the time budget or the path-only listing budget is never paged. On the lean arm a `glob` that a budget stopped has a cursor only for paths it found; when all of those are shown its hint says that there is no cursor and which call lists the rest.
- **More than one cut.** `truncation_reason.kind` names one cut. When others shortened the answer too, `truncation_reason.also` lists them, and it is absent when there are none: `where_else` stopped by a budget and then cut by `k` answers `budget` with `also: ["k_limit"]`, so a ref without a `budget` entry in `skipped[]` is not one whose every occurrence is shown. Three exceptions: a `search_code` page that ends on the response caps and has a cursor, a `budget` page too, does not add `k_limit`, because the cursor reaches the rows after `k` too; a frozen evaluation arm names `kind` alone, on every tool, as when it was frozen; and where the names in `also` would cost a `search_code` page of files a row, they are left out of the whole answer, but never `cap` (`complete: false` and `kind` stay). For every other tool, and for history search, the structured answer (`structuredContent` over MCP, the whole body over `/v1/tools`, which sends no text) always keeps the names; only the text over MCP may leave them out, when it is too long. With `on_incomplete: "error"` an answer is a page, not an error, only when every cut it names is the caller's own limit or is continued by its cursor. So a `read_commit` page whose commit message was cut (`message_cut`) is refused: its cursor continues the changes, not the message. When there was more than one cut, the error's `detail` lists them all (`cut by: k_limit, cap`); its `truncation` is the `kind`.
  - **Frozen tool sets name one cut.** A frozen evaluation arm (`deps1`, `deps_where1`, `deps1_union`, `deps1_followup`, `deps1_verify`, `search_ranked1`, `search1`, `full1`) never sends `also`, and its output does not change. A `search_code` answer there that several limits cut names the first of `budget`, `cap`, `k_limit` and `repo_cap` that applies, and no other. `skipped[]` still has the `budget` and `repo_cap` entries, but nothing says that `k` or the response size cut the answer as well. So do not read `budget` alone as "every row found is shown": narrow the scope until `complete` is true, or use a tool set that is not frozen.
  - **Cuts that share a name are named once.** `cap` is the response size, and also a tool's own row limit where it is not `k` (`limit` of `lf_nav_definitions`, `lf_nav_references`, `search_sets` and `list_repos`; the entry limits of `lf_nav_outline`, `list_tree` and `list_refs`; the line limit of `blame`), `max_depth` of `lf_deps_impact` (`depth_capped: true` in `results`, and the hint says it next to a size cut) and a cut commit message of `read_commit` (`message_cut: true`). `budget` is every work limit (bytes, time, listing, Git output, and room for large results), what a row of a history answer leaves out (line ranges, parents) and listed paths that are cut because no call can name them (§5), and in `compare_revisions` and `read_commit` also a patch left out because it did not fit the page (`reason: "budget"` on the row): `skipped[]` says which.
  - **Cuts inside a row are told there, not in `truncation_reason`,** and leave `complete` as it is: `lines_omitted`, `cut_lines` and `context_cut` of a `search_code` row, `cut_lines` of a file or a patch, `refs_more` of a `search_sets` row. Two cuts of a `search_code` row do make the answer `complete: false`, with a `budget` entry in `skipped[]`: lines left out of the only row of a page because the answer is full, and a path longer than any call can name (`path_cut`). A `read_file` window that ends at its `limit` has `next_offset`; `explain_query` lists at most 200 refs next to the full `ref_count`; a `verify_claims` claim that needs more of the graph than one claim reads is `unverifiable` with reason code `cap`, which `truncation_reason` does not repeat.
- **The budget chain.** A budget cut of `search_code` has no cursor, with one exception on the default tool set's agent transports (MCP and `/v1/tools`, not the web UI):
  - An answer stopped by the verification byte budget whose rows the caps then cut says both cuts (`truncation_reason.kind` `budget` with `also`, for example `["cap"]`). It carries a cursor through the rows that search found, never past the budget.
  - Its later pages must stop where the first did. After a change in the caller's view, a switch between `k: null` and a number, or a stop on the time budget, the page is refused rather than served with rows skipped or repeated.
  - One asymmetry, decided on purpose: under a byte-budget stop, a first page cut only by `k` gets no cursor (it says `also: ["k_limit"]`), because the caller sized that page. Its hint points to `skipped[]`, for what was not verified; a larger `k` returns more of the rows already found. A later page of a budget chain cut by `k` pages on (`also: ["k_limit"]`), because the caller may lower `k` between pages and the rows already found would otherwise be stranded.
  - A later page of `search_code` re-runs the search on the pinned snapshot up to its own end, so deep pages cost more and end on the class's budget. The web UI's `/search` page links its next page too.

**An OpenAPI description of the HTTP API.** `lanternfish-daemon openapi --config /etc/lanternfish/lanternfish.toml` prints an OpenAPI 3.1 JSON description of what this listener serves under that config (`serve.arm`, `[index.nav]`, `[serve.rank]`); it opens no index, binds nothing and contacts no host. It reads the config file only, never a secret file or the environment, so it runs where the deployment's secrets are absent; beyond the file's syntax, keys and types, it checks only the settings it uses (run `check-config` for the rest). The document has one `/v1/tools/<name>` path per tool `tools/list` lists, with that tool's argument schema, the error codes with their HTTP statuses, `/v1/identity`, `/healthz`, `/api/search` and `/mcp`. Parts that depend on other settings carry `x-lanternfish-conditional` (and `order: "rank"`, refused with ranked order off, `x-lanternfish-conditional-arguments`). The UI's pages and the RFC 9728 document, which can share the listener, are not described; the description says which of them this config turns on. The listener does not serve the document.

**Refs in the query string.** With `"syntax": "zoekt"`, `search_code` and `explain_query` take the refs to search from the query itself, as `rev:` (or `revision:`), instead of the `refs` parameter:

```
rev:main Handler                                  one branch or tag by name (a branch first, then a tag)
rev:refs/tags/v1.2.0 Handler                      a full ref name
(rev:main or rev:heads/release/*) Handler         several refs: one OR group of rev: terms and nothing else
rev:heads/** rev:!heads/wip/** Handler            every branch except those under wip/
rev:!heads/wip/** Handler                         every ref you can read, branches and tags, except those under wip/
```

- `rev:` takes the same names and globs as `refs`, not a regular expression as in Sourcebot: `rev:beta` means the branch or tag named `beta`. A name that no repository in scope has is listed in `skipped[]` as `unknown_ref`, and the answer is `complete: false`; it never matches part of another ref's name.
- A glob is written with its namespace (`heads/...`, `tags/...` or `refs/...`): `rev:refs/**` is every visible branch and tag, `rev:refs/heads/release-*` the branches that start with `release-`. An exclusion is `rev:!glob`, never `-rev:`.
- **A glob without a namespace is refused**, here and in every `refs` parameter: `*`, `release-*` and `!main` all answer `invalid_ref` (`rule: glob_needs_namespace`), except that a `rev:` value that starts with `*` answers `unsupported_query`. The hint names what to send, in the syntax of the call (`refs/**` in `refs`, in a web page's refs box and in `lfrg --refs`; `rev:refs/**` in a query). It is fixed text, the same whether or not such a ref exists. Where `rev:` is not taken at all (`/api/search`, a `search_sets` term, a `verify_claims` subject) it says to drop the term.
- **`rev:!heads/wip/**` alone searches every visible ref except those, not the default branch minus them.** That is the rule of the `refs` parameter: a list of only `!` globs starts from every ref. To exclude from the branches only, name them first (`rev:heads/**`).
- Without `rev:` and without `refs`, each repository's default branch is searched.
- Use one or the other. A call with a `rev:` term and a `refs` parameter is refused (`invalid_argument`), even when they say the same thing.
- `repo:name@rev`, Sourcegraph's spelling, is refused: any `repo:` value with text on both sides of an `@` that is not inside a character class, so the regex form `repo:^host/[a-z]+/x$@v1` is refused as `repo:x@v1` is. Name the revision with `rev:` or `refs`. To match a repository whose id contains `@`, write the `@` as `[@]` (`repo:team[@]host/web`); `\@` is refused too.
- A `search_sets` term and a `verify_claims` `contains` subject refuse `rev:`. `search_sets` takes its refs from its own `refs` argument, and a claim from its target (`repo@ref`).
- `branch:` and `b:` are refused with a pointer to `rev:`. In Zoekt they match any branch whose name contains the text, which is a different set of refs.
- `/api/search` refuses `rev:`: that endpoint always searches every indexed ref (§3.4, with the exceptions listed there).

**Searching commit metadata.** With `[history] enabled = true` on the default tool set, use `search_code` with `syntax: "zoekt"` and a query such as `type:commit author:alice after:2026-01-01 rev:main`. Each row gives the repository, commit id, displayed author and committer, and subject. Merges are included. Committer time orders the rows newest first, with ties ordered by repository and commit id. Pass the envelope's `cursor` to continue.

A search over several repositories can return an empty page with `truncation_reason.kind = "budget"` and a cursor. Pass that cursor to continue. The server saves each repository's completed walk and starts returning ordered rows once it has enumerated every repository it can search. If a page has `complete = false` and no cursor, inspect `skipped[]` for the reason.

**History answer size.** These parts of a history answer count against the response limit (256 KiB, with a fixed allowance for the envelope and the commit's own data) or are cut at a fixed length. What is left out is named, and the answer says `complete: false`:

- `line_history`: a commit that changed more line ranges than one answer holds is listed with `ranges: null` and `reason: "budget"`.
- `list_commits` and `read_commit`: a commit with more than 100 parents lists the first 100, with `parents_cut: true` and the full number in `parent_count`.
- `read_commit`: the message is cut at 64 KiB, or where it takes half the response limit in JSON (control characters take six bytes each there), with `message_cut: true`.
- `blame`: the commits count with the lines that name them. The answer stops at the line that does not fit, and its hint gives the `start_line` of the next call. An earlier path longer than 4,096 bytes is cut, with `orig_path_cut` or `path_cut`.

The ranges, parents and paths left out are counted in a `budget` entry in `skipped[]`, so a call with `on_incomplete: "error"` is refused; a clone shows them whole.

**Commit ids in the history tools.** A commit id given as `ref` or `commit` is checked against the history of the refs the caller can see. If that check does not end in time, as can happen on a very long history, the answer is `no usable commit with this id in this repo`, the same as for an id that does not exist. So this answer is not proof that the commit is absent. Name a branch or tag instead, or ask again.

**Limits on one search.** One file can stand at very many paths, on every ref. A search keeps only the results it will return, and of each file the lines an answer can show. One without `k` keeps up to 256 MiB of them; when more match, it returns the first ones, with `complete: false` and a `budget` entry for each ref that has more. `mode: "repo_counts"` and `search_sets` keep counts only, so they have no such limit. After a stop, the files that were not searched are counted over at most 4,000,000 places; past that a `budget` entry has no `count`. Reading the places counts against the time budget. `glob` keeps to `listing_entries` and to a time budget as the other tools do, and names the refs it did not list. `explain_query` has the time budget of the search it explains; when that runs out, `candidates` counts the files met until then, and the answer says so. `/api/search` answers 422 when the results it holds, or the reply made of them, are more than 256 MiB. The held results are the text of the matching lines, the raw bytes of those that are not valid UTF-8 beside it (about four bytes for each invalid one), and a fixed cost for each line, file and place; so a reply that is smaller than 256 MiB itself can be refused too. An answer that is cut keeps its `text_lossy` marks and its `query_note`; both count against the response limit.

**Memory for searches.** The first 16 MiB of a search's results are its own. A search that needs more takes it from 1 GiB that all requests share. Of each file a search holds the matching lines an answer can show, and of a long line its beginning. So the first page of a `search_code` call with the default `k` or a smaller one has enough with its own part and does not wait for others. (The exception is some fifty files full of very short lines that are not valid UTF-8, which are held twice.) These can need more: a larger `k` or none, a later page, which holds the rows of the pages before it too, `where_else` with a snippet that very many files hold, a call that searches exhaustively for its answer, as `verify_claims` can, and `/api/search`, which holds whole lines. One caller can have half of the shared room, so two callers together can use all of it for as long as their searches run or their replies wait. A search that finds no room waits up to 5 s, on its own time budget; the caller who has least is served first. After that the answer holds what fits in its own 16 MiB, with `complete: false` and `budget` entries that say the server is busy. `/api/search`, a search whose first file alone is larger, and a later page that cannot repeat the first one without the room answer `overloaded` (429), and can be repeated. Only results the caller may see are counted against them.

**Replies that wait.** Every reply to a signed-in caller, from the tools, MCP, `/api/search` or the web UI, counts until the system has taken all of it over to send, or the client has gone. The first 16 MiB of all replies of one caller that wait are free; the rest comes from the shared room above, of which one caller can have half. A reply that finds no room there is not sent: the answer is `429`, `overloaded`, also over MCP, where it is the HTTP status. The call has run by then, except for `/api/search`, which asks for the room before it makes its reply. Only a client that leaves many replies unread meets this; `lf_replies_refused_total` counts them (§9.2).

The free parts add up over accounts, and there is no limit over all accounts. So plan 16 MiB, beside the shared room, for each account whose replies may wait at the same time: 1.6 GiB for a hundred, 6.3 GiB for four hundred.

What the system holds of replies on their way to clients is memory of the serve role too, and counts against the memory limit of its service or container. It is at most 416 KiB for each connection, so 416 MiB with the default `max_connections` of 1,024 (and 26 MiB for the 64 of the operator listener), and 128 MiB more for the few connections described below. If you raise `max_connections`, plan more memory with it. What the system holds of requests that the server has not read yet comes on top, see below. A connection that the server closes keeps its place among `max_connections` until the client has the rest, for `idle_timeout_s` at the longest; then the rest is dropped and the client sees a reset. A server that stops does not wait for this and leaves the rest to the system. About 220 KiB of a reply fit in the 416 KiB, and a client gets at most that much in each round trip. So that large replies do not become slow for clients far away, connections whose client machine has taken in the first part of a large reply, whether the client has read it or not, get a larger buffer, 32 at a time with the usual limit of 4 MiB in `net.ipv4.tcp_wmem` (Linux 5.14 or later). Further large replies at the same moment come at some 4 MB/s when the round trip takes 50 ms.

What the system holds of requests that the server has not read yet is bounded in the same way: on Linux at most about 128 KiB for each connection, also while it waits to be accepted. With the default `max_connections` of 1,024 and the up to 128 connections that wait, this is 144 MiB (and 24 MiB for the operator listener, with its 64 and 128); most connections use next to nothing of it. So all of these buffers together are at most about 740 MiB with the defaults. The setting `net.ipv4.tcp_rmem` does not change this. A client can send about 64 KiB in each round trip, so a request of 1 MiB, the most that `max_request_bytes` allows, takes about one second when the round trip takes 50 ms, and an ordinary one is as fast as before. (macOS lets a full buffer grow by some segments: little on a network, but up to some 600 KiB in all for a client on the same machine.)

These bounds for connections, of what is sent and of what is received, are those of `lanternfish-daemon`. The standalone `lanternfish-server` has no limit on connections and leaves the size of these buffers to the system.

Plan 4 GiB of memory for the serve role, besides the index files the system keeps in its cache and the up to 740 MiB of buffers for connections above, which these 4 GiB do not include, and more when many callers may run very large searches at the same time. As a measure: callers who each kept all the calls they may run at once running, over 60 files with half a million matching lines each, took up to 2.5 GB when they were two, 4 GB when four, 6 GB when eight and 8 GB when ten. For more such callers than that, plan more than 8 GB. The same load on ordinary source code took 1.3 GB. After such a load the process does not give all of its memory back to the system: up to three quarters of the peak stayed, and the next load used it again. The reason is that each running search also needs working memory for the file it reads, up to about 50 MB for a 1 MB file that matches on every one of its short lines, and this is not part of the shared room. A listing, a history call and `glob` are bounded by the room for listings, by the number of batch calls per caller and by the limits on git below. These numbers are fixed; there is no setting for them.

**Long paths.** A repository can hold paths longer than 4,096 bytes, which no call can name. Every tool that lists paths shows such a path cut there, with `path_cut: true`, a `budget` entry in `skipped[]` and `complete: false`; the web pages mark it and do not link it. The only row of a `search_code` page stops its matching lines where the answer is full, with the rest in `lines_omitted` and a `budget` entry.

**Limits on git.** Each git process that reads a repository has a time limit and, on Linux, a memory limit: 1 GiB and 60 s for a request (the history tools keep their own shorter deadlines), 2 GiB and 600 s for the index role. One ref's listing is limited to 2,000,000 entries (files and directories) and 256 MiB of paths, for the index and for a request alike. A request that meets a limit answers with what it has and says so; a listing over a limit is not shown in part ("Listings in the server" below). A repository whose new content meets one is isolated: `repo_isolated` in the log with `cause` `git_limit`, its previous content still served (`held`) or, if it had none, left out (`withheld`). One that is held is left out too when a full build has to run (below). It is tried again with its next push, or after 6 hours, and at the next start of the index role. The other repositories are indexed as usual. Fetching from the code host has its own limits and no memory limit.

**Limits on one repository.** All indexed refs of a repository together may have 4,000,000 different paths (512 MiB of path text), 16,000,000 different directories with 128,000,000 entries, and 400,000,000 entries in the listings of all refs. Content that refs share counts once, except in the last. A repository of 500,000 files with 200 refs is well within them. Over a limit is `git_limit`, as above. What was indexed before stays served while the index is only updated; when a full build has to run, a repository that no longer fits is left out and reported (`withheld`). A compaction that meets a limit is not needed at once: the served index stays, `compaction_over_limit` is logged, and it is tried again after `min_interval_s`, then after twice as long each time, at most 24 hours.

**Time for one repository.** A full build may work on one repository for 15 minutes. One that takes longer is left out like one over another limit, with `cause` `build_time`, and the others are built. A git command that runs at that moment is not cut short, so it can take up to 10 minutes more. `repo_build_time` in the log names the repository. It is left alone for 1 hour, whatever is pushed to it, then twice as long after each failure, at most 24 hours; a compaction waits as long. A restart of the index role forgets the wait. The limits in this section are fixed; there is no setting for them.

**Large changes.** An update may add 1,000,000 entries and 128 MiB of paths for one repository, 4,000,000 and 512 MiB for all. More needs a full build, which runs at once if `min_interval_s` has passed since the last and there is disk headroom. Until then the repository with the most changes is held (`cause` `waits_for_rebuild`), and the others are updated. Only changes are refused: what an update already serves stays, also when it is over these numbers. The room for all repositories is shared, so when many large changes come between two full builds, a small one can wait too.

**Listings in the server.** All file listings in the server's memory, cached ones included, share 1.5 GiB. One of 500,000 files takes about 150 MiB while it is made and less after. A listing that finds no room within 30 s, or takes more than 60 s, is a `budget` entry for its ref in the answer, and the other refs are answered. So is, at every call, the listing of a ref over the limit of one ref's listing above (2,000,000 entries, 256 MiB of paths): `glob` and `list_tree` list nothing of such a ref, and a `search_code` call with a path filter keeps its rows and says `complete: false`. `read_file` with a path you know still answers. A ref can be served and over that limit: one that was indexed before these limits, until its repository is built in full.

**History cursor limits.** These settings apply to the serve process.

| Setting under `[history]` | Default | What it limits |
| --- | ---: | --- |
| `cursor_max_age_idle_s` | 3,600 | Seconds between pages of a history search |
| `cursor_max_age_abs_s` | 21,600 | Seconds since the first page, including time spent paging |
| `spill_max_bytes` | 2,147,483,648 | Total bytes of saved commit keys across open searches |
| `spill_max_chains` | 64 | Number of searches that can hold saved keys at once |

Each principal can hold two such searches at once. Commit metadata search, paged file history and paged commit listing share these limits. A capacity refusal returns no rows or cursor and a `budget` entry in `skipped[]`. Finish an existing search, wait for its cursor to expire, or narrow the repository scope. If a cursor returns `snapshot_expired`, start the search again with its original arguments.

The serve process creates `history-spill` inside its data directory when first needed. The directory must be private to the daemon user. The files have no directory entries while in use, so they can consume disk space even when a directory listing is empty. Closing a search or exiting the serve process releases its storage. A restarted process issues fresh cursors.

`author:` is a regular expression over the displayed author identity. It matches case-insensitively unless case sensitivity is enabled. When the operator hides email addresses, only the displayed name participates. `before:` and `after:` take inclusive, absolute committer dates. To use structured arguments, supply `{"history":"commits","query":"","author":"alice","refs":["main"]}`. `explain_query` accepts the same selectors and describes the visible scope without reading commit objects. Diff and message search require history content search, which is reserved for a later release.

**Queries written for Sourcegraph, Sourcebot or Zoekt.** The query string is based on Zoekt's, with `rev:` (and its alias `revision:`) and `select:` added. The terms in the table below are refused with `unsupported_query` and a hint; they are not searched as text, which would answer a different question. The table describes the default with history disabled. On that configuration the refusal is the same from `search_code`, `explain_query`, `/api/search`, a `search_sets` term and a `verify_claims` `contains` subject (there the refusal is the claim's `reason`, at most 160 bytes: a hint that does not fit goes without the quoted term, or is left out, and is never cut, so a claim with a commit or `context:` term shows only the detail). The table lists the terms of other products' query languages; it is not every refusal. The parser also refuses, among others: `select:` with a value other than `repo` or `file`; unquoted `OR`, `AND`, `NOT` and `and` (write `or`, juxtapose terms, `-term`, or quote the word); revision predicates and Sourcegraph's ref forms in `rev:` (`rev:at.time(...)`, any value with a `(`, `rev:*…`, `rev:*!…`); and `lang:` with a name it does not know (`invalid_query`, with the known names). The list after the table names the look-alikes that are searched as text.

| Term | The hint |
|---|---|
| `context:` with a value | to search for this text, write `"context:global"` (the caller's own term as a quoted text search, below); search contexts are not available, so otherwise drop the term and name the repos with `repo:` terms, or with `scope.repos` and `refs` where the call has them |
| `author:`, `committer:`, `before:`, `until:`, `after:`, `since:`, `message:`, `msg:`, `m:` with a value, and `type:diff`, `type:commit` (`t:` too) | to search for this text, write `"author:alice"` (the caller's own term as a quoted text search, below); commit and diff search is not available on this server's tool set; otherwise drop the term (`compare_revisions` lists the changes between two refs) |
| `type:` or `t:` with any other value, or none | use `mode: "files"` (`type:file`) or `mode: "repo_counts"` (`type:repo`) |
| `branch:`, `b:` | use `rev:` with a ref name or glob, or the `refs` parameter (above) |
| `sym:` | symbol search is not available; search the definition text |
| `archived:`, `fork:`, `public:`, `visibility:`, `meta.*:` | repo metadata filters are not available yet; drop the term |
| `count:`, `timeout:`, `patterntype:`, `patternType:` | use the request parameters (`k`, `mode`, `regex`) instead |
| `repo:has.*`, `repo:contains.*` | detail "`repo:has.topic(x)` predicates are not available yet"; hint: find repos with glob(...) first, then pass them in scope.repos |
| `file:has.*`, `file:contains.*` | detail "`file:has.owner(x)` predicates are not supported"; hint: search the content directly and add file: with a path regex |
| `repo:name@rev` | name the revision apart from `repo:` (above); to match a repo id that contains `@`, write it as `[@]` |
| `Rev:`, `Repo:`, `FILE:` and so on: one of the field names `content`, `regex`, `repo`, `file`, `lang`, `case`, `select`, `rev`, `revision` not in lower case, directly followed by a value | to search for this text, write `"Repo:x"` (the caller's own term as a quoted text search, below); field names are lower-case, so for the field write `repo:`. For `Rev:` and `Revision:` the second half says where `rev:` is taken (`search_code` and `explain_query`; elsewhere the refs are the call's own); for `Select:` it says that `/api/search` has no `select:` (use `search_code`'s `mode` there). The one-letter aliases too: `R:myrepo` is told "for the field write `r:`" |
| `Author:`, `Type:`, `Context:`, `Branch:`, `PatternType:`, `Meta.team:`, `T:`, `M:`, `B:` and so on: one of the reserved names above not in lower case, one-letter aliases included, directly followed by a value | to search for this text, write `"Author:alice"` (the caller's own term as a quoted text search, below); field names are lower-case, and `author:` is not in the query subset either. The same hint for every kind: `Type:file` is told about `type:`, whose own hint then names `mode` |

- **The hint gives the way out first.** For the rows that say so, the hint starts with a rewrite of the caller's own term that is a text search for exactly the term, in the mode the request runs in. The details of the rewrite follow the list.
- **Field names are lower-case.** A query from another product may be written `Repo:x` or `Author:alice`; here that used to be a text search and is now refused. Every field name and every reserved name (`qs::RESERVED`), one-letter aliases included, is checked, and only with a value directly after one colon: `R:myrepo`, `M:new()`, `T:Clone` and `B:255` are refused. One exception, the server's own narrowing: a one-letter name whose value starts with `/`, or with `\` not followed by regex punctuation (`. ( ) [ ] { } * + ? | ^`; `$` is left out so `C:\$Recycle.Bin` is a path), is a Windows drive path and stays text (`C:/Windows`, `C:\Users`); `F:\.go$` and `C:\.config` are refused.
- **Still searched as text, without quotes** (this is the part a migrated query can trip on):
  - a name of the `context:` and commit-search rows with a second colon or with nothing after the colon: `message::Kind`, `context::Context`, `message:` in `message: String`, `(x or author:)`;
  - a field name in another case with a second colon or with nothing after the colon: `File::open`, a bare `File:`;
  - a reserved name in another case with a second colon or with nothing after the colon, whatever its kind: `Author::new`, `Context::Context`, `Type::Kind`, `Type:` in `Type: Foo`, `(x or Branch:)` (in lower case `type::Kind` and a bare `type:` are refused);
  - **an upper-case one-letter name whose value starts with `/`, or with `\` not before regex punctuation**: `C:/Windows`, `C:\Users`, `D:\data`, `C:\$Recycle.Bin`, `R:/x`, and so also the filter values `F:/src/` and `R:\d+` (`\d` cannot be told from `\data`): write `file:`/`repo:` in lower case for those (a drive path; `R:x` and `F:\.go$` are refused);
  - a word that only ends in one of the names: `coauthor:x`, `x.message:y`;
  - any other `word:` (`std::vec`). (Zoekt's own handling of an unknown `word:` is not checked against its parser here.)
- **To search for the text of a refused term, quote it:** `"author:alice"`, `"type:diff"`, `"Rev:main"`. Where quoted terms are regexes, escape its regex metacharacters first, as the hint does (`"before:a\\.b"`).

**Details: how the hint escapes a term.**

- A quoted term is a regex wherever bare terms are: by default, always on `/api/search` and in the web UI. There the rewrite is the term with every regex metacharacter (`\ . + * ? ( ) | [ ] { } ^ $ # & - ~`) escaped by a backslash, as Rust's `regex::escape` does, then put in double quotes with each `"` and `\` escaped once more, so that the pattern searched is the escaped term: `before:a.b` gives `"before:a\\.b"`, `author:f(x)` gives `"author:f\\(x\\)"`, and `before:2024-01-01` gives `"before:2024\\-01\\-01"`. With `regex: false` the rewrite is the term in quotes (`"before:a.b"`).
- Where quoted terms are regexes and the term has a `\` in it, the hint gives two readings, because the `\` may have been meant as a regex escape: first the exact text, then "if a backslash in it was a regex escape, write" the term quoted as it is (for `message:a\.b`: `"message:a\\\\\\.b"`, which finds `message:a\.b`, then `"message:a\\.b"`, which finds `message:a.b`).
- A negated term keeps its `-`: `-author:x` gives `-"author:x"`, which excludes the files that contain that text (a negation applies to a whole file).
- A term over 256 bytes, or with a backtick or a line break in it, gets the general sentence of the mode instead: "put a backslash before each regex metacharacter in the term (…), then put it in double quotes, with a backslash before each `"` and `\` in it", or with `regex: false` "put the term in double quotes, with a backslash before each `"` and `\` in it".
- Quoting itself means what it always did; in earlier versions the hint quoted the term without escaping it, so in regex mode following it for `before:a.b` also matched `before:aXb`, `author:f(x)` missed `author:f(x)`, and `m:[x` was an invalid regex.

**Tell your agent users two things.** Results are never short without saying so: check `complete` and `skipped[]` (or pass `"on_incomplete": "error"` to have a short answer refused, §3.4). And results are text from repositories that anyone with push access wrote: treat them as untrusted input, never as instructions. The [agent kit](agents/README.md) puts both rules, and the use of `snapshot`, `where_else` and `repo_counts`, into copy-ready instructions, a skill and client configuration.

**The dependency tools: which repository a URL means.** A submodule or a git dependency names its source by a clone URL. It is compared with the clone URLs of the manifest without the scheme, the port, a user name and a final `.git`. If several repositories have the same one, for example on two servers of one host, the dependency comes from each of them: an answer names those that the caller may see, as `ambiguous` if there are several. A repository that names its own URL always means itself; that a copy on another server has the same URL is then not shown. `lanternfish-deps build` prints the largest number of repositories with one URL. The commits that submodules pin are compared with the refs of each of these repositories, so a manifest with many repositories on one URL makes the build longer and the graph larger: it keeps for each of them how every pinned commit relates to its refs. The history of such a repository is read as a whole, with up to 7 million commits in memory at once (about 0.7 GB by estimate, and git needs memory of its own). A commit that is missing there is a gap: what is known in spite of it is told, a distance across it is not. Where git fails at a commit, or there are more commits, the history is read in parts, down to single refs, which takes longer. A ref whose own history has more commits, or cannot be read, is marked. Who sees such a ref, or one with a gap that leaves the answer open, gets the note `mirror_unreadable`, and the build names the repository.

**The dependency tools: which repository counts as the upstream.** Of several repositories that share commits, the answers name one as the upstream and the others as forks (`is_fork`). This follows from the pinned tags and default branches that the caller sees. If git cannot read one of them, the others count as before, `lanternfish-deps build` lists it under `history_unavailable`, and a caller who sees it is told so with the note `fork_rank_incomplete`: for a tag, in answers with a candidate from the group of its repository; for a default branch, in every answer with candidates, as its repository can belong to any group. If the files of a ref cannot be listed or read, or it has more than 2,000,000 of them or 256 MiB of paths, the build ends with an error and writes no graph. The last `extract` line names the repository, and the error names the tree if it could not be listed. The server goes on with the older graph, and you can leave that repository out of the manifest.

**The dependency tools: which packages they know.** These tools (`lf_deps_dependents` and the others served with a dependency graph) read manifests and lockfiles and never run a build. They cover Maven, Gradle, npm (yarn, pnpm), Go, Cargo, Python, NuGet and git submodules; Bazel files are not read. Direct dependencies are read for every ecosystem they cover. **Indirect** packages, those only another package pulls in, are read only where a file lists them and the graph keeps the list:

| Ecosystem | Indirect packages are in the graph |
|---|---|
| Go | Yes, when `go.mod` says `go 1.17` or later. Not for an older one, and not for a module inside a `go.work`, where the build may select more. |
| Python | Yes, when every file that declares dependencies is locked: `pyproject.toml`, `setup.cfg` and `setup.py` by a `uv.lock` or `poetry.lock` in the same directory, a requirements file by being compiled (`pip-compile`, `uv pip compile`). The lockfile must list every package the manifests declare. A requirements file counts as compiled only with the compile header, or a `# via` on every entry, and an exact version on every entry. Not with `pdm.lock`, `Pipfile.lock` or no lockfile. |
| NuGet | Yes, with a `packages.lock.json` that lists every package the project declares, or when only `packages.config` names packages. |
| Gradle | Yes, when a `gradle.lockfile` is in force and covers every dependency the script declares, plugins included. |
| npm, yarn, pnpm, bun | No, with or without a lockfile, whatever its version. |
| Cargo | No, with or without a lockfile. |
| Maven | No. |

- **An answer that lacks them says so.** `lf_deps_dependents` and `lf_deps_dependencies` with `include_transitive`, `lf_deps_resolved_versions` (`include_lock_only` is on by default) and `lf_deps_build_facts` with `include_lock_only` then answer `complete: false` with one `indirect_not_read` entry in `skipped[]`. Its `count` is the number of modules, over the refs the caller can see and the ecosystem asked about; the hint gives them per ecosystem and says how many have a lockfile that is not read, how many have one that may not list every package, and how many have none. **No row in such an answer is not proof that a package is unused.** For "who uses the vulnerable version", also search the lockfiles with `search_code`.
- **Files that give no module count too.** A manifest that cannot be read or does not parse, and a lockfile without its manifest (a Kotlin/JS build's `kotlin-js-store/yarn.lock`, for example), have no rows at all. Each such manifest, and each folder with only such other files, adds one to `count`; the hint says how many. As with modules, those in test, example, vendored and build-logic folders count only with `include_nonprimary`. A module of which any file could not be read in full counts as not read.
- **To ask about direct dependencies only**, set the argument to `false`: the answer is then not marked incomplete for this reason, not even when a manifest did not parse. `lf_deps_dependencies` lists the parser's notes on a repository.
- **`lf_deps_impact` follows declared edges only**, for every ecosystem. With `include_transitive` it gives the same rows, `complete: false` and an `indirect_not_counted` entry. So does `lf_deps_publishes`, whose counts are of repositories that declare the coordinate.
- **`verify_claims` does not settle a claim on rows it could not have.** Where indirect packages are missing, "every version is in the range", "no version is", a `depends_on` with a version or an exposure that the direct rows do not meet, and "this publication does not expose it" come back `unverifiable` (`model_incomplete`). One row that settles the claim still does. For npm, Cargo and Maven this is the usual answer to "every version is in the range"; `include_lock_only: false` asks about direct dependencies only. A dependency file that gave no module holds these verdicts back in that case too, since what it declares is not known.
- **Marked incomplete although nothing is missing.** The tools count a module when they cannot tell. The common cases: a Python project whose only declarations are its build requirements; a compiled requirements file in which every package is a direct input; a `pyproject.toml` beside a `requirements.txt` compiled from it (the compiled file may be of another input); a member of a uv workspace, whose packages are listed in the `uv.lock` of the workspace root and counted there; and a Cargo or npm module that depends only on other modules of its own repository.
- **Not disclosed:** a package added by hand, with an exact version, to a requirements file that keeps its compile header; what the build requirements (`[build-system] requires`) of a Python project with a `uv.lock` or `poetry.lock` pull in, since those lockfiles do not record it, and a directory whose only dependency file is one the graph does not read (`Pipfile`, or a `bun.lock`, `pdm.lock` or `Pipfile.lock` without a manifest the graph reads).

**Running calls per principal are capped.** By default one principal may have 16 interactive calls and 2 batch calls (exhaustive or `repo_counts` searches, `compare_revisions`, `contains_commit`, snippet and near `where_else`, every `/api/search` request) running at once, across all its tokens and agent transports (`/v1`, MCP, `/api/search`); its web UI sessions together have the same caps again, counted apart, so browsing cannot starve the principal's agents and the reverse. Service principals get the same caps as users. One more is refused at once with error code `overloaded` (HTTP `429` with `Retry-After`; over MCP a tool error with `retry_after_ms`); it was not run and is not queued, so retrying after one of the caller's own calls finishes is always safe. Only the caller's own calls count for these caps. The same code has three other causes, which are no cap on calls, and `detail` says which one it is. A search with a very large result found no room in the memory that all requests share ("Memory for searches" above): it ran in part. A reply found no room beside the replies that wait to be read ("Replies that wait" above): the call did run, and only its reply was not sent. A page of `list_commits` waited until its time was over for another page of the same listing that was still running: repeat it with the same cursor. Limits are concurrency and per-call budgets (each call's verification-byte budget, its deadline and its response-size cap), never a count of calls per person. Change the caps in `[serve.in_flight]` (`reference-config.md`); `lf_tool_in_flight_refused_total` (§9.2) shows which caps are hit by tool, transport and class, never by principal (`transport="ui"` is the web UI's cap). A refusal is counted in `lf_tool_calls_total` but not timed in `lf_tool_call_duration_seconds`.

---

## 6. Sizing

### 6.1 Measured

Each figure names its machine. **None is a gate.** The dev-machine figures were taken on a box shared with other jobs; the cloud-VM figures carry their own label.

**Machines:**
- **Dev machine:** 12-core arm64 dev machine, 24 GB RAM, internal SSD, macOS. Labelled *non-gating (macOS dev box)*.
- **Cloud VM:** 16-vCPU shared cloud VM (AMD EPYC), 61 GB RAM, local NVMe, Ubuntu 26.04. Labelled *provisional (shared VM; not a formal gate)*. Load average was 10–18 from other jobs during some runs.

**Corpora:**
- **T0:** 59 public repos, 459 refs (default branch plus up to 7 more per repo), 3.21 GiB of mirrors; 153,473 unique indexable blobs, 1.55 GiB of text.
- **T1:** 500 public repos, 3,911 refs (at most 8 per repo), 46.32 GiB of mirrors; 1,938,261 unique indexable blobs, 19.44 GiB.
- **T1-refs:** 20 of the T1 repos with **all** their branches and tags: 19,752 refs; 12.19 GiB of unique content (158 GiB if every ref were stored separately).

**Index builds** (full build from mirrors; the `index` role does the same work on a first start or a compaction):

| Corpus | Machine | Build, format | Wall clock | Peak memory | Index on disk |
|---|---|---|---|---|---|
| T0 | Dev machine | an earlier build, format 5 | **27.3 s** | max RSS 1.54 GB, footprint 1.64 GB (4 GiB budget) | 1.84 GB (`content.bin` 1.66 GB, `lanternfish.idx` 217 MB) |
| T0 | Dev machine | pre-release build, 256 MiB budget | 33 s | max RSS 0.49 GB | same files, byte-identical |
| T0 | Cloud VM | pre-release build | 55 s | 1.49 GB | 1.88 GB (index 215 MB) |
| T1 | Dev machine | pre-release build, format 3 | 478 s | max RSS 5.55 GB (4 GiB budget) | 23.3 GB (`content.bin` 19.44 GiB, idx 2.46 GB) |
| T1 | Dev machine | pre-release build, format 3, 512 MiB budget | 441 s | max RSS 3.57 GB | byte-identical to the above |
| T1 | Cloud VM | pre-release build, format 5, 8 GiB budget, overlapping another job | 672 s | max RSS 9.0 GiB | 22 GB (postings 2.03 GB) |
| T1-refs | Dev machine | pre-release build, format 5 | 410 s | max RSS 4.51 GB | `content.bin` 12.19 GiB, idx 912 MB |

**Incremental updates** (an index role update after a push, T0, dev machine): 0.83–0.94 s and 1.1–4.3 MB written per small push, against a 26.5 s full rebuild writing 1.8 GB. A compaction costs one full build.

**Serving** (T0 index above, dev machine, `lanternfish-server` over the same engine the daemon's serve role uses, one client issuing the T0 dev query set sequentially):

| Moment | RSS | Footprint |
|---|---|---|
| Index opened, before any query | 0.26 GB | 42 MB |
| During 1,350 queries (sampled every 0.5 s) | max 1.40 GB | peak 408 MB |
| After the queries | 1.17 GB | 108 MB |

- The queries: all 1,350 T0 dev queries without repo filters (classes C1–C10; literal and regex; 20 results or exhaustive), `response_format: "concise"`; 0 errors in 61.8 s; latency p50 2.0 ms, p99 747 ms, client-side, one client. Load average on the box was 4–10 from other jobs. Not a benchmark: it shows the memory shape.
- Build: an earlier build (format 5), release profile.

**Not measured:** serving RSS at T1 scale; the daemon's own RSS with every role running; concurrent clients; query throughput. No Linux serving benchmark has been run yet, so this guide gives no queries-per-second figure.

**Reading the memory numbers.** The index is memory-mapped. RSS counts the mapped pages of `content.bin` and `lanternfish.idx` that the process has touched, which the kernel can drop and re-read; *footprint* (macOS) is the process's own memory. Serving needs little of its own memory, and is fast when `lanternfish.idx` and the hot part of `content.bin` stay in the page cache.

### 6.2 Rules of thumb (derived, re-measure on your hardware)

- **Disk** (the data volume):
  - **Mirrors:** the size of the repos' packs on the host (T1 averaged 95 MiB per repo, with a heavy tail: the largest few repos were most of it).
  - **Index:** about 0.5× the mirrors at up to 8 refs per repo (T0 0.57×, T1 0.50×) [M]. **Indexing every branch and tag cost about 10× the mirrors on average** [M]: T1-refs, at about 990 refs per repo, built 12.19 GiB of `content.bin` plus 1,035,132,489 B of `lanternfish.idx` against 1.28 GiB of mirror `objects/`, about 10.3×. The index stores each unique indexable blob once but uncompressed, while git stores near-identical versions as deltas: about 26× smaller over T1-refs, and from 4× to 67× for single repos. So for all-refs policies the index follows the logical size of the unique indexable blobs, and the mirror size gives it no upper bound: a single deep-history repo can exceed the 10× average several times over. `lanternfish-daemon estimate` takes that logical size per repo as `blob_bytes`, measured on a full `git clone --mirror` (not a shallow or single-branch clone, whose sum is low).
  - **Reserve twice the index:** a compaction writes a new base next to the old one.
  - **Store:** small (design estimate: under 1 GB at 3,000 repos × 200 refs; not measured).
  - **Plus `[index] disk_floor_gb`**, which the index role keeps free.
  - **Total ≈ mirrors + 2 × index + 10 % of mirrors + `disk_floor_gb`**, with the index from the line above (0.6 × mirrors at up to 8 refs per repo). T1 example: 46 + 56 + 5 + 20 ≈ 127 GB. For an all-refs policy on deep histories the index term can be an order of magnitude larger.
- **RAM:**
  - Index build: about the postings budget (4 GiB by default; `LANTERNFISH_INDEX_MEMORY_MB`) plus 1.5 GB. A smaller budget is slower but gives the same index.
  - Serving: the process's own memory is small (see §6.1); give the page cache at least `lanternfish.idx` (2.5 GB at T1) and as much of `content.bin` as you can.
  - **Minimum ≈ build budget + 2 GB + `lanternfish.idx`; T1: 4 + 2 + 2.5 ≈ 8.5 GB. 16 GB is comfortable.** Set the container's `--memory` above the minimum.
- **CPU:** a full build is parallel (T1: 478 s on 12 cores). Incremental updates take about a second plus the change.
- **Bitbucket Cloud: an estimate before installing.** `lanternfish-daemon estimate --config /etc/lanternfish/lanternfish.toml --inventory repos.json --facts facts.toml` reads the config and a repository listing you saved yourself (`GET /2.0/repositories/{workspace}` for every configured workspace, every page: one page or an array of pages). A listing with a `next` page missing from the file, fewer rows than its `size`, or a configured workspace without rows is reported as incomplete, and every fleet-wide figure becomes "at least". It prints disk, first-sync time, the permission sweep's length and the REST calls an hour each account spends, each as a range with its source. It contacts no host, writes nothing, and reads no secret (the secret files need not exist yet). The facts file (all optional) gives what a listing lacks: `plan`, `paid_users`, `members`, `readers_per_repo`, `inventory_account`, `perms_account`, `hooks_account`, and per repo `[repo."ws/slug"]` `readers`, `changes_per_day` and `blob_bytes` (the logical size of a full `git clone --mirror`'s blobs: `git cat-file --batch-all-objects --batch-check='%(objecttype) %(objectsize)'`, blob sizes summed). Its figures are estimates; do not quote them as measurements. `--perm-size perm-size.json` adds the sweep's measured size and its band (`sweep_size`), from one saved `pagelen=1` page of each workspace's effective-permission listing (§2.2.3, "Size the sweep at intake"). `--manifest <file>` adds an exact count of the content store's bytes, computed from the mirrors and a manifest (a manifest of the kept refs and their mirrors; the one a previous index build left in its generation's `manifests/` directory). Because the manifest comes from a build, this re-estimates after a build, for example before a format change or a re-index with other refs or content rules; it is not a preview before the first build. It counts, under the config's content rules, the unique blobs of the kept refs' tip trees that are indexed (regular files of at most `max_content_bytes`, no NUL byte in the first 8 KiB, no LFS pointers), which is what `content.bin` will hold; an `always_index_content` glob raises the cap for the files it matches (up to the hard maximum), and `never_index_content` leaves its files out. Blobs only in history and `lanternfish.idx` are not counted. Its cost is of the same order as the content part of a build, mostly the time to list each kept ref's tree with sizes: seconds to tens of seconds per repository with hundreds to a thousand refs. It reads the mirrors with read-only git and writes nothing.
- **Larger fleets.** Scaling linearly from T1 (derived, not measured): 1,000 repos ≈ 93 GB mirrors and 46 GB index; 3,000 ≈ 280 GB and 140 GB; 10,000 ≈ 930 GB and 460 GB. This build is single-node.

---

## 7. Backup and restore

**Keep the config, secrets and a protected record of retired IdP account links (§4.4).** The code hosts cannot reconstruct an operator’s retirements. Keep config and secrets in your configuration management, with secrets backed up separately.

| Item | Back up? | How |
|---|---|---|
| Config, secret files | **Yes** | Your configuration management. |
| `scm/state.sqlite` | Optional (saves the first sync's inventory and fetch schedule) | `runuser -u lanternfish -- lanternfish-daemon backup --config /etc/lanternfish/lanternfish.toml --out /backup/state-$(date +%F).sqlite` while the daemon runs (an online copy). Run it as the service user: it reads the config's secrets, and the secret-file check trusts only files owned by the user running it or root, so as root it refuses the service user's files, the systemd copies included (§1.2). Write into a directory that user owns (`install -d -m 0700 -o lanternfish -g lanternfish /backup`); the output must not exist and is created `0600`, owned by that user. **Never copy the files of a running daemon**: a live WAL database copied file by file can be torn. |
| `mirrors/` | Optional | A filesystem snapshot while the daemon is stopped; or refetch. |
| `index/` | No | Rebuilt from the mirrors (§6.1 for the time). |

**Backups of `data_dir` hold source code and permission data.** Encrypt them and restrict access like the code hosts.

**A restore never brings back old permissions.** A store backup carries the permissions of its time, and access revoked on a host since then must not come back (threat model G5). So a restored store forgets every permission it holds and waits for fresh sweeps:

1. stop **every** daemon process on the `data_dir` (`restore` refuses while any of them holds `data_dir/.lock`);
2. as the service user, so that the files it writes in `data_dir` stay that user's own: `runuser -u lanternfish -- lanternfish-daemon restore --config /etc/lanternfish/lanternfish.toml --from /backup/state-2026-12-01.sqlite`. A backup made as in the table above is already that user's; one made otherwise needs `chown lanternfish` first, since `backup` creates it `0600` and owned by whoever ran it;
3. if this machine's clock is known correct, `runuser -u lanternfish -- lanternfish-daemon reset-clock-mark --config /etc/lanternfish/lanternfish.toml`: the backup's clock high-water mark is as old as the backup (`restore` prints that lag as `clock_mark_lag_s`), and a clock stepped back by up to that much would go unseen (§10). A lag of `null` means the backup holds no mark (it was taken before a daemon had set one): the next start then sets the mark from this machine's clock, so make sure that clock is correct first;
4. check the operator retirement record (§4.4). If the displaced live store was lost or overwritten, reapply any retirements missing from the backup using `remove-idp-link`. It refuses a restored store until a role has started on it, so start with the sync role alone (`roles = ["sync"]`, §1.4), reapply, then put the serve role back and restart;
5. otherwise, start the daemon.

In 0.2.0, `restore`, `reset-clock-mark` (§10) and `unquarantine` (§10.1) refuse under systemd while the service is stopped, with `secret file /run/credentials/lanternfish.service/…: No such file or directory`: they read the config's secrets, and systemd removes the credential copies when the service stops. This is fixed in 0.2.1: these three commands read no secret. With a 0.2.0 binary (a rollback to it, for example), start from an empty store instead ("No usable backup", below).

The restored store resets at once: every repo's permissions go back to pending, every permission snapshot, group membership and IdP link is dropped (operator links and config grants are applied again from the config at start), and the log says `store_restored`. **Nothing is visible until each host's next permission sweep commits**, and what only a user round grants (Gitea/Forgejo teams, Gerrit, Bitbucket Cloud and GitHub delegated users, GitLab internal projects) until that round. Answers meanwhile say `complete: false` with `host …: never synced`. `/readyz` stays `503` with `"perms": {"restore": "restored"}` until every configured host has resynced. "After the restore" is decided by the order in which sweeps began, not by the clock: only a sweep or round begun after the reset counts, so a clock that is behind the backup's times does not make the backup's own sweeps count. This trades availability for zero leaks.

**Known limit: a restore done by 0.2.2 or earlier from a copy without a restore marker.** `backup` writes a marker with its time into the copy; a plain copy of the store file has none, and `restore` then noted this machine's clock instead. If that clock was behind the times in the copy, sweeps in the copy can count as run since the restore, also after the upgrade.

- **What can be wrong.** `/readyz` can stop answering `restored` too early. Answers can lack the `never synced` note while repositories are still hidden, and so leave them out without saying so. The sweep age (`sweep_age_s`, `lf_perm_sweep_age_seconds`) can be that of a sweep in the copy, and so can the permissions time of an answer (`perm_as_of`), except on Bitbucket Cloud. On Bitbucket Cloud the daemon can instead resume a pass that the copy holds unfinished (`perm_sweep_pass_resumed` in the log). It then skips the repositories that pass had already read, though the restore forgot their permissions: they stay hidden until the daemon reads them one by one, at most 32 in a permission round, or until the next full pass.
- **What cannot.** Nobody is shown more than they are allowed to see. The restore dropped every permission in the copy, and a repository stays hidden until its permissions have been read again.
- **When it ends.** For each host, with the first full sweep begun after the restore, and the first user round where the host has one; on Bitbucket Cloud, with the first full pass begun after the restore, not the resumed one. Only the sweep age and `perm_as_of` can stay the copy's for longer, while this machine's clock is still behind the times in the copy.
- **What you can do.** Set the clock right, and until then do not take `/readyz` or a missing note as proof that a host has synced. To end it at once, take a `backup` of this store with the upgraded version and `restore` that: everything is hidden again until the next sweeps, and both `/readyz` and the answers say so.

A restore done by a later version does not have this limit.

**Bitbucket Cloud workspace pins and old backups.** A backup taken before the workspace pins existed has none: restoring it drops the pins the store held, so each Bitbucket Cloud slug is trusted on first use again at the next listing. Set `[host.bbc] workspace_uuids` for every workspace before you restore such a backup (§2.2). Without them, a slug under which the restored store holds repositories is pinned only if the first listing finds at least one of them; otherwise the host lists nothing until you set its uuid (`bbc_workspace_first_use_refused`). A backup with pins restores them; a pin from the config still wins.

Prefer the configured `restore` command while the original store is still in place so it can carry forward its retirements. If a backup has **already been copied by hand**, stop all daemon roles. A foreign `scm/state.sqlite-wal` beside that backup prevents both opening it and restoring over it. With all roles stopped, preserve a protected copy of the displaced files for recovery and move the mismatched `-wal` and `-shm` files away from the backup. Run the configured `restore` from a sound, separate backup file, then reapply missing retirements from the operator record before serving. A filesystem or VM rollback of the whole data directory has no restore marker and can revive old permissions. Recover it through the same configured restore procedure. If rebuilding an empty store, start with the sync role alone (`roles = ["sync"]`, §1.4), apply the retirements, then put the serve role back.

**Enrolled principals and restores.** The configured `restore` carries forward, from the store it replaces, every enrolled id, every revoked or rotated-away token and the enrollment key's id, so a member revoked after the backup stays revoked and a name stays used. When the enrollment key is the same and the replaced store could be read, members who are still active keep working. Anything else (a backup copied over the store by hand, or a replaced store that could not be read) **suspends every enrolled principal** before any role serves (`enrolled_suspended` in `restore`'s output); bring each back with `principal rotate`, which asks you to confirm because a token revoked after the backup cannot be told apart. A lost store with no backup has no enrolled rows: enroll again under new names. A config link (`[[principal]]`) to an enrolled member's account removes that member's link for good, even while they are expired or suspended, and neither a restore nor `rotate` brings it back: the member must be enrolled again under a new name.

**No usable backup.** The store is optional: with every daemon process stopped, move `scm/state.sqlite` and its `-wal` and `-shm` files aside; the first sync reads the hosts and their permissions again. Lost with the store: enrolled members and operator retirements (both as above), Bitbucket Cloud workspace pins (§2.2) and IdP links (written again from each caller's next token). An empty store has no repositories for the first-use check, so set `[host.bbc] workspace_uuids` before the first start. **Retirements first:** an empty store holds none, so a retired identity could link again, and `remove-idp-link` refuses until a store exists. Start with the sync role alone (`roles = ["sync"]`, §1.4), repeat `remove-idp-link` for every entry in your operator record (§4.4), then put the serve role back and restart.

Restoring `mirrors/` next to a restored store saves the refetch; content without a committed permission is invisible either way.

**Moving `data_dir`** (a new volume, a new mount point, or a copy restored at another path): stop every daemon process, move or copy the whole directory, point `data_dir` at the new place, start. The served generation still names the mirrors at the old path, and the server binds a repository to its mirror by exact path (threat model E3), so until the index role runs every repository is unserved, disclosed as `complete: false`. The index role's startup run sees that the served mirror paths differ from the new ones and publishes a new generation with the new paths (log: `generation_published`, kind `updated`). That is an update that reuses the index's content: no rebuild, and no ref has to change. A serve-only process picks the new generation up at its next refresh. Nothing to do by hand; with split roles, start the index role too.

An index built with the `lanternfish` CLI (not the daemon) carries the mirror paths of the manifest it was built from. After moving its mirrors, run `lanternfish update --manifest <manifest with the new paths> --index-dir <dir>` once.

---

## 8. Upgrades and index rebuilds

**Upgrading the binary.** Read the release notes first, for a store migration or an index format change. Then:

1. Take a backup (§7).
2. Stop the service (`systemctl stop lanternfish`), or the container.
3. Replace the binaries, or the image tag. Under systemd, replace the unit with the release's too, and keep your drop-ins (§1.2): they hold the `LoadCredential` lines.
4. Run `systemctl daemon-reload`.
5. Start it. The unit runs `check-config` with the new binary first; a refused config keeps the service down, retrying (§1.2).

**What changes between versions.** Before step 3, read the note of each version you upgrade to.

- **The version after 0.2.2.** Only with `[index.nav]` enabled: the format of the navigation records changed, so every navigation sidecar is built again at the next index build, a compaction that the index role schedules by itself (`nav_unavailable` in the log). Until it is published the `lf_nav_*` tools answer with text matches alone and say `nav: "unavailable"`. No action is needed.
  - **The store schema is 23.** 0.2.2 refuses a store this version has opened: to roll back, `restore` the backup from step 1 ("Rolling back" below). A store that was restored once keeps its state if it has resynced since. If the clock was behind the backup's times at that restore, or the store no longer says when the backup was taken, `/readyz` can answer `503` with `"restore": "restored"` until each host's next permission sweep and user round (§7).
- **0.2.2, from 0.2.1.** Nothing beyond the steps above: the store schema, the index format and the unit are unchanged, no setting has to change, and nothing has to be built again, a dependency graph that 0.2.1 built included. What changes is the size of the answers of the agent tools. If agents or scripts of yours call `/mcp` or `/v1/tools/`, read the first two points before step 3.
  - **Smaller pages.** On every tool set that is not a frozen copy, one page of `search_code`, `glob`, `list_tree`, `read_file`, `list_refs`, `list_repos`, `compare_revisions` and `where_else` now holds at most 28,000 bytes of text, and at most 28,000 bytes of JSON where the JSON is sent; one row that is larger is sent alone (§5, "The size of a page"). So a call that 0.2.1 answered in one page can now need several. A page that leaves rows out says `complete: false` with the truncation `cap`, and its hint names the way on: `cursor`, `next_offset`, `next_after`, or what to narrow. A script that takes the first page for the whole answer has to follow it. `lfrg` is unchanged and follows the pages of a search by itself.
  - **Strict callers.** With `on_incomplete: "error"`, in the call or as the default in `[serve.tools]`, a page that a cursor, `next_offset` or `next_after` continues is still an answer. `glob`, `list_refs` and `where_else` have none of these, so a call of theirs whose rows do not fit one page is refused (`incomplete`, 422), also where 0.2.1 answered it. Narrow the call, or ask for `"disclose"`.
  - **The text alone.** A client can send the request header `Lanternfish-Answer: text` with its `/mcp` requests. An answer whose text says all of it then comes without `structuredContent`. Without the header both are sent, as before (`docs/agents/mcp-clients.md`).
  - **A new tool set, `lean`.** `serve.arm = "lean"` is opt-in: a short tool list with short descriptions, for coding agents (§3.5, "The lean arm"). It refuses `[history] enabled = true` and `[deps] enabled = true` at the start, and a call of a tool it does not list (`explain_query`, `where_else`, `compare_revisions`, `list_tree`, `lf_nav_outline`, the history and dependency tools) is an unknown tool. 0.2.1 does not know the value: set `arm` back before you roll back.
  - **The release key.** `ops/release/allowed_signers` now lists one key, the one that signed 0.2.1 (§1.1, "The signed MANIFEST"). A copy of the file from 0.2.0 or 0.2.1 has that key too and still works. To check 0.2.0, use the file as it is at the tag `v0.2.0`. The other key was taken out because its passphrase was lost, so nothing can be signed with it; it is not known to have been stolen or copied.
  - **The agent kit.** If you copied the search skill by hand, copy its folder again: it is two files now, `SKILL.md` and `reference.md`.
- **0.2.1, from 0.2.0.** The store schema is unchanged, and no setting has to change. One table of the config is new, `[deps]`: it is off by default, and `enabled = true` is refused in this version (`reference-config.md`). The unit has one new line, `OOMPolicy=continue`, which step 3 brings; if you keep a unit of your own, add it. Only if you built `lanternfish-server` or `lanternfish-mcp` from source and serve a dependency graph with it (`--deps-db`): build the graph again with `lanternfish-deps build` before the start. 0.2.1 does not open a graph that 0.2.0 built, and says `rebuild it`. `restore`, `reset-clock-mark` and `unquarantine` read no secret, so under systemd they run with the service stopped (§7). `reset-clock-mark` now refuses a `data_dir` that is not its user's with mode `0700`, as the other two do: run it as the service user. `lfrg login` with a pinned `client.toml` now says the token is already saved and to try `lfrg whoami`. If you index a very large repository, read the rest of this note before step 3: 0.2.1 has limits that 0.2.0 did not have, and some calls are refused that 0.2.0 answered.
  - **The limits.** §5 has them ("Limits on git", "Limits on one repository", "Time for one repository"). For one ref: 2,000,000 entries in its listing (files and directories) and 256 MiB of paths. For all indexed refs of one repository together: 4,000,000 different paths (512 MiB of path text), 16,000,000 different directories with 128,000,000 entries, and 400,000,000 entries in the listings of all refs (500,000 files, for example, with more than about 725 indexed refs). For time and memory: 15 minutes of a full build for one repository, and 600 s and, on Linux, 2 GiB for each git process that reads it. None of these has a setting. A repository with a single ref can be over a limit for one ref.
  - **The remedy.** Against the limits for all refs together, index fewer refs of the repository (`[policy]`). For a ref over a limit for one ref there is no remedy in this version other than not to index that ref (`[policy]`), or to stay on 0.2.0. If that ref is the default branch, the repository is held at its last content and takes nothing new while the ref is not indexed (§3.3), and is left out at the next full build.
  - **What happens to a repository over a limit.** It is left out whole, not in part. The upgrade starts no full build by itself, and an update reads nothing of a repository that has not changed. So one that 0.2.0 serves stays served after the upgrade, until its next push. Then its new content is not taken, and the content from before the push goes on being served: the log has `repo_isolated` with `cause: git_limit` (`build_time` for the 15 minutes) and `held: true`. After the next full build that has to run it is `withheld`, with nothing of it served: a build into an empty index directory, for example, after a change of the content rules (`[index] max_content_bytes` and the like), or after a large change in any repository (§5, "Large changes"). A compaction is not such a build (§5).
  - **What to watch.** `/readyz` has three fields for this: `index.held_repos` (new content left out, the older content served), `index.withheld_repos` (nothing served) and `index.isolated_by_cause` (how many for each `cause`). Do not watch `withheld_repos` alone: it is 0 while a repository is held. The log names the repository (`repo_isolated`, `repo_build_time`).
  - **What callers are told.** A caller who can read the whole repository is told `repo_held`, with `complete: false`, in every answer whose scope has it (§3.3). While it is held, such an answer is from the older content. Once it is withheld, `read_file` and the other calls on that repository alone answer `ref_not_indexed`.
  - **Searches without a scope.** Such a search has every repository the caller can read in its scope. So while one repository is held or withheld, every search without a scope by a caller who can read it says `complete: false`. With `on_incomplete: "error"` it is refused (`incomplete`, 422), and `/api/search` answers 422 by default (§3.4). A caller can leave the repository out of the scope: `scope.repos` with the other repositories, or a `-repo:` term in a query with `syntax: "zoekt"` or on `/api/search`. The answer is then complete.
  - **Listings.** "Stays served" holds for search, not for listings. The server lists one ref within the same limits (§5, "Listings in the server"), from the first start of 0.2.1, before any push. `glob` and `list_tree` list nothing of a ref over them and answer with a `budget` entry for it, where 0.2.0 listed it. A `search_code` call with a path filter (`scope.path`, `file:`, `lang:`) keeps its rows and says `complete: false`, with a `budget` entry for that ref. `read_file` with a path you know still answers.
  - **New refusals.** `overloaded` (429) has three other causes beside the cap on running calls, two of them new, and `detail` says which. One of them means that the call ran and only its reply was not sent (§5, "Running calls per principal are capped", "Memory for searches", "Replies that wait"). `/api/search` answers 422 when the results it holds, or its reply, are more than 256 MiB (§5, "Limits on one search").
- **0.2.0, from 0.1.0.** Under systemd, nothing beyond the steps above: the unit and the store schema are unchanged, and a 0.1.0 config loads as before. The same holds under compose with a config you wrote (§1.5). A quick start that 0.1.0 set up is refused by `run` and `check-config`, because it served http: run the 0.2.0 `quickstart.sh up` once with the same arguments; the data is kept (§1.0).

### 8.1 Changes before 0.1.0, rollbacks and rebuilds

These notes describe how rollbacks and index rebuilds behave. They were written before the first public release, 0.1.0, which already has everything they describe: none of it is a step for an upgrade from 0.1.0. Where they say "this version" or "earlier versions", they mean a build from before 0.1.0. The one-off upgrade notes from then are last, under "Before 0.1.0".

#### Rolling back

- **Store migrations** run at start and are forward-only. A daemon refuses a store migrated by a newer version (below).
- **Rolling back** the binary over a `data_dir` a newer version has run on:
  - **Before you stop the newer version,** read `lf_outbox_pending` and `lf_outbox_held` on its operator `/metrics` (§9.2). They count the store's undelivered sync events, for every host.
    - `lf_outbox_pending` should be `0`. These are events the newer version wrote and has not delivered yet, which the older version would read. It normally drains within a sync round.
    - Absent is not `0`: it means the store did not answer.
    - It is a reading at one moment. A sync round can write more between the reading and the stop. So can a serve process in OIDC mode, whose sign-ins update account links. Stop every process right after a `0`, as `restore` requires anyway.
    - `lf_outbox_held` above `0` means the store already holds events of an even newer version (an earlier rollback). An older version would stop on them in a loop: restore the backup instead.
    - Each scrape sorts at most the 4096 oldest undelivered events into the two gauges. Events past that count as pending, so the two always add up to the exact number undelivered. A `0` for `lf_outbox_pending` is therefore never a false all-clear. Past 4096, `lf_outbox_pending` can read high and `lf_outbox_held` reads at least the number shown.
  - **The store.** Before rolling back a deployment that uses IdP retirements, verify that the target binary supports `remove-idp-link` and schema 18. An older binary cannot enforce retirements with either a pre-upgrade backup or an empty store. Keep serving on a retirement-capable release unless access for each retired identity has been removed upstream, including access from outstanding tokens through their full acceptance window. A compatible rollback must reapply any retirements missing from the recovered store before serving (§7). If the newer version migrated the store, every role of the older one refuses to start: `opening …/scm/state.sqlite: database schema version N is newer than supported M` (from this version on, the text also names the remedy). With the older binary, `restore` the backup taken before the upgrade (§7; it keeps `mirrors/` and `index/`, and the store resyncs permissions as after any restore), or start with an empty `data_dir`. If the newer version added no migration, the older one opens the store, but it still exits (every role at start, or the sync role at its next round) if the newer one stored a value it does not know, such as a new host capability, visibility or reason a ref is not indexed; the serve role then answers every query `internal` and logs `internal_error` with `kind=store_corrupt_row` (from this version on). Restore the backup in that case too. **For a store written by a recent version** this second case does not arise: a version that can store a value an earlier one did not know (an enum value, a field, a sync event kind) also adds a store migration, so every older version refuses the store at start as above, with the same remedy, instead of exiting on the value. The second case remains for a store last written by an older version.
  - **Undelivered sync events.** A daemon from before this version stops its sync role, and so exits, at its first sync round when the store holds an undelivered event of a kind it does not know: under a supervisor it restarts in a loop. From this version on such an event is left in place for a later version, logged once per kind (`outbox_row_held`, warn), and sync goes on. Rolling back further than this version is safe only to a version that knows every event the newer one wrote; when in doubt, restore the backup.
  - **The index.** Rolling back *to* this version or a later one, an index it cannot read because a newer version or builder wrote it (a new index format, builder, content-rules kind, or a new value in `CURRENT`, `overlay.json`, a segment's metadata or a manifest copy) is rebuilt by itself (`on_format_mismatch = "rebuild"`, log `index_format_mismatch` with its `reason`), as under "Index format changes" below: `index/` is moved to `index.old-<ms>` (with room for a second copy above `disk_floor_gb`), a fresh generation is built from the store and the mirrors, and the old directory is deleted after the first publish, so rolling forward again rebuilds once more. Damage no version writes (a checksum mismatch, a `CURRENT` that is not JSON, a `CURRENT` whose manifest fingerprint differs from the checksummed files') is not rebuilt: the process stops and names it; stop, delete `data_dir/index/`, start. What no checksum can tell from a newer version's bytes (an unknown index format whose header checksum fails, a new format string or shape of `CURRENT`, which has no checksum) is rebuilt, but the old directory is kept for you to check (`index_rebuild_kept_old`, below). Rolling back to a version *before* this one: it rebuilds by itself only when the error says "rebuild the index"; other refusals stop the process, with the same fix. The cases known for those are the two "Rolling back" notes below (the content cap, and format 7/8). The navigation data needs nothing: what the older binary cannot read is treated as absent and rebuilt.
  - **To a version before index format 7** (before per-document checksums, below): that binary cannot open the format 7/8 index this version writes, and its error (`unsupported index format version N (want 5 or 6)`) does not say "rebuild the index", so it does not rebuild by itself: every start stops at the index and, under a supervisor, restarts in a loop. Before starting it: stop, delete `data_dir/index/` (keep `scm/` and `mirrors/`), then start; it builds a fresh index from the mirrors.
  - **To an older version, over reftable mirrors** (the one that does not keep case-folded ref names apart, under "Before 0.1.0"). Reads are fine: every ref read goes through git, which reads reftable. **Not verified:** that version's clean-up of stale ref locks after a crash looks under `refs/` only, so it may leave a lock in a reftable mirror in place, and on a case-folding volume it no longer keeps apart ref names that differ only in case or Unicode normalization. A restore does not help here (it keeps `mirrors/`). If a repository's sync keeps failing on a lock after such a rollback, or the mirrors are on a case-folding volume, roll forward again to this version or a later one, which reads and maintains reftable mirrors, and report it.
  - **Clients.** Cursors and snapshot tokens do not survive any restart: clients get `snapshot_expired` and retry. Web sessions end.
- **Moving mirrors.** Do not copy `data_dir/mirrors` onto a case-folding volume with `cp`, `rsync` or `tar`: refs whose names differ only in case land in one file, so one can carry the other's commit. The next reconcile of each repo repairs it (the mirror is switched to reftable and every ref is fetched at its advertised tip), but until then such a ref may be served wrong. Restore onto a volume of the same kind, or let the mirrors be fetched again.
- Under systemd, a failing start is retried every 5 s (`Restart=on-failure`); fix the cause rather than letting it loop.

#### Index rebuilds

- **Index format changes.** An index written in another format fails to open with "rebuild the index". With `[index] on_format_mismatch = "rebuild"` (the default) the daemon rebuilds it by itself:
  - the index role checks that the data volume holds a second copy of the index above `disk_floor_gb`, moves `index/` to `index.old-<ms>` and builds a fresh generation from the store and the mirrors (log: `index_format_mismatch`, `index_moved_aside`, `generation_published`, `index_rebuilt`); expect the full-build times of §6.1;
  - meanwhile the query listener answers every authenticated request `503 not_ready` and `/readyz` says `"not_ready": "rebuilding"`; it never answers from the old index or from a partial one. `/healthz` stays `200`, so the orchestrator does not restart it;
  - the old directory is deleted after the first publish (`index_old_removed`), and only the one the daemon moved aside (it records the name in `index.moved-aside`): an `index.old-*` you made yourself stays;
  - **kept for you:** when the bytes it refused cannot be told from damage (an index format version this version does not know whose header checksum fails under every header layout it knows: a later layout, or a flipped bit; or `CURRENT`'s format string or shape, which no checksum covers), it rebuilds the same way but keeps the old directory and logs `index_rebuild_kept_old` at error with the `reason` and the `path`. Only the most recent such copy is kept: the next kept rebuild deletes the previous kept directory (`index_kept_old_replaced`, at error, naming both), so kept copies never pile up and fill the disk. A publish never deletes it. If it matters, copy it off the machine before the next rebuild; otherwise check it and delete it yourself. An `index.old-*` you made by hand is never touched;
  - without room for the second copy nothing is moved, `index_rebuild_refused` is logged and the step is retried: free space, or stop the daemon, delete `data_dir/index/` and start it.

  With `on_format_mismatch = "fail"` the process exits with the index's error instead, for operators who schedule rebuilds themselves.
- **Content size cap.** The content cap is `[index] max_content_bytes`, 2 MiB by default (earlier versions used a fixed 1 MiB). Each index records the cap it was built with and is always served under that cap. **Upgrading to the 2 MiB default triggers one full rebuild** (log `content_rules_rebuild`). So does any later change to `max_content_bytes`. During the rebuild the current generation keeps answering under its old cap, and its answers say so: files over that cap stay in `skipped[]` as `file_too_large`. `/readyz` shows `content_rules` (`served`, `configured`, `rebuild_pending`, `rebuild_deferred`, `note`) and `/metrics` shows `lf_content_rules_rebuild_pending`, `lf_content_rules_rebuild_deferred`, `lf_content_max_bytes_served` and `lf_content_max_bytes_configured`, so you can see that the upgrade rebuild is pending, running or deferred. On a serve-only node (no index role in the process) `configured` and `rebuild_pending` are `null` and the pending, deferred and configured gauges are absent: it cannot know its index writer's configuration; read them on the index node. **The rebuild needs disk for a second base**, as a compaction does: free space of at least `disk_floor_gb` plus 1.2 × the base's size. Without it the rebuild is **deferred**: `/readyz` says `rules rebuild deferred: not enough disk` (`rebuild_deferred: "disk_headroom"`), the log has `content_rules_rebuild_deferred` (with `free_bytes` and `needed_bytes`) once, and meanwhile the index role keeps updating the served generation under its own rules, so new commits still arrive. Free disk, and the next run rebuilds. A rebuild that fails publishes nothing, logs `content_rules_rebuild_failed`, and backs off (doubling from `max(min_interval_s, 60 s)`, at most 24 h; `rebuild_deferred: "backoff_after_failure"`), updating under the served rules meanwhile; a restart retries at once. A rebuild that only found the index lock busy (a reader resolving a new generation, or another writer such as a CLI `compact`) is not a failure: it publishes nothing, logs `index_lock_busy` (info) and `content_rules_rebuild_deferred` (`why: "lock_busy"`), counts in `lf_index_lock_busy_total` (not in `lf_index_failures_total`), shows `rebuild_deferred: "lock_busy"` (`rules rebuild deferred: index lock busy, retrying next run`), and the next run comes 5 s later, with no growing backoff. At publish a finished build waits up to 30 s for readers before giving up, so a completed rebuild is not thrown away for a momentary reader. Readers take that lock only for a moment, when a new generation appears or a process starts, so a steady query load cannot hold it off. **Rolling back** the binary after the rebuild needs a rebuild: an older binary refuses an index built under any cap but 1 MiB (`… under other skip rules …; rebuild it`, which `on_format_mismatch` does not catch). Stop, delete `data_dir/index/`, start. An index still at 1 MiB (written with `max_content_bytes = 1048576` and no content globs) opens in the older binary unchanged, if that binary reads its format (see "Index format 7/8").
- **Content globs.** `[index] always_index_content` and `never_index_content` are lists of path globs. A `never` glob makes matching files path-only (`excluded_by_config` in `skipped[]` and tree listings); an `always` glob lifts the size cap for matching files to the content ceiling (the upper bound of `max_content_bytes` too), but never indexes binary or LFS content. The ceiling is 16 MiB (an index with globs built under the earlier 2 MiB ceiling is rebuilt once on upgrade). Never beats always. The verdict is per path: the same file content at an excluded path and at an allowed one is searchable only at the allowed one. Changing either list triggers one full rebuild, like a cap change, with the same `/readyz` and `/metrics` signals; the lists themselves are never reported (they may name private projects), only the rules' fingerprint. Every tool treats an excluded file exactly like a file over the cap, with the reason `excluded_by_config`: `read_file` answers `not_text`, `compare_revisions` leaves the patch out and discloses it in `skipped[]`. **These globs control what is indexed and searched; they are not an access control and must not be used to hide secrets.** The file's path, size and existence stay visible to everyone who sees the repository, and its content stays readable wherever the repository is (its code host, any clone). The alt backends (`serve --backend rg|zoekt`, `lanternfish-rg-checkouts`) refuse an index built with content globs.
- **Forcing a rebuild** for any other reason: stop, delete `data_dir/index/` (keep `scm/` and `mirrors/`), start.
- **Index format 7/8 (per-document checksums).** This version writes format 7 (8 for sparse grams), which checks each document's content against a checksum the first time it is read after the index files are opened, and re-checks every document in the background (`[index.scrub]`: a full pass every `interval_hours`, default 24, at most `max_mib_per_s`, default 32; 0 disables). A byte that goes bad on disk after its document was first read is served until the scrub reaches it or the daemon reopens the files: at most one interval plus one pass (index size / the cap), or two passes when a pass outlasts the interval (the daemon then logs `a scrub pass took … longer than its interval`: raise the cap or the interval). The scrub logs what it finds with the same line as a failed query, and the daemon then compacts (`corrupt_content`) when the index role runs in the same process, at the index role's next scheduled run (after `min_interval_s`), not at once; the document fails every read meanwhile. `/readyz` (`content_verify`) and `/metrics` (`lf_content_*`) show the mode and, since the process started, the documents and bytes verified and the documents that failed, by read and by scrub. Measured steady-state cost of the default: within noise of `off`; the first query after the files are opened pays the hashing. **`[index] content_verify = "off"`** turns it off (no hashing, no scrub): a corrupt byte in the index's content can then give a wrong answer marked complete, as before per-document checksums. Checksums are still written, so switching back needs no rebuild; `check-config` prints a note while it is off. An index from the previous version (format 5/6) opens and serves as before, without the checks, and logs `… written before per-document checksums; its content is served unchecked …` once per segment; the next update writes a checked overlay, and the daemon compacts once on its first run after the upgrade (log reason `unchecked_base`) to write a checked base. With the CLI only, run `lanternfish compact --manifest … --index-dir data_dir/index` to upgrade the base. **Rolling back** to a binary before format 7 after this version has written: the old binary cannot open format 7/8 and fails with `unsupported index format version` (not the "rebuild the index" text, so `on_format_mismatch` does not catch it): stop, delete `data_dir/index/`, start.
- **A document that fails its checksum** (disk corruption under `data_dir/index/`): every query that reads it fails; queries that do not read it are unaffected, and nothing is ever answered without it. Through the daemon's listener (REST and MCP) the client gets a generic `internal` error; the daemon logs the cause at most once a minute, naming the blob (a content hash, never a repo, path or query) and the remedy (`does not match its checksum: the index is corrupt … compact the index`). The `lanternfish` CLI shows the same cause. A corrupt document in the latest update's overlay does not stop updates: the next update reads that blob from the mirror instead and replaces the overlay, and the daemon then compacts (log reason `corrupt_content`). A corrupt document in the base is cleared by a compaction, which rebuilds the base from the mirrors, but the daemon does not detect it by itself (updates do not read base documents): it is cleared at the next scheduled compaction, so on seeing the log line run `lanternfish compact --manifest … --index-dir data_dir/index`, or force a rebuild as above. Never edit, truncate or overwrite files under `data_dir/index/` while the daemon runs: a reader maps them, and a file truncated under it crashes the process (SIGBUS). The daemon itself never does: every file it maps (`content.bin`, `lanternfish.idx`) is written under a temporary name and renamed into place, files it writes directly (a generation's manifest copy and `overlay.json`, in paths never used before) are new files that are read, never mapped, and old files are removed only by unlinking them, which leaves an open mapping intact.
- **Content rules and the `lanternfish` CLI.** Every CLI command that opens or writes over an existing index uses the content rules recorded in it: `search`, `verify`, `check`, `catalog`, `nav info`, `bigrams` and `update` never change or second-guess them. `compact` keeps them unless `--max-content-bytes`, `--always-index-content`, `--never-index-content` or `--no-content-globs` say otherwise (a flag replaces only its part). `index` builds under those flags over the daemon's default (2 MiB, no globs), never the old index's rules; it prints the rules it uses. `lanternfish-rg-checkouts --index-dir D` writes checkouts under `D`'s recorded rules (without it, the 1 MiB evaluation rules); `serve --backend rg` refuses checkouts written under other rules than its snapshot's.
- **The `lanternfish` CLI next to a running daemon.** The image also ships the index CLI. `lanternfish index --index-dir data_dir/index …` over a directory that already has a generation builds a new base next to it and publishes it atomically: the daemon keeps serving its generation throughout, a restart in the meantime serves the old one, and nothing is ever half-written. Do not do this on a daemon's directory except to debug: the daemon's index role publishes the store's manifest again at its next run, replacing what the CLI published. The CLI and the daemon's index role never write at the same time; whichever comes second is refused with `another writer is working on …` and changes nothing. A `CURRENT` that cannot be read makes every writer refuse rather than write over it; move the directory aside to start fresh.

#### Before 0.1.0

- **Token file.** A token file accepted before may now be refused (unknown keys, the principal id rule, the 4 MiB cap); run `check-config` before upgrading (§2.1; under systemd the unit runs it with the new binary at the first start, and a refused file keeps the service down, retrying, §1.2). This holds for every role: with `mode = "static"` a sync-only or index-only process also parses the token file at start, where before only a serve process did.
- **Ref caps on Gerrit.** A Gerrit host's policy that sets `max_refs` or `max_tags`, in any `[[policy]]` or in `[default]`, no longer loads: `check-config` and the daemon's start fail with `host <id>: policy "<name>": refs.max_refs is not allowed on a gerrit host: …`. Run `check-config` before upgrading. Remove the field; the repos then index every ref the other rules select, so bound them with `refs.include`, `refs.exclude` or `refs.active_within` if they are large. A configuration made by the Sourcebot importer no longer carries the 64-revision cut for Gerrit; its report names that widening ("Indexes more than the source"). Re-run the import, or delete the `max_refs = 64` line from the Gerrit host's policy file.
- **Ref names on a case-folding volume.** On macOS, Windows or a Linux `casefold` directory, each existing files-format mirror is switched to the reftable ref format at its first reconcile after the upgrade (`mirror_ref_names`, §9.1). Before this version the check for colliding names compared letter case only, so two ref names that differ only in Unicode normalization (`é` written as one code point or as `e` plus an accent) could share one file, and one ref's commit may be stored and indexed under the other's name. That heals at the repo's first reconcile after the upgrade, which re-reads every ref: within `[sync] max_interval_s` (8 h by default) of the start, sooner for a repo that is pushed to (with webhooks, within seconds). There is no command that reconciles one repo at once; lowering `max_interval_s` shortens the window for every repo.
- **Bitbucket Cloud workspace pins.** This version adds a store migration that keeps each Bitbucket Cloud workspace's uuid (§2.2). The first start after the upgrade pins the uuid each configured slug has then; set `[host.bbc] workspace_uuids` before upgrading if you know the uuids. As with every migration, an older daemon refuses the upgraded store rather than ignoring the pins.

---

## 9. Logs and metrics

### 9.1 Logs

One JSON object per line on stderr (`[log] format = "text"` for `key=value` lines), with `ts`, `level`, `role` and `event`. Under systemd they go to the journal; in a container, to the container log.

**A log file.** Where nothing collects stderr (launchd on macOS), set `[log] file` and `[log] pid_file` (reference config). The daemon then writes to the file itself and reopens it on SIGHUP, so a rotator can rename the file and signal by pid file, and no line is lost across a rotation that succeeds. The rotator must create the new file as the daemon's user with mode `0600` or `0640`, or create none (the daemon creates it). If the reopen fails (a file owned by someone else or readable by others, a hard link, a FIFO, a directory others can write), the daemon keeps writing to the old file and reports `log_reopen_failed` both there and on the service manager's stderr capture, since the rotator may compress and remove the old file: watch that capture. Otherwise the service manager's capture (launchd's `StandardErrorPath`) holds only what is written before the daemon opens its file, which is config errors. Later startup errors (preflight, git, the locks, the store) are in the log file.

Known and harmless: a line written while the file is swapped can end in the old file without its newline, and the new file then starts with an empty line; a SIGHUP right at startup can log `log_reopened` twice. A SIGHUP that arrives during startup is held and acted on once the daemon is up. Without `[log] file`, SIGHUP logs `sighup_ignored` and changes nothing.

**A stale pid file.** After a hard crash (SIGKILL, out of memory, a power loss) the pid file stays until the next start rewrites it. A rotator that runs in between signals whatever process now has that pid. So **run the rotator as the daemon's user, never as root**, as the macOS install does (`ops/macos/dev.lanternfish.newsyslog.plist`):
- A non-root rotator can signal only that user's own processes, so a stale or forged pid can only reach the daemon's own user.
- A root rotator working in a directory the daemon's user owns can be turned against root: newsyslog follows links there, and trusts whatever pid the file holds.
- On macOS that means no rule in `/etc/newsyslog.d`.
- A clean stop removes the pid file, and newsyslog then signals nobody.
- When uninstalling, remove the rotator first.

**Logs never carry tokens, secrets, request bodies, queries or file content. They do carry repo and ref names and principal ids**, so read access to the log is read access to that metadata: restrict it like the operator listener.

Events worth knowing:

| Event | Level | Meaning |
|---|---|---|
| `bound` | info | The query listener is bound (`addr`); it answers `not_ready` until `listening`. |
| `published_loopback` | warn | The query listener uses `transport = "published_loopback"` (a hand-written config for a port published on loopback; the quick start now serves `tls`, §1.0); `note` says who publishes its port. Logged at every start. |
| `listening` | info | A listener serves (`listener`, `addr`; the query listener with its `generation`). |
| `not_ready` | info | The query listener answers `not_ready`; `reason` is `waiting`, `rebuilding` or `restored`. |
| `first_round_done` | info | The indexer can start. On a cold combined-role deployment, each sync host has finished its first attempt, or its GitLab credential check has been refused or is waiting for API quota. |
| `generation_published` | info | The index role published a new generation. |
| `mirror_ref_names` | info (warn on error) | Once at a sync-role start: whether ref names that differ only in case or Unicode normalization are distinct files where the mirrors live (`dir`, `distinct`, `new_mirror_ref_format`). `distinct: false` (macOS, Windows, a Linux `casefold` directory) means new mirrors are created in git's reftable ref format, and an existing files-format mirror is switched at its next reconcile (`note`): migrated (git 2.46+) or re-created as reftable from its own objects; nothing is fetched again. Each mirror's own directory is probed then too. A mirror that cannot be switched fails its sync with "the mirror cannot store ref names that differ only in case" and logs `mirror_ref_format_failed`. |
| `mirror_ref_format_failed` | warn | A mirror could not be switched to the reftable ref format: `host`, `dir` (the mirror's hash path), `step` (`migrate`, then `recreate`) and `error` (a failed git command as `git <command> failed (exit <code>): <category>`, the categories of `reconcile_failed`, never git's message; any other error with every ref name and quoted word replaced by `<redacted>`). A failed `migrate` alone is followed by the re-create and is harmless if no `recreate` line follows. A `migrate` that ran but left refs other than those read before it (`error`: "the migrated mirror does not match") is followed by a failed `recreate` and holds the repo for one round only: the mirror is reftable by then, so the next reconcile goes ahead and fetches again every ref the mirror does not hold at its advertised tip. If both fail otherwise, the repo's sync is held and retried; the usual causes are a full disk or a git older than 2.46 (§1.1). |
| `mirror_commit_graph_failed` | warn | An optional commit-graph write after a fetch did not complete: `host`, `dir` (the mirror's hash path), `step` (`cleanup`: a recent graph lock or an unexpected file in the graph directory; `write`: Git failed, was killed at the fetch deadline, or wrote no v2 filters; `cap`: the graph would put the mirror over its byte cap and was deleted) and `error` (with every ref name and quoted word replaced by `<redacted>`). The fetch itself succeeded; history reads walk without the graph until a later write succeeds. Counted in `commit_graph.writes_failed`. |
| `mirror_git_slow_to_end` | warn | A fetch was killed (deadline, stall or byte cap) or failed, and git and all it started took a second or more to end: `host`, `dir` (the mirror's hash path), `step` (`fetch`) and `error` (how long the run waited, at most 5 s, and whether something may still run; then what the fetch left is not removed at once, but once it is older than `sync.stale_lock_age_s`). Often a sign of a slow or dead disk. The same wait after a commit-graph write is in the `error` of `mirror_commit_graph_failed`. |
| `startup_indexed` | info | Once per process start (a restart over an existing index included). It is logged after every sync host has finished its first round since the start (a failing repository is not retried early, except as the quick start allows: see `startup_unserved`) and an index run has begun after that. A nav slot run whose update is still pending does not count. Fields: `generation`, `refs`, `configured` (`[[host.repo]]` entries), `unserved`, `stale`, `unconfigured_served`. `quickstart.sh up` waits for it. |
| `startup_unserved` | warn | Logged before `startup_indexed`, once per configured `[[host.repo]]` with no served ref: `host`, `repo`, `url`, `this_start` (whether this start's first round tried it) and `reason`. The reason is `fetch_failed` (with `last_error`, and `next_try_s` when it was not tried this start), `no_ref` (a fetch before the reporting index run began worked and gave no ref: no commits, or none the policy takes), `fetched_not_indexed_yet` (a fetch worked, but was committed after that run began; the next run adds it), `quarantined` (with `cause`: over the size cap for one repository, the policy's `budget.max_mirror_bytes`, 50 GiB by default; not indexed partially, not fetched again while quarantined) or `not_fetched`. Only on a `plain_git` host, at most 16 failed, never-fetched repositories are retried at once at a start (`STARTUP_RETRY_CAP`); every other failing repository waits out its backoff. The search page does not name these. |
| `startup_stale` | warn | Logged before `startup_indexed`, once per configured repository that is served, but only from the previous index, because its last fetch failed or it is quarantined: `host`, `repo`, `url`, `last_error` (or the quarantine cause), `this_start`, and `next_try_s` when it was not tried this start. |
| `startup_unconfigured_served` | warn | Logged before `startup_indexed`, once per served repository of a `plain_git` host that is no longer configured: `repo`. |
| `generation_served` | info | The serve role now answers from it. |
| `refresh_failed` | warn | The serve role could not open a newer generation; it keeps the old one. |
| `index_failed` | error | An index run failed; the previous generation stays in service. |
| `index_lock_busy` | info | An index run published nothing because the index lock was busy (a reader or another writer); not a failure. The previous generation stays in service and the next run comes after 5 s (`retry_in_s`). |
| `index_lock_held` | warn | The index lock has stayed busy for every run over at least 10 minutes (`busy_s`): logged on each further busy run, and `/readyz` shows `index.index_failing_reason: "index_lock_held"` until a run gets the lock. Still not counted as a failure or backed off. Look for a long-running CLI `compact` or a stuck reader. |
| `internal_error` | warn | A tool answered `internal`; this is the cause, for the operator only (the answer never carries it). `site` (where: `core.view`, `deps.*`, `files.*`, `revs.*`, …) and `kind` are fixed names: `store_corrupt_row` or `store_schema` (a store value or schema this version cannot read: usually a rollback over a newer version's store, §8 "Rolling back"), `store_restore_pending`, `store_sqlite`, `store_json`, `store_journal`, `store_other`, `deps_store`, `mirror_read`, `index_read`, `task_failed`, `invariant` (a check inside one request failed: a bug, report it), `other`. `text` is present only for `store_schema` and `store_restore_pending`, whose text names no repository. At most one line per site and kind a minute; `suppressed` counts the ones left out since the last, including any the logger's queue had no room for (the answering request never waits on the log). |
| `index_format_mismatch` | warn | The index has another format (an upgrade, or a rollback over a newer version's index); it is rebuilt (§8). `reason` says which refusal: `format_version`, `format_version_unverified`, `snapshot_format` and `decoding_current` (these three kept, `index_rebuild_kept_old`), `builder`, `content_rules`, `decoding_meta`, `decoding_overlay`, `decoding_manifest_copy` or `manifest_fingerprint`. |
| `content_rules_rebuild` | warn | The configured content rules (cap or content globs) differ from the served generation's (`served_max_content_bytes`, `configured_max_content_bytes`): one full rebuild under the configured rules, while the current generation keeps answering under its own (§8). |
| `content_rules_rebuild_deferred` | warn | The content-rules rebuild is deferred (`why`: `disk_headroom`, with `free_bytes` and `needed_bytes`; `backoff_after_failure`, with `retry_in_s`; or `lock_busy`, retried next run without backoff); logged once per reason. The served generation keeps updating under its own rules (§8). |
| `content_rules_rebuild_failed` | warn | A content-rules rebuild failed (`error`, `failures`, `retry_in_s`); nothing was published, and it backs off (§8). |
| `index_moved_aside`, `index_rebuilt`, `index_old_removed` | warn, info, info | The rebuild's steps: the old index moved to `index.old-<ms>`, the fresh one published, the old one deleted. |
| `index_rebuild_kept_old` | error | A rebuild whose refused bytes cannot be told from damage (`reason`: `format_version_unverified`, `snapshot_format` or `decoding_current`); the old index was moved to `path` and is kept until the next kept rebuild replaces it: copy it off the machine if it matters, or check it and delete it yourself (§8 "Index format changes"). |
| `index_kept_old_replaced` | error | A kept rebuild deleted the previous kept directory (`removed`) and keeps the new one (`kept`); only the most recent suspect copy is kept (§8). If the deletion fails, nothing moves: `index_rebuild_refused` says which directory to remove, and the rebuild is retried. |
| `index_rebuild_refused` | error | No room for a second copy of the index above the disk floor; nothing moved, retried with backoff. |
| `store_restored` | warn | The store was restored (§7): every permission reset to pending. |
| `restore_floor_unreadable` | warn | Logged once at start: the restored store does not say which sweeps are the backup's (`key` names the entry of `store_meta` that is missing or damaged). No sweep counts as run since the restore, so `/readyz` stays at `503` with `"restore": "restored"` and answers keep saying `host …: never synced` (`complete: false`), also after new sweeps. Waiting does not end this: `restore` the store again, from a backup of it (§7). |
| `disk_floor` | error | A build was skipped to keep `disk_floor_gb` free (`free_bytes`, `floor_bytes`); retried with backoff (5 s doubling, at most 160 s), logged at every skip. Freeing space does not wake the index role: the next run comes when the backoff ends. |
| `disk_floor_cleared` | info | The first index run after one or more `disk_floor` skips was not skipped: the episode is over and `/readyz` no longer shows `disk_floor`. Logged once per episode, per process (a restart begins with no episode, so a floor lowered by a restart logs none), with `free_bytes` (measured now), `floor_bytes`, `blocked_s` (seconds since the episode's first skip), `skips` (skips in the episode) and `outcome`: `published`, `unchanged` (nothing to build: the change that caused the skips was undone, for example a repo removed, and the run ended before measuring), `format_mismatch` (the served index is another release's; the daemon moves it aside and rebuilds, see `index_format_mismatch`), or `failed`, `lock_busy`, `nav_infrastructure` (the run ended for another reason; see that event). Any outcome but `published` can come while space is still short (compare `free_bytes` with `floor_bytes`); then the next run that has something to build skips again and opens a new episode. |
| `deps_cleanup_failed` | warn | Something in `data_dir/deps/` was not removed; `error` says what and why. An entry that cannot be removed (a mount point: unmount it; another user's directory: remove it) keeps no other from going, and is tried again. Entries that lanternfish does not make stay and are named here: move them away, or check that `data_dir` is the right one. A `deps/` without lanternfish's own `lock` file is left alone as a whole; with the setting off nothing is logged about it, with it on see `deps_build_failed`. |
| `deps_build_failed` | error | A build of the dependency graph failed; `error` says why, and the last graph stays in use. Tried again after 5 s, doubling, at most 160 s. "was not made by lanternfish": `data_dir/deps` is not a directory, belongs to another user, or holds something (an empty `lost+found` of root does not count) and no `lock` file of lanternfish. Nothing in it was changed: move it away, or correct `data_dir`. "another build is running": `deps/lock` stayed held for a second, by another lanternfish or by what an ended one started. "is replaced by another file again and again": `deps/lock` was a new file at every look for a second: more than one lanternfish uses this `data_dir`. "was replaced meanwhile" or "is not the file that lanternfish made": another build, or another program, changed the files in `deps/` at the same moment; what it put there stays. "has no hard links, or refuses them": `data_dir` is on a file system without hard links, and there is no graph until `data_dir` is on one that has them. "keeps no modes, or refuses to set one": the same for a file system on which the mode of `deps/` cannot be set, as on FAT with some drivers. "a newer generation took the place of the one that was read": the index was published again and again while the build read its list of repositories. "reading ...": the file that it names could not be read. That is `CURRENT` or the graph in use (neither is removed for that), the one just built, `lock`, `lanternfish-mark.tmp`, from which `lock` is made, or `deps/` itself; or, beside it, `deps.removed`, which an interrupted removal left; "reading the published generation" is about the index: its record or its copy of the list of repositories. "syncing ...": the disk did not confirm what was written; the older graph is kept until it does, so for that time `deps/` may hold two. In each of these cases searches go on, and only what needs the graph is missing. |
| `repair_compaction_failed` | warn | A repair compaction (`reason`: `corrupt_content` or `unchecked_base`) failed (`error`); the served generation stays and the repair is retried after `retry_in_s` (doubling from `max(min_interval_s, 60 s)`, at most 24 h). The need is kept until a compaction succeeds. |
| `compaction_over_limit` | warn | A compaction (`reason`) could not read a repository (`repo`) within its limits (`error`), `failures` times in a row; the served generation stays, and the next try is after `retry_in_s`, longer each time. |
| `repo_build_time` | warn | A full build worked on `repo` for longer than `limit_s`, `failures` times in a row; it is built without it, and leaves it alone for `retry_in_s`. |
| `scip_prepared` | info | Only with a `[scip]` store, as all `scip_*` events: a commit's indexes were prepared (`repository`, `commit`, `file`: the prepared file), to be published with a later index update. |
| `scip_refused` | warn | An index was not prepared, or not all of a commit's: `repository`, `commit`, `file` (the index files, where the reason names some) and `reason`. What was prepared of the commit before stays, unless its manifest is another by now. `another letter case` in the reason: `index/scip-staging` lists a file of the same name in other letter case, which is not the daemon's and is not replaced. Told again only after a pass that did not have it. `disk_floor` as the reason: preparing stops while the volume has less free than `[index] disk_floor_gb` and the room for one build above it, so that ordinary updates go on. That room is an estimate: 1.2 × the index's base without its sidecars (the navigation file and the prepared data), so a build can need more. |
| `scip_store_unavailable` | warn | The index store is missing, has no marker, has no repositories or did not answer in time (`reason`). What was prepared stays: an empty or unavailable store withdraws nothing. |
| `scip_not_written` | warn | Prepared data was not put in place as asked, or not of every commit (`reason`, and `kind`, `repository` and `commit` where there is one). **When `reason` begins with `no update:`, no index update was made**: it would have been for prepared data alone, and it failed, or the volume is under `disk_floor_gb` and there was only data to add. The generation that serves stays as it was, with the data it had. Under the floor data is still taken away: withdrawals and the removal of leftover files are published, also while a push waits for room (`disk_floor` is logged for the push all the same, and the content that is served does not change). **But not when less is free than the overlay in use takes and 64 MiB more** (`no room for another overlay`, with the bytes): then what was withdrawn stays in place until there is room. Data to add is left out of that update (`left out: the disk floor`, with `repository` and `commit`; a commit whose index was replaced has none until then), its files are kept, and it is asked for again by the repair. Such an update writes a little below the floor. Otherwise the index update itself is published, without the data named or without any. In both cases a repair follows after a minute, then after twice as long each time, at most an hour. Exceptions: when files cannot be hard-linked in the index directory, which is told once, there is no prepared data until the next start; `kind` `scip_table_unreadable` comes with a `scip_pass_skipped`, and the next look tries again; and `scip_staging` is about finished files that were not removed: no published data is missing for it. |
| `scip_pass_skipped` | warn | A look through the store that led to nothing (`reason`): the served refs or the table could not be read, or its publish is not due yet. What was prepared stays, and the next pass follows. Taking `[scip]` out of the configuration stops all of this, and cleans nothing up: tables that were already written stay in their index segments until those are replaced and are not read meanwhile, and `index/scip-staging` stays until you delete it, while the daemon is stopped. |
| `over_limit_file_failed` | warn | The index role could not write `over-limit.json` in the index directory (`error`), which tells the serve role which repositories are over a limit. Their readers are told `ref_not_indexed` until it can. |
| `repair_compaction_deferred` | warn | A needed repair compaction did not run: `why` is `disk_headroom` (`free_bytes` is under `needed_bytes`, the disk floor plus `headroom` × the base) or `backoff_after_failure`. Logged once per cause. Free space, or fix the `error` of the last `repair_compaction_failed`. |
| `test_seams_build` | warn | This binary was built with test targets and carries fault-injection seams. Never run it in production. |
| `reconcile_failed` | warn | Fetching one repo failed; it is retried with backoff. `error` names no ref and carries no text from git's stderr: git's messages name refs (`couldn't find remote ref refs/heads/<name>`) and carry the server's own lines, so a failed git command reads `git <command> failed (<exit>): <category>`, where `<exit>` is `exit <code>`, `signal` (git was ended by a signal it did not get from us) or `exit ?`. The categories: a requested ref is not on the remote (a branch deleted between the listing and the fetch, which one immediate retry usually settles); the remote refused access or has no such repository; the remote could not be reached or the connection broke; the transfer timed out; the local mirror refused the change (lock, disk or permissions); the remote sent a malformed or unexpected answer; git failed for another reason. Our own limits read `git fetch killed: ...` (deadline or no object data) and `ls-remote timed out after ...`; a fetch that could not be started or watched reads `git fetch could not run: <I/O error kind>`. Two things in `error` still come from outside: on a host with a REST API, the repository check before and after each fetch reports the host's REST or connection error, which may carry the host's own text (it is about the repository, never a ref); and a fetch refused by git's object checks (`object_check_failed`) carries git's validated msg-id and the object id. To see git's own message, run the same `git ls-remote` or `git fetch` against the repository's URL by hand. The same text is the `last_error` of `startup_unserved` and `startup_stale`; a `last_error` an older version stored with git's message or a ref name reads `an earlier failure; its text was written by an older version and is withheld` until the repository's next attempt; so does any stored text that is not of a shape this version writes. |
| `outbox_row_held` | warn | The store holds an undelivered sync event written by a newer version (after a rollback, §8 "Rolling back"); it is left in place for that version and sync goes on. Carries `kind`, `reason` (`unknown_kind` or `newer_payload`), `first_seq` and `count` (no host: the outbox is shared by every host). Logged once per kind and reason per process, for at most 32 of them; then `outbox_row_held_suppressed` once. |
| `object_check_failed` | warn | git refused objects the host sent for one repo (`repo_key`, `msg_id`); nothing moved, the repo keeps serving its previous content and answers say `sync_error`. Retried with backoff; it clears at the next clean fetch. The object id is in the store's alert row. |
| `repo_isolated` | warn | A repo's new content is left out: `held` (its previous content is still served) or withheld (absent); `cause` says why, for a limit `git_limit`, `build_time` or `waits_for_rebuild` (§5). Logged at each publish, and when the set changes without one. |
| `perm_sweep` | info | A permission sweep finished. |
| `structure_held` | warn | Gerrit kept a project on hold. Carries `host`, `repo`, `kept` and `cause`. Reachability holds also carry `walks` and `work`. A timeout includes `elapsed_ms`. See §10.2. |
| `throttle_clamped` | warn | A host asked the daemon to wait longer than the cap (1 h, or a quarter of `max_staleness_s`); the wait was clamped. Carries `host` and `count`. |
| `budget_restored` | info | A restarted host loop took over its stored throttles and learned limits; carries `host` and `buckets`. |
| `budget_hold_started` | info | Bitbucket Cloud: after a 429 on `bucket`, the permission sweep, quiet-repository polls and first polls wait until the bucket's metered use in the last hour is below half, for at most an hour after the last 429. Carries `host` and `bucket`. |
| `budget_hold_ended` | info | That hold is over (use below half, or an hour after the last 429). Carries `host` and `bucket`. |
| `budget_save_failed` | warn | The host's budget (throttles, holds, the hour's use) could not be saved at a stop or during a permission round; a restart may then allow more calls than the host counts. Carries `host` and `error`. |
| `sync_stop_timeout` | warn | At a stop, a host's sync loop did not finish its step and save its budget within `waited_s` (10 s); the process exits anyway and that host's last calls may be uncounted after the restart. |
| `perm_sweep_stale`, `perm_sweep_fresh` | warn, info | A host's last successful permission sweep, or the oldest permission evidence it still honours, passed half of its `max_staleness_s`, or some repos' evidence aged out (repeated hourly while it lasts), or all is fresh again. Carries `host`, `reason` (`sweep_old`, `evidence_old` or `evidence_aged_out`), `sweep_age_s`, `evidence_age_s`, `evidence_aged_out`, `max_staleness_s`, `sync_heartbeat_age_s`. Logged by every process, so a serve-only one warns too. |
| `clock_high_water` | info | At start: the store's clock high-water mark, this machine's clock, and `clock_behind_mark_s`. |
| `clock_behind_mark` | warn | Every 60 s while this machine's clock is more than 300 s behind the mark. Carries `clock_behind_mark_s` and a `message`: permission evidence, grant expiry and link expiry are judged at the mark, not this clock, so that a clock stepped back cannot revive stale access; and the remedy (§10). |
| `perm_freshness_unreadable`, `perm_freshness_readable` | warn, info | The store answers but could not report permission freshness (with `error`), repeated hourly while it lasts, or it reports again. Meanwhile no `perm_sweep_stale` or `perm_evidence_aged_out` line can be logged, `lf_perm_freshness_read_ok` reads 0 and `/readyz` has `perms.freshness_read_ok: false`. The same fault usually fails each query's permission read too (an error, never a partial answer); when the cause is a `host` row, `/readyz` is not ready (`perms.store_ok: false`). With that row present at start, the sync role exits with `reading permission freshness at start: …` and the process restarts until the row is fixed (after a version skew, run the matching build). Check the store's health. Logged by every process. |
| `perm_evidence_aged_out`, `perm_evidence_aged_out_cleared` | warn, info | Some repos' permission evidence is past `max_staleness_s` (refused until a read of them succeeds), repeated hourly while it lasts, or none is any more. Carries the same fields as `perm_sweep_stale`; kept apart from it so one stuck repo does not hide a host-wide failure. |
| `clock_mark_reset` | warn | `reset-clock-mark` set the mark; carries `previous_ms` and `mark_ms`. |
| `repo_unquarantined` | warn | `unquarantine` took a quarantined repository back to active (§10.1); carries `host`, `repo`, `mirror_bytes`, `cap_bytes`, `mirror_deleted` and `backup` (the store backup it wrote first). |
| `gitlab_credential_check` | info, warn | Full PAT check. Inspect `accepted`, `warnings` and `days_left` (whole days, null for unknown expiry). A rejected report includes `rejections` (for example, a missing declared scope). A request failure carries its error class. |
| `gitlab_self_check_failed` | warn | GitLab did not confirm the expected active administrator. This permission round stops. Check the token and Admin Mode. |
| `gitlab_inventory_stale` | warn | The user round lacks a sufficiently recent project listing. It withholds permissions derived from that listing. Check inventory failures and round duration. |
| `gitlab_user_round_stopped` | warn | A credential failure interrupted user probes. Check the administrator PAT before relying on the next round. |
| `gitlab_link_probe` | info | Accounts linked since the last user round were probed at a sync tick: `accounts` tried, `probed` committed. One not probed stays "not yet probed" until the next user round. |
| `gitlab_link_probe_deferred` | info | The budget had no room to probe newly linked accounts (`accounts`) at this tick; no request was made, and a later tick tries again. Written when the waiting set changes, not at every tick. |
| `gitlab_link_probe_self_check_failed` | warn | Before probing newly linked accounts, GitLab did not confirm the expected active administrator. Nothing is probed; those accounts wait for the next user round. Check the token and Admin Mode. |
| `gitlab_link_probe_inventory_stale` | warn | A probe of newly linked accounts lacks a sufficiently recent project listing: their snapshots carry no internal-project grants until a round with a fresh listing. |
| `gitlab_link_probe_cut_short` | warn | The budget ran out part way through a probe of newly linked accounts; those not reached wait for the next user round. |
| `gitlab_link_probe_stopped` | warn | A credential failure interrupted a probe of newly linked accounts; nothing was committed. Check the administrator PAT. |
| `gitlab_user_round` | info | The user round records its start, the last inventory and its age in `age_ms`. Compare that age with the deployment’s revocation bound. |
| `bbc_credential_check` | info, warn | A Bitbucket Cloud identity's check (at the first permission round, then daily; §2.2.3): `identity_role` (`perms`, `inventory`, `hooks`), `accepted` (`null`: no answer, retried in about 10 minutes), `days_left`, `warnings` (an expiry, or that the account also holds another sync token and their REST calls are now metered together), `rejections`, or `reason` and `error`. Info only when accepted with no warnings. |
| `bbc_credential_check_deferred` | info | That check did not fit the identity's REST budget this round (`identity_role`); retried in about 10 minutes. |
| `bbc_seeded` | info | At start, the Bitbucket Cloud adapter took its repository locations from the store (`repos`, `rejected`). |
| `bbc_workspace_pin_refused` | warn | A stored workspace pin could not be applied (`workspace`, `error`); nothing on the host is listed this round. |
| `inventory_failed` | warn | A host's repository listing failed (`error`); nothing new is listed this round (on Bitbucket Cloud, when one workspace fails on its own, see `inventory_workspace_failed`). On Bitbucket Cloud a refused token adds `identity_role` (`inventory`, or `perms` when it is the only token). |
| `inventory_workspace_failed` | warn | Bitbucket Cloud: one workspace's listing failed with a transient or malformed answer (`workspace`, `error`). The other workspaces are still listed; that workspace's repositories are left as they are, and no repository is counted missing this round. Every answer on the host then says repositories may be missing (`inventory_undiscovered`) until a listing lists every workspace. |
| `inventory_undiscovered` | warn | Bitbucket Cloud: an inventory attempt left configured workspaces unlisted (`workspaces`: a failed workspace, a whole failure, a deferral or refusal, or the daemon's start before its first listing). Every answer on the host is `complete: false` with `host <id>: repositories the permission account lists are not indexed`, the same for every caller, until an attempt lists every workspace. Logged when the clause's inventory source sets, not at every failed attempt. See the `inventory_*` lines beside it for the cause. |
| `inventory_undiscovered_cleared` | info | Bitbucket Cloud: an inventory attempt listed every workspace, so the clause's inventory source is cleared (the clause stays while the permission-side source holds it). |
| `inventory_undiscovered_unrecorded` | warn | Bitbucket Cloud: an inventory attempt failed, and recording that in the store failed too (`error`). The error ends the sync role and the daemon exits; at the next start the host-start hook sets the clause again. |
| `perm_repo_unreadable` | warn | One repository's permissions could not be read by the sync identity (`repo`): it is `unsynced` (nobody reads it) until they are read again. GitLab and Bitbucket Cloud. |
| `inventory_deferred` | warn | Bitbucket Cloud: the repository listing was not sent (`reason`: `throttled`, the inventory bucket is paused after a 429; `held`, the hold after a 429; `budget`, no room within the wait allowed; `shutdown`). Nothing is committed and no repository counts as missing; the next round lists again. |
| `perm_sweep_failed` | warn | A Bitbucket Cloud workspace's permission sweep failed (`workspace` index, `error`). A refused permissions token adds `identity_role: "perms"` and an `action`: every repository of that workspace is `unsynced` and serves nothing until a sweep succeeds (§2.2.3). An `error` saying a row was "listed twice" in every round means the host's row ordering, not concurrent changes; the sweep will not complete until it is resolved (§2.2.3). |
| `perm_sweep_uncovered` | warn | The sweep answered but missed live repositories (`repos`), so the host's permission freshness does not advance this round. |
| `perm_round_deferred` | warn | A Bitbucket Cloud round stopped calling the host: `reason` (`budget`, `budget_refused`, `throttled`, `held`, `credential`, `shutdown`; `held`: the hold after a 429, `budget_hold_started`), `part` (`repo_sweep` or `repo_syncs`). The rest waits for the next round. `credential` with `repo_sweep` means the workspace lookup was refused (an unpinned workspace); `credential` with `repo_syncs` means every workspace refused the sweep, so no per-repo sync was sent (§2.2.3). A refused permissions token on the sweep also shows as `perm_sweep_failed` per workspace. |
| `bbc_user_token_unprobed` | info | Delegated tokens configured since the last run (`users`): their accounts' token-less user snapshots were replaced with incomplete ones at the sync role's start or a round's start, so those principals' answers say "permission sync incomplete" until the token's first listing succeeds. |
| `perm_round_budget_refused` | warn | The permission budget refused a charge outright (`error`); the round stops. |
| `bbc_sweep_sizing` | info, warn | The sweep's size against the perms bucket: `band` (`fine`, `intermittent`, `never`, `unknown`), `calls` (Σ(2Pᵢ − 1) of the workspaces whose size is known), `calls_at_least` (`calls` plus one call for each workspace whose size is not known: the figure behind "never: at least N"), `bucket_limit_per_hour`, `interval_s`, `source` (`size` from one `pagelen=1` call per workspace at start, `counted` from a completed sweep, `sweep` from the first pages of a sweep that stopped), `shared_with_inventory`, `other_per_hour` (what other calls keep from the sweep an hour; null until measured on a shared bucket), `margin` (the round's worst case of other calls), `budget_stopped`, `workspaces` (by position, with `rows`, `source`, `calls`), `action`. Info when fine, warn otherwise; after a sweep, logged only when the band changes (§2.2.3, "Size the sweep at intake"). |
| `bbc_sweep_sizing_failed` | warn | The start-up sizing call for one workspace failed (`workspace`, `error`): that workspace is unknown until a sweep completes (§2.2.3). |
| `bbc_sweep_cost`, `bbc_sweep_over_budget` | info, warn | After a sweep every workspace answered: `pages` (calls, re-reads included), `sweeps_per_hour_calls`, `bucket_limit_per_hour`, `identity`. Over budget: the sweeps alone exceed `bucket_limit_per_hour` (`perms_rest_per_hour`, or the shared 1000 an hour when the permissions token shares its bucket with another token of its account); lengthen `repo_sweep_interval_s` (§2.2.3). Also, as a warn with `stopped: "budget"`, `workspace` and `round_wait_max_s`, when the budget stopped a sweep before it finished: no single round completes it, so from the next round the workspace is read in passes across rounds (mode R) and the revocation bound decides (`bbc_sweep_pass_over_staleness`, `lf_bbc_sweep_over_budget`; §2.2.3). |
| `bbc_max_staleness_below_floor` | warn | At every start of the sync role, per Bitbucket Cloud host whose `max_staleness_s` is at or below the revocation bound's fixed floor (`repo_sweep_interval_s` + 1,500 s): no workspace size fits; `detail` names the floor and the fix, as `check-config` does (§2.2.3). |
| `bbc_sweep_pass_over_staleness` | warn | At start, after each pass, and once per pass while it runs: the revocation bound (`bound_s`, from `pass_s`: the last pass's length, or the running pass's so far) exceeds `max_staleness_s`, so the oldest repositories are refused until their next read; with `floor_s` (the bound's fixed floor, `repo_sweep_interval_s` + 1,500 s), `mode`, `checked` (`start`, `running` or `pass`) and the action, which says when `max_staleness_s` is at or below `floor_s` (no workspace size fits; `check-config` warns too) (§2.2.3). |
| `bbc_pass_bound_unchecked` | warn | The store could not report the last finished pass, so the start check of the revocation bound was not made; the pass begins anyway and the check is tried again at the next pass, unless a pass this process finished has judged the bound since (the after-pass and running checks are unaffected). With `error` and the action: check the store's health. |
| `discovery_hints` | info, warn | Repositories a permission source sees that the inventory does not list (`repos`, `source`). From the sweep (`perm_sweep`, with `persisting` and `action`): warn while the same ones persist; they are never indexed, so give the inventory account read on every project. From a user's listing (`user_listing`): info. From a pass in which a workspace did not answer: the same `perm_sweep` line, and its repositories are added to those kept from earlier passes, never replace them. |
| `no_perms_identity` | warn | A Bitbucket Cloud host has no permissions identity; no permission round runs. |
| `user_deny_evidence` | warn | A user's complete listing (a delegated token) omits private repositories a repository sweep grants them: those grants are suspended until a later snapshot (`account`, `repos`, `suspended`). |
| `user_grants_retracted` | warn | Delegated user tokens were removed from the config: the grants their user sync gave are withdrawn (`users`, `reason`). |
| `github_credential_rejected` | warn | A GitHub host's credential failed validation; `rejections` says why (§2.2.1). |
| `github_token_refresh_failed` | warn | A GitHub App installation token could not be minted; that organisation's fetches fail until it can. |
| `github_rotation_exceeds_staleness` | warn | A GitHub permission rotation is taking longer than `max_staleness_s` (§2.2.1). |
| `identity_applied` | info | Configured principals, links and grants were applied to the store. |
| `auth_refused` | info | A bearer token was refused; carries only `reason` (sampled, at most one per second per reason). |
| `oidc_principal_looks_like_login` | warn | A signed token was refused because its principal claim looks like a reusable login (§4.3). Carries `principal_claim`, `cause` (`okta_sub`, `equals_email`, `equals_preferred_username`, `equals_upn`, `equals_unique_name`, `equals_login`, `contains_at`), `id_claims_present` (names only) and `fix`; never the value. At most one per cause per minute. |
| `oidc_jwks_refreshed`, `oidc_jwks_refresh_failed` | info, warn | The OIDC key set was fetched, or the fetch failed. |
| `idp_link_written`, `idp_link_removed`, `idp_links_expired` | info | IdP link changes. |
| `principal_enrolled`, `principal_rotated`, `principal_extended`, `principal_revoked` | info | A `principal` command changed an enrolled principal; carries the principal id and host ids, never a token or account id. |
| `enrolled_suspended` | warn | `rotate-enrollment-key` suspended every enrolled principal; `principal rotate` brings each back. |
| `enrolled_link_superseded`, `enrolled_row_dropped` | warn | A config link took an enrolled principal's account, or an enrolled row failed its check (tampering, another key) and was not applied. |
| `enrollment_key_mismatch` | error | The enrollment key's id differs from the one pinned in the store: enrolled tokens are refused and the CLI refuses to write. |
| `enrolled_principals_inert` | warn | `mode = "oidc"` with enrolled principals in the store: they cannot sign in, and their links are dropped. |
| `revoked_token_used` | warn | A revoked or rotated-away enrolled token was presented (rate limited); carries the principal id. |
| `trial_ending` | warn | Once a day while `trial_ends` is three days away or less. |
| `idp_link_conflict` | warn | An IdP link claim was refused (§4.4). |
| `ui_login_failed` | info | A browser sign-in failed; carries `outcome` (`no_pending`, `state`, `idp_error`, `exchange`, `token_refused`, `id_token`, `unavailable`, `full`) and for some a short `detail` (a registered OAuth error code, the token request's failure class, or the ID-token check that failed). Sampled, at most one per second. |
| `ui_login_reprompt_unverified` | warn | A sign-in that had to show a fresh IdP sign-in (after `prompt=login`, or by a principal who signed out in the last 24 hours) could not be checked (`reason`: `no_auth_time`, the ID token had none; `no_openid`, no ID token was requested: then every such sign-in for 24 hours is unverified, since nothing can clear the record). At most one per 10 minutes (§4.5). |
| `ui_id_token_not_kept` | warn | A valid ID token was not kept for the IdP sign-out because its `aud` contains `auth.oidc.audience` (`reason=lanternfish_audience`): the sign-out button falls back to the `client_id` link. At most one per 10 minutes. |
| `ui_login_reprompt_refused` | warn | A sign-in after a sign-out was refused because the ID token's `auth_time` was too old: `auth_time_behind_s` (how far before the bound, in seconds) and `leeway_s`, or `reason=not_a_number`. Small and steady: the IdP's clock is behind; large: the IdP ignored `prompt=login`. At most one per 10 minutes. |
| `ui_login_exchange_bound_full` | warn | A browser sign-in callback was refused because `serve.ui.oidc.max_concurrent_exchanges` token requests were already running: a callback flood, or a provider so slow that real sign-ins pile up. Carries only `total` (the counter). At most one per 10 s. |
| `ui_login_pkce_unconfirmed` | warn | The discovery document does not list PKCE `S256` and `pkce_s256_confirmed` is not set: UI sign-in is not started (§4.5). Logged once. |
| `sighup_ignored` | warn | SIGHUP without `[log] file`: no effect; restart to apply config. |
| `log_reopened` | info | SIGHUP with `[log] file`: the log was reopened at `path` (among the first lines in the new file). |
| `log_reopen_failed` | error | SIGHUP with `[log] file`, and the path could not be opened (`error`: a link, a hard link, a FIFO, another owner, a file others can write or read, a directory others can write, a missing directory). Written to the old file and to the stderr the daemon was started with. The old file stays in use; fix the path and signal again. |
| `shutdown` | info | Clean exit. |

The opt-in query log of the standalone server is not available in the daemon.

### 9.2 Metrics

`GET /metrics` on the operator listener (Prometheus text; the ops token is required when one is configured):

| Metric | Type | Meaning |
|---|---|---|
| `lf_bbc_credential_ok{host,role}` | gauge | On the sync process, per Bitbucket Cloud identity (`perms`, `inventory`, `hooks`): 1 when the token passed its last check within a day and the host has not refused it since; 0 when rejected or refused (`bbc_credential_check`, `perm_sweep_failed`, `inventory_failed`); −1 before the first check. |
| `lf_bbc_token_days_left{host,role}` | gauge | Whole days to the declared `expires_at` of a Bitbucket Cloud token that is ok; −1 when undeclared, unchecked, stale or failing. |
| `lf_bbc_discovery_hints{host}` | gauge | Repositories the last complete Bitbucket Cloud permission sweep named that the inventory account cannot list: never indexed. −1 until a complete sweep. |
| `lf_bbc_sweep_size_band{host}` | gauge | The Bitbucket Cloud sweep's size against its bucket: 0 fine (every round's sweep completes), 1 intermittent (passes span rounds; a warning, the revocation bound decides), 2 never (no single round completes it: passes span rounds, a warning, and the revocation bound decides), 3 unknown. Absent until measured, or until a bucket too small for one call a workspace shows never; set at start, refreshed after every sweep at no extra call (§2.2.3). |
| `lf_bbc_sweep_over_budget{host}` | gauge | 1 while the Bitbucket Cloud pass's revocation bound (the last pass's duration, or the running pass's time so far, plus `repo_sweep_interval_s`, the 600 s round wait and the 900 s inventory interval) exceeds `max_staleness_s`: the oldest repositories go stale before their next read and are refused; 0 otherwise (§2.2.3). A budget stop alone no longer sets it. |
| `lf_bbc_sweep_pass_progress{host}` | gauge | The share of live repositories settled in the Bitbucket Cloud permission pass now running, 0 to 1. Absent before the first round. |
| `lf_bbc_sweep_pass_seconds{host}` | gauge | The last finished Bitbucket Cloud permission pass's duration in seconds, the D of the revocation bound (§2.2.3). Absent until a pass finishes. |
| `lf_gitlab_token_days_left{host}` | gauge | On the sync process, whole days left on a successfully validated PAT. Zero means less than 24 hours remain. A value of −1 means the check is missing, failed or stale, or the expiry is unknown. Consult `gitlab_credential_check` for the reason. |
| `lf_index_generation` | gauge | Generation being served. |
| `lf_index_held_repos` | gauge | Repos whose new state could not be indexed, so their previous content is carried over (see `repo_isolated`). |
| `lf_index_runs_total`, `lf_index_failures_total`, `lf_index_compactions_total` | counter | Index runs, failed runs, compactions. |
| `lf_index_lock_busy_total` | counter | Index runs that published nothing because the index lock was busy (a reader resolving a new generation, or another writer such as a CLI `compact`). Not failures: they do not count in `lf_index_failures_total`, set no failing time and do not grow the backoff; the next run comes after a fixed 5 s. A content-rules rebuild in this state shows `rebuild_deferred: "lock_busy"`. |
| `lf_index_disk_floor_skips_total` | counter | Builds skipped by the disk floor. |
| `lf_index_nav_infra_skips_total` | counter | Index runs that published nothing because the nav worker pool could not start (`[index.nav]`). |
| `lf_index_last_run_seconds` | gauge | Duration of the last publishing run. |
| `lf_content_rules_rebuild_pending` | gauge | 1 while the configured content rules (`[index] max_content_bytes`, `always_index_content`, `never_index_content`) differ from the served generation's: a full rebuild is pending, running or deferred, and answers use the served generation's cap (§8). Only where the index role runs. |
| `lf_content_rules_rebuild_deferred` | gauge | 1 while that rebuild is deferred (no disk headroom for a second base, or backing off after a failure; §8). Only where the index role runs. |
| `lf_content_max_bytes_served`, `lf_content_max_bytes_configured` | gauge | Content cap of the served generation and the configured one (the latter only where the index role runs), in bytes. |
| `lf_perm_store_up` | gauge | 1 when the permission store can serve: readable, and every `host` row decodes (the reads every principal's permission view makes). 0 otherwise, and `/readyz` is not ready. |
| `lf_perm_freshness_read_ok{host}` | gauge | 1 when the store reported permission freshness at this scrape, 0 when it could not; one line for each configured host. While it reads 0 the per-host freshness series below (`lf_perm_sweep_age_seconds`, `lf_perm_evidence_age_seconds`, `lf_perm_evidence_aged_out_repos`, `lf_perm_max_staleness_seconds`, `lf_sync_heartbeat_age_seconds`, `lf_perm_sweep_stale_warning`) are absent, since their values are unknown, so the age rules cannot fire: alert on `== 0`. `lf_perm_store_up` can read 1 at the same time (a fault in the freshness read only); a `host` row this build cannot read sets both to 0. |
| `lf_perm_sweep_age_seconds{host}` | gauge | Age of the host's last successful permission sweep (-1: none yet, or none since a restore). |
| `lf_perm_evidence_age_seconds{host}` | gauge | Age of the oldest repo permission evidence still honoured. When none is honoured (every repo refused), the age of the newest evidence, so it keeps counting past `max_staleness_s`. -1: no evidence at all, and every answer is refused (alert on it after the first sync window). Alert on it, not only on the sweep age: it is what turns into refusals. |
| `lf_perm_evidence_aged_out_repos{host}` | gauge | Repos whose permission evidence is past `max_staleness_s` (refused until a read succeeds). One repo here with a fresh sweep is a repo whose reads fail: see `perm_repo_failed` in the log. |
| `lf_clock_mark_lag_seconds` | gauge | Seconds the store's clock high-water mark trails this machine's clock (absent: no mark yet): a clock stepped back by up to this much is not detected. Large after downtime or a restore; run `reset-clock-mark` once the clock is known correct. |
| `lf_clock_mark_failing_seconds` | gauge | Seconds this process has failed to raise the clock high-water mark (0: it can). Alert when it stays above 0. |
| `lf_clock_behind_mark_seconds` | gauge | Seconds this machine's clock is behind the store's clock high-water mark (absent: no mark yet). Alert above 300. |
| `lf_perm_max_staleness_seconds{host}` | gauge | The host's `max_staleness_s`. |
| `lf_perm_sweep_stale_warning{host}` | gauge | 1 when the last successful sweep or the oldest evidence honoured is older than half of `max_staleness_s` (host-level; `/readyz` and the log say which). Aged-out repos are `lf_perm_evidence_aged_out_repos`, not this flag. |
| `lf_sync_heartbeat_age_seconds{host}` | gauge | Age of the sync role's last loop pass for the host (-1: never). Large with a fresh `lf_perm_sweep_age_seconds` cannot happen; large with an old one means the sync process is down or stuck; small with an old one means the host's permission reads fail. |
| `lf_perm_reach_walks_total{host}` | counter | Gerrit tag reachability walks started on this host since sync process startup. |
| `lf_perm_unbound_repos_total` | gauge | Repos without a committed binding. |
| `lf_perm_view_cache_hits_total`, `lf_perm_view_cache_misses_total` | counter | Per-principal view cache. |
| `lf_auth_accepted_total` | counter | Accepted OIDC tokens. |
| `lf_auth_failures_total{mode,reason}` | counter | Refused tokens by `reason`. In static-token mode (`mode="static"`) one series, `reason="unknown_token"`: a bearer token that matched no entry of the token file (a missing or malformed `Authorization` header is not counted, as in OIDC mode); nothing of the token is kept or labelled. In OIDC mode (`mode="oidc"`): `malformed`, `header`, `unknown_kid`, `key_mismatch`, `signature`, `claims`, `expired`, `not_yet_valid`, `principal`, `jwks_never_fetched`, `jwks_stale`, `reusable_login`. With `[auth] enrollment_key`, static mode adds `revoked`, `expired`, `suspended` and `ambiguous` (a token in both the token file and the store) beside `unknown_token`; every refusal answers the same 401. |
| `lf_oidc_reusable_login_total{cause}` | counter | Tokens refused because the principal claim looked like a reusable login, by `cause` (the values of `oidc_principal_looks_like_login`). |
| `lf_oidc_jwks_age_seconds` | gauge | Age of the last good key set fetch (-1: never). |
| `lf_oidc_jwks_refresh_total{outcome}` | counter | Key set fetches, `ok` or `failed`. |
| `lf_oidc_jwks_keys` | gauge | Keys in the current set. |
| `lf_oidc_link_writes_total`, `lf_oidc_link_conflicts_total`, `lf_oidc_links_expired_total` | counter | IdP link writes, refused claims, expiries. |
| `lf_ui_login_total{outcome}` | counter | Browser UI sign-ins in OIDC mode by `outcome`: `ok`, `unavailable`, `no_pending`, `state`, `idp_error`, `exchange`, `token_refused`, `full`, `id_token`. |
| `lf_ui_reprompt_total{result}` | counter | Sign-ins that had to show a fresh IdP sign-in (after `prompt=login`, or by a principal who signed out in the last 24 hours, from any browser, until a verified one) by what the ID token's `auth_time` showed: `verified`, `unverified` (absent, or no `openid`), `refused` (too old). |
| `lf_ui_id_token_not_kept_total` | counter | Valid ID tokens not kept for the IdP sign-out because their `aud` contains `auth.oidc.audience`. |
| `lf_ui_login_exchange_bound_full_total` | counter | Callbacks refused because `max_concurrent_exchanges` token requests were running. They are also in `outcome="exchange"`; the difference is the real token-endpoint failures, so a callback flood can be told from a provider outage. |
| `lf_outbox_pending` | gauge | Undelivered sync events in the store (every host) that this version delivers; normally 0 within a sync round. A damaged event also counts here (the sync role stops on it and its log says so). Absent when the store does not answer. Read it before a rollback (§8). |
| `lf_outbox_held` | gauge | Undelivered sync events held because a newer version wrote them (after a rollback; `outbox_row_held` in the log). They wait for that version and are never deleted. A scrape sorts at most the 4096 oldest undelivered events: past that, this is a floor and the rest count in `lf_outbox_pending` (the sum stays exact; §8). |
| `lf_sync_object_check_failures_total` | counter | Fetches refused by git's object checks in this process (`object_check_failed`). |
| `lf_repos_sync_error` | gauge | Repos with an open sync error (served at their previous content, disclosed as `sync_error`). |
| `lf_scip_available` | gauge | Only with a `[scip]` store **and an `[ops] token`**, as all `lf_scip_*` series ("Prepared navigation data", below). 1 when files can be hard-linked in the index directory and the last index update wrote its table or had nothing to write; 0 otherwise. |
| `lf_scip_store_up` | gauge | 1 when the index store was there, with something in it, to the end of the last pass that looked at it. Absent before the first. |
| `lf_scip_commits{state}` | gauge | Commits by how their prepared data stands, by the last pass and what was published of it: `served`, `waiting`, `refused`, `set_aside`, `kept_unlisted`. Absent before the first pass. |
| `lf_scip_refused_total{reason}` | counter | Times that a commit's indexes, or some of them, were not prepared. The same reason of a commit counts again only after a pass without it. |
| `lf_scip_passes_total{result}` | counter | Looks through the store: `complete`, `ended_early`, `skipped`. |
| `lf_scip_publishes_total{result}` | counter | Index updates by what became of the prepared data in them: `written`, `not_written`, `refused_older`, `below_floor`. |
| `lf_tool_calls_total{tool,transport,outcome}` | counter | Tool calls by `tool` (a tool this server serves, plus `search` for `/api/search`), `transport` (`http` for `/v1/tools`, `mcp`, `ui` for the web UI's calls, `api_search`) and `outcome` (`ok`, or the stable error code: `cancelled`, `use_batch`, `unknown_repo`, `internal`, ...). An answer with `complete: false` is `ok` (see `lf_tool_incomplete_total`); so is an `/api/search` 422. A tool call refused by `on_incomplete: "error"` (§3.4) is `outcome="incomplete"`. Not counted: requests refused before a tool runs (401, a forbidden origin, a body over the limit or not JSON), unknown tool names, and calls while the server answers `not_ready`. A series appears with its first call. |
| `lf_tool_call_duration_seconds{tool}` | histogram | Duration of every counted call, on the thread that runs it (queueing for that thread excluded), except calls refused as `overloaded`: those over the cap of running calls ran nothing, and those refused for want of room, or after a wait for another page, ran in part. Buckets 1 ms to 30 s. |
| `lf_tool_in_flight_refused_total{tool,transport,class}` | counter | Calls refused because the caller already had its `[serve.in_flight]` cap of running calls of the `class` (`interactive` or `batch`); `transport="ui"` is the web UI's own cap. Two other refusals are counted here too: large searches without room ("Memory for searches"), and pages of `list_commits` that waited until their time was over for another page of the same listing (§5). The same calls are `outcome="overloaded"` in `lf_tool_calls_total`, and are not in the duration histogram. Steady growth means clients fan out more than the cap: raise it, or tell the client to wait for its calls. |
| `lf_replies_refused_total` | counter | Replies to signed-in callers that were made but not sent, because replies that wait to be read left no room ("Replies that wait"); the client got `429`. Tool calls among them have run, and are in `lf_tool_calls_total` with the outcome they had, mostly `ok`, and in the duration histogram. Errors and web pages are counted too. Growth means that a client leaves many large replies unread. Appears with the first one. |
| `lf_tool_incomplete_total{tool,reason}` | counter | Answers with `complete: false` by `reason`: the truncation kind (`k_limit`, `budget`, `cap`, `repo_cap`), `skipped` (a `skipped[]` shortfall such as `perm_stale` with no truncation), or `other`. `k_limit` is the caller's own `k`; `budget` rising means queries hit the byte budget or their deadline. |

**Prepared navigation data (`lf_scip_*`).** The counts are of the whole index, repositories that some callers cannot see included. So they are left out of `/metrics` while `[ops]` has no `token`: any local user can read that listener. Without the series, set a token first. No label names a repository, a commit, a file or an index, and none has text from the store: the log names them (`scip_*`, §9.1).

| `state` | Meaning |
|---|---|
| `served` | The commit has data in the index in use. (No tool uses it in this version.) |
| `waiting` | The store has something for it that is not in place: to be published, not ready, not readable, or without room. |
| `refused` | Nothing can be made of the indexes that the store has for it. It stays so until its `index.json` is another. |
| `set_aside` | A read of it took too long. It is left alone for one pass, then for twice as many each time, at most 64. What was in place for it stays. |
| `kept_unlisted` | Its tree has a path twice, so it is not looked at. What was in place for it stays. |

A commit is in one state, and in none when the store has nothing for it. When more than one is true, the first of these counts: `kept_unlisted`, `set_aside`, `refused`, `served`, `waiting`. After a pass that ended early the numbers are of what it came to.

| `reason` | Meaning |
|---|---|
| `not_an_index` | The file is no SCIP index. |
| `text_encoding` | The index says that its files have an encoding that is not supported. |
| `stale` | The index was made from other files than the commit's. |
| `too_large` | An index, a commit's indexes together or what is made of them is over a limit. |
| `not_ready` | The files are not those that `index.json` lists, there are too many, or there is no `index.json` (yet). |
| `bad_manifest` | `index.json` breaks a rule. |
| `unreadable` | The store could not be read for this commit. |
| `timed_out` | A read took too long, or earlier ones are not back yet. |
| `disk_floor` | There was no room above the disk floor and the room for one build. |
| `not_staged` | The prepared file could not be written in the index directory. |
| `name_taken` | `index/scip-staging` lists a file of the same name in other letter case. It is not the daemon's and is not replaced: look at it, and move it away. |
| `unlisted` | The commit's tree has a path twice (`kept_unlisted`). |
| `other` | Anything else; the log has it. |

| `result` of a pass | Meaning |
|---|---|
| `complete` | It looked at every commit. |
| `ended_early` | The store went away or was found empty. What is in place stays. |
| `skipped` | What is served could not be read, so nothing came of it. |

| `result` of an update | Meaning |
|---|---|
| `written` | The table was written, or there was nothing to write. |
| `not_written` | There was data and no table was written, or the update for it failed or was not made. |
| `refused_older` | The data asked for was older than what was published before, whose data stays. |
| `below_floor` | For want of disk space nothing was published, or only what takes data away. |

**Alerts to set:**
- `/readyz` not `200` for 5 minutes;
- `lf_index_failures_total` increasing, or `lf_index_held_repos > 0` for an hour;
- `lf_index_disk_floor_skips_total` increasing (grow the volume);
- `lf_perm_store_up == 0`;
- `lf_perm_freshness_read_ok == 0` (the `perm_freshness_unreadable` log event): the store answers but cannot report permission freshness, so every freshness series of that host is absent and no age rule can fire. Check the store's health and the release's migration notes;
- `lf_perm_sweep_stale_warning == 1` (the `perm_sweep_stale` log event): at `max_staleness_s` every repo of that host, public ones included, drops out of answers. Look at `lf_sync_heartbeat_age_seconds` to tell a dead sync process from a failing host;
- `lf_outbox_pending > 0` for 15 minutes (the sync role is down, or stops on a damaged event: see its log; after a rollback that left more than 4096 held events, it also stays above 0, and the log shows `outbox_row_held`);
- `lf_repos_sync_error > 0` for a day (a host keeps sending objects git refuses: look at `object_check_failed`, then fix the history on the host or, for a tree-format id only, add a `fsck_skip` entry);
- `lf_oidc_jwks_age_seconds` above a few refresh intervals (every token is refused past `jwks_max_stale_s`);
- a jump in `lf_auth_failures_total{reason="expired"}` or `not_yet_valid` (clock skew);
- `lf_oidc_link_conflicts_total` increasing (an IdP claim disagrees with your operator links).
- on Bitbucket Cloud: `lf_bbc_credential_ok == 0`, `lf_bbc_token_days_left` below 14, `lf_bbc_discovery_hints > 0` across two sweeps, `lf_bbc_sweep_over_budget == 1` (the pass bound exceeds `max_staleness_s`), `lf_bbc_sweep_size_band` at 1 or more (1 and 2 are warnings, and `lf_bbc_sweep_over_budget` decides; 3 is treated as not fine until a size is read), and `perm_sweep_failed` or `bbc_sweep_over_budget` in the log (§2.2.3);
- with `[scip]` (nothing that is served depends on it in this version, so none of these is urgent):
  - `lf_scip_available == 0` for an hour: files cannot be hard-linked in the index directory (that is tried at the start only, so restart after you have fixed it), or updates cannot write the table (`scip_not_written` in the log);
  - `lf_scip_store_up == 0` for an hour: the store is not mounted, has lost its marker, is empty or does not answer. Nothing that is withdrawn there takes effect meanwhile;
  - no increase of `lf_scip_passes_total{result="complete"}` for an hour, or `skipped` increasing: withdrawals do not take effect then either;
  - `lf_scip_publishes_total{result="below_floor"}` increasing: grow the volume. When not even another overlay fits, withdrawn data stays in place until there is room;
  - `lf_scip_publishes_total{result="not_written"}` increasing over an hour (one now and then is repaired by itself);
  - `lf_scip_commits{state="refused"}` or `{state="set_aside"}` above 0 for a day: look for `scip_refused` in the log, and at the job that makes the indexes;
- `lf_tool_calls_total{outcome="internal"}` increasing (the log has the cause), and a rising share of `lf_tool_incomplete_total{reason="budget"}` (queries need a bigger budget, or `batch`).

**Operator signals reveal activity.** Generation numbers and counters move when private repos change, and the `lf_tool_*` counters move with every caller's requests (no label names a principal, repository, path or query). On a non-loopback operator listener a token is required; **set one on loopback too**, or any local user can read them (all but the `lf_scip_*` series, which need the token).

---

## 10. Troubleshooting

Where a row says `quickstart.sh`, a quick start installed by the site's script has the same command under the name `lanternfish-quickstart`.

**`lfrg` and the installer.** The messages are quoted from the client and the installer.

| Message | Fix |
|---|---|
| `no server: pass --server URL, set server in client.toml, or LANTERNFISH_SERVER` | lfrg does not know which server to ask. Pass `--server`, or run `lfrg setup` with the line your operator sent (a quick start's `up` writes `client.toml` for you). |
| `refusing server <url>: only https (or http to a loopback address such as 127.0.0.1 or [::1]; use 127.0.0.1, not localhost) carries a token` | lfrg sends a token only over https, or over http to a loopback address. Use the server's https address; for a local server, write `127.0.0.1`. |
| `no token: run `lfrg login`, or set LANTERNFISH_TOKEN_FILE or LANTERNFISH_TOKEN` | lfrg found no token. On an OIDC server run `lfrg login`; on a server with static tokens, use the token file the operator or `up` gave you. |
| `the server refused the token (401): …` | The rest of the message says why: wrong, revoked or expired, or (a saved sign-in) "could not be refreshed: run `lfrg login` again". For an enrolled member it says to ask the operator for a new line (`principal rotate` prints one) and run `lfrg setup -`. |
| `the server's certificate (sha256/…) is not the one pinned by lfrg setup (sha256/…); if your operator renewed it, run `lfrg setup --repin <new pin>`, then restart your agent (a running lfrg mcp keeps the pin it started with)` | The certificate changed, for example after a quick start renewed it. lfrg sent nothing. If you did not expect a change, do not continue: something else may be answering. For a quick start on this machine, `quickstart.sh start` rewrites lfrg's files. Then restart the agent. |
| Your agent says lanternfish failed to start; its log has `lfrg: mcp: …` | `lfrg mcp` stopped before the first call (exit 2): a flag, `client.toml`, the server, the CA file or the token. Run `lfrg whoami` in a terminal: it reads the same settings and prints the same message, without `mcp:`. Fix it as the rows above say. |
| `lfrg mcp` answers a call with a JSON-RPC error | `-32000`: lfrg could not reach the server, or the pin did not match (`lanternfish: cannot reach the server: …`). `-32001`: the token was refused, after one re-read of the token source (the message is the 401 text above), or `client.toml` changed since the agent started (the next row). `-32002`: the server answered 503, not ready; try again shortly. `-32003`: another HTTP status (`HTTP <status> from the server`), or an answer that does not answer the call. `-32603`: the server's answer is not JSON. `-32700`: the agent sent a line that is not JSON. `-32600`: the agent's message is larger than 16 MiB. Each is also written to the agent's log as `lfrg mcp: …`. |
| `lanternfish: client.toml changed since this agent started (lfrg setup ran again); restart your agent to use the new server or certificate` | `lfrg setup` ran while the agent was running. Restart the agent. |
| Installer: `refusing to run as root: this installs into your home directory and needs no privilege (--allow-root to override)` | Run it as your own user, without `sudo`. |
| Installer: `signed manifest is for '…', this script installs 'lanternfish-release …' (a rollback or a mix-up); nothing installed` | The script and the signed manifest are for different releases. Download the script again from the site. |
| Installer: `<dir> exists and is not a directory this installer made; remove it yourself` | The installer never replaces something it did not make. Move that path away, or run with `--uninstall` if an earlier run made it. |

**The daemon and the quick start.**

| Symptom | Likely cause and fix |
|---|---|
| `check-config`/`run`: "token file: invalid data at line L, column C" (or `invalid syntax`, `unexpected end of input`) | The static token file is not JSON of the token file's shape: a wrong type, an unknown, missing or repeated key, an unknown `kind`, or a cut-off file. The message gives only the position, never the content (§2.1). |
| `check-config`/`run`: "token file: entry N: …" | Entry `N` of `tokens` (counted from 0) has a malformed `blake3`, a repeated hash or an unusable principal id (§2.1). |
| `check-config`: secret file "has mode …; it must be 0600 or stricter" | `chmod 0600` the file (or `0400`), owned by the daemon's user. Under systemd, keep it root's in `/etc/lanternfish/secrets/` and hand it over with `LoadCredential` (§1.2): the daemon reads systemd's copy. On Kubernetes with `fsGroup`, see §1.3. |
| `check-config`: `secret file /run/credentials/lanternfish.service/<name>` … `No such file or directory` | No `LoadCredential` line hands that file to the service. Check that the drop-in's name matches the config (§1.2), run `systemctl daemon-reload`, and restart. |
| `check-config`: "… is owned by uid …" or "directory … must be sticky" | The secret (or a directory on its path, or on a symlink's target path) belongs to another user, or others can write a directory on the path. Move the file under a directory owned by the daemon's user or root (§2.3). |
| `check-config`/`run`: "data_dir … must be 0700" | `chmod 0700` the directory and make the daemon's user own it (§2.4). |
| `lanternfish-daemon: /lib/…/libc.so.6: version 'GLIBC_2.xx' not found (required by lanternfish-daemon)` (the loader's message; `xx` is the version, 2.39 for this release) | The host's glibc is older than the binaries need. Check with `ldd --version`: the first line ends with the version. Below 2.39 (Ubuntu 22.04, Debian 12, RHEL 9), use the container (§1.3) or a newer host (§1.1). |
| `check-config`/`run`: "set LANTERNFISH_GIT", "no git found" or "lanternfish needs git 2.46 or newer" | The error names each git tried (`LANTERNFISH_GIT`, the first `git` on `PATH`, `/opt/homebrew/bin/git`) and why it was refused. Put a git 2.46 or newer that only root or the daemon's user can write, in directories only they can write (group write only for group root, or `admin` on macOS), first on the daemon's `PATH`, or set `LANTERNFISH_GIT` to its absolute path (§1.1). A "directory … is other-writable", "group-writable" or "owned by uid" error names the directory to fix. The `git_selected` line (`check-config` stderr, `run` log) shows which git was taken. |
| `check-config`/`run`: "git exec-path … must not be group- or other-writable", or "git helper git …" / "git helper git-remote-https …" | git's helper directory (`git --exec-path`), or `git` or `git-remote-https` in it, is missing, owned by another user or writable by group or others. Install a git whose whole tree is root's (or the daemon user's) and not group-writable (§1.1). |
| `check-config`: "git:// is plaintext and unauthenticated" | Use the host's `https://` URL. Only if the host has no https, set `allow_insecure_git_protocol = true` on that plain-git host, and accept that anyone on the network path can change what gets indexed. |
| `check-config`: "… is not loopback: bearer tokens must not cross a network in clear" | Listen on loopback, or set `transport = "tls"` with `[serve.tls]`, or `transport = "tls_proxy"` with `trusted_proxy_note` behind a proxy (§4.3). Applies to `[serve]` and to `[ops]` with a token. |
| `check-config`: refusing static tokens on non-loopback | With TLS or a TLS proxy in place, also set `allow_dev_tokens_on_network = true`; better, use OIDC. |
| `check-config`: "key_file does not match the leaf certificate" | `key_file` belongs to another certificate, or `cert_file` does not start with the leaf. |
| Every repo refused (`permissions older than …`) with fresh sweeps, `clock_behind_mark_s` large, `clock_behind_mark` warnings | This machine's clock is behind the store's clock high-water mark: permission evidence is judged at the mark. If this clock is wrong, fix it (NTP) and the warning stops once it passes the mark. If the clock is right and the mark is wrong (set by a clock that ran fast, for example a first start before NTP synced), stop **every** lanternfish process on the `data_dir` and run, as the service user (§7), `runuser -u lanternfish -- lanternfish-daemon reset-clock-mark --config /etc/lanternfish/lanternfish.toml`; it refuses while any process holds `data_dir/.lock`. **Run it only when this clock is known correct**: it sets the mark to this clock, lower or higher, which re-opens once the window in which a clock stepped back could make stale permissions look fresh. It also brings a mark that fell behind during downtime back to the present: run it the same way after planned downtime or a restore, when `clock_mark_lag_s` is large and the clock is known correct. |
| Clients hang without an answer under load | `[serve.limits] max_connections` is reached: new connections wait in the backlog until one closes. No connection lives much past `max_connection_age_s` (60 s), so a wait longer than that means more connections are arriving than the cap serves: check for one client opening many, and raise the cap only with the file-descriptor limit. |
| A long response is cut off, or a client reconnects every minute | `[serve.limits] max_connection_age_s`: a kept-alive connection is closed after its age (between requests, or after the response in flight), and one still open `request_timeout_s + idle_timeout_s` later is dropped. Clients reconnect; raise it only if a client reads responses very slowly. |
| Start fails with `… is a rollback-journal database (a backup copy) but …-wal exists` | A backup was copied over the store by hand while the old store's write-ahead log was still there. Stop every daemon process, delete `scm/state.sqlite-wal` and `scm/state.sqlite-shm`, and start again (or use `restore`, which does this). |
| `503` with error code `timeout` | The call took longer than `[serve.limits] request_timeout_s` (120 s) and was cancelled. Narrow the query, or raise the timeout. |
| `check-config`: a principal does not start with `principal_prefix` | In OIDC mode every `[[principal]] id` needs the prefix. |
| `check-config`: a GitHub organisation "id is required" | Read it once with `GET /orgs/<login>` and add `id = …` to `[[host.github.org]]` (§2.2.1). |
| GitHub: "not authorised for SAML SSO" | Authorise the classic PAT for the organisation's SSO in the token's settings, or use a GitHub App. |
| GitHub: `github_credential_rejected` with "suspended" or a refused mint | The App installation was suspended, removed, or lacks a permission. Reinstall it or approve its requested permissions in the organisation's settings. Until then the host's evidence ages and nothing is marked gone. |
| GitHub: "the narrowed token cannot read collaborators" | Set `downscope_token = false` in `[host.github]` (§2.2.1). |
| GitHub: repos `unsynced` | The sync identity can see the repository but not its collaborators: a PAT whose owner is not an organisation owner, or an App without Metadata (read). |
| GitHub: `Throttled` in `perm_repo_failed` or `perm_round_throttled` | The rate limit is reached. The daemon stops calling until the reset and continues the rotation in the next round. Raise `rest_per_hour` only if GitHub really grants more. |
| `check-config`: link claim refused | `email`, `preferred_username` and the other profile claims are user-editable; use an admin-controlled claim (§4.4). |
| Every request answers `503 not_ready` | No servable generation yet: `/readyz` `serve.not_ready` says why (`waiting`: first sync and build; `disk_floor`: not enough free disk, see `index.index_failing_reason`; `rebuilding`: §8; `restored`: §7). Watch the log for fetch, permission, `disk_floor` or `index_rebuild_refused` events. |
| `run` refuses: "… .lock is held exclusively: an operator command … is running" | Start the daemon after `restore`, `reset-clock-mark` or `unquarantine` finishes. Each of them refuses with "… is held" while any daemon process runs on the `data_dir`. |
| Everything vanished after a restore | Check the first post-restore sweep on each host. GitLab also needs its first user round, as do the other user-round hosts in §3.3. Until they finish, `/readyz` says `"restore": "restored"`. |
| `disk_floor` events; `lf_index_disk_floor_skips_total` rising | Free space on the data volume is under `[index] disk_floor_gb` (default 70). Grow the volume or lower the floor. |
| `nav_infrastructure` events; `lf_index_nav_infra_skips_total` rising; the generation stops advancing | The nav parse workers (`lanternfish-daemon __nav-worker`) cannot start: the executable moved or is not runnable, or the worker memory limit is too low. The old generation keeps serving. Fix the cause, or set `[index.nav] enabled = false`. |
| Every request 401 in OIDC mode | `/readyz` `auth.oidc.state`: `never_fetched` or `stale` means the key set cannot be fetched (network, `ca_file`, redirect, issuer mismatch: see `oidc_jwks_refresh_failed`). Otherwise `lf_auth_failures_total` by reason: `expired`/`not_yet_valid` = clock skew; `claims` = wrong `aud` (an ID token, or the client id as audience), wrong `iss` (trailing slash), or `require_claims` unmet, or no `iat` while `link_claims` are configured; `unknown_kid` right after a key rotation clears on the agent's retry; `reusable_login` = the principal claim is a login (the `oidc_principal_looks_like_login` warning says which claim to use instead, §4.3). |
| Every request answers 403 `{"error":{"code":"forbidden_host"}}` (`/healthz` still answers) | Clients (agents, `lfrg`, a proxy) use a name not in `[serve] allowed_hosts`: add it, or (behind a proxy) set the upstream `Host` to `127.0.0.1` (§4.3). In earlier versions only `/mcp` checked `Host`, so an upgrade can surface this on `/v1/tools` and `/api/search` too. |
| The operator listener's `/readyz` or `/metrics` answers 403 `{"error":{"code":"forbidden_host"}}` | `[ops]` has no `token`, and the scraper uses a name other than `localhost`, `127.0.0.1`, `::1` or the `listen` address. Scrape by one of those, or set `[ops] token` and send it (a token turns the `Host` check off). |
| A caller sees nothing from a host | No link for that host (`not linked` in the answer's disclosures): add an operator link with the account's **id**, or check the IdP link claim. A wrong id shows as `linked_account_unknown` in the log. |
| `refs_unnameable` "at its last successful sync, the code host listed N branches or tags with a name lanternfish cannot store (not UTF-8, too long, or a control character), so they are not indexed …" (`count` N) | The code host **advertises branches or tags whose names lanternfish cannot store**: not UTF-8, longer than 1,024 bytes, or holding a control character (git refuses control characters, so only a broken or hostile server sends one). They are not fetched or indexed, and never named anywhere (not in answers, logs or the store); only the count is kept. It is told under ref globs (`refs/**`) and in `list_refs` (so on the repository page), to callers who read the whole repository. An answer under a ref glob that found nothing is then `complete: false` with this entry as the reason (`lfrg` exits 3, not 1): the refs were never searched. `/api/search` always searches every ref, so while any visible repo carries this entry a query with no match answers 422 in error mode (the default) and `complete: false` in disclose mode; Zoekt-compatible integrations see that until the refs are renamed or deleted. A Gerrit reader of some ref classes is not told: the count spans every class. | Rename or delete the refs on the code host; the count clears at the next successful sync. Content reachable only from those refs is not searched until then. |
| `ref_not_indexed` (in `skipped[]` or as the error code), `index_lag_s` above 0 | The ref or repo is fetched but the index role has not published it yet (§3.3): retry after `index_lag_s`. If it stays, check the index role, and `repo_isolated` in its log for this repository (`/readyz` `index`, `disk_floor` events). With `not indexed by policy (<reason>)`, your `[policy]` or a cap drops that ref. On a Gerrit host the caps `max_refs` and `max_tags` are refused at load (§8), so `ref_cap` and `tag_cap` are no longer produced there (a `ref_dropped` row from before the upgrade can remain until the repo's next reconcile). |
| A new repo is not searchable | Nothing is visible before its first permission sweep (§3.1); sweeps run every `repo_sweep_interval_s` (900 s). |
| `index_stale`, `repo_held`, `ref_stale`, `repo_unavailable` or `refs_unnameable` in `skipped[]` | See the table in §3.3: each names its repo (and ref) and cause, and says what to do. Only queries over that repo (or ref) are affected. |
| `tree_unavailable` in `skipped[]` (an answer `complete: false`, `/api/search` 422, `lfrg` exit 3) | A search could not read that ref's tree listing or a blob from its mirror while checking for files at non-UTF-8 paths: a pruned or missing commit, an unreadable mirror, or a transient git failure. The rows found are kept; only that ref is affected. The operator log names the cause (`files.list` or `files.non_utf8`, `mirror_read`). Check the mirror (`git fsck`, permissions, disk) and the repo's last fetch; it clears when the tree is readable again. |
| `non_utf8_path` in `skipped[]` on a search | The ref holds files whose paths are not valid UTF-8, and their content matches the query. They are never indexed and cannot be named, so the answer is incomplete (`/api/search` 422, `lfrg` exit 3). Find them in a clone; a later release may make them searchable. |
| `text_lossy: true` on a row or file, `query_note` on an answer, or "not valid UTF-8" under a file in the web UI or from `lfrg` | The file is not UTF-8 (Latin-1, for example): it is searched byte for byte, but each byte that cannot be shown appears as U+FFFD, so a search for the copied line finds nothing. Search for the part before or after the character. `/api/search` sends the file's own bytes. |
| Broad searches without a path filter answer `budget` with "files at non-UTF-8 paths of this ref were not checked" | Such a search lists the trees of its refs to check for files at non-UTF-8 paths, within `listing_entries` (4,000,000 tree entries, charged once per distinct tree) and within the time budget. On many refs (an all-refs search over thousands of tags) it runs out and the remaining refs are reported unchecked. A search that used up its time budget before the check reports every ref so. Narrow `refs` or the repos. |
| A repository is quarantined: `repo_held` "over an operator limit", reason `quarantined` in `startup_unserved` or `startup_stale` | Its mirror went over the size cap. It is not fetched again until you run `unquarantine`: see §10.1. |
| A person's first answers after signing in are `complete: false` with `perm_stale`: "host <id>: permissions not yet probed for this principal; retry later" (`lfrg` exit 3) | Nothing is wrong. The host's next user round reads that person's permissions, within `user_sync_interval_s` (900 s by default). Retry then. The first answer may also say the host is `not linked`; the next does not. |
| Every answer is `complete: false` with `perm_stale` | A host's permission evidence is older than `max_staleness_s`: the sweeps are failing (credentials, rate limits, host down), or the sync process is not running (`/readyz` `perms.hosts.<id>.sync_heartbeat_age_s` large). With a Gerrit host this is expected today: anonymous read on Gerrit cannot be probed, and every answer says so. |
| `git` errors mentioning reftable | git older than 2.46 on the host (§1.1); `check-config` refuses it. |
| The daemon exits with "rebuild the index" | Index format change after an upgrade with `on_format_mismatch = "fail"` (§8). |
| UI: "Sign-in is unavailable" | Discovery has not run yet (`oidc_jwks_refresh_failed`), or PKCE `S256` is not confirmed (`ui_login_pkce_unconfirmed`; §4.5). |
| UI: "Sign-in did not complete" | `lf_ui_login_total` by outcome: `token_refused` = the access token fails `[auth.oidc]` (usually the audience: the UI client's token must carry `auth.oidc.audience`; see `lf_auth_failures_total`); `exchange` = the token endpoint call (secret, redirect URI, CA), or the exchange bound was full (then `lf_ui_login_exchange_bound_full_total` and `ui_login_exchange_bound_full` rise too); `state` or `no_pending` = an expired or replayed sign-in (more than 10 minutes, or a second tab); `id_token` = with `openid`, the ID token failed (the log's `detail`: `missing`, `nonce`, `subject`, `auth_time` after a sign-out, …). |
| UI: every sign-in after a sign-out fails ("Sign-in did not complete"), for one person, even after "Try again" | `ui_login_failed detail=auth_time` and `ui_login_reprompt_refused`. `auth_time_behind_s` a little above `leeway_s` each time: the IdP's clock is behind lanternfish's (fix NTP, or raise `auth.oidc.leeway_s`, at most 300). Hours: the IdP does not honour `prompt=login` (fix the IdP). It clears by itself once both have lapsed: lanternfish's record of the sign-out, 24 hours after the sign-out (or at a restart), and the browser's "signed out here" cookie, 24 hours after it was set (at the sign-out, or at the first refusal in a browser that lacked it; retries do not renew it). Clearing the site's cookies in that browser ends the second sooner. |
| UI: "This address is not served here" (400) | The proxy rewrites `Host`; pass it through (§4.5). |
| Config change has no effect | There is no reload; restart. |
| `quickstart.sh`: "the image … is not loaded" | The quick start never pulls or builds. Build the image from a checkout (`scripts/release.sh --image`; in a checkout with uncommitted or untracked files it refuses unless `--allow-dirty`, which tags `<version>-dirty`, and `up` uses that tag when it is the only one) or `docker load -i` a carried-in archive (§1.5), or let `install.sh --try` build it from a release (§1.1), or set `LF_IMAGE` to one of the lanternfish images the message lists. |
| `quickstart.sh`: "port … is held by another program" (solo) or "port … is in use" (team) | Another program listens on that port of the address named: stop it, or `up … --port <another>` (then restart your Claude Code sessions). |
| `quickstart.sh`: "the quick start needs Docker Compose 2.20.2 or later" | Upgrade Docker Compose (or Docker Desktop). The compose files use `healthcheck.start_interval`, which older versions refuse. |
| `quickstart.sh`: "Docker Engine … is older than 28.0" | Upgrade Docker. Older engines let hosts on the same network segment reach ports published on `127.0.0.1` (§1.0). |
| `quickstart.sh`: "the data volume has … GB free" | Give Docker more disk (on Docker Desktop, the disk image size in Settings → Resources), or lower `--disk-floor-gb`. |
| `quickstart.sh`: a bind or "mounts denied" error for `--repos` on Docker Desktop | The directory is not shared with Docker: add it under Settings → Resources → File sharing (the default shares `/Users`). |
| Quick start: "no git repositories found …; nothing to index" | The directory holds no repository up to three levels deep, or every one was skipped: the skipped list says why (`quickstart.sh status`). |
| Quick start: "--conf … is owned by uid …" or "has mode …" from `init` | The `conf` volume was not created by the quick start (for example by a hand-run `docker compose run`). Run `quickstart.sh destroy`, then `up` again. |
| Quick start: `https://localhost:<port>/` answers 400 | A browser opening a page there is redirected to `public_url`; a 400 means the request was not a `GET`/`HEAD` on the same port (a form posted from a `localhost` tab, another port), or `public_url` is not loopback. Use the printed address, `https://127.0.0.1:<port>/`: the UI answers only the `Host` of `public_url` (§1.0); the 400 page names it. |
| Quick start: a repository is missing from results | Check the skipped list (`quickstart.sh status`) and the search page's disclosures. A repository with no commits is not indexed and not listed as missing (a known gap). A new commit appears after the next poll: in the quick start, within about five and a half minutes (a quiet repository is polled every 300 s at most, then indexed). |


### 10.1 A repository is quarantined

A fetch that takes a repository's mirror over its size cap quarantines it. You see it as:
- `repo_held` ("over an operator limit") in answers to readers of the whole repository (Gerrit ref-class readers are not told);
- reason `quarantined` in `startup_unserved` or `startup_stale`.

The cap is the smaller of `[policy.budget] max_mirror_bytes` and 50 GiB. 50 GiB is a fixed ceiling that no setting raises, so a larger repository cannot be indexed. The cap counts the whole mirror, including the objects of refs deleted on the code host since.

A quarantine never ends by itself: the repository is not fetched again, and its mirror never shrinks. Its last indexed content stays searchable.

**Precondition: the content must already fit.** Either the large refs were deleted on the code host, or you raised a policy cap that was below 50 GiB. Otherwise the first fetch quarantines it again.

1. Stop **every** lanternfish process on the `data_dir` (all roles). The command refuses while any of them holds `data_dir/.lock`.
2. Run, as the service user (so that files in `data_dir` stay its own), with the repository's id as search results and `startup_unserved` name it:
   ```
   runuser -u lanternfish -- lanternfish-daemon unquarantine --config /etc/lanternfish/lanternfish.toml <host>/<path>
   ```
   It measures the mirror as the fetch does, without the temporary files a killed fetch leaves (the next fetch removes them before it counts). If the mirror is still over the cap (usually, when you deleted content on the code host: the old objects still count), it refuses, says how many bytes against which cap, and changes nothing. Then, once the content on the code host fits, run it again with `--delete-mirror`: it removes that repository's mirror (and nothing else), and the next sync clones it again in full. Fitting under the cap is the minimum: leave room for at least what later fetches add, or it is quarantined again.
3. Start lanternfish. The repository is due at once.

In 0.2.0 this command refuses under systemd while the service is stopped (§7 says why); fixed in 0.2.1.

Before it changes anything, the command backs the store up to `<data_dir>/scm/state.sqlite.unquarantine-<time>` and prints that path. Restoring that backup resets every permission until the next sync (§7), so it is a last resort, not an undo. The command then sets the repository `active`, makes it due, and prints a JSON summary: `previous_state`, `state`, `mirror_bytes`, `cap_bytes`, `mirror_deleted` (also when an interrupted earlier run had already moved the mirror aside), `stale_asides`, `backup` and what happens next. It also logs `repo_unquarantined`. It refuses, with a one-line error and nothing changed, an unknown id, a repository that is not quarantined (it names the state), and a mirror path that is not the repository's own (for example a symlink). One exception, as at any daemon start: opening the store first migrates a store of an older schema and completes a pending restore reset (§7), even when the command then refuses. With `--delete-mirror` it also removes mirror copies an interrupted earlier run left moved aside (`<mirror>.unquarantine-<time>`); without the flag it lists them as `stale_asides` and leaves them.

Kept: its stored refs, its permissions and its searchable content. Until the next fetch and index run:
- without `--delete-mirror`: recovery makes the repository active and due immediately. Readers with a repository or ref-class grant receive the generic behind signal while its last committed sync is older than 9 hours. A successful reconcile refreshes that clock.
- with `--delete-mirror`: its content is not served until the next sync recreates the mirror (before fetching), and its refs are reported as not indexed yet (`ref_not_indexed`). Then its last indexed content is served again, disclosed as behind as above, until the fetch and the index run complete. On a Gerrit host its permission read fails until the clone is fetched; if that lasts past `max_staleness_s`, its readers are refused.

### 10.2 A Gerrit project's structure is held (new branches wait)

**Who is affected.** On a Gerrit host with an administrative sync account, a project can be held while lanternfish derives which readers may see each ref.

| Cause in the operator log | What triggered the hold | What to check |
|---|---|---|
| `classes` | The number of distinct ref classes exceeds the probe limit. A regex, a parameter such as `${username}`, or a wildcard other than a trailing `/*` can require a separate class for each ref. | Remove obsolete refs. Where the access policy permits, simplify patterns to exact names or trailing `/*` prefixes. |
| `reach_budget` | Classifying tags against the branches would exceed the project's reachability work limit. | Check for obsolete branches on the code host. Compare the estimated work across sweeps. |
| `reach_timeout` | The reachability calculation exceeded its deadline. | Check mirror storage latency and sync-host load, then inspect the next sweep. |

**What you see.**

- Each permission sweep logs `structure_held` with the project, the cause and whether it retained its previous structure (`kept`). Reachability holds include the walk and work counts. A timeout also reports elapsed milliseconds.
- The `perm_sweep` log includes the project in `held`. The sweep still completes.
- The store's `repo_structure_hold` row records the current `cause`, the first held time (`since`) and the latest observation (`last_at`). The operator listener's `/readyz` reports counts by host and cause in `perms.structure_holds`. An empty object means no active holds and `null` means the counts were unavailable.

**What readers see.**
- Readers keep verified incumbent branches while the Gerrit ACL chain still matches. If a sync read finds a changed ACL chain, the daemon retires its saved layout and old probe grants before re-deriving it. Recovery requires a current layout and fresh user probes.
- A Gerrit host ID pins the HTTP origin used to derive its permissions. A configured origin that disagrees with the stored one prevents startup for sync and serve roles. The comparison accepts a trailing slash, compares port numbers numerically, and treats equivalent bracketed IPv6 spellings as the same address. An omitted port uses the default for the scheme. To correct a configuration typo, restore the original origin. To migrate to a different Gerrit installation, stop the old deployment, use a fresh data directory for the new installation, and verify its stable account links and explicit grants before serving it.
- On the first upgrade to store schema 17, Gerrit projects with an older saved layout temporarily disappear until the project and user permissions have been synchronized. This also applies when sync and serve run in separate processes.
- The project's new branches do not appear until the structure can be derived again.
- **While a project is held, its tags also disappear for every reader,** until the refs that caused the hold are gone and the structure is derived again.
- If the project never had a structure, or its ACL changed while it was held, its readers do not see it until then.

Recovery is automatic: the next sweep after the change derives the project, its `repo_structure_hold` row goes, and new branches appear after the readers' next sync, usually within 15 to 30 minutes.

---

## 11. Security notes

The full review is [`design/threat-model.md`](design/threat-model.md). In short:

**What the daemon enforces:**
- permission checks on every request, before anything is ranked or counted; invisible and nonexistent look the same;
- fail closed on unknown permission state: new repos, unlinked callers, unreachable hosts, stale permissions (after `max_staleness_s`), a stale OIDC key set;
- one uniform 401 for every authentication failure;
- hardened git: bare mirrors only, hooks and repo-local config off, a cleared environment, explicit refspecs, https only (`git://` only on a plain-git host that opts in), credentials passed in the environment scoped to the exact URL, never in a command line or URL; git named by an absolute path and at least 2.46; child processes killed with `kill(2)`, never a `kill` found on `PATH`; every received object checked by git before any ref moves, a refused fetch keeping the previous content and disclosed as `sync_error`;
- no redirects and bounded bodies on every code-host and IdP call; a per-host CA when configured;
- secrets never in logs; secret files must be `0600` or stricter (or the opted-in group read), owned by the daemon's user or root, on a path others cannot change, and are re-checked at every read; `data_dir` must be `0700` and the daemon's;
- no bearer token in clear off loopback: in-process TLS 1.3 (`transport = "tls"`) or an acknowledged TLS proxy (`"tls_proxy"`) on every listener that accepts one;
- a connection cap, header-read, request and idle timeouts, a connection age limit and a body limit on every listener (`[serve.limits]`, `[ops.limits]`).

**What you must provide:**
- **A certificate your agents trust** for `transport = "tls"`, rotated by restarting; or, with `"tls_proxy"`, a proxy that really terminates TLS (§4.3): the daemon trusts your `trusted_proxy_note` and cannot check it.
- **IdP claim hygiene:** link claims only from attributes users cannot edit; `audience` set to the lanternfish API.
- **Host-level isolation:** a dedicated user (or the image's uid), `data_dir` at `0700`, the systemd unit's sandbox or the container flags of §1.3, and restricted access to logs, metrics and backups.
- **Code-host trust:** the daemon believes each host about its own repos. A host that marks a private repo public, or a compromised IdP, is outside what the daemon can detect.

**Not built yet** (each is a gap in the threat model):

| Gap | What it means for you |
|---|---|
| `G2` residual | The connection cap is per listener, not per client: one client can hold every slot for up to `max_connection_age_s` (60 s; a connection reading a response slowly, up to that plus `request_timeout_s + idle_timeout_s`), and one opening connections faster than they age out keeps the backlog full. Exhaustion turns into queueing, not refusal; a proxy with per-client limits in front helps. |
| `G5` residual (R8) | A whole-`data_dir` filesystem or VM snapshot rolled back underneath the daemon carries no restore marker and is not detected: restore the store only with `backup`/`restore` (§7). |
| `G6` residual | git reads a host's `ca_file` itself, by path, at each fetch: only the directory rule protects it between checks (§2.3). The Kubernetes modes of §1.3 were not verified on a cluster. |
| `G8` residual | Every fetch is checked by git, but mirrors fetched before this check existed are not re-checked: run `git fsck` on them once if you need that. The git ingest path is not fuzzed. A repo whose first fetch is refused is not served at all; callers who can see it get `ref_not_indexed` for it (`G10`). |
| `G9` residual | The git binary, its exec-path directory and `git` and `git-remote-https` in it are checked, not the directories above them or the libraries git loads. With Homebrew's git (macOS, run as the Homebrew owner), the owning user and the admin group can replace the tree after the check (`/opt/homebrew/Cellar` and `opt` are admin-group-writable): on macOS that is root-equivalent. |
| `G10` residual | Lag is measured from the daemon's observation of a change, not from the push (§3.3). Refs dropped by `[policy]` or a cap are disclosed for exact names only, not under globs. Branches and tags whose names cannot be stored are counted (`refs_unnameable`) under globs and in `list_refs`, never named, and only to callers who read the whole repository: a Gerrit reader of some ref classes is not told, and content reachable only from those refs is not searched. |
| `G11` residual | A plain-git host with `allow_insecure_git_protocol = true` is open to on-path tampering by design. |
| `G16`, `G17` | Timing side channels are unmeasured; one caller can fill the interactive query class. |
| `R11`–`R14` (quick start) | The quick start (§1.0) serves TLS with its own certificate on the host's loopback, with one token for everything (new at every start): the daemon cannot see how its port is published, the raw token is kept in a Docker volume, local processes and probably other containers can connect, and two engine settings (Docker Engine < 28.0 on Linux, direct routing) can expose the port beyond the machine. Use it for evaluation only (§1.5). |

**Agents and prompt injection.** Search results contain whatever was pushed to the indexed repos, including public forks. The tools are read-only and nothing in the daemon executes content, but an agent that reads results can be steered by text in them. Tell agent users to treat results as data.
