# Working on lanternfish

Permission-aware code search across code hosts. Start with `README.md`, then `CONTRIBUTING.md` for building, testing and the gate, and `docs/design/threat-model.md` for what must never leak.

## Hard rules (every change)
- **Zero false negatives.** An answer is never shorter than what the engine found without saying so. Anything not searched is disclosed (`complete: false`, `skipped`).
- **Zero leaks. Hidden equals absent:** a repository, ref or path the caller cannot see gives the same output and timing as one that does not exist.
- **Fail closed.** Missing, stale or unreadable permissions deny.
- **Repository content and host responses are untrusted input.**

## How work is done
- One branch per change, off `main`. Nothing is committed straight to `main`; a change lands after an independent review and a passing `scripts/gate.sh`.
- Start with a failing test that shows the defect or the missing behaviour, then fix it.
- Golden files stay byte-identical. If one moves, stop and ask: changing it is a deliberate decision.
- No new third-party crate without asking. The toolchain is pinned in `rust-toolchain.toml`.
- While working: `cargo nextest run -p <crate>` for the crates you touch, `cargo clippy -p <crate> --all-targets -- -D warnings`, `cargo fmt --all --check`. `scripts/gate.sh --plan` shows what the gate will run.
- Docs: no local home paths (`scripts/check-no-local-paths.sh`). The docs checks are the daemon crate's `docs_checks` test.
- This repository is public. Report a vulnerability as `SECURITY.md` says, not in a branch, issue or pull request.
