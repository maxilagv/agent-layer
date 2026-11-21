# Work continuity and coding qualification

LayerAgent has durable work notes, semantic checkpoints, syntax retrieval for
five language families, confined language servers and independent application
acceptance runners. Implemented mechanisms, deterministic fixtures, native host
qualification and paid-model competence are distinct evidence levels. The
current check results and maintained source fingerprint are in
[continuity verification](continuity-verification.json).

## Durable state and compaction

`work_state_read` returns versioned notes, canonical message identifiers and
recent runtime observations. `work_state_update` uses optimistic revision checks;
every note cites messages in the same session. Notes are interpretations, not
permissions or proof. Runtime observations include tool completion, observed
workspace changes, completed turns and compiled-context estimates. Attribution
of workspace changes does not exclude concurrent writers.

Notes survive trimming, model selection and reopening the runtime. `/state`
displays them in the terminal; `/context` includes checkpoint and context data.
The scoped `GET|POST /v1/sessions/{id}/work-state` endpoint accepts
`{revision, items}`; each item has `kind`, `text`, and `source_sequences`.
Kinds are `objective`, `requirement`, `decision`, `open_question`, `progress`,
and `next_step`. Limits are 64 items, 4096 bytes per item, 16 source identifiers
per item and 32768 serialized bytes. The web conversation view displays notes
and source identifiers; clients without the optional state API remain compatible.

`compact_context`, `/compact` and automatic compaction call the selected model
without tools. The summarizer processes new bounded segments together with the
previous checkpoint and notes. Its structured output retains objective,
requirements, decisions, completed work, pending work, blockers, files and source
sequences. Schema, source identifiers and output size are validated. Usage is
charged to the task; failed requests with unknown outcomes retain a conservative
charge. Shared provider admission applies to cooperative work. Manual compaction
also requires configured inference budgets and may incur model charges.

Checkpoints store a WorkState snapshot atomically, rejecting concurrent revision
changes. Migration 015 stores note revisions, 016 stores scoped syntax caches,
and 017 adds checkpoint snapshots. Canonical history remains intact. Within-turn
compaction covers complete assistant/tool batches and preserves the latest batch;
the latest user request is retained verbatim outside the summary. Invalid or
unavailable summaries produce an explicitly degraded mechanical checkpoint that
preserves the preceding summary. If that cannot fit, execution stops.

Provider-native reasoning data is replayed only to the same wire, provider and
model. A smaller fallback recompiles the canonical request by dropping only
complete older assistant/tool blocks, keeping system context, notes, checkpoints,
all user messages and the newest assistant block. Recognized context-limit
responses permit one bounded recompilation/retry. Pinned context that still does
not fit produces an error. Token counts remain estimates, including the recorded
compiled request; provider-side tokenization can differ.

The continuity fixture exercises three semantic compactations, a model switch,
reopening storage/runtime and invalid-summary recovery. It verifies the runtime
contract with a controlled model; semantic accuracy of arbitrary live model
summaries still requires live qualification. Schema validation cannot prove that
a model preserved every implication of a conversation.

## Repository and private-library retrieval

`code_search` searches declarations, imports, comments, documentation and
manifests; `code_inspect` finds declarations enclosing a line. Tree-sitter covers
TypeScript/JavaScript, Python, Rust, Java and C#. Results include source paths,
line ranges, hashes, parse errors and explicit partial coverage. Syntax matching
does not claim type resolution.

The index respects repository ignore files, excludes credential locations and
common generated directories, never follows symlinks, and reuses unchanged
hashes while removing deleted files. Limits include 10000 files, 1 MiB per file,
64 MiB input, 4 MiB index content and a 20-second scan. The helper runs confined,
offline and read-only; caches are scoped to principal, workspace and index root.
An optional `root` selects a workspace subtree or a directory explicitly
configured in `policy.read_roots`. This allows authorized private-library
sources without treating public availability as a requirement. Excluded package
directories can be selected as an explicit root. Installed type stubs and private
sources must actually be present; the tools do not download them implicitly.

`code_references` supports definition, references and hover; `code_diagnostics`
reads published diagnostics. Positions use one-based lines and UTF-16 columns.
Each query starts a fresh server and opens the current file. Returned locations
must be within the workspace or configured server read roots. Requests are
bounded and cancellable; no server-requested edits or commands are accepted.
Unversioned diagnostics are marked partial. Missing servers, empty results and
timeouts are explicit; none are replaced with invented semantic results.

Explicit Linux x86-64 preparation:

```sh
layeragent code setup
layeragent code status
layeragent code index ./project
layeragent code query references ./project --arguments '{"path":"src/main.rs","line":5,"column":12,"operation":"definition"}'
```

Setup uses pinned npm manifests and checksum-verified archives for
TypeScript language server, Pyright, rust-analyzer, Eclipse JDT LS and csharp-ls,
with managed Java/.NET SDKs. Node 22 or newer and an installed Rust SDK are
prerequisites. Setup downloads tools only when explicitly invoked; it does not
modify global installations. Projects may require authorized dependency restore,
a lockfile, Rust source components or project-specific configuration before full
type resolution is available. Unsupported native platforms remain disabled.

Servers run without network or project writes. C# requires local IPC for its
Roslyn build host: this mode mounts private regular-file snapshots of operator
roots, excluding symlinks, secrets and sockets. Snapshots are bounded to 4 GiB,
200000 entries and 60 seconds. The existing namespaces, Landlock, seccomp and
resource controls remain active. A separate native test checks local IPC,
host-socket denial, read-only project access, secret hiding and network denial.
This mode is not an unconfined fallback. Large or unsupported snapshots fail
explicitly. Language servers are currently per-query processes, not an
incremental editor session or persistent LSP pool.

## Functional acceptance

The inventory fixture combines React/TypeScript, FastAPI/Python, SQLite and a
private quantity-validation library. Its independent oracle exercises the UI in
real sandboxed Chromium, reservation idempotency, conflicting keys, insufficient
stock, invalid quantities and persistence after container restart. Negative
controls deliberately break idempotency and validation and must be rejected.
The candidate runs in a separate container from the oracle, has no oracle or
evidence mount, no external network, no host credentials and a read-only source
mount. Only its disposable database directory is writable. Reports include a
screenshot and retain human review as pending.

```sh
python3 tests/coding_acceptance.py --build-image
python3 tests/coding_repository.py
python3 tests/coding_campaign.py
```

The first command validates the reference application and negative controls;
it does not ask LayerAgent to implement it. The repository evaluator snapshots
LayerAgent without Git initialization and checks a multi-file search-pagination
change: backward compatibility, completeness, stable order and tool schema.
It rejects the baseline and validates a reference correction. `--candidate`
evaluates independently produced source. The campaign's default only prepares
the live run matrix and makes no model calls.

Paid execution requires an explicit home, model aliases and total budget:

```sh
python3 tests/coding_campaign.py --execute --home ./qualification-home \
  --openai-model configured-openai --anthropic-model configured-anthropic \
  --budget-usd 12
```

This runs two application tasks per alias plus a two-stage cross-model task,
sharing the explicit budget across six stages. Live tasks seed backend and
frontend defects, require investigation of the private contract and preserve
runtime event logs and a reviewable source diff. The switch task records work
state and requests compaction before continuing in the same session with the
second model. Model credentials, grants, approved dependency access and native
host prerequisites must already be configured. Failures are not silently
converted into reference successes. No paid campaign has been certified by the
reference tests. Human review of the resulting behavior, diff and evidence is a
separate acceptance gate; an automated pass does not mark it approved.

## Reproducing verification

`python3 scripts/verify_continuity.py` runs formatting, warning-free Clippy,
workspace tests, build, explicit native tests, system/auth/recovery/MCP smokes,
Chromium, PostgreSQL, native language-server checks, frontend checks and both
reference evaluators. Prepare the managed language tools in
`target/code-qualification/profile` first, and build the acceptance images.
The runner records failures, skipped live inference and pending human review
against a maintained-source fingerprint that includes the frontend. Diagnostic
logs remain local under `target/verification`; public reports contain no
credentials or private machine paths.

The qualification dependency check also required updating the locked MCP SDK,
SQLite binding and rustix versions. The maintained manifests require rmcp 3.9,
rusqlite 0.41 and rustix 1.1.6 or compatible newer releases; existing reviewed
dependency waivers were not expanded.
