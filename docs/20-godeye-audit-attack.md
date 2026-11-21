# GodEye: audit, review and approved attack

GodEye is the cooperative bus plus an optional bug-hunting workflow. Existing
cooperative audit/debug/review teams keep their behavior unless `godeye` is
enabled. This workflow coordinates investigation and controlled validation;
it does not add exploit modules or certify a finding by agreement.

## Operator workflow

Start a team with an explicit resource scope and budget:

```sh
layeragent godeye audit "Audit the local authorization fixture and plan its controls" \
  --workspace ./fixture --resource local-fixture --max-tokens 300000 --max-seconds 600
```

`--resource` is repeatable. Resources are operator-defined labels/targets that
the proposed plan must select exactly from the task scope. They do not configure
network access or grant filesystem permissions: configure the existing sandbox
and network policy separately. An external target's authorization and current
state cannot be established by a local source fingerprint.

The coordinator proposes a concrete pattern, falsifiable hypothesis, resources,
steps, success criteria, stop conditions and risks. A different reviewer or
verifier accepts or rejects that exact plan. Acceptance pauses the team at safe
boundaries. In-flight operations drain; no new inference is admitted while
paused. The audit CLI returns after producing the reviewable plan.

Inspect its complete contents, peer review, id and digest before approving:

```sh
layeragent godeye status TASK
layeragent godeye attack TASK --plan PLAN_ID --sha256 PLAN_SHA256 --reason "Reviewed the proposed controls"
layeragent team watch TASK
```

The authenticated `attack` command is the explicit user approval. It automatically
continues the paused team, retaining every existing sandbox rule, budget, model
restriction, write scope and per-tool approval. It does not override a separate
operator pause or restart hold. Mode approval and tool approval are separate.
Plain messages, including user instruction messages saying “approved”, do not
authorize this transition.

Reject a pending plan or revoke execution authorization:

```sh
layeragent godeye reject TASK --plan PLAN_ID --sha256 PLAN_SHA256 --reason "Revise the stopping rule"
layeragent godeye stop TASK --reason "Return to static analysis"
```

`stop` returns to audit at the next operation boundary. It cannot undo an
operation already in flight. `layeragent team cancel TASK` cancels the whole
team. A new resource scope requires a new task.

The equivalent creation API uses `execution: "cooperative"` and
`cooperative: {"godeye": true, "scope": {"resources": ["local-fixture"]}}`.
`layeragent run --execution cooperative --godeye --resource local-fixture`
also opts in. Ordinary teams do not silently enter this workflow.

## Member communication and authority

- `team_message` provides direct messages, linked responses, broadcasts, urgent
  interruptions, evidence references and atomic work handoffs. A linked response
  must come from an original recipient and return to the original author.
- `team_conversation` recovers the caller's inbox/outbox, optionally for one peer,
  with cursor pagination (1–100 messages; default 30), reply references and
  per-recipient incorporation/response/resolution receipts. It neither consumes
  messages nor grants access to another member's private conversation. An
  incorporation receipt does not establish comprehension.
- `godeye_status` returns the workflow revision, phase and exact plan. This
  revision is independent of concurrent team messages.
- `godeye_propose` is coordinator-only; `godeye_review` is reviewer/verifier-only.
  Both require the workflow revision and an idempotency key. Reviews also require
  the exact plan id and SHA-256. Consultants cannot decide the plan.

Audit and review use an explicit allowlist of static reading, source search,
context/budget controls and team coordination tools. Shell, terminals, arbitrary
custom tools, external MCP, browser interaction, file changes, patch integration
and `team_verify` are withheld. Calls that bypass the advertised list are refused
by the runtime, including a second check after an asynchronous tool approval.
Execution calls also retain the workflow revision of their provider request:
approving a new plan cannot authorize an old queued call. Consultants inherit
this gate. Every normal provider request carries runtime role and member ids
outside compactable peer history, preserving identity across context checkpoints.

Replacing a plan invalidates its previous review. Peer rejection and user
rejection return to audit. A changed local snapshot invalidates pending review
and approval; the API re-observes local source before attack approval. Snapshot
coverage remains bounded and excludes secrets, protected metadata, dependency
and build directories, and symlinks. It is not a full filesystem or remote-target
snapshot. Source changes during an already approved attack do not by themselves
revoke that attack; use `stop` or cancellation when the scope/pattern must change.
Restart invalidates pending and active attack authorization and requires fresh
review, approval and explicit team resume.

State, plan history, decisions, runtime notices and events commit transactionally.
Idempotency keys bind to actor, team, operation and exact content; stale revisions
and conflicting replays fail. Up to 64 plan revisions are retained per team.
JSON/Markdown exports include the current workflow and historical decision events.

## Follow a running team in a second terminal

Open the interactive terminal with the same profile and enter `/team attach TASK`.
Use `/team messages` for the live conversation and delivery receipts.
Send a suggestion with `/team message MEMBER TEXT`. This queues an ordinary
operator message for incorporation at a member boundary.
Use `/team consult` to see the current phase, member states and reasons,
recent unresolved objections with their required checks, and work assignments.
While this panel is open, a plain-text question returns a local activity summary. Include an exact member name or ID to focus the answer. Close the panel with `/team` to return to normal chat input.
The panel refreshes from the existing team event feed. Each resource view
covers up to 200 recent records. Use `layeragent team export TASK` for history.

## Local verification

```sh
python3 scripts/verify_godeye.py
```

The verifier runs formatting, warning-free Clippy, workspace tests, CLI build,
system/authentication/recovery and cooperative terminal smoke tests, three runs of the GodEye
loopback scenarios, and explicit native tests on an already delegated Linux
systemd user service. It records failures and blocked checks without installing
an unconfined fallback. No paid-provider evaluation is enabled.

Actual outcomes for the maintained source fingerprint are recorded locally in
`godeye-verification.json`. Scripted-provider success demonstrates mechanisms;
it does not establish live-model reasoning quality, finding completeness, remote
target permission or universal platform support. See the
[implementation status](10-implementation-status.md).
