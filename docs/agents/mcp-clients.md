# Connecting an MCP client

The server speaks MCP over Streamable HTTP (stateless) at `/mcp` on its query listener, for example `https://search.example.test/mcp`. Every tool is read-only.

Use `lfrg mcp` when you can: it keeps the token off the command line and checks the certificate. A client that cannot run it sends the URL and an `Authorization: Bearer <token>` header itself (operator guide §4 and §5).

## The quick start

The quick start (operator guide §1.0) serves TLS with its own self-signed certificate and makes a new sign-in token at every start. Agents connect to it through `lfrg mcp`, a stdio MCP server: `quickstart.sh` writes `lfrg`'s config with the certificate's pin and a token file bound to that server, and prints the line to add it:

```bash
claude mcp add lanternfish -- /absolute/path/to/lfrg mcp
claude mcp list
```

`lfrg` connects only when the server's certificate is the pinned one, and sends nothing otherwise. After a new token, `lfrg mcp` reads the token file again at the first `401`; after a renewed certificate, restart the agent, which keeps the pin it started with. A client that starts stdio servers from a configuration file takes the same command: `{"command": "/absolute/path/to/lfrg", "args": ["mcp"]}`.

Never set `NODE_TLS_REJECT_UNAUTHORIZED=0`, and never point `NODE_EXTRA_CA_CERTS` or `SSL_CERT_FILE` at the quick start's certificate: that would trust it for every connection the agent makes. `lfrg mcp` holds the pin for this server only.

For yourself, on a Mac, `lfrg open` opens the web page in your browser through the same pinned connection and token, signed in, with no certificate warning (operator guide §1.0). It is for a person at a browser, not for agents: agents use `lfrg mcp`.

## With OIDC

The client must send a current access token whose audience the server accepts. Unless the operator set `auth.oidc.resource`, the server publishes no OAuth discovery metadata, so a client's built-in OAuth sign-in will not start by itself.

Let `lfrg` do it. `lfrg login` finds the identity provider in one of two ways: the server publishes it (the operator set `auth.oidc.resource`), or you give the issuer, with `--issuer` or `issuer` in `client.toml`. Without either it stops and says the server uses static tokens. `lfrg` also needs its own public client at the provider: the device grant, or the authorization code with PKCE and the redirect `http://127.0.0.1:<any port>/callback`. Sign in once, then give your agent `lfrg mcp` as the server command:

```bash
lfrg login --server https://search.example.test --client-id <id your operator registered for lfrg>
claude mcp add lanternfish -- /absolute/path/to/lfrg mcp
```

`lfrg mcp` sends the access token that `lfrg login` saved and, after a `401`, refreshes it once and tries again. If the refresh fails, run `lfrg login` again. A client test covers the saved login and its refresh under `lfrg mcp`, with a stand-in identity provider. `lfrg login` has run against Keycloak 26.5.2 with the device grant, and `lfrg` refreshed that saved login by itself on a later search. `lfrg mcp` has not been run against a real provider.

Without `lfrg`, obtain the token from your identity provider and send it as the bearer header (operator guide §4.3 and §5).

## With a static token

Use `lfrg mcp` here too. Put the token on the first line of a file only you can read (`chmod 600`), and name the server and the file in `~/.config/lanternfish/client.toml` (`$XDG_CONFIG_HOME/lanternfish/client.toml` when that is set):

```bash
mkdir -p ~/.config/lanternfish
cat > ~/.config/lanternfish/client.toml <<'EOF'
server = "https://search.example.test"
token_file = "/home/you/.config/lanternfish/token"
EOF
claude mcp add lanternfish -- /absolute/path/to/lfrg mcp
```

`lfrg` keeps the token off the command line, and any agent can start it, because it reads `client.toml` and not your shell. The environment variables `LANTERNFISH_SERVER` and `LANTERNFISH_TOKEN_FILE` (or `LANTERNFISH_TOKEN`) do the same, but an agent started from an IDE or a desktop app does not see what you exported in a shell, and then `lfrg mcp` stops with `no server`. Where both are set, `--server` and `--token-file` win, then `LANTERNFISH_TOKEN_FILE` and `LANTERNFISH_TOKEN`, then `client.toml`; for the server, `client.toml` comes before `LANTERNFISH_SERVER`.

## With a static token, as a header

Only for a client that cannot run `lfrg`. **Keep the token out of files you commit.** Read it from an environment variable, here `LANTERNFISH_TOKEN`; the header then shows in the process list while the command runs. From the operator guide, §5:

```bash
claude mcp add --transport http lanternfish https://search.example.test/mcp \
  --header "Authorization: Bearer $LANTERNFISH_TOKEN"
claude mcp list
```

This keeps the entry in the default `local` scope, outside the repository.

To share the server entry with a team through a committed `.mcp.json`, reference the variable instead of the token. Claude Code expands `${VAR}` in `.mcp.json` according to its own documentation; that expansion is the client's behaviour and is not tested here:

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

Any client that supports Streamable HTTP servers with custom headers can connect: give it the `/mcp` URL and the bearer header. Configuration file names and keys differ between clients and change over time, so take them from your client's documentation. Then confirm that the client lists the tools (`search_code`, `glob`, `list_tree`, `read_file`, `list_refs`, `list_repos`, `compare_revisions`, `where_else`, `explain_query`).

## Check without an agent

```bash
printf 'header = "Authorization: Bearer %s"\n' "$LANTERNFISH_TOKEN" |
  curl -s -K - -H 'Content-Type: application/json' \
  -d '{"query": "func main", "k": 3}' https://search.example.test/v1/tools/search_code \
  | jq '{complete, skipped, snapshot}'
```

The token reaches curl on stdin from the shell's builtin `printf`, not on its command line, where another local user could read it.

`/v1/tools/<tool>` answers with the same envelope as MCP's structured content, so the same fields can be read there.

## Then add the instructions

The server sends its own instructions at connect time, but not every client shows them to the model. Add [`AGENTS-snippet.md`](AGENTS-snippet.md) or the [skill](skills/lanternfish-search/SKILL.md) as well.
