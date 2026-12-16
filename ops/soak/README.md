# Soak run

`soak.py` runs the daemon (roles `sync` and `index`) and a serve-only replica
(role `serve`, "the server") on one `data_dir` for a fixed time. A writer
keeps changing local git repositories: adds, edits, deletes, renames,
force-pushes, branch creation and deletion, and a repository that
disappears from the host and comes back. Readers query throughout as two
principals, and every answer is checked. See the docstring at the top of
`soak.py` for the exact checks.

Everything is local. The repositories are bare repos under `--work`, served
by `git daemon` on 127.0.0.1. Both listeners bind 127.0.0.1 on a free port.
The script uses the Python standard library, `git` and `lsof`, and does not
touch Docker.

```sh
export PATH="/opt/homebrew/opt/rustup/bin:$HOME/.cargo/bin:/opt/homebrew/bin:$PATH"
cargo build --release -p lanternfish-daemon
# 5-minute shakedown, then the main run
python3 ops/soak/soak.py --bin target/release/lanternfish-daemon --work /tmp/soak-shake --minutes 5
python3 ops/soak/soak.py --bin target/release/lanternfish-daemon --work /tmp/soak-main --minutes 75
```

- `--work` must not exist. Afterwards it is deleted, and `<work>-summary.json`,
  `<work>-daemon.log` and `<work>-server.log` are kept next to it. Pass
  `--keep` to keep everything.
- Output: one `SAMPLE {...}` line every `--sample-s` (default 30) seconds,
  `ANOMALY ...` lines when a check fails, then `STOPPED ...` and
  `SUMMARY {...}`.
- Exit status 1 on any false negative, wrong answer, leak, `overloaded`
  refusal or panic.
- The config sets `[serve.in_flight]` to `interactive = max(16, --readers)`
  and `batch = max(2, --readers)`. Each reader makes one call at a time as
  either principal, so no call should be refused and every answer is
  checked. A `429` is still counted (`http_429_overloaded`) and is a failure
  (`overloaded`). `--readers` is 1 to 1024.
- Wall-clock gaps longer than 3 samples (the machine slept) are listed in
  `gaps` and are not counted toward `--minutes`.
- On a server, run it under `nohup` or `tmux` with a `--work` on local disk;
  it needs a few hundred MB.
- `--min-free-gib` (default 30) ends the run early, cleanly, when the `--work`
  volume runs low. `--write-delay MIN MAX` sets the writer's pace.
- Truth is `git grep` at the commit `list_refs` reports for the answer's
  snapshot. `git grep` has been seen to drop a line (exit 0) while a push
  lands in the same bare repo (git 2.56.1, macOS: 2 runs in 2,100). So on
  any mismatch, the truth is recomputed until two runs in a row agree, and
  the answer is judged against that. Each such case prints `TRUTH_FLAKY`
  and counts `truth_flaky`; it is not an anomaly.
- Ctrl-C ends the run early and still stops everything and prints the
  summary.
