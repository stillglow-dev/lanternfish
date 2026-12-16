# GitLab CE live stand (dev machine, Docker Desktop)

GitLab CE 19.6.2 behind a Caddy TLS front, seeded by `ops/stand/seed-gitlab.sh`
plus the GitLab-only extras.

**First run 2026-12-04** on CE 19.6.2. Live tests: `gitlab_live` (contract, GitLab
as the oracle, merge requests; opt-in system hooks) and `e2e_gitlab`.

```
export LF_E2E_GITLAB_PROJECT=lf-scm-gitlab   # default lf-e2e-gitlab
./preflight.sh   # read-only: disk floor (30 GB + 6 GB image) and Docker VM memory (4.5 GB free)
./pull.sh        # once, after preflight: the pinned images (tests never pull)
./up.sh          # preflight, ports, per-run secrets + CA, compose up --pull never, readiness
./seed.sh        # stand matrix + extras; gitlab.token, accounts.tsv under $LF_E2E_GITLAB_RUN
./down.sh        # compose down -v; removes $LF_E2E_GITLAB_RUN; checks nothing else changed
```

Tests (both skip without their variables):

```
LANTERNFISH_STAND_GITLAB_URL=http://127.0.0.1:18929 \
LANTERNFISH_STAND_GITLAB_TOKEN=$LF_E2E_GITLAB_RUN/gitlab.token \
  cargo test -p lanternfish-scm --test gitlab_live -- --nocapture
LANTERNFISH_E2E_GITLAB=1 cargo test -p lanternfish-daemon --test e2e_gitlab -- --ignored --nocapture
```

Rules: every port on 127.0.0.1; no `container_name`; compose only through
`lib.sh` `dc`; never stop, remove or prune anything outside the project.
