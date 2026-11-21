# Security hardening and upgrade notes

This document describes implementation boundaries, not a certification that all
attacks are impossible. Current evidence belongs to the maintained source
fingerprint; historical test reports do not certify edited source. See
[implementation status](10-implementation-status.md) and [security policy](../SECURITY.md).

## Execution and repository authority

Broker Git operations run offline in the Linux sandbox, including worktree and
team operations. Repository configuration is checked against a limited supported
grammar and mounted as an immutable snapshot. Hooks, external diff, textconv,
filters, global attributes and Git transports cannot become host execution.
Unsupported repository configuration fails explicitly. Linked worktrees require
matching common-directory and backlink metadata.

Before the runtime syncs, applies handed-over work to, reverts or retires a team
member's worktree, it terminates every terminal running in that worktree and
waits for it to exit. A live process therefore cannot swap paths for symbolic
links while brokered Git rewrites the worktree. Batch shell calls already end
with their PID namespace. A unit test covers stopping and waiting for terminals
of a workspace and its nested paths; a native race test against the real broker
is still pending.

Commit approval identifies the staged tree, base commit, target reference and
binary diff digest. Execution snapshots the index again, rejects a mismatch,
constructs the reviewed commit and updates its reference with a compare-and-swap.
Concurrent staged work is preserved in the real index. Explicit staging rejects
Git pathspec magic and protected or secret paths.

Shell approval also covers PTY start and input and team verification. Worktree
spawning requires approval. Native tests cover PTY confinement as well as batch
execution. Nested secret names use the same classifier as file tools; guard
ancestors are separate mountpoints so a workload cannot rename away a mask.
New nested Git metadata is preserved under a protected quarantine name when a
writable workload ends. Quarantine is defense in depth, not a guarantee against
an external IDE executing files while a workload is still running. Review
workspace changes before running external development automation.

Socket families are restricted, x32 syscalls are denied, inherited descriptors
are sealed on exec and setuid/setgid chmod and creation are refused. Basic
null/random devices remain usable. Temporary storage is capped at 512 MiB.
Aggregate memory, swap, process and CPU ceilings are on by default through a
delegated cgroup or a verified transient systemd user scope; execution is
refused when neither is available. `cgroup = false` is an explicit opt-out to
per-process limits. Workloads also carry an address-space backstop. Core dumps
are limited so that a crash inside the sandbox never reaches a host core
handler. Inventory overflow or a guarded symlink stops execution with an
operator-actionable error. Guard and metadata audits walk directory descriptors,
so trees deeper than `PATH_MAX` no longer wedge a workspace; a guarded path too
deep for a mount hides its deepest mountable ancestor instead.

Bubblewrap can leave empty `.git`, `.agents` and `.layeragent` mountpoint
directories in writable roots. They are harmless and may be deleted while no
LayerAgent run is active. LayerAgent does not delete them itself, because doing
so is unsafe while other sandboxes run concurrently.

The ordinary tool sandbox synthesizes minimal account files and hides PID 1's
command line. Linux mount topology and explicitly granted workspace paths remain
observable. They are not treated as secret credentials.

## Accounts, web and network

The HTTP gateway binds to loopback unless `gateway.allow_remote` is explicitly
set. Remote HTTP requires a correctly configured TLS-terminating proxy. Bearer
tokens must contain at least 32 bytes. Webhook signing secrets must contain at
least 16 bytes; missing or empty secrets stop startup and fail request validation.
Failed HTTP authentication incurs a delay and webhooks have separate ingress
capacity. Jobs and direct turns share admission and budget controls. Delegated
inference requires configured model prices to enforce its ceiling.

Connection authority is stored centrally across tenants. Fresh model, MCP and
channel operations check revocation; disabled fallback providers are removed
from the eligible fallback list. Delegated callers cannot inspect global account
topology. Artifact reads also check the bound session's workspace grant.

The web console never searches the current repository for frontend assets.
Install assets under the runtime home's `web` directory or select `--assets`
explicitly. Assets are copied into a bounded, symlink-free snapshot at startup.
Access codes contain 128 random bits. Five failed attempts impose a 30 second cooldown; codes retain their original expiry and single-use behavior.
A session cookie alone cannot authorize API reads: a separate proof is stored in
origin-scoped `sessionStorage`, preserving refresh while isolating other local
ports. Logout invalidates streams; concurrent streams are bounded. A new tab
without the proof needs a newly issued console login.

Browser domain access defaults to an empty allowlist. The proxy rejects private
and directly connected destinations, restricts CONNECT to TLS port 443 and binds
TLS SNI to the approved destination. Plain HTTP is limited to port 80 and one
framed request per connection; chunked or pipelined plain requests are refused.
Request targets and authorities containing control bytes, spaces or non-ASCII
are rejected before any lookup. ECH is rejected because its authority cannot
be inspected. The proxy does not decrypt application traffic or promise to verify
encrypted HTTP Host headers. Browser download-denial failures are fatal.
Chromium installation verifies a pinned version, bucket and SHA-256.

## Persistent instructions and MCP authorization

Generated and imported skills enter quarantine. Passing fixtures never makes a
skill active. Review all files with `skills review` and accept the exact displayed
hash with `skills accept --hash`. Modified accepted skills stop being offered.
Descriptions are bounded to one line, and skill catalogs are reference data,
not additions to system authority.

Project instruction files require operator-approved SHA-256 values in
`project_instruction_hashes`; unknown or changed content is omitted and a review
notice is shown. Existing AGENTS.md and GEMINI.md are protected from model edits.
Automatic memory and repository content remain lower-trust reference material.

Preregistered MCP OAuth clients require an explicit issuer pin before their
credentials are sent. Requested scopes come from the operator's configured scope
list, not an automatically expanded discovery list. Review the displayed issuer
URL and scopes before authorizing. A successful login still does not enable an
unreviewed MCP catalog. Invalid callback noise cannot exhaust a fixed request
counter. Real-account consent and permissions remain provider-specific.

## Storage, backups and deployment

State databases, migration snapshots, artifacts and configuration writes use
private permissions. Configuration loading refuses symlinks and foreign owners
and tightens legacy modes. Artifact storage is bounded to 16 MiB per object,
1 GiB and 100,000 directory entries per tenant. Original argument fingerprints
use a private persistent HMAC key, which is included only in signed encrypted
backups. Workspace hashing uses held directory descriptors and refuses symlink,
hardlink and mount aliases.

Backup format 2 authenticates its manifest with Ed25519 in addition to age
encryption. Creation requires a signing key; verification and restore require an
independently trusted public signing key. Knowing the public encryption recipient
is insufficient to forge a trusted backup. Unsigned old archives are rejected;
retain old tooling and keys separately for an operator-controlled legacy recovery.
The private signing key and recipient configuration belong outside the runtime
home. The maintenance service records whether it must restart the runtime after
an interruption. Retention ignores future-dated archive names.

The source fingerprint uses explicit length framing and includes desktop inputs.
Release preparation uses Git's tracked-file inventory and refuses maintained
untracked inputs. Source signing stages private material in tmpfs. Publishing a
trusted release key or signing a release is a separate operator action.

The supplied AppArmor installer no longer installs a broad unconfined Bubblewrap
profile: it requires the distribution's restricted Bubblewrap profile. Existing
host overrides need administrator review; changing source does not unload a
previously installed host profile. Service environment files are tightened before
startup. Desktop build dependencies are locked, but a successful Rust workspace
build does not qualify Tauri's GTK/WebKit runtime or its IPC permissions.

## Verification boundaries

Run formatting, warning-free Clippy, workspace tests, system/authentication and
backup CLI smokes, the explicit Linux native suite, native Git tests, real
Chromium tests and remote PostgreSQL tests. UI tests cover tab-proof refresh and
approval text handling. Real OAuth accounts, restricted AppArmor deployment and
an actual desktop build require their corresponding environments. Test doubles
and static configuration review do not replace those checks.

## Follow-up boundary corrections

Broker Git freezes hooks, info, modules, description and objects/info, including
absent paths. Staging uses update-index with explicit file names and rejects
gitlinks and nested repository paths. Broker diffs ignore submodules. Repositories
whose index contains submodules are currently refused; this is an explicit
compatibility limitation. Path inventories are bounded at 32 MiB instead of 64 KiB.

Planning restrictions apply when advertising, authorizing and dispatching tools.
Shell and PTY calls are rejected even if a model invents a call. Read operations
in planning execute without workspace write permission.

Internal browser inspection runs in an isolated execution world. Approval
snapshots use CDP frame/loader identities and backend node IDs resolved from
isolated-world references, never page-writable DOM attributes. Page text and
labels remain untrusted; a website can still implement malicious behavior behind
a legitimate-looking control. Malformed provider blocks and page snapshots are
errors. Turn cleanup covers unwinding and dropped futures; child timeouts allow
cleanup before returning. Abandoned effects retain an uncertain outcome.

Secret redaction replaces capture offsets and limits nested encoded JSON. Stream
framing scans and consumes input linearly. Workspace text diffs have computation
deadlines and retain a manifest when presentation is incomplete. Metadata cleanup
skips protected/secret subtrees, continues beyond the preflight inventory budget,
and blocks subsequent launches if quarantine fails. Only empty mountpoints absent
before execution are removed.

Five invalid web codes impose a 30 second cooldown rather than requiring a
restart. Existing codes remain subject to their original expiry and single use.
Job cancellation reports whether an active job was actually signalled.

Remote transport reserves authenticated connection capacity for the owner and
limits each runner certificate. Revoked runner identities are checked before
serving and at request admission. Accept errors retry with a delay. Runners bind
leases to signed job identities before signing any outcome; rejected jobs are
journaled before acknowledgement and cannot later execute on redelivery.

Artifact retention is an explicit offline operator action. Stop the runtime,
inspect `layeragent artifacts prune --older-than-days 30`, then repeat with
`--apply` to remove those old bytes. Select `--tenant` and the global `--profile`
when needed. Historical references to removed bytes become unavailable; no
active turn or model can invoke this maintenance command through the tool API.
