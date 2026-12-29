# Connecting an MCP client

The server speaks MCP over Streamable HTTP (stateless) at `/mcp` on its query listener, for example `https://search.example.test/mcp`. Every tool is read-only. The examples assume a proxy serves the name on port 443; otherwise the port is part of the address, for example `https://search.example.test:18765/mcp`.

Use `lfrg mcp` when you can: it keeps the token off the command line and checks the certificate. A client that cannot run it sends the URL and an `Authorization: Bearer <token>` header itself (operator guide §4 and §5).

In Claude Code, the [plugin](README.md#install-the-claude-code-plugin) can take the place of the `claude mcp add` lines below: set up `lfrg` as described here, then install it.

## The quick start

The quick start (operator guide §1.0) serves TLS with its own self-signed certificate and makes a new sign-in token at every start. Agents connect to it through `lfrg mcp`, a stdio MCP server: `quickstart.sh` writes `lfrg`'s config with the certificate's pin and a token file bound to that server, and prints the line to add it, with `lfrg`'s full path. Run that line as printed. When `lfrg` already had a `client.toml` that `up` did not write, or this machine has more than one quick start, the line sets `XDG_CONFIG_HOME` and names the server `lanternfish-<project>`: without that, the agent would read another server's settings. Otherwise this line does the same:

```bash
claude mcp add lanternfish -- "$(command -v lfrg)" mcp
claude mcp list
```

`"$(command -v lfrg)"` puts in `lfrg`'s full path, wherever the installer or Homebrew put it, and Claude Code stores that path: it may start its servers without your shell's `PATH`. If `command -v lfrg` prints nothing, put `lfrg`'s folder on your `PATH` first.

In Claude Code, `claude mcp add` adds the server only for the folder you run it in, or for the whole git repository if the folder is in one (the `local` scope). To have it everywhere, put `--scope user` after `claude mcp add`, but then a project's `.mcp.json` can replace it: read [the plugin's README](README.md#use-claude-mcp-add-instead) first. That holds for every `claude mcp add` line on this page.

`lfrg` connects only when the server's certificate is the pinned one, and sends nothing otherwise. After a new token, `lfrg mcp` reads the token file again at the first `401`; after a renewed certificate, restart the agent, which keeps the pin it started with. A client that starts stdio servers from a configuration file takes the same command, with the path `command -v lfrg` prints, as one entry in its list of servers: `{"command": "<that path>", "args": ["mcp"]}`, plus `XDG_CONFIG_HOME` in its environment when the printed line sets it.

Never set `NODE_TLS_REJECT_UNAUTHORIZED=0`, and never point `NODE_EXTRA_CA_CERTS` or `SSL_CERT_FILE` at the quick start's certificate: that would trust it for every connection the agent makes. `lfrg mcp` holds the pin for this server only.

For yourself, on a Mac, `lfrg open` opens the web page in your browser through the same pinned connection and token, signed in, with no certificate warning (operator guide §1.0). It is for a person at a browser, not for agents: agents use `lfrg mcp`.

## With OIDC

The client must send a current access token whose audience the server accepts. Unless the operator set `auth.oidc.resource`, the server publishes no OAuth discovery metadata, so a client's built-in OAuth sign-in will not start by itself.

Let `lfrg` do it. `lfrg login` finds the identity provider in one of two ways: the server publishes it (the operator set `auth.oidc.resource`), or you give the issuer, with `--issuer` or `issuer` in `client.toml`. Without either it stops and says the server uses static tokens. `lfrg` also needs its own public client at the provider: the device grant, or the authorization code with PKCE and the redirect `http://127.0.0.1:<any port>/callback`. Put the server and the client id in `client.toml`, sign in once, then give your agent `lfrg mcp`: it reads the same file.

```bash
(umask 077 && mkdir -p ~/.config/lanternfish &&
 printf 'server = "https://search.example.test"\nclient_id = "<id your operator registered for lfrg>"\n' > ~/.config/lanternfish/client.toml)
lfrg login
claude mcp add lanternfish -- "$(command -v lfrg)" mcp
```

`umask 077` keeps the folder and the file closed to others: `lfrg` refuses a `client.toml` that others can write. `lfrg login` saves the sign-in for that server; `lfrg mcp` sends it and renews it itself after a `401`. If renewal fails, run `lfrg login` again. Tested: against Keycloak 26.5.2, `lfrg` still searched 13 minutes after `lfrg login`. `lfrg mcp`'s renewal is covered by a test with a stand-in identity provider, not yet a run.

`lfrg whoami` shows when the current access token expires and whether `lfrg` renews it: `(renewed automatically)` when the saved sign-in has a refresh token, ``(then run `lfrg login` again)`` when it has none. The instant is the token's `exp` claim, which the server sends as `token_expires_at` in `GET /v1/whoami` (unix ms; `null` for static and enrolled tokens). An expiry already past is printed as `expired <instant> (renewed on the next request)` with a refresh token, ``expired <instant> (run `lfrg login` again)`` without one.

A search with the saved sign-in ends its footer with the same words, ` · expires 2027-01-11T09:30:00Z (renewed automatically)` or ` · expired …`, without asking the server. That instant is not the server's: `lfrg` computes it when it saves the sign-in, as the time of the login or renewal plus the identity provider's `expires_in`, so it can differ from `whoami`'s verified `exp` by the time the reply took and by any clock difference. A sign-in whose provider sent no `expires_in` adds nothing to the footer.

Without `lfrg`, obtain the token from your identity provider and send it as the bearer header (operator guide §4.3 and §5).

## With a static token

Use `lfrg mcp` here too. The first command names the server and the token file in `client.toml` (this replaces any `client.toml` you have). The second saves the token in a file only you can read: it waits for you to paste the token, press Enter, then Ctrl-D.

```bash
(umask 077 && mkdir -p ~/.config/lanternfish &&
 printf 'server = "https://search.example.test"\ntoken_file = "%s"\n' "$HOME/.lanternfish-token" > ~/.config/lanternfish/client.toml)
(umask 077 && cat > "$HOME/.lanternfish-token")   # paste the token, Enter, Ctrl-D
lfrg whoami
claude mcp add lanternfish -- "$(command -v lfrg)" mcp
```

With `XDG_CONFIG_HOME` set, `lfrg` reads `$XDG_CONFIG_HOME/lanternfish/client.toml` instead of `~/.config/lanternfish/client.toml`, here and with OIDC: write the file there.

`lfrg` keeps the token off the command line, and any agent can start it, because it reads `client.toml` and not your shell. The environment variables `LANTERNFISH_SERVER` and `LANTERNFISH_TOKEN_FILE` (or `LANTERNFISH_TOKEN`) do the same, but an agent started from an IDE or a desktop app does not see what you exported in a shell, and then `lfrg mcp` stops with `no server`. A token in an environment variable can also be read by every program the agent starts, so prefer the file ([why](README.md#in-a-folder-you-do-not-trust)). Where both are set, `--server` and `--token-file` win, then `LANTERNFISH_TOKEN_FILE` and `LANTERNFISH_TOKEN`, then `client.toml`; for the server, `client.toml` comes before `LANTERNFISH_SERVER`.

**Name the server in `client.toml`, also when the token comes from elsewhere.** The server that `lfrg` uses is the one that gets the token. If `client.toml` names none, whatever sets `LANTERNFISH_SERVER` chooses it: in Claude Code, the `env` of a project's settings can, and `lfrg` then sends a token from a variable or from a file like the one above to that server ([more](README.md#in-a-folder-you-do-not-trust)).

## With a static token, as a header

Only for a client that cannot run `lfrg`. **Keep the token out of files you commit.** Here it is read from the token file above; the header shows in the process list while the command runs. Claude Code:

```bash
claude mcp add --transport http lanternfish https://search.example.test/mcp \
  --header "Authorization: Bearer $(head -n 1 "$HOME/.lanternfish-token")"
claude mcp list
```

This keeps the entry in the default `local` scope, outside the repository.

To share the server entry with a team through a committed `.mcp.json`, reference an environment variable, here `LANTERNFISH_TOKEN`, instead of the token. Claude Code expands `${VAR}` in `.mcp.json` according to its own documentation; that expansion is the client's behaviour and is not tested here:

```json
{
  "mcpServers": {
    "lanternfish": {
      "type": "http",
      "url": "https://search.example.test/mcp",
      "headers": { "Authorization": "Bearer ${LANTERNFISH_TOKEN}" }
    }
  }
}
```

## Other clients

A client that starts stdio servers from a configuration file runs `lfrg mcp`, as one entry in its list of servers: `{"command": "<absolute path to lfrg>", "args": ["mcp"]}`. The file runs no shell, so paste the path `command -v lfrg` prints. Set up `lfrg` first, as the sections above say.

A client that cannot run a command, but supports Streamable HTTP servers with custom headers, takes the `/mcp` URL and the bearer header. Configuration file names and keys differ between clients and change over time, so take them from your client's documentation. Then confirm that the client lists the tools (`search_code`, `glob`, `list_tree`, `read_file`, `list_refs`, `list_repos`, `compare_revisions`, `where_else`, `explain_query`).

A client that hands its model only the JSON of an answer, or refuses a long answer, can send the request header `Lanternfish-Answer: text` (exactly that value) with its `/mcp` requests: a tool answer whose text says all of it then comes as the text alone, without `structuredContent`, at about half the bytes. The JSON is still sent with every error, with `response_format: "detailed"`, with `spans: true`, when the text was cut at its 48 KiB limit, for a search over commits, for a navigation answer that holds a cut path, for every tool other than the nine above and the `lf_nav_*` tools, and on a frozen evaluation tool set, whose text is the one it was frozen with and says less. The text leaves out a few fields of the JSON that an agent does not act on (the commit id of a row, blob ids, the ranking profile); without the header, and on `/v1/tools/<tool>`, nothing changes.

With `lfrg mcp`, the flag `--text-only` sends that header on every request: `"args": ["mcp", "--text-only"]` in a configuration file, or `text_only = true` in `client.toml`. The server decides per answer. It still sends both forms for an error, for `response_format: "detailed"` or `spans: true`, for a text cut at 48 KiB, for a search over commits, for a navigation answer that holds a cut path, for every tool other than the nine above and `lf_nav_*`, and on a frozen evaluation tool set. Every other answer of a server newer than 0.2.1 comes without `structuredContent` (an older server does not know the header and sends both forms), so do not use the flag where your client reads only the JSON and the agent needs a field that the text leaves out, such as a row's commit id or a blob id. Without either setting, `lfrg mcp` sends no such header. Both need an `lfrg` newer than 0.2.2: an older `lfrg` does not know the flag, and it refuses a `client.toml` that holds `text_only`, in every command that reads the file, so prefer the flag where an older `lfrg` may read the same file. The quick start's `up` writes its own `client.toml` again and drops the key; `lfrg setup` keeps it.

One page of an answer of the nine tools above except `explain_query` holds at most 28,000 bytes of text, and at most 28,000 bytes of JSON where the JSON is sent too: about 20,000 tokens, under the 25,000 tokens and 50,000 characters past which a client replaces a tool answer with an error. A `search_code` answer over commits is such a page too, and its JSON is always sent. `/v1/tools/<tool>` sends the JSON alone and is fitted to the same page: its body is the JSON that `/mcp` sends without the header, at most 28,000 bytes. A page that leaves rows out says `complete: false` with the truncation `cap`, and its hint names the way on. The hint names `cursor` only where the tool has one: `search_code`, `list_tree` and `compare_revisions` on the default tool set, and `compare_revisions` on every tool set that is fitted. `read_file` names `next_offset` and `list_repos` names `next_after`. Otherwise the hint names what to narrow: the pattern, the scope or `k` for `glob`, `glob` or `kind` for `list_refs`, the scope, the refs or `k` for `where_else`, and, where they have no cursor, `k`, `lines_per_file`, the mode or the scope for `search_code` and a deeper path for `list_tree`. A page keeps one row whatever its size, and that lone row is sent whole only up to the limits a row and a text already have: 64 KiB of lines in one `search_code` row, and 48 KiB of text, past which the text is cut and says so while the JSON has the row. The frozen evaluation tool sets, the navigation tools, the history tools other than a search over commits, and the web UI are not fitted, and their text is cut at 48 KiB as before.

### Gemini CLI

The kit's directory is also a Gemini CLI extension. [`gemini-extension.json`](gemini-extension.json) names the plugin's server (`lfrg mcp`, the `lfrg` on Gemini CLI's `PATH`) and [`GEMINI.md`](GEMINI.md), a few lines that Gemini CLI puts into every session; the two skills come with the directory. Set up `lfrg` first, as the sections above say. Then install from a checkout of this repository, in its top directory:

```bash
gemini extensions install ./docs/agents
gemini extensions list
gemini mcp list
```

Gemini CLI asks whether you trust the folder, shows the skills and asks before it installs. It copies the directory, so a later change in the checkout does not reach the installed copy. `gemini extensions list` shows `lanternfish` with its version, the context file, the server and both skills. `gemini mcp list` starts the server and shows its state.

**An install straight from GitHub is not offered.** The manifest is in `docs/agents`, not at the top of this repository, and Gemini CLI's documentation says an install from GitHub needs the manifest at the top of the repository. That install was not tried. Use a checkout.

**Do not count on variables from your shell.** Gemini CLI's documentation says that an extension's server gets only standard variables such as `HOME` and `PATH`, so `XDG_CONFIG_HOME` and `LANTERNFISH_*` set in the shell do not reach `lfrg` there. Seen with 0.74.1, `gemini mcp list` passed more than that: `XDG_CONFIG_HOME` and `LANTERNFISH_SERVER` reached the server, and `LANTERNFISH_TOKEN` and `LANTERNFISH_TOKEN_FILE` did not. So keep the settings where `lfrg` finds them through `HOME` alone: the server and a `token_file` in `~/.config/lanternfish/client.toml`, or `lfrg login`. Name the server there: when `client.toml` names none, a `LANTERNFISH_SERVER` that does reach `lfrg` chooses it ([why](README.md#in-a-folder-you-do-not-trust)). The extension does not set `XDG_CONFIG_HOME`: if the quick start printed a line that sets it, the extension reads another server's settings or none.

Tested with Gemini CLI 0.74.1 on 2026-12-28: `gemini extensions validate`, the install of a copy of the directory, `gemini extensions list`, and `gemini mcp list` with a stand-in program named `lfrg`. No session was started: that a model gets `GEMINI.md`, the skills and the tools was not tested.

### Codex CLI

Codex CLI needs no file of the kit, only a server entry and a copy of the skill. Set up `lfrg` first, as the sections above say. Add the server:

```bash
codex mcp add lanternfish -- lfrg mcp
codex mcp list
```

This writes one table to `~/.codex/config.toml`, which you can also write yourself:

```toml
[mcp_servers.lanternfish]
command = "lfrg"
args = ["mcp"]
```

Codex CLI then starts the `lfrg` on its `PATH`. To fix which program starts, put the path that `command -v lfrg` prints in place of `lfrg`. Its documentation does not say which variables of your shell the server gets, and that was not tested: keep the settings in `client.toml`.

For the skill, copy `docs/agents/skills/lanternfish-search/` with both of its files to `$HOME/.agents/skills/`, or to `.agents/skills/` in a repository where it should apply:

```bash
mkdir -p "$HOME/.agents/skills"
cp -R docs/agents/skills/lanternfish-search "$HOME/.agents/skills/"
```

The copy does not follow this repository: copy it again after an update.

Tested with Codex CLI 0.180.0 on 2026-12-28: `codex mcp add` wrote that table and `codex mcp list` showed the entry. No session was started: that Codex CLI starts `lfrg` and finds the copied skill is from its documentation and was not tested.

## Check without an agent

```bash
printf 'header = "Authorization: Bearer %s"\n' "$(head -n 1 "$HOME/.lanternfish-token")" |
  curl -s -K - -H 'Content-Type: application/json' \
  -d '{"query": "func main", "k": 3}' https://search.example.test/v1/tools/search_code \
  | jq '{complete, skipped, snapshot}'
```

The token reaches curl on stdin from the shell's builtin `printf`, not on its command line, where another local user could read it.

`/v1/tools/<tool>` answers with the same envelope as MCP's structured content, so the same fields can be read there.

## Then add the instructions

The server sends its own instructions at connect time, but not every client shows them to the model. Add [`AGENTS-snippet.md`](AGENTS-snippet.md) or the [skill](skills/lanternfish-search/SKILL.md) as well.
