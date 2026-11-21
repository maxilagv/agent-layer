//! Native qualification of resource ceilings and workspace audits.
//!
//! These run real Bubblewrap/Landlock/seccomp confinement and need the built
//! helper: `LAYERAGENT_TEST_HELPER=target/debug/layeragent cargo test -p
//! layeragent-sandbox -- --ignored`. Aggregate tests also need either a
//! delegated cgroup or a systemd user manager with memory/pids controllers.
#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::expect_used)]
use layeragent_config::{Limits, Policy};
use layeragent_sandbox::{ExecOutput, ExecRequest, NativeSandbox, Sandbox};
use std::path::Path;
use tokio_util::sync::CancellationToken;

fn sandbox() -> NativeSandbox {
    NativeSandbox::new(
        std::env::var_os("LAYERAGENT_TEST_HELPER")
            .expect("LAYERAGENT_TEST_HELPER must name the built layeragent binary")
            .into(),
    )
}

async fn run(workspace: &Path, policy: Policy, argv: &[&str]) -> anyhow::Result<ExecOutput> {
    sandbox()
        .execute(
            ExecRequest {
                argv: argv.iter().map(|a| a.to_string()).collect(),
                workspace: workspace.into(),
                policy,
                stdin: None,
            },
            CancellationToken::new(),
            None,
        )
        .await
}

fn limited(memory: u64) -> Policy {
    Policy {
        limits: Limits {
            memory_bytes: Some(memory),
            max_pids: Some(64),
            cgroup: true,
            ..Limits::default()
        },
        timeout_secs: 60,
        ..Policy::default()
    }
}

#[tokio::test]
#[ignore = "requires native Linux sandbox, LAYERAGENT_TEST_HELPER and an aggregate cgroup backend"]
async fn memory_ceiling_is_aggregate_across_child_processes() {
    let ws = tempfile::tempdir().unwrap();
    // Four children each touch 160 MiB of private memory: within RLIMIT_DATA
    // per process, but 640 MiB together against a 256 MiB policy.
    let code = r#"
import os, sys
pids = []
for _ in range(4):
    pid = os.fork()
    if pid == 0:
        b = bytearray(160 << 20)
        for i in range(0, len(b), 4096): b[i] = 1
        import time; time.sleep(2)
        os._exit(0)
    pids.append(pid)
ok = sum(1 for p in pids if os.waitpid(p, 0)[1] == 0)
print("survivors", ok)
"#;
    let out = run(
        ws.path(),
        limited(256 << 20),
        &["python3", "-I", "-c", code],
    )
    .await
    .unwrap();
    let survivors: Option<usize> = out
        .stdout
        .trim()
        .strip_prefix("survivors ")
        .and_then(|n| n.parse().ok());
    // Either the parent itself was OOM-killed or at most one child survived.
    assert!(
        survivors.is_none_or(|n| n <= 1),
        "aggregate memory exceeded the policy: {out:?}"
    );
}

#[tokio::test]
#[ignore = "requires native Linux sandbox, LAYERAGENT_TEST_HELPER and an aggregate cgroup backend"]
async fn shared_mappings_are_bounded_per_process_and_in_aggregate() {
    let ws = tempfile::tempdir().unwrap();
    // A shared anonymous mapping escapes RLIMIT_DATA; RLIMIT_AS refuses a huge
    // one outright and the aggregate ceiling stops a touched smaller one.
    let code = r#"
import mmap, sys
try:
    mmap.mmap(-1, 40 << 30)
    print("huge-mapped")
except OSError:
    print("huge-refused")
sys.stdout.flush()
m = mmap.mmap(-1, 768 << 20)
for i in range(0, len(m), 4096): m[i] = 1
print("touched")
"#;
    let out = run(
        ws.path(),
        limited(256 << 20),
        &["python3", "-I", "-c", code],
    )
    .await
    .unwrap();
    assert!(out.stdout.contains("huge-refused"), "{out:?}");
    assert!(!out.stdout.contains("touched"), "{out:?}");
}

#[tokio::test]
#[ignore = "requires native Linux sandbox and LAYERAGENT_TEST_HELPER"]
async fn core_dumps_cannot_reach_host_handlers_and_dev_shm_is_not_writable() {
    let ws = tempfile::tempdir().unwrap();
    let code = r#"
import pathlib
limits = pathlib.Path('/proc/self/limits').read_text().splitlines()
core = [l for l in limits if l.startswith('Max core file size')][0].split()
print('core', core[4], core[5])
try:
    pathlib.Path('/dev/shm/x').write_bytes(b'x'); print('shm-writable')
except OSError:
    print('shm-denied')
"#;
    let out = run(ws.path(), limited(1 << 30), &["python3", "-I", "-c", code])
        .await
        .unwrap();
    assert!(out.stdout.contains("core 1 1"), "{out:?}");
    assert!(out.stdout.contains("shm-denied"), "{out:?}");
}

#[tokio::test]
#[ignore = "requires native Linux sandbox and LAYERAGENT_TEST_HELPER"]
async fn ordinary_runtimes_work_under_the_default_ceilings() {
    let ws = tempfile::tempdir().unwrap();
    let policy = Policy::default();
    assert!(policy.limits.cgroup, "aggregate limits are on by default");
    for argv in [
        &["git", "--version"][..],
        &["git", "init", "-q", "scratch"][..],
        &[
            "python3",
            "-I",
            "-c",
            "import json, ssl, sqlite3; print('ok')",
        ][..],
    ] {
        let out = run(ws.path(), policy.clone(), argv).await.unwrap();
        assert_eq!(out.code, Some(0), "{argv:?}: {out:?}");
    }
    if Path::new("/usr/bin/node").is_file() {
        let out = run(
            ws.path(),
            policy,
            &[
                "node",
                "-e",
                "new WebAssembly.Memory({initial: 10}); console.log('ok')",
            ],
        )
        .await
        .unwrap();
        assert_eq!(out.code, Some(0), "{out:?}");
    }
}

#[tokio::test]
#[ignore = "requires native Linux sandbox and LAYERAGENT_TEST_HELPER"]
async fn a_tree_deeper_than_path_max_does_not_wedge_the_workspace() {
    let ws = tempfile::tempdir().unwrap();
    let code = r#"
import os
for _ in range(1600):
    os.mkdir('dd'); os.chdir('dd')
os.mkdir('.git')
open('.env', 'w').write('SECRET')
print('built')
"#;
    let out = run(ws.path(), limited(1 << 30), &["python3", "-I", "-c", code])
        .await
        .unwrap();
    assert!(out.stdout.contains("built"), "{out:?}");
    assert!(!ws.path().join(".layeragent-quarantine-required").exists());
    // The next execution starts, and the deep secret is not readable.
    // The deep subtree sits under a masked ancestor, so walking down stops early.
    let read = r#"
import os
try:
    for _ in range(1600): os.chdir('dd')
    print(open('.env').read())
except OSError:
    print('hidden')
"#;
    let out = run(ws.path(), limited(1 << 30), &["python3", "-I", "-c", read])
        .await
        .unwrap();
    assert!(out.stdout.contains("hidden"), "{out:?}");
    assert!(!out.stdout.contains("SECRET"), "{out:?}");
}
