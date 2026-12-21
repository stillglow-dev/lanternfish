# Security policy

lanternfish decides who can read which source code, so a flaw in it can
expose code to people who must not see it. Please report such flaws
privately, as described here, and not in a public issue.

## Reporting a vulnerability

Use "Report a vulnerability" on the Security tab of this repository (GitHub
private vulnerability reporting). Please include:

- the version or commit you tested;
- what an attacker can do, and what they need first (network access, a
  valid token, control of a repository's content, of a code host, or of
  the identity provider);
- the steps or a test case that shows it.

Please do not test against systems you do not own or run.

What happens next:

- stillglow acknowledges the report and keeps you informed until it is
  fixed or declined. These are best-effort: response times are not promised.
- A fix is released, then announced (below). You are credited in the
  announcement unless you ask not to be.
- Please give stillglow a reasonable time to release a fix before you
  disclose the problem publicly.

## What counts

Anything that breaks the project's security rules is in scope, in
particular:

- a principal seeing a repository, path, branch, count, snippet or ranking
  effect it may not read (a **leak**, which lanternfish treats as worse
  than a missed match);
- permission state that is unknown or stale being treated as a grant
  (lanternfish must fail closed);
- repository content, code-host responses or identity-provider responses
  making lanternfish execute code, read or write outside its data
  directory, or exhaust resources beyond its configured limits;
- authentication or session flaws in the HTTP, MCP and web UI surfaces.

The threat model is
[docs/design/threat-model.md](docs/design/threat-model.md); its known gaps
are listed there and are not new reports.

## Where fixes are announced

Security fixes are announced on this repository's Security Advisories page
and its GitHub Releases.

lanternfish never checks for updates and never contacts its authors: it will
not tell you that a fix exists. To learn about fixes, follow those pages. Whether and how you
follow them is your choice.

## Supported versions

Only the latest release gets fixes. Releases are at https://github.com/stillglow-dev/lanternfish/releases.
