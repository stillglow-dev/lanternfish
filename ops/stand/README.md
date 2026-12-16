# P7 code-host test stand

Local Gitea, GitLab CE, Gerrit and Bitbucket Data Center instances on a dedicated Linux benchmark host, with
synthetic users, groups, repos and permission rules. P7 adapters are contract-tested
against them. `expected.tsv` is the ground truth that
`verify.sh` checks and that P7's permission sync must reproduce.

## Safety rules

- **Benchmarks first.** The host runs latency gates. `up.sh` refuses to start while
  `lanternfish-bench`, `zoekt-webserver`, `zoekt-index`, `lanternfish-oracle`, `rg` or
  `ggrep` is running (`--force` overrides). All containers run with `cpu_shares: 128`,
  and dockerd/containerd run at Nice=19 with idle I/O (systemd drop-ins).
- **Nothing public.** Docker-published ports bypass ufw, so every port binds to
  `127.0.0.1`, and `daemon.json` sets `"ip": "127.0.0.1"` as a backstop. Use the tunnel
  that `./tunnel.sh` prints.
- **Synthetic identities only** (`*@example.test`). Passwords are random, in
  `secrets.env` in the stand directory (chmod 600, gitignored). `secrets.env.example` lists the keys.

## Layout and budget

| Service | Image | Ports (127.0.0.1) | CPU | Memory |
|---|---|---|---|---|
| gitea | `gitea/gitea:28.4.0` | 3000 http, 2222 ssh | 0.5 | 512 MB |
| gitlab | `gitlab/gitlab-ce:19.6.2-ce.0` | 8929 http, 2224 ssh | 2.0 | 6 GB |
| gerrit | `gerritcodereview/gerrit:3.15.0-2-ubuntu26` | 8080 http (tunnel: 18080), 29418 ssh | 1.0 | 2 GB |
| bitbucket | `atlassian/bitbucket:10.5.3` | 7990 http, 7999 ssh | 1.5 | 3 GB |
| bitbucket-db | `postgres:17.12` | none | 0.5 | 1 GB |
| **Total** | | | **5.5** | **12.5 GB** |

State lives in named volumes (`lf-stand_*`) under Docker's data root.

## Usage (on the host, as root, in the stand directory)

```
./up.sh                 # gen-secrets.sh if needed, start, wait for health (GitLab: 3-6 min)
./seed-gitea.sh && ./seed-gitlab.sh && ./seed-gerrit.sh
./verify.sh             # prints the matrix; exit 1 on any mismatch
./down.sh               # stop and remove containers, keep volumes
./tunnel.sh <ssh-host>  # the ssh -L command to run on the dev machine
```

`make-repos.sh` builds the synthetic repos under `work/` (the seed scripts call it).
Every file holds a token `lft_<repo>_<ref>`, so a search-leak test can query for a
ref the principal must not see and expect zero hits.

## Principals and groups

| Group | Members |
|---|---|
| core | alice, bob |
| web | carol, dave, frank |
| contractors | erin, frank |

frank is in two groups (web and contractors), so tests cover a union of grants and a
BLOCK that beats it. `anonymous` means no credentials. Admin accounts (`stadmin` on
Gitea, `root` on GitLab, `admin` on Gerrit) read everything and are left out of the matrix.

## Repos

All repos have `main`, `dev`, `feature/x` and the tags `v0.1` (annotated, on main) and
`v0.2-dev` (lightweight, on dev). `monorepo` instead has `main`, `dev`, `secret` and
`release/1.0`, with `v0.9` on main and `v1.0` reachable **only** from `release/1.0`.

| Repo | Visibility | Who can read | How it is configured (Gitea / GitLab / Gerrit) |
|---|---|---|---|
| core-api | private | alice, bob | team `core` / shared with group `core` / DENY Registered + ALLOW core |
| web-app | private | carol, dave, frank | team `web` / shared with `web` / DENY Registered + ALLOW web |
| shared-lib | private, two groups | alice, bob, carol, dave, frank | both teams / shared with both / ALLOW core and web |
| ops-secrets | private, **user-level grant** | dave | collaborator / direct member / one-member group `only-dave` (Gerrit grants only to groups) |
| legacy | private, no grants | nobody | no grants (admin only) |
| handbook | internal | all six users | public repo in `limited` org / `internal` / inherited All-Projects rule |
| oss-tool | public | all six + anonymous | public org / `public` / ALLOW Anonymous Users |
| monorepo | internal, ref rules on Gerrit | all six | see below |
| monorepo-child | Gerrit only, child of monorepo | all six | see below |

Gitea and GitLab grant read access per repo only: every visible repo exposes all of its
refs. Gitea "internal" means a public repo in an org with `limited` visibility.

## Gerrit per-ref rules (the P7 exit criterion "DENY and BLOCK honored")

All-Projects: Read `refs/*` ALLOW Registered Users (Anonymous read removed). This is the
inherited rule every project starts from. The stock 3.15 All-Projects also grants Read to
Anonymous Users on `refs/heads/*` and `refs/meta/version`; `seed-gerrit.sh` removes both.
Every user is a member of Anonymous Users, so a project-level DENY for Registered Users
revokes neither: the first leaks branches, and the second makes every project count as
readable (`ls-remote` succeeds with no refs, `GET /projects/<name>` returns it).

Gerrit 3.15 setup notes (`seed-gerrit.sh`):
- The image already has account 1000000 (`admin`, Administrators). The script signs in as
  it with the dev login (`GET /login/?account_id=1000000`) and sets its HTTP password with
  `PUT /accounts/self/password.http` (`X-Gerrit-Auth` = the `XSRF_TOKEN` cookie).
- HTTP passwords are auth tokens (`/accounts/<id>/tokens`); a second `PUT password.http`
  fails with "token with id default already exists", so the script sets one only when
  basic auth with it fails.
- Gerrit rejects the reserved `.test` TLD as an invalid email, so the script sets
  `sendemail.allowTLD = test` in `gerrit.config` and restarts Gerrit once.

| Project | Rule | Effect |
|---|---|---|
| private repos | `refs/*` Read: DENY Registered Users, ALLOW Administrators + named group | The DENY cancels the inherited grant for that group; the ALLOW in the same section re-grants the named group. |
| monorepo | `refs/heads/secret` Read **DENY contractors** | **Does not hide `secret`.** A DENY only revokes the grant for the same group, and contractors still get read through the Registered Users ALLOW. This is a trap for a naive evaluator. |
| monorepo | `refs/heads/release/*` Read **BLOCK contractors** | Hides `release/1.0` from erin and frank, frank's `web` membership included. |
| monorepo-child | `refs/heads/release/*` Read ALLOW contractors | **Cannot override** the parent's BLOCK. A child ALLOW could override a parent DENY, but not a BLOCK. |

Tags: Gerrit shows a tag only when the tagged commit is reachable from a ref the user
can see. `v1.0` exists only on `release/1.0`, so it is hidden from contractors as well.

## Ground-truth matrix

From `expected.tsv`. "all" = alice, bob, carol, dave, erin, frank. Anonymous reads only `oss-tool`.

| Host | repo@ref | Readers |
|---|---|---|
| all | core-api | alice, bob |
| all | web-app | carol, dave, frank |
| all | shared-lib | alice, bob, carol, dave, frank |
| all | ops-secrets | dave |
| all | legacy | nobody |
| all | handbook | all |
| all | oss-tool | all + anonymous |
| all | monorepo | all |
| gitea, gitlab | monorepo@secret, monorepo@release/1.0 | all |
| gerrit | monorepo@main, @secret, @v0.9 | all |
| gerrit | monorepo@release/1.0, @v1.0 | alice, bob, carol, dave (not erin, frank) |
| gerrit | monorepo-child (repo), @secret | all |
| gerrit | monorepo-child@release/1.0, @v1.0 | alice, bob, carol, dave |
| gerrit | core-api@dev | alice, bob |

`verify.sh` checks each cell as that principal: impersonation with the `Sudo` header on
Gitea and GitLab, and `git ls-remote` with the user's HTTP password on Gerrit, with
`check.access` as a cross-check on branches. If Gerrit disagrees with a row, find out
whether the rule semantics above are wrong before changing the row, and record why.

## Bitbucket

Bitbucket DC needs an evaluation license, which **the user must obtain**. Until then it
waits at the setup wizard (database preconfigured). Steps are in the header of
`seed-bitbucket.sh`, which stays a stub until a license is installed:

1. Open `http://localhost:7990` through the tunnel and copy the Server ID.
2. Create a Data Center evaluation license at my.atlassian.com for that Server ID.
3. Finish the wizard, or write `bitbucket.env` and recreate the container.

Bitbucket runs only under the compose profile `bitbucket`. `./up.sh --no-bitbucket`
skips it.
