# 17 · External MCP connections

LayerAgent can connect to MCP servers over confined stdio and Streamable HTTP.
The existing application-owned `project-files` adapter remains available with its
file broker and per-operation grants. External servers use a separate trust model:

- A local server receives one project workspace, read-only by default, an empty
  host environment, temporary storage and the native sandbox's runtime mounts.
  Network access and additional host roots are unavailable. Optional project writes
  require both `--write` and the runtime write policy. Requested cgroups are
  enforced; unsupported hosts fail closed.
- An HTTP server receives requests and its own bearer credential. The operator
  explicitly accepts the server's entire account authority with
  `--trust-remote-account`. Use a credential restricted at the service to the
  intended repositories or projects. A tool allowlist limits dispatch, but cannot
  prevent a remote server from misusing its own credentials. MCP annotations do
  not enforce read-only behavior.

Both kinds bind to one tenant, principal and canonical workspace. Every runtime
operation requests approval with its destination. External MCP is unavailable in
planning mode. Returned content is marked as untrusted reference material.

## Connect and review

Install a server's dependencies before connecting it; stdio does not download
packages or inherit the operator's environment. Replace the example executable
and endpoint with your installed server and service endpoint.

```sh
layeragent mcp add project-docs --workspace "$PWD" -- python3 -I "$PWD/server.py"
layeragent mcp add development --workspace "$PWD" \
  --url https://mcp.example.org/mcp --trust-remote-account --key-env DEVELOPMENT_MCP_TOKEN
layeragent mcp list
layeragent mcp probe development
```

Connections start disabled. `probe` connects, negotiates capabilities, retrieves
paginated tools/resources/prompts and prints a `catalog_sha256`. A stdio probe
starts the configured executable under its project grant; inspection is not a
promise that arbitrary server code has no effects. Review the returned schemas
and descriptions, then select individual entries using that exact hash:

```sh
layeragent mcp review development --catalog-sha256 '<observed hash>' \
  --tool search_code --resource 'docs://guide' --prompt review
```

Review reconnects and verifies the hash before saving. It replaces that
connection's allowlists and enables it. An empty selection grants no calls,
resource reads or prompts. Every subsequent operation reconnects, negotiates
capabilities and checks the complete catalog against the reviewed hash. Changes
require a fresh probe and review. Resource templates, roots negotiation, sampling,
elicitation, asynchronous tasks and automatic server installations are not enabled.

`mcp_list`, `mcp_call`, `mcp_read_resource` and `mcp_get_prompt` are available to the
agent. Tool arguments must match the reviewed JSON schema; remote schema references
are forbidden. Catalogs are limited to 32 pages per kind, 2,000 entries per kind
and 2 MiB total. HTTP response bodies/SSE are bounded to 2 MiB; each stdio
connection can emit at most 8 MiB. The configured tool output limit also applies.
Connections last for one operation and have a maximum 60-second deadline.

## Credentials and lifecycle

Use `--key-env` for a credential reference. To use the OS credential store instead,
add the HTTP connection without `--key-env` and pipe a token from your secret
manager into `layeragent mcp login development`. Login accepts a pipe, not a token
argument or echoed terminal input. Endpoint changes cannot reuse the stored token.
`layeragent mcp logout development` removes the stored token; it does not unset
external environment variables or revoke consent at the provider. Logout also
disables the local connection. OAuth has a separate flow described below; it is
independent of LLM provider subscription login.

```sh
layeragent mcp disable development
layeragent mcp remove development
```

Edits affect the selected profile's TOML, retaining other settings and comments.
Inherited base entries can be disabled in a profile; removing them requires
editing their source configuration, to avoid changing other profiles. The daemon
watches configuration and invalidates existing authority on reload. Runtime
connection controls also support immediate disable/revoke; probing does not
re-enable a disabled connection. Reviewing configuration does not clear an explicit
runtime revocation: re-enable that connection through runtime controls as well.

URLs require HTTPS, except explicit IPv4 loopback for local testing. Redirects,
URL credentials, query tokens and proxy inheritance are prohibited. Session expiry,
transport failure, cancellation and unsupported continuations never automatically
retry a tool mutation. A remote operation may already have taken effect; reconcile
its outcome before repeating it.

Bare `layeragent mcp` still exposes LayerAgent itself to another MCP client over
stdio. Connection management uses the subcommands above.

## OAuth browser login

Add the HTTP connection without `--key-env`, then discover and authorize:

```sh
layeragent mcp oauth-discover development
layeragent mcp oauth-login development --scope read
layeragent mcp oauth-status development
layeragent mcp probe development
```

Use the scopes actually advertised by your service. `oauth-login` automatically
registers a public native client when the issuer supports Dynamic Client
Registration. For an existing registration, pass `--issuer PINNED_ISSUER_URL --client-id ID` and, if
required, `--client-secret-env SECRET_VARIABLE_NAME`. `--client-metadata-url`
uses an already published HTTPS Client ID Metadata Document when supported;
LayerAgent does not publish one. `--redirect-port PORT` supports registrations
with a fixed callback. The callback is `http://127.0.0.1:PORT/callback`; otherwise
an available port is selected. `--no-open` prints the authorization link without
launching the browser. Open it on the same machine as LayerAgent.

The browser flow expires after five minutes and can be cancelled with Ctrl+C.
It validates state, duplicate parameters and the advertised issuer before
exchanging a code. PKCE S256 and the target resource indicator accompany the
exchange. Protected resource discovery follows the `WWW-Authenticate` metadata
pointer, then path/root well-known locations; issuer discovery supports both
OAuth and OIDC locations. Missing metadata, issuer mismatches, multiple
advertised issuers and missing S256 advertisement fail closed. Discovery does
not invent authorization/token endpoints.

Metadata and token requests use bounded bodies, public DNS addresses pinned for
each request, HTTPS, no ambient proxy and no redirects. Explicit HTTP loopback
fixtures must keep all endpoints on their original origin. A successful login
pins the discovered issuer and token endpoint with the session; a metadata
change cannot redirect an existing refresh token.

Access/refresh tokens live only in the OS credential store. Their identity
includes the MCP endpoint, connection, local principal, workspace and OAuth
configuration. Cross-process locks serialize refresh and logout. Expiring tokens
are refreshed before MCP dispatch, including rotating refresh tokens. A rejected
refresh clears local authorization. HTTP errors and insufficient scopes do not
replay tool operations or silently broaden permissions. Reauthorize explicitly
when the provider requires different scopes. Login disables the connection and
clears the old catalog hash; probe/review the authenticated catalog to enable it.

Atlassian example, using only identity and read/search permissions:

```sh
layeragent mcp add atlassian --workspace "$PWD" \
  --url https://mcp.atlassian.com/v2/mcp --trust-remote-account
layeragent mcp oauth-login atlassian \
  --scope read:me --scope read:account --scope offline_access \
  --scope read:jira:agent-interface --scope search:jira:agent-interface \
  --scope read:confluence:agent-interface --scope search:confluence:agent-interface
```

GitHub's remote endpoint is `https://api.githubcopilot.com/mcp/`. Its issuer does
not offer Dynamic Client Registration; use your own registered application or an
existing token. Never embed an application's client secret in distributed source.
See the official [GitHub host integration guide](https://github.com/github/github-mcp-server/blob/main/docs/host-integration.md),
[Atlassian setup guide](https://support.atlassian.com/atlassian-ai-gateway/docs/get-started-with-the-atlassian-remote-mcp-server/)
and [MCP authorization specification](https://modelcontextprotocol.io/specification/2026-07-28/basic/authorization).

The MCP transport advertises `2025-11-25` for its implemented
`initialize`/`initialized` lifecycle. OAuth follows the independent authorization
requirements above. The stateless 2026 MCP request lifecycle is not advertised.

## Verification boundaries

Rust fixture tests cover pagination, capability negotiation, schema checks,
allowlists, workspace scope, revocation, catalog drift, bounded transport and
session expiry without replay. The CLI smoke uses a real loopback HTTP server and
runtime approvals. Native Linux tests separately exercise persistent stdio pipes,
project write denial, hidden secrets, network denial, PID limits, process cleanup
and CLI catalog review with delegated cgroups. Outcomes, including blocked checks,
are recorded in `mcp-verification.json` against the source fingerprint.

The fixtures do not certify GitHub, documentation vendors or arbitrary third-party
servers. The optional `python3 tests/mcp_live_probe.py` separately checks anonymous
initialization and catalog discovery against the public Microsoft Learn endpoint;
it does not exercise its tools or certify service effects. These anonymous tests use no real account credentials or paid model calls.
Authenticated qualification is separate, as described below.

OAuth-specific outcomes are in `mcp-oauth-verification.json`, with a separate
source fingerprint. `python3 tests/mcp_oauth_smoke.py` uses disposable loopback
tokens and the real OS keyring, testing callback rejection, PKCE, refresh
serialization, pinned destinations, invalid-grant cleanup and logout. It is
opt-in because a usable OS credential service is required (`tests/verify.py
--oauth-keyring`).

`python3 tests/mcp_live_account.py --github-gh` explicitly uses the existing
GitHub CLI login for a real `get_me` call through LayerAgent's runtime and
approval flow. It uses a local model fixture, incurs no paid model calls and
records no account content. It does not qualify login using a newly registered
GitHub OAuth application. Atlassian account qualification similarly requires an
operator-completed OAuth login. Run
`python3 tests/mcp_live_account.py --atlassian-login` to create an isolated login
and then execute the account check, or use `--atlassian-home` with an existing
isolated test home. The `--atlassian-login` flow deletes its local test tokens
afterward; provider-side consent remains managed in the Atlassian account. Discovery/registration alone is not a
successful account test. Native confinement tests remain required separately.
