# 11 · Configuration and operations

Configuration merges defaults, `HOME/config.toml`, then `HOME/profiles/NAME.toml`. Choose a profile with `--profile NAME`. Invalid reloads retain the last valid snapshot. Changes to execution authority cancel work and pending approvals.

```bash
layeragent config validate
layeragent config explain
layeragent config schema
layeragent models
layeragent doctor --json
```

`layeragent profile` edits the `[operator]` table and leaves the rest of the file as it is.

Use [examples/config.toml](../examples/config.toml) as an annotated reference. Keep runtime home outside workspaces and credential values outside the configuration file.

## Useful policy controls

| Setting | Meaning |
| --- | --- |
| `policy.shell` / `write` | Enable shell and workspace writes |
| `policy.allowed_tools` | Optional tool allowlist |
| `policy.approval_tools` | Additional tools requiring approval |
| `policy.read_roots` / `write_roots` | Additional absolute scoped roots |
| `policy.protected_paths` | Metadata paths kept protected |
| `policy.network` + `allow_domains` | Confined shell network policy |
| `policy.limits` | Resource ceilings; aggregate limits (`cgroup = true`) are the default and fail closed |
| `privacy.local_models_only` | Forbid remote model endpoints |
| `privacy.allowed_providers` | Restrict eligible providers and fallbacks |
| `models.NAME.team_access` | What the model may do in a cooperative team: `write` (default), `read` or `none` |
| `models.NAME.notes` | One line on the model's strengths, shown to team members choosing a model |
| `models.NAME.prompt_cache` | Mark the reusable request prefix for Anthropic's prompt cache |
| `operator.technical` | `none`, `some` or `expert`: fits what the agent builds and how it explains it |
| `operator.language` / `publish` / `notes` | Answer language, where results get published, anything else in one line |
| `operator.default_budget_usd` | Budget of tasks that set none (applied only to priced models) |
| `models.NAME.cache_read_per_million` / `cache_write_per_million` | Prices of cached input; the input price when unset |
| `browser.enabled` / `allow_domains` | Separate browser network policy |

Default process ceilings include 120 CPU seconds, a 256 MiB individual-file limit and 256 open files. Workloads also get an address-space backstop of `max(4 × memory_bytes, 16 GiB)`; JVMs on large hosts may need `-Xmx`. The managed browser is exempt from the address-space backstop because Chromium reserves very large virtual ranges.

`policy.limits.cgroup` defaults to `true` and means an aggregate memory, swap, process and CPU ceiling for each workload, including interactive terminals. LayerAgent uses a delegated cgroup v2 leaf when one is available, otherwise a transient systemd user scope whose limits are read back before they are trusted. When neither can be established, execution is refused. `cgroup = false` is an explicit opt-out to per-process limits only; `doctor` shows it as a warning. Configuration files that already contain `cgroup = false` keep the per-process behavior until edited.

`doctor` validates the selected configuration and reports `required` for each JSON check. Namespaces, Landlock and Python are required. Node is optional; an aggregate limit backend is required while `policy.limits.cgroup = true`. An unavailable optional check prints `WARN` and does not block the command. Effective enforcement is checked again during execution.

For full native qualification, install the scoped AppArmor profiles when needed, authenticate with `sudo -v` in your terminal and run `python3 tests/verify.py --native`. The runner creates a transient delegated systemd service for the tests; it requires systemd 254+ and does not install a persistent daemon. A successful run qualifies that host and source snapshot, not every Linux distribution.

## HTTP service

Set a strong owner token in the referenced environment variable, then:

```bash
layeragent serve
```

The default listener is loopback. For remote access, use TLS termination, correctly forwarded host/origin information, a private service environment and scoped delegated tokens. Review `deploy/layeragent.service` before installing it as a user service. Do not expose owner MCP to callers who should have only delegated workspace access.

## Encrypted remote bridge

The optional remote coordinator and project runners use separate mTLS identities and signed/encrypted jobs. Their JSON configuration, grants, pairing, rotation and recovery are documented in [remote execution and MCP trust](14-remote-execution-and-mcp-trust.md). The coordinator directly terminates mTLS; its identities are not forwarded-header or owner-gateway bearer credentials.

`python3 tests/verify.py --native-user` selects the same native checks through an already delegated systemd user manager. It does not install policy or weaken unavailable checks.

## Troubleshooting

| Symptom | Check |
| --- | --- |
| Namespace/loopback permission denied | `doctor`, host kernel and AppArmor profile |
| HTTP 401 | Owner/delegated token reference and actual environment |
| HTTP 403 | Owner-only operation, Origin mismatch or read-only identity |
| HTTP 429/503 | Rate, connection or job admission limits |
| Approval expired | Configuration change, timeout or changed browser target |
| Memory degraded | Embedding build, ONNX Runtime and model cache |
| Backup busy | Stop every profile using the home before taking a snapshot |
| Unknown operation/delivery | Reconcile the external effect before repeating |

Never resolve a failed security preflight by enabling an unconfined fallback.
