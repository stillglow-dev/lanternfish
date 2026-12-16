# lanternfish end-to-end stand (dev machine, Docker Desktop)

Gitea and Gerrit behind a Caddy TLS front, compose project `lf-e2e`, seeded
by `ops/stand`'s scripts. The daemon reaches both over https with a per-run
CA.

```
./pull.sh     # once: the pinned images (tests never pull)
./up.sh       # checks, per-run secrets + CA under $LF_E2E_RUN, compose up, health
./seed.sh     # users, groups, repos, rules; gitea.token, gerrit.token, accounts.tsv
./down.sh     # compose down -v --remove-orphans; removes $LF_E2E_RUN
```

Automated: `LANTERNFISH_E2E=1 cargo test -p lanternfish-daemon --test e2e_stand -- --ignored`.
