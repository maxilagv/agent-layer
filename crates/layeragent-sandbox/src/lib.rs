#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]
use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use layeragent_config::Policy;
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::mpsc,
};
use tokio_util::sync::CancellationToken;
mod browser;
#[cfg(target_os = "linux")]
mod cgroup;
mod guard;
mod inner;
#[cfg(target_os = "linux")]
mod plan;
mod proxy;
mod pty;
mod seatbelt;
mod windows;
pub use browser::{BrowserInnerSpec, browser_command, browser_inner};
#[cfg(not(windows))]
pub use inner::inner;
pub use layeragent_config::Limits;
pub use proxy::{NetworkDecider, NetworkDecision, NetworkProxy, host_matches, is_public};
pub use pty::PtyManager;
#[cfg(windows)]
pub use windows::inner;

/// Configuration handed to the in-namespace helper (as one JSON argument).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct InnerSpec {
    #[serde(default)]
    pub local_ipc: bool,
    pub write_roots: Vec<PathBuf>,
    pub limits: Limits,
    /// Path of the host proxy socket inside the sandbox, when networking is enabled.
    pub proxy_socket: Option<PathBuf>,
    /// Loopback proxy port for platforms without network namespaces.
    #[serde(default)]
    pub proxy_port: Option<u16>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExecRequest {
    pub argv: Vec<String>,
    pub workspace: PathBuf,
    pub policy: Policy,
    #[serde(default)]
    pub stdin: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExecOutput {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub interrupted: bool,
    pub truncated: bool,
}
#[async_trait]
pub trait Sandbox: Send + Sync {
    async fn execute(
        &self,
        request: ExecRequest,
        cancel: CancellationToken,
        stream: Option<mpsc::Sender<String>>,
    ) -> Result<ExecOutput>;
}
#[derive(Clone)]
pub struct NativeSandbox {
    helper: PathBuf,
}
impl NativeSandbox {
    pub fn new(helper: PathBuf) -> Self {
        Self { helper }
    }
    /// A confined command for long-lived children (PTYs, MCP servers). The returned
    /// guards must outlive the child; they remove per-run temporary state when dropped.
    pub fn confined_command(&self, r: &ExecRequest) -> Result<Launch> {
        ensure!(
            !r.policy.network,
            "interactive and server processes cannot use the network proxy yet"
        );
        let mut launch = launch(&self.helper, r, None)?;
        // Terminal callers rebuild the command from its program, arguments and
        // environment, dropping pre-exec hooks: only the scope wrapper applies.
        enforce_aggregate(&mut launch, &r.policy.limits, false)?;
        apply_env(&mut launch, false);
        launch.command.kill_on_drop(true);
        Ok(launch)
    }
}

/// Interactive server with the same kernel controls as batch execution.
/// Dropping it kills the process group and releases mount/cgroup guards.
pub struct ConfinedServer {
    _group: ProcessGroup,
    child: tokio::process::Child,
    _guards: Vec<Box<dyn std::any::Any + Send>>,
}
impl ConfinedServer {
    pub fn take_io(&mut self) -> Result<(tokio::process::ChildStdout, tokio::process::ChildStdin)> {
        Ok((
            self.child
                .stdout
                .take()
                .context("server stdout unavailable")?,
            self.child
                .stdin
                .take()
                .context("server stdin unavailable")?,
        ))
    }
    pub fn take_stderr(&mut self) -> Option<tokio::process::ChildStderr> {
        self.child.stderr.take()
    }
    pub async fn close(&mut self) {
        let group = std::mem::replace(&mut self._group, ProcessGroup(None));
        drop(group);
        let _ = self.child.start_kill();
        let _ = self.child.wait().await;
    }
}
impl NativeSandbox {
    /// Offline MCP server: no host environment, no extra roots, optional
    /// project writes; requested cgroup controls are never downgraded.
    pub fn spawn_server(&self, request: &ExecRequest) -> Result<ConfinedServer> {
        self.spawn_server_inner(request, false, false)
    }
    pub fn spawn_language_server(
        &self,
        request: &ExecRequest,
        local_ipc: bool,
    ) -> Result<ConfinedServer> {
        self.spawn_server_inner(request, true, local_ipc)
    }
    fn spawn_server_inner(
        &self,
        request: &ExecRequest,
        diagnostics: bool,
        local_ipc: bool,
    ) -> Result<ConfinedServer> {
        ensure!(
            !request.policy.network,
            "stdio MCP networking is not enabled"
        );
        ensure!(!request.argv.is_empty(), "empty MCP command");
        let mut launched = if local_ipc {
            launch_private_ipc(&self.helper, request)?
        } else {
            launch(&self.helper, request, None)?
        };
        enforce_aggregate(&mut launched, &request.policy.limits, true)
            .context("MCP aggregate resource controls unavailable")?;
        apply_env(&mut launched, true);
        let c = &mut launched.command;
        c.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(if diagnostics {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .kill_on_drop(true);
        #[cfg(unix)]
        c.process_group(0);
        let child = c.spawn().context("unable to start confined MCP server")?;
        Ok(ConfinedServer {
            _group: ProcessGroup(child.id()),
            child,
            _guards: launched.guards,
        })
    }
}

/// A prepared confined process plus resources that must live as long as it does.
pub struct Launch {
    pub command: tokio::process::Command,
    pub guards: Vec<Box<dyn std::any::Any + Send>>,
    env: Vec<(String, String)>,
}

fn apply_env(launch: &mut Launch, batch: bool) {
    let c = &mut launch.command;
    c.env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("HOME", "/tmp")
        .env("LANG", "C.UTF-8");
    if batch {
        c.env("TMPDIR", "/tmp").env("PYTHONNOUSERSITE", "1");
    }
    for (key, value) in &launch.env {
        c.env(key, value);
    }
}

#[derive(Debug, Serialize)]
pub struct Diagnostic {
    pub name: String,
    pub available: bool,
    pub detail: String,
}
pub async fn doctor(limits: &Limits) -> Vec<Diagnostic> {
    let _ = limits;
    let mut out = vec![];
    #[cfg(target_os = "linux")]
    {
        out.extend(namespace_diagnostics().await);
        let limits_owned = limits.clone();
        out.push(
            tokio::task::spawn_blocking(move || aggregate_diagnostic(&limits_owned))
                .await
                .unwrap_or_else(|e| Diagnostic {
                    name: "cgroup_v2".into(),
                    available: false,
                    detail: format!("aggregate limit probe failed: {e}"),
                }),
        );
        let supported = landlock::ABI::V3 as i32;
        out.push(Diagnostic {
            name: "landlock".into(),
            available: std::fs::read_to_string("/sys/kernel/security/lsm")
                .is_ok_and(|s| s.contains("landlock")),
            detail: format!(
                "Landlock ABI {supported} required; effective enforcement checked in each child"
            ),
        });
    }
    #[cfg(target_os = "macos")]
    out.push(Diagnostic {
        name: "seatbelt".into(),
        available: false,
        detail: "Disabled: Seatbelt confinement has not been certified on a native macOS host"
            .into(),
    });
    #[cfg(windows)]
    out.push(Diagnostic {
        name: "windows_isolation".into(),
        available: false,
        detail: "Disabled: unrestricted reads and incomplete network isolation; no production opt-in is accepted".into(),
    });
    for (name, path) in [("python3", "/usr/bin/python3"), ("node", "/usr/bin/node")] {
        out.push(Diagnostic {
            name: name.into(),
            available: Path::new(path).is_file(),
            detail: path.into(),
        });
    }
    out
}

/// Reports how (and whether) one ceiling covers every process of a workload.
/// `memory_bytes`/`max_pids` rlimits are per process; only a cgroup bounds the sum.
#[cfg(target_os = "linux")]
fn aggregate_diagnostic(limits: &Limits) -> Diagnostic {
    let direct = match cgroup::probe(limits) {
        Ok(controllers) if controllers.is_empty() => Err(
            "delegated, but no controllers are enabled for child groups (enable memory, pids and cpu in cgroup.subtree_control; systemd Delegate=yes)".to_string(),
        ),
        Ok(controllers) => Ok(controllers.join(" ")),
        Err(e) => Err(format!("{e:#}")),
    };
    let (available, detail) = match (direct, scope::verify(limits)) {
        (Ok(controllers), _) => (
            true,
            format!("delegated cgroup; child controllers: {controllers}"),
        ),
        (Err(_), Ok(summary)) => (
            true,
            format!(
                "transient systemd user scopes enforce {summary} for terminals and tools; delegated cgroup not configured"
            ),
        ),
        (Err(direct), Err(scope)) => (
            false,
            format!(
                "no aggregate limit: delegated cgroup: {direct}; systemd user scope: {scope:#}"
            ),
        ),
    };
    if !limits.cgroup {
        return Diagnostic {
            name: "cgroup_v2".into(),
            available: false,
            detail: format!(
                "DISABLED by policy.limits.cgroup = false: memory_bytes and max_pids bind each process separately, so a workload can exhaust host memory and processes with many children; set cgroup = true ({detail})"
            ),
        };
    }
    Diagnostic {
        name: "cgroup_v2".into(),
        available,
        detail: if available {
            detail
        } else {
            format!("{detail}; every confined execution is refused until one is available")
        },
    }
}

/// Places every process of the workload under one aggregate memory/pids/CPU
/// ceiling: a delegated cgroup v2 leaf when this service owns one, otherwise a
/// transient systemd user scope. With `policy.limits.cgroup = true` (the
/// default) and neither available, the launch is refused; there is no silent
/// per-process-only fallback.
#[cfg(target_os = "linux")]
fn enforce_aggregate(launch: &mut Launch, limits: &Limits, pre_exec: bool) -> Result<()> {
    if !limits.cgroup {
        return Ok(());
    }
    let direct = if pre_exec {
        match cgroup::Cgroup::create(limits) {
            Ok(group) => {
                group.attach_before_exec(&mut launch.command)?;
                launch.guards.push(Box::new(group));
                return Ok(());
            }
            Err(e) => format!("{e:#}"),
        }
    } else {
        "not usable for terminal sessions".to_string()
    };
    scope::wrap(launch, limits).map_err(|scope| {
        anyhow::anyhow!(
            "aggregate resource limits are required (policy.limits.cgroup = true) but unavailable. Delegated cgroup: {direct}. Systemd user scope: {scope:#}. Run `layeragent doctor`; setting policy.limits.cgroup = false accepts per-process limits only, which cannot stop a workload from exhausting host memory"
        )
    })
}
#[cfg(not(target_os = "linux"))]
fn enforce_aggregate(_launch: &mut Launch, limits: &Limits, _pre_exec: bool) -> Result<()> {
    ensure!(
        !limits.cgroup,
        "aggregate cgroup limits require a qualified Linux host"
    );
    Ok(())
}

/// Transient systemd user scopes: the aggregate ceiling when this process has
/// no delegated cgroup (an interactive CLI, a desktop session). `systemd-run
/// --scope` moves itself into the new scope and then executes Bubblewrap, so
/// the process identity, process group and descriptors stay the same.
#[cfg(target_os = "linux")]
mod scope {
    use super::{Launch, Limits};
    use anyhow::{Context, Result, ensure};
    use std::{
        collections::BTreeSet,
        ffi::OsString,
        path::{Path, PathBuf},
        process::{Command, Stdio},
        sync::Mutex,
    };

    const SYSTEMD_RUN: &str = "/usr/bin/systemd-run";
    const SYSTEMCTL: &str = "/usr/bin/systemctl";
    const BWRAP: &str = "/usr/bin/bwrap";
    /// Manager variables that systemd-run passes on and the workload must not see.
    const MANAGER_ENV: [&str; 6] = [
        "XDG_RUNTIME_DIR",
        "INVOCATION_ID",
        "SYSTEMD_EXEC_PID",
        "JOURNAL_STREAM",
        "MANAGERPID",
        "DBUS_SESSION_BUS_ADDRESS",
    ];
    /// Property sets whose enforcement was read back from a probe scope.
    static VERIFIED: Mutex<BTreeSet<Vec<String>>> = Mutex::new(BTreeSet::new());

    pub(crate) fn properties(limits: &Limits) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(bytes) = limits.memory_bytes {
            out.push(format!("MemoryMax={bytes}"));
            out.push("MemorySwapMax=0".into());
        }
        if let Some(n) = limits.max_pids {
            out.push(format!("TasksMax={n}"));
        }
        if let Some(percent) = limits.cpu_percent {
            out.push(format!("CPUQuota={percent}%"));
        }
        out
    }

    /// The user manager's runtime directory; it must belong to this user alone.
    fn runtime_dir() -> Result<PathBuf> {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no preconditions.
        let uid = unsafe { libc::geteuid() };
        let dir = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| PathBuf::from(format!("/run/user/{uid}")));
        let metadata = std::fs::metadata(&dir)
            .with_context(|| format!("no user runtime directory at {}", dir.display()))?;
        ensure!(
            metadata.is_dir() && metadata.uid() == uid && metadata.mode() & 0o077 == 0,
            "user runtime directory {} is not private to this user",
            dir.display()
        );
        Ok(dir)
    }

    fn arguments(unit: &str, properties: &[String]) -> Vec<OsString> {
        let mut args: Vec<OsString> = [
            "--user",
            "--scope",
            "--quiet",
            "--collect",
            "--description=LayerAgent confined workload",
        ]
        .map(OsString::from)
        .into();
        args.push(format!("--unit={unit}").into());
        for property in properties {
            args.push("--property".into());
            args.push(property.into());
        }
        args.push("--".into());
        args
    }

    fn unit_name() -> String {
        format!(
            "layeragent-{}.scope",
            layeragent_protocol::new_id().replace('-', "")
        )
    }

    /// Reads one probe scope's cgroup files back, so a manager without the
    /// memory/pids/cpu controllers (where these properties are silently inert)
    /// is never mistaken for enforcement.
    pub(crate) fn verify(limits: &Limits) -> Result<String> {
        ensure!(
            Path::new(SYSTEMD_RUN).is_file(),
            "{SYSTEMD_RUN} is not installed"
        );
        let runtime = runtime_dir()?;
        let properties = properties(limits);
        const SCRIPT: &str = r#"g=$(sed -n 's/^0:://p' /proc/self/cgroup); d="/sys/fs/cgroup$g"
for f in memory.max memory.swap.max pids.max cpu.max; do
  if [ -r "$d/$f" ]; then cat "$d/$f"; else echo absent; fi
done"#;
        let output = Command::new(SYSTEMD_RUN)
            .args(arguments(&unit_name(), &properties))
            .args(["/bin/sh", "-c", SCRIPT])
            .env_clear()
            .env("XDG_RUNTIME_DIR", &runtime)
            .env("PATH", "/usr/bin:/bin")
            .stdin(Stdio::null())
            .output()
            .context("cannot run systemd-run")?;
        ensure!(
            output.status.success(),
            "transient user scope refused: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        let text = String::from_utf8_lossy(&output.stdout);
        let values: Vec<&str> = text.lines().map(str::trim).collect();
        ensure!(values.len() == 4, "unexpected scope probe output");
        check(limits, &values)
    }

    fn check(limits: &Limits, values: &[&str]) -> Result<String> {
        let mut enforced = Vec::new();
        if let Some(bytes) = limits.memory_bytes {
            let read: u64 = values[0]
                .parse()
                .ok()
                .context("memory controller is not enabled for the systemd user manager")?;
            // The kernel rounds the limit down to whole pages.
            ensure!(
                read <= bytes && read > bytes.saturating_sub(1 << 16),
                "scope memory.max is {read}, expected {bytes}"
            );
            ensure!(
                matches!(values[1], "0" | "absent"),
                "scope memory.swap.max is {}, expected 0",
                values[1]
            );
            enforced.push(format!("MemoryMax={read}"));
        }
        if let Some(n) = limits.max_pids {
            ensure!(
                values[2] == n.to_string(),
                "pids controller is not enabled for the systemd user manager (pids.max {})",
                values[2]
            );
            enforced.push(format!("TasksMax={n}"));
        }
        if let Some(percent) = limits.cpu_percent {
            ensure!(
                !matches!(values[3], "absent") && !values[3].starts_with("max"),
                "cpu controller is not enabled for the systemd user manager"
            );
            enforced.push(format!("CPUQuota={percent}%"));
        }
        Ok(if enforced.is_empty() {
            "no aggregate properties (none configured)".into()
        } else {
            enforced.join(" ")
        })
    }

    fn verified(limits: &Limits) -> Result<()> {
        let properties = properties(limits);
        if VERIFIED
            .lock()
            .map(|set| set.contains(&properties))
            .unwrap_or(false)
        {
            return Ok(());
        }
        verify(limits)?;
        if let Ok(mut set) = VERIFIED.lock() {
            set.insert(properties);
        }
        Ok(())
    }

    /// Kills whatever is still in the scope when the execution ends.
    struct ScopeGuard {
        unit: String,
        runtime: PathBuf,
    }
    impl Drop for ScopeGuard {
        fn drop(&mut self) {
            let _ = Command::new(SYSTEMCTL)
                .args(["--user", "kill", "--signal=SIGKILL", "--", &self.unit])
                .env_clear()
                .env("XDG_RUNTIME_DIR", &self.runtime)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }

    /// Rewrites a Bubblewrap launch as `systemd-run --scope ... -- bwrap ...`.
    pub(crate) fn wrap(launch: &mut Launch, limits: &Limits) -> Result<()> {
        verified(limits)?;
        let runtime = runtime_dir()?;
        let unit = unit_name();
        let original = launch.command.as_std();
        ensure!(
            original.get_program() == BWRAP,
            "only Bubblewrap launches can be scoped"
        );
        let mut args = arguments(&unit, &properties(limits));
        args.push(BWRAP.into());
        for name in MANAGER_ENV {
            args.extend(["--unsetenv".into(), name.into()]);
        }
        args.extend(original.get_args().map(OsString::from));
        let mut command = tokio::process::Command::new(SYSTEMD_RUN);
        command.args(args);
        launch.command = command;
        launch.env.push((
            "XDG_RUNTIME_DIR".into(),
            runtime.to_string_lossy().into_owned(),
        ));
        launch.guards.push(Box::new(ScopeGuard { unit, runtime }));
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn scope_properties_cover_memory_swap_pids_and_cpu() {
            let limits = Limits {
                memory_bytes: Some(1 << 30),
                max_pids: Some(64),
                cpu_percent: Some(50),
                cgroup: true,
                ..Limits::default()
            };
            assert_eq!(
                properties(&limits),
                [
                    "MemoryMax=1073741824",
                    "MemorySwapMax=0",
                    "TasksMax=64",
                    "CPUQuota=50%"
                ]
            );
            let args = arguments("layeragent-x.scope", &properties(&limits));
            assert_eq!(args.last().unwrap(), "--");
            assert!(args.iter().any(|a| a == "--scope"));
        }

        #[test]
        fn inert_scope_properties_are_never_reported_as_enforced() {
            let limits = Limits {
                memory_bytes: Some(1 << 30),
                max_pids: Some(64),
                cpu_percent: Some(50),
                ..Limits::default()
            };
            assert!(check(&limits, &["1073741824", "0", "64", "50000 100000"]).is_ok());
            // Controllers missing from the user manager: properties are silently inert.
            assert!(check(&limits, &["absent", "absent", "64", "50000 100000"]).is_err());
            assert!(check(&limits, &["max", "0", "64", "50000 100000"]).is_err());
            assert!(check(&limits, &["1073741824", "max", "64", "50000 100000"]).is_err());
            assert!(check(&limits, &["1073741824", "0", "max", "50000 100000"]).is_err());
            assert!(check(&limits, &["1073741824", "0", "64", "max 100000"]).is_err());
            assert!(check(&limits, &["2147483648", "0", "64", "50000 100000"]).is_err());
        }

        #[test]
        fn wrapped_launch_runs_bubblewrap_inside_the_scope_without_manager_variables() {
            if verify(&Limits::default()).is_err() {
                eprintln!("skipped: no systemd user manager with memory/pids controllers");
                return;
            }
            let mut launch = Launch {
                command: tokio::process::Command::new(BWRAP),
                guards: vec![],
                env: vec![],
            };
            launch
                .command
                .args(["--ro-bind", "/", "/", "--", "/bin/true"]);
            wrap(&mut launch, &Limits::default()).unwrap();
            let std = launch.command.as_std();
            assert_eq!(std.get_program(), SYSTEMD_RUN);
            let args: Vec<_> = std
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            let bwrap = args.iter().position(|a| a == BWRAP).unwrap();
            assert_eq!(args[bwrap - 1], "--");
            assert!(
                args[bwrap..]
                    .windows(2)
                    .any(|w| w == ["--unsetenv", "XDG_RUNTIME_DIR"])
            );
            assert!(args[..bwrap].iter().any(|a| a == "MemoryMax=4294967296"));
            assert_eq!(launch.env[0].0, "XDG_RUNTIME_DIR");
            assert_eq!(launch.guards.len(), 1);
        }
    }
}

#[cfg(target_os = "linux")]
fn launch(helper: &Path, r: &ExecRequest, proxy: Option<&NetworkProxy>) -> Result<Launch> {
    let plan = plan::plan(
        helper,
        &r.workspace,
        &r.policy,
        &r.argv,
        proxy.map(NetworkProxy::socket),
    )?;
    let mut command = tokio::process::Command::new("/usr/bin/bwrap");
    command.args(plan.args);
    Ok(Launch {
        command,
        guards: vec![
            Box::new(plan.runtime_files),
            Box::new(guard::MetadataAudit::capture(&r.workspace, &r.policy)?),
        ],
        env: vec![],
    })
}
#[cfg(any(target_os = "macos", windows))]
fn launch(_helper: &Path, _r: &ExecRequest, _proxy: Option<&NetworkProxy>) -> Result<Launch> {
    bail!(
        "native execution is disabled on this platform until filesystem, network and descendant confinement are certified on a real host"
    )
}
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn launch(_helper: &Path, _r: &ExecRequest, _proxy: Option<&NetworkProxy>) -> Result<Launch> {
    bail!("native isolation is unavailable on this platform")
}

#[cfg(target_os = "linux")]
fn launch_private_ipc(helper: &Path, request: &ExecRequest) -> Result<Launch> {
    ensure!(
        !request.policy.network && !request.policy.write && request.policy.write_roots.is_empty(),
        "local IPC requires a read-only offline request"
    );
    let (plan, snapshot) = plan::private_ipc_plan(helper, request)?;
    let mut command = tokio::process::Command::new("/usr/bin/bwrap");
    command.args(plan.args);
    Ok(Launch {
        command,
        guards: vec![Box::new(snapshot), Box::new(plan.runtime_files)],
        env: vec![],
    })
}
#[cfg(not(target_os = "linux"))]
fn launch_private_ipc(_helper: &Path, _request: &ExecRequest) -> Result<Launch> {
    bail!("private IPC requires a qualified Linux host")
}

#[cfg(target_os = "linux")]
fn launch_git(
    helper: &Path,
    request: &ExecRequest,
    metadata: &Path,
    config: &Path,
) -> Result<Launch> {
    let plan = plan::git_plan(helper, request, metadata, config)?;
    let mut command = tokio::process::Command::new("/usr/bin/bwrap");
    command.args(plan.args);
    Ok(Launch {
        command,
        guards: vec![Box::new(plan.runtime_files)],
        env: vec![],
    })
}
#[cfg(not(target_os = "linux"))]
fn launch_git(
    _helper: &Path,
    _request: &ExecRequest,
    _metadata: &Path,
    _config: &Path,
) -> Result<Launch> {
    bail!("Git broker requires qualified Linux confinement")
}

#[async_trait]
impl Sandbox for NativeSandbox {
    async fn execute(
        &self,
        r: ExecRequest,
        cancel: CancellationToken,
        stream: Option<mpsc::Sender<String>>,
    ) -> Result<ExecOutput> {
        self.execute_scoped(r, cancel, stream, None).await
    }
}
impl NativeSandbox {
    /// Internal broker capability, never deserialized from model/tool requests.
    pub async fn execute_git(
        &self,
        r: ExecRequest,
        metadata: &Path,
        config: &Path,
        cancel: CancellationToken,
    ) -> Result<ExecOutput> {
        ensure!(!r.policy.network, "Git broker must be offline");
        self.execute_scoped(r, cancel, None, Some((metadata, config)))
            .await
    }
    async fn execute_scoped(
        &self,
        r: ExecRequest,
        cancel: CancellationToken,
        stream: Option<mpsc::Sender<String>>,
        git: Option<(&Path, &Path)>,
    ) -> Result<ExecOutput> {
        ensure!(!r.argv.is_empty(), "empty command");
        ensure!(!cancel.is_cancelled(), "execution cancelled");
        // The proxy lives exactly as long as this execution.
        let proxy = if !r.policy.network {
            None
        } else if cfg!(target_os = "macos") {
            Some(NetworkProxy::start_tcp(r.policy.allow_domains.clone(), None).await?)
        } else {
            #[cfg(unix)]
            {
                Some(NetworkProxy::start(r.policy.allow_domains.clone(), None).await?)
            }
            #[cfg(not(unix))]
            bail!("tool networking is not available on this platform")
        };
        let mut launched = if let Some((metadata, config)) = git {
            launch_git(&self.helper, &r, metadata, config)?
        } else {
            launch(&self.helper, &r, proxy.as_ref())?
        };
        enforce_aggregate(&mut launched, &r.policy.limits, true)?;
        apply_env(&mut launched, true);
        let _launch_guards = launched.guards;
        let mut c = launched.command;
        c.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        c.process_group(0);
        let mut child = c.spawn().context("unable to start confined process")?;
        let pid = child.id();
        let process_group = ProcessGroup(pid);
        let limit = r.policy.max_output_bytes;
        let stdin = child.stdin.take();
        let input = r.stdin;
        let input_task = tokio::spawn(async move {
            if let Some(mut stdin) = stdin
                && let Some(data) = input
            {
                let _ = stdin.write_all(data.as_bytes()).await;
            }
        });
        let stdout = child.stdout.take().context("missing stdout")?;
        let stderr = child.stderr.take().context("missing stderr")?;
        let exceeded = CancellationToken::new();
        let remaining = Arc::new(AtomicUsize::new(limit));
        let out_task = tokio::spawn(capture(
            stdout,
            remaining.clone(),
            stream.clone(),
            exceeded.clone(),
        ));
        let err_task = tokio::spawn(capture(stderr, remaining, stream, exceeded.clone()));
        let mut interrupted = false;
        let status = tokio::select! {
            res=child.wait()=>res?,
            _=cancel.cancelled()=>{interrupted=true;terminate(&mut child,pid).await?},
            _=exceeded.cancelled()=>{interrupted=true;terminate(&mut child,pid).await?},
            _=tokio::time::sleep(Duration::from_secs(r.policy.timeout_secs))=>{interrupted=true;terminate(&mut child,pid).await?},
        };
        // Kill descendants even if the leader exited normally while a child still
        // holds stdin/stdout. Aborting this future also triggers the same cleanup.
        drop(process_group);
        input_task.abort();
        let _ = input_task.await;
        let (stdout, truncated_out) = out_task.await??;
        let (stderr, truncated_err) = err_task.await??;
        if status.code() == Some(1)
            && (stderr.starts_with("bwrap:") || stderr.contains("sandbox enforcement failed"))
        {
            bail!("sandbox unavailable: {}", stderr.trim());
        }
        #[cfg(target_os = "linux")]
        for guard in &_launch_guards {
            if let Some(audit) = guard.downcast_ref::<guard::MetadataAudit>() {
                audit.finish()?;
            }
        }
        Ok(ExecOutput {
            code: status.code(),
            stdout,
            stderr,
            interrupted,
            truncated: truncated_out || truncated_err,
        })
    }
}
async fn capture<R: tokio::io::AsyncRead + Unpin>(
    mut reader: R,
    remaining: Arc<AtomicUsize>,
    stream: Option<mpsc::Sender<String>>,
    exceeded: CancellationToken,
) -> Result<(String, bool)> {
    let mut data = Vec::new();
    let mut buf = [0u8; 8192];
    let mut truncated = false;
    loop {
        let n = reader.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        let previous = remaining
            .try_update(Ordering::AcqRel, Ordering::Acquire, |left| {
                Some(left.saturating_sub(n))
            })
            .unwrap_or(0);
        let keep = n.min(previous);
        if keep > 0
            && let Some(s) = &stream
        {
            let _ = s.try_send(String::from_utf8_lossy(&buf[..keep]).into_owned());
        }
        data.extend_from_slice(&buf[..keep]);
        if keep < n {
            truncated = true;
            exceeded.cancel();
        }
    }
    Ok((String::from_utf8_lossy(&data).into_owned(), truncated))
}
/// RAII cleanup also runs when a caller drops/cancels the execution future.
#[cfg_attr(not(unix), allow(dead_code))]
struct ProcessGroup(Option<u32>);
impl Drop for ProcessGroup {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.0 {
            // SAFETY: process group belongs to the child started by this execution.
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
        }
    }
}

async fn terminate(
    child: &mut tokio::process::Child,
    #[cfg_attr(not(unix), allow(unused_variables))] pid: Option<u32>,
) -> Result<std::process::ExitStatus> {
    #[cfg(unix)]
    if let Some(pid) = pid {
        unsafe {
            libc::kill(-(pid as i32), libc::SIGINT);
        }
    }
    if let Ok(status) = tokio::time::timeout(Duration::from_millis(1500), child.wait()).await {
        return Ok(status?);
    }
    #[cfg(unix)]
    if let Some(pid) = pid {
        unsafe {
            libc::kill(-(pid as i32), libc::SIGTERM);
        }
    }
    if let Ok(status) = tokio::time::timeout(Duration::from_millis(1500), child.wait()).await {
        return Ok(status?);
    }
    #[cfg(unix)]
    if let Some(pid) = pid {
        unsafe {
            libc::kill(-(pid as i32), libc::SIGKILL);
        }
    }
    child.start_kill()?;
    Ok(child.wait().await?)
}

/// Probes namespace creation step by step so a failure names the missing capability.
#[cfg(target_os = "linux")]
async fn namespace_diagnostics() -> Vec<Diagnostic> {
    let steps: [(&str, &[&str]); 4] = [
        ("user_namespace", &["--unshare-user"]),
        ("pid_namespace", &["--unshare-user", "--unshare-pid"]),
        ("net_namespace", &["--unshare-user", "--unshare-net"]),
        ("all_namespaces", &["--unshare-all"]),
    ];
    let mut out = Vec::new();
    for (name, flags) in steps {
        let result = tokio::process::Command::new("/usr/bin/bwrap")
            .args(flags)
            .args([
                "--ro-bind",
                "/",
                "/",
                "--die-with-parent",
                "--",
                "/bin/true",
            ])
            .env_clear()
            .output()
            .await;
        out.push(match result {
            Ok(x) if x.status.success() => Diagnostic {
                name: name.into(),
                available: true,
                detail: "verified".into(),
            },
            Ok(x) => Diagnostic {
                name: name.into(),
                available: false,
                detail: format!(
                    "{} {}",
                    String::from_utf8_lossy(&x.stderr).trim(),
                    apparmor_hint()
                ),
            },
            Err(e) => Diagnostic {
                name: name.into(),
                available: false,
                detail: e.to_string(),
            },
        });
    }
    out
}

#[cfg(target_os = "linux")]
fn apparmor_hint() -> String {
    let restricted =
        std::fs::read_to_string("/proc/sys/kernel/apparmor_restrict_unprivileged_userns")
            .is_ok_and(|v| v.trim() == "1");
    if restricted {
        "Host AppArmor restricts unprivileged user namespaces for unprofiled programs; install deploy/apparmor/layeragent-bwrap (see docs) rather than disabling the protection.".into()
    } else {
        "Check kernel.unprivileged_userns_clone and user.max_user_namespaces.".into()
    }
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;
    #[tokio::test]
    async fn output_limit_also_caps_streaming_and_cancels_the_workload() {
        let (reader, mut writer) = tokio::io::duplex(32);
        let (tx, mut rx) = mpsc::channel(8);
        let exceeded = CancellationToken::new();
        tokio::spawn(async move {
            writer.write_all(b"0123456789").await.unwrap();
        });
        let (text, truncated) = capture(
            reader,
            Arc::new(AtomicUsize::new(5)),
            Some(tx),
            exceeded.clone(),
        )
        .await
        .unwrap();
        assert_eq!(text, "01234");
        assert!(truncated && exceeded.is_cancelled());
        assert_eq!(rx.recv().await.as_deref(), Some("01234"));
        assert!(rx.recv().await.is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn forced_termination_kills_descendants_that_ignore_signals() {
        let mut command = tokio::process::Command::new("/bin/sh");
        command
            .args(["-c", "trap '' INT TERM; sleep 60 & wait"])
            .process_group(0)
            .kill_on_drop(true);
        let mut child = command.spawn().unwrap();
        let pid = child.id();
        let cleanup = ProcessGroup(pid);
        tokio::time::sleep(Duration::from_millis(50)).await;
        let status = tokio::time::timeout(Duration::from_secs(5), terminate(&mut child, pid))
            .await
            .unwrap()
            .unwrap();
        assert!(!status.success());
        drop(cleanup);
        // The process table is inspected through /proc, which only Linux has.
        #[cfg(target_os = "linux")]
        if let Some(pid) = pid {
            // The group can briefly contain a zombie awaiting the host's reaper;
            // no live child may remain after escalation.
            let table = std::fs::read_dir("/proc").unwrap();
            for entry in table.flatten() {
                let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
                    continue;
                };
                let Some((_, fields)) = stat.rsplit_once(") ") else {
                    continue;
                };
                let fields: Vec<_> = fields.split_whitespace().collect();
                if fields.get(2).is_some_and(|p| *p == pid.to_string()) {
                    assert_eq!(fields[0], "Z", "live descendant: {stat}");
                }
            }
        }
    }
}
