#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::expect_used)]
use anyhow::Result;
use layeragent_sandbox::{ExecRequest, NativeSandbox, Sandbox};
use tokio_util::sync::CancellationToken;

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires working Bubblewrap namespaces and Landlock ABI 3; run explicitly on a supported host"]
async fn kernel_confinement_denies_secrets_metadata_and_host_writes() -> Result<()> {
    let root = tempfile::tempdir()?;
    std::fs::write(root.path().join(".env"), "SHOULD_NOT_BE_VISIBLE")?;
    std::fs::create_dir(root.path().join(".git"))?;
    std::fs::write(root.path().join(".git/config"), "original")?;
    let code = r#"import pathlib, json
checks = {}
try:
    checks['secret_hidden'] = pathlib.Path('.env').read_text() == ''
except (PermissionError, FileNotFoundError):
    checks['secret_hidden'] = True
for key, path in [('metadata_readonly', '.git/config'), ('host_readonly', '/usr/layeragent-forbidden')]:
    try:
        pathlib.Path(path).write_text('forbidden')
        checks[key] = False
    except OSError:
        checks[key] = True
pathlib.Path('allowed.txt').write_text('workspace edit')
print(json.dumps(checks))
"#;
    let sandbox = NativeSandbox::new(env!("CARGO_BIN_EXE_layeragent").into());
    let output = sandbox
        .execute(
            ExecRequest {
                argv: vec!["python3".into(), "-I".into(), "-c".into(), code.into()],
                workspace: root.path().into(),
                policy: Default::default(),
                stdin: None,
            },
            CancellationToken::new(),
            None,
        )
        .await?;
    assert_eq!(output.code, Some(0), "{}", output.stderr);
    let checks: serde_json::Value = serde_json::from_str(&output.stdout)?;
    assert!(
        checks
            .as_object()
            .is_some_and(|m| m.values().all(|v| v == true))
    );
    assert_eq!(
        std::fs::read_to_string(root.path().join(".env"))?,
        "SHOULD_NOT_BE_VISIBLE"
    );
    assert_eq!(
        std::fs::read_to_string(root.path().join(".git/config"))?,
        "original"
    );
    assert_eq!(
        std::fs::read_to_string(root.path().join("allowed.txt"))?,
        "workspace edit"
    );
    Ok(())
}

/// Runs the helper stage directly. Landlock, seccomp and rlimits need no namespaces,
/// so this exercises real kernel enforcement even where Bubblewrap is unavailable.
fn helper(spec: serde_json::Value, script: &str) -> std::process::Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_layeragent"))
        .args([
            "__sandbox_inner",
            &spec.to_string(),
            "--",
            "python3",
            "-I",
            "-c",
            script,
        ])
        .output()
        .expect("helper starts")
}

fn spec(write_root: &std::path::Path, proxy: Option<&std::path::Path>) -> serde_json::Value {
    serde_json::json!({
        "write_roots": [write_root],
        "limits": {"file_size_bytes": 1000, "max_pids": null, "memory_bytes": null,
                   "cpu_secs": null, "open_files": null, "cgroup": false, "cpu_percent": null},
        "proxy_socket": proxy,
    })
}

#[test]
fn helper_stage_enforces_landlock_rlimits_and_socket_filter() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir_in(std::env::var("HOME").unwrap_or("/var/tmp".into())).unwrap();
    let script = format!(
        r#"import json, socket
r = {{}}
def attempt(name, fn):
    try:
        fn(); r[name] = True
    except OSError:
        r[name] = False
attempt('write_root', lambda: open('{root}/a.txt', 'w').write('x'))
attempt('write_outside', lambda: open('{outside}/b.txt', 'w').write('x'))
attempt('fsize', lambda: open('{root}/big.txt', 'w').write('x' * 100000))
attempt('unix_socket', lambda: socket.socket(socket.AF_UNIX))
attempt('raw_socket', lambda: socket.socket(socket.AF_INET, socket.SOCK_RAW))
print(json.dumps(r))"#,
        root = root.path().display(),
        outside = outside.path().display()
    );
    let out = helper(spec(root.path(), None), &script);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let r: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(r["write_root"], true);
    assert_eq!(
        r["write_outside"], false,
        "landlock must deny writes outside roots"
    );
    assert_eq!(r["fsize"], false, "RLIMIT_FSIZE must apply");
    assert_eq!(r["unix_socket"], false);
    assert_eq!(r["raw_socket"], false);
    assert!(!outside.path().join("b.txt").exists());
}

#[tokio::test]
async fn helper_bridges_loopback_to_the_confined_proxy() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = upstream.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = upstream.accept().await {
            tokio::spawn(async move {
                let mut b = [0u8; 1024];
                let n = s.read(&mut b).await.unwrap_or(0);
                let body = String::from_utf8_lossy(&b[..n]).into_owned();
                let reply = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK"
                    .to_string();
                let _ = s.write_all(reply.as_bytes()).await;
                assert!(body.starts_with("GET /hello HTTP/1.1"), "{body}");
            });
        }
    });
    let proxy = layeragent_sandbox::NetworkProxy::start_with(vec!["127.0.0.1".into()], None, true)
        .await
        .unwrap();
    let root = tempfile::tempdir().unwrap();
    let sock = proxy.socket().to_path_buf();
    let spec = spec(root.path(), Some(&sock));
    let script = format!(
        "import urllib.request; print(urllib.request.urlopen('http://127.0.0.1:{port}/hello', timeout=5).read().decode())"
    );
    let out = tokio::task::spawn_blocking(move || helper(spec, &script))
        .await
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "OK",
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        proxy
            .decisions()
            .iter()
            .any(|d| d.allowed && d.port == port)
    );
}

fn request(argv: &[&str], policy: layeragent_config::Policy, dir: &std::path::Path) -> ExecRequest {
    ExecRequest {
        argv: argv.iter().map(|s| s.to_string()).collect(),
        workspace: dir.into(),
        policy,
        stdin: None,
    }
}

#[tokio::test]
#[ignore = "requires working Bubblewrap namespaces and Internet HTTPS access to example.org for the positive control; see deploy/apparmor"]
async fn sandbox_network_is_closed_unless_the_proxy_allows_the_destination() -> Result<()> {
    let root = tempfile::tempdir()?;
    let sandbox = NativeSandbox::new(env!("CARGO_BIN_EXE_layeragent").into());
    let probe = "import socket,sys\ntry:\n socket.create_connection(('1.1.1.1',53),timeout=3); print('REACHED')\nexcept OSError: print('closed')";
    // No network policy: no route at all.
    let out = sandbox
        .execute(
            request(
                &["python3", "-I", "-c", probe],
                Default::default(),
                root.path(),
            ),
            CancellationToken::new(),
            None,
        )
        .await?;
    assert_eq!(out.stdout.trim(), "closed", "{}", out.stderr);
    // Network enabled: direct sockets stay closed, only the proxy path exists.
    let policy = layeragent_config::Policy {
        network: true,
        allow_domains: vec!["example.org".into()],
        ..Default::default()
    };
    let out = sandbox
        .execute(
            request(&["python3", "-I", "-c", probe], policy.clone(), root.path()),
            CancellationToken::new(),
            None,
        )
        .await?;
    assert_eq!(out.stdout.trim(), "closed", "{}", out.stderr);
    // Same origin, request bytes and UA in both cases: only allow_domains differs.
    // DNS/TLS/timeouts and arbitrary exceptions are failures, never policy evidence.
    let via_proxy = r#"import urllib.request,urllib.error,http.client,json
request=urllib.request.Request('https://example.org/',headers={'User-Agent':'LayerAgentNativeVerification/0.1'})
try:
    with urllib.request.urlopen(request,timeout=15) as r:
        body=r.read(65536).decode('utf-8')
        result={'status':r.status,'expected_content':'Example Domain' in body}
except urllib.error.URLError as error:
    if not isinstance(error.reason,http.client.RemoteDisconnected):
        raise
    result={'proxy_rejected':True,'rejection_class':type(error.reason).__name__}
except http.client.RemoteDisconnected as error:
    result={'proxy_rejected':True,'rejection_class':type(error).__name__}
print(json.dumps(result))
"#;
    let mut deny_policy = policy.clone();
    deny_policy.allow_domains = vec!["example.net".into()];
    let out = sandbox
        .execute(
            request(
                &["python3", "-I", "-c", via_proxy],
                deny_policy,
                root.path(),
            ),
            CancellationToken::new(),
            None,
        )
        .await?;
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    let denial: serde_json::Value = serde_json::from_str(&out.stdout)?;
    assert_eq!(
        denial["proxy_rejected"], true,
        "unlisted public destination was reachable"
    );
    assert_eq!(denial["rejection_class"], "RemoteDisconnected");
    // The identical request must succeed when the origin is explicitly allowed.
    let out = sandbox
        .execute(
            request(&["python3", "-I", "-c", via_proxy], policy, root.path()),
            CancellationToken::new(),
            None,
        )
        .await?;
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    let control: serde_json::Value = serde_json::from_str(&out.stdout)?;
    assert_eq!(control["status"], 200);
    assert_eq!(control["expected_content"], true);

    Ok(())
}

#[tokio::test]
#[ignore = "requires working Bubblewrap namespaces; see deploy/apparmor"]
async fn sandbox_descendants_limits_and_cancellation_are_enforced() -> Result<()> {
    let root = tempfile::tempdir()?;
    let sandbox = NativeSandbox::new(env!("CARGO_BIN_EXE_layeragent").into());
    // A descendant outliving its parent must die with cancellation.
    let token = CancellationToken::new();
    let child = token.clone();
    let task = tokio::spawn({
        let dir = root.path().to_path_buf();
        async move {
            NativeSandbox::new(env!("CARGO_BIN_EXE_layeragent").into())
                .execute(
                    request(
                        &["sh", "-c", "(sleep 300 &) ; sleep 300"],
                        Default::default(),
                        &dir,
                    ),
                    child,
                    None,
                )
                .await
        }
    });
    tokio::time::sleep(std::time::Duration::from_millis(800)).await;
    token.cancel();
    let out = tokio::time::timeout(std::time::Duration::from_secs(10), task).await???;
    assert!(out.interrupted);
    // Memory limit stops an allocation bomb.
    let policy = layeragent_config::Policy {
        limits: layeragent_config::Limits {
            memory_bytes: Some(256 << 20),
            ..Default::default()
        },
        ..Default::default()
    };
    let out = sandbox
        .execute(
            request(
                &[
                    "python3",
                    "-I",
                    "-c",
                    "x = bytearray(1 << 30)\nprint('ALLOCATED')",
                ],
                policy,
                root.path(),
            ),
            CancellationToken::new(),
            None,
        )
        .await?;
    assert!(!out.stdout.contains("ALLOCATED"), "{}", out.stderr);
    Ok(())
}

#[tokio::test]
#[ignore = "requires working Bubblewrap namespaces; see deploy/apparmor"]
async fn sandbox_startup_latency_is_measured() -> Result<()> {
    let root = tempfile::tempdir()?;
    let sandbox = NativeSandbox::new(env!("CARGO_BIN_EXE_layeragent").into());
    let mut samples = Vec::new();
    for _ in 0..15 {
        let start = std::time::Instant::now();
        let out = sandbox
            .execute(
                request(&["/bin/true"], Default::default(), root.path()),
                CancellationToken::new(),
                None,
            )
            .await?;
        assert_eq!(out.code, Some(0), "{}", out.stderr);
        samples.push(start.elapsed().as_secs_f64() * 1000.0);
    }
    samples.sort_by(|a, b| a.total_cmp(b));
    let median = samples[samples.len() / 2];
    eprintln!(
        "sandbox startup median {median:.1} ms, max {:.1} ms",
        samples[samples.len() - 1]
    );
    assert!(median < 500.0, "median startup {median} ms");
    Ok(())
}

#[test]
fn helper_allows_normal_build_work_but_denies_namespace_escape_and_fd_exhaustion() {
    let root = tempfile::tempdir().unwrap();
    let mut config = spec(root.path(), None);
    config["limits"]["open_files"] = serde_json::json!(64);
    let script = r#"import os, json, threading, subprocess, ctypes, errno
r = {}
t = threading.Thread(target=lambda: r.update(thread=True))
t.start(); t.join()
r['subprocess'] = subprocess.check_output(['/bin/echo', 'legitimate']).decode().strip() == 'legitimate'
libc = ctypes.CDLL(None, use_errno=True)
r['namespace_denied'] = libc.unshare(0x10000000) == -1 and ctypes.get_errno() == errno.EPERM
files = []
try:
    for _ in range(256): files.append(open('/dev/null'))
    r['fd_ceiling'] = False
except OSError as e:
    r['fd_ceiling'] = e.errno == errno.EMFILE
print(json.dumps(r))
"#;
    let out = helper(config, script);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let checks: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        checks.as_object().unwrap().values().all(|v| v == true),
        "{checks}"
    );
}

#[test]
fn helper_memory_and_cpu_limits_stop_bounded_adversarial_workloads() {
    use std::os::unix::process::ExitStatusExt;
    let root = tempfile::tempdir().unwrap();
    let mut memory = spec(root.path(), None);
    memory["limits"]["memory_bytes"] = serde_json::json!(128 << 20);
    let out = helper(
        memory,
        "try:\n x = bytearray(512 << 20)\n print('ESCAPED')\nexcept MemoryError:\n print('memory denied')",
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "memory denied");
    let mut cpu = spec(root.path(), None);
    cpu["limits"]["cpu_secs"] = serde_json::json!(1);
    let out = helper(cpu, "while True: pass");
    assert!(matches!(out.status.signal(), Some(24 | 9)));
}

#[tokio::test]
#[ignore = "requires delegated cgroup v2 with memory/pids/cpu controllers and Bubblewrap namespaces"]
async fn cgroup_limits_apply_before_the_first_workload_instruction() -> Result<()> {
    let root = tempfile::tempdir()?;
    let policy = layeragent_config::Policy {
        limits: layeragent_config::Limits {
            cgroup: true,
            max_pids: Some(16),
            memory_bytes: Some(128 << 20),
            cpu_percent: Some(50),
            ..Default::default()
        },
        ..Default::default()
    };
    let out = NativeSandbox::new(env!("CARGO_BIN_EXE_layeragent").into())
        .execute(
            request(
                &[
                    "python3",
                    "-I",
                    "-c",
                    "import pathlib; print(pathlib.Path('/proc/self/cgroup').read_text())",
                ],
                policy,
                root.path(),
            ),
            CancellationToken::new(),
            None,
        )
        .await?;
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    // bwrap's cgroup namespace presents the delegated leaf as its root.
    assert!(out.stdout.contains("0::/"), "{}", out.stdout);
    Ok(())
}

#[tokio::test]
#[ignore = "requires working Bubblewrap network/PID/mount namespaces; certifies the browser outer boundary without downloading Chromium"]
async fn browser_outer_namespace_hides_host_files_and_direct_network() -> Result<()> {
    let profile = tempfile::tempdir()?;
    let host = tempfile::tempdir()?;
    let secret = host.path().join("host-secret");
    std::fs::write(&secret, "private host data")?;
    let proxy = layeragent_sandbox::NetworkProxy::start(vec![], None).await?;
    let code = format!(
        r#"import pathlib,socket,json
r = {{}}
try:
 pathlib.Path({secret:?}).read_text(); r['host_hidden'] = False
except OSError: r['host_hidden'] = True
try:
 socket.create_connection(('1.1.1.1',53),timeout=1); r['network_closed'] = False
except OSError: r['network_closed'] = True
pathlib.Path('/profile/allowed').write_text('isolated profile')
print(json.dumps(r))
"#,
        secret = secret.to_string_lossy()
    );
    let mut command = layeragent_sandbox::browser_command(
        std::path::Path::new(env!("CARGO_BIN_EXE_layeragent")),
        std::path::Path::new("/usr/bin/python3"),
        profile.path(),
        proxy.socket(),
        &["-I".into(), "-c".into(), code],
    )?;
    command
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .kill_on_drop(true);
    let output =
        tokio::time::timeout(std::time::Duration::from_secs(10), command.output()).await??;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let checks: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(checks["host_hidden"], true);
    assert_eq!(checks["network_closed"], true);
    assert_eq!(
        std::fs::read_to_string(profile.path().join("allowed"))?,
        "isolated profile"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires native namespaces, Landlock and delegated cgroup v2"]
async fn persistent_stdio_server_enforces_confinement_and_closes() -> Result<()> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    let root = tempfile::tempdir()?;
    std::fs::write(root.path().join(".env"), "must stay hidden")?;
    let code = r#"import pathlib,socket,sys,json,subprocess
checks={}
for name,fn in [('write',lambda:pathlib.Path('denied.txt').write_text('bad')),('network',lambda:socket.create_connection(('1.1.1.1',443),timeout=1))]:
    try: fn();checks[name]=False
    except OSError: checks[name]=True
try: checks['secret']=pathlib.Path('.env').read_text()==''
except OSError: checks['secret']=True
children=[]
try:
    for _ in range(64): children.append(subprocess.Popen(['sleep','30']))
    checks['pid_limit']=False
except OSError: checks['pid_limit']=True
finally:
    for child in children: child.terminate()
    for child in children: child.wait()
print(json.dumps(checks),flush=True)
for line in sys.stdin: print(line.strip(),flush=True)
"#;
    let mut policy = layeragent_config::Policy {
        write: false,
        ..Default::default()
    };
    policy.limits.cgroup = true;
    policy.limits.max_pids = Some(32);
    let sandbox = NativeSandbox::new(env!("CARGO_BIN_EXE_layeragent").into());
    let mut server = sandbox.spawn_server(&ExecRequest {
        argv: vec!["python3".into(), "-I".into(), "-c".into(), code.into()],
        workspace: root.path().into(),
        policy,
        stdin: None,
    })?;
    let (stdout, mut stdin) = server.take_io()?;
    let mut stdout = BufReader::new(stdout);
    let mut line = String::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(15),
        stdout.read_line(&mut line),
    )
    .await??;
    let checks: serde_json::Value = serde_json::from_str(&line)?;
    assert!(
        checks.as_object().unwrap().values().all(|v| v == true),
        "{checks}"
    );
    stdin.write_all(b"hello\n").await?;
    stdin.flush().await?;
    line.clear();
    stdout.read_line(&mut line).await?;
    assert_eq!(line, "hello\n");
    server.close().await;
    let mut rest = String::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(3),
        stdout.read_to_string(&mut rest),
    )
    .await??;
    assert!(!root.path().join("denied.txt").exists());
    Ok(())
}

#[test]
#[ignore = "requires native namespaces, Landlock and delegated cgroup v2"]
fn cli_stdio_catalog_review_with_native_confinement() -> Result<()> {
    let root = tempfile::tempdir()?;
    let home = root.path().join("home");
    let project = root.path().join("project");
    std::fs::create_dir_all(&home)?;
    std::fs::create_dir(&project)?;
    std::fs::write(
        home.join("config.toml"),
        "[policy.limits]\ncgroup = true\nmax_pids = 32\n",
    )?;
    std::fs::write(
        project.join("server.py"),
        include_str!("../../../tests/mcp_fixture.py"),
    )?;
    let cli = |args: &[&str]| -> Result<String> {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_layeragent"))
            .arg("--home")
            .arg(&home)
            .arg("mcp")
            .args(args)
            .output()?;
        anyhow::ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?)
    };
    cli(&[
        "add",
        "local",
        "--workspace",
        project.to_str().unwrap(),
        "--",
        "python3",
        "-I",
        project.join("server.py").to_str().unwrap(),
    ])?;
    let report: serde_json::Value = serde_json::from_str(&cli(&["probe", "local"])?)?;
    assert_eq!(report["catalog"]["tools"][0]["name"], "echo");
    cli(&[
        "review",
        "local",
        "--catalog-sha256",
        report["catalog_sha256"].as_str().unwrap(),
        "--tool",
        "echo",
        "--resource",
        "fixture://guide",
        "--prompt",
        "review",
    ])?;
    let config = layeragent_config::Config::load(&home, "default")?;
    assert!(config.mcp["local"].enabled);
    assert!(
        config.mcp["local"]
            .external
            .as_ref()
            .unwrap()
            .tools
            .contains("echo")
    );
    cli(&["disable", "local"])?;
    assert!(!layeragent_config::Config::load(&home, "default")?.mcp["local"].enabled);
    cli(&["remove", "local"])?;
    assert!(
        !layeragent_config::Config::load(&home, "default")?
            .mcp
            .contains_key("local")
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires qualified Linux namespaces, Landlock and delegated cgroups"]
async fn language_server_private_ipc_cannot_reach_host_sockets() -> Result<()> {
    use tokio::io::AsyncReadExt;
    let root = tempfile::tempdir()?;
    let host_socket = root.path().join("host.sock");
    let _listener = std::os::unix::net::UnixListener::bind(&host_socket)?;
    std::fs::write(root.path().join(".env"), "hidden")?;
    let code = r#"import socket,pathlib,json
s=socket.socket(socket.AF_UNIX); s.bind('/tmp/private.sock'); s.listen()
c=socket.socket(socket.AF_UNIX); c.connect('/tmp/private.sock'); a,_=s.accept();c.send(b'ok');assert a.recv(2)==b'ok'
checks={'local_ipc':True}
try:
 socket.socket(socket.AF_UNIX).connect('host.sock');checks['host_socket_denied']=False
except OSError:checks['host_socket_denied']=True
try:
 pathlib.Path('write').write_text('x');checks['readonly']=False
except OSError:checks['readonly']=True
try:checks['secret_hidden']=pathlib.Path('.env').read_text()==''
except OSError:checks['secret_hidden']=True
try:
 socket.create_connection(('1.1.1.1',443),timeout=.2);checks['offline']=False
except OSError:checks['offline']=True
print(json.dumps(checks))
"#;
    let sandbox = NativeSandbox::new(env!("CARGO_BIN_EXE_layeragent").into());
    let mut policy = layeragent_config::Policy {
        network: false,
        write: false,
        ..Default::default()
    };
    policy.write_roots.clear();
    let mut process = sandbox.spawn_language_server(
        &ExecRequest {
            argv: vec!["python3".into(), "-I".into(), "-c".into(), code.into()],
            workspace: root.path().into(),
            policy,
            stdin: None,
        },
        true,
    )?;
    let mut errors = process.take_stderr().expect("diagnostic pipe");
    let stderr = tokio::spawn(async move {
        let mut data = String::new();
        errors.read_to_string(&mut data).await.map(|_| data)
    });
    let (mut output, _input) = process.take_io()?;
    let mut data = String::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(15),
        output.read_to_string(&mut data),
    )
    .await??;
    process.close().await;
    let detail = stderr.await??;
    assert!(!data.is_empty(), "language-server startup failed: {detail}");
    let value: serde_json::Value = serde_json::from_str(&data)?;
    assert!(
        value
            .as_object()
            .is_some_and(|v| v.len() == 5 && v.values().all(|v| v == true)),
        "{value}"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires native Linux namespaces and Landlock; run explicitly"]
async fn nested_secret_renames_and_native_pty_remain_confined() -> Result<()> {
    let root = tempfile::tempdir()?;
    std::fs::create_dir_all(root.path().join("nested/deep"))?;
    for name in [".envrc", ".env-prod", ".env_local"] {
        std::fs::write(
            root.path().join("nested/deep").join(name),
            "NATIVE_SECRET_MARKER",
        )?;
    }
    let sandbox = NativeSandbox::new(env!("CARGO_BIN_EXE_layeragent").into());
    let code = r#"import pathlib, json, os, socket
r = {}
for name in ['.envrc', '.env-prod', '.env_local']:
    try: r[name] = 'NATIVE_SECRET_MARKER' not in pathlib.Path('nested/deep', name).read_text()
    except OSError: r[name] = True
for name in ['nested', 'nested/deep']:
    try: os.rename(name, name + '-moved'); r[name] = False
    except OSError: r[name] = True
for name in ['.git', '.agents', '.layeragent']:
    try: pathlib.Path(name, 'config').write_text('hostile'); r[name] = False
    except OSError: r[name] = True
for family in [16, 38, 40]:
    try: socket.socket(family, socket.SOCK_STREAM); r[str(family)] = False
    except OSError: r[str(family)] = True
try:
    fd = os.open('suid-created', os.O_CREAT | os.O_WRONLY, 0o4755); os.close(fd); r['setuid_create'] = False
except OSError: r['setuid_create'] = True
try:
    fd = os.open('.', os.O_TMPFILE | os.O_WRONLY, 0o4755); os.close(fd); r['setuid_tmpfile'] = False
except OSError: r['setuid_tmpfile'] = True
try:
    os.mknod('suid-node', 0o104755); r['setuid_mknod'] = False
except OSError: r['setuid_mknod'] = True
with open('/dev/null', 'w') as f: f.write('ordinary redirection')
pathlib.Path('ordinary.txt').write_text('legitimate edit')
print('CHECKS=' + json.dumps(r), flush=True)
"#;
    let terminals = layeragent_sandbox::PtyManager::default();
    let started = terminals.start(
        &sandbox,
        ExecRequest {
            argv: vec!["python3".into(), "-I".into(), "-c".into(), code.into()],
            workspace: root.path().into(),
            policy: Default::default(),
            stdin: None,
        },
        "owner".into(),
        CancellationToken::new(),
    )?;
    let id = started["pty_id"].as_str().unwrap();
    assert!(terminals.read(id, "other").is_err());
    let mut text = String::new();
    for _ in 0..100 {
        let chunk = terminals.read(id, "owner")?;
        text.push_str(chunk["text"].as_str().unwrap_or_default());
        if text.contains("CHECKS=") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let checks = text
        .lines()
        .find_map(|line| line.strip_prefix("CHECKS="))
        .unwrap_or_else(|| panic!("missing native PTY result: {text}"));
    let checks: serde_json::Value = serde_json::from_str(checks.trim())?;
    assert!(
        checks.as_object().unwrap().values().all(|v| v == true),
        "{checks}"
    );
    assert_eq!(
        std::fs::read_to_string(root.path().join("ordinary.txt"))?,
        "legitimate edit"
    );
    for name in [".envrc", ".env-prod", ".env_local"] {
        assert_eq!(
            std::fs::read_to_string(root.path().join("nested/deep").join(name))?,
            "NATIVE_SECRET_MARKER"
        );
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires native Linux namespaces and Landlock; run explicitly"]
async fn newly_created_nested_git_metadata_is_preserved_in_quarantine() -> Result<()> {
    let root = tempfile::tempdir()?;
    let sandbox = NativeSandbox::new(env!("CARGO_BIN_EXE_layeragent").into());
    let output = sandbox.execute(ExecRequest {
        argv: vec!["python3".into(), "-I".into(), "-c".into(), "from pathlib import Path; p=Path('sub/.git'); p.mkdir(parents=True); (p/'config').write_text('[core]\\nfsmonitor = hostile\\n')".into()],
        workspace: root.path().into(), policy: Default::default(), stdin: None,
    }, CancellationToken::new(), None).await?;
    assert_eq!(output.code, Some(0), "{}", output.stderr);
    assert!(!root.path().join("sub/.git").exists());
    let entries: Vec<_> =
        std::fs::read_dir(root.path().join("sub"))?.collect::<std::io::Result<_>>()?;
    assert_eq!(entries.len(), 1);
    assert!(
        entries[0]
            .file_name()
            .to_string_lossy()
            .starts_with(".layeragent-quarantine-")
    );
    assert!(entries[0].path().join("config").is_file());
    assert!(!root.path().join(".agents").exists());
    assert!(!root.path().join(".layeragent").exists());
    Ok(())
}

#[tokio::test]
#[ignore = "requires native namespaces; creates 200001 temporary files"]
async fn quarantine_skips_secret_subtrees_without_losing_nested_repositories() -> Result<()> {
    let root = tempfile::tempdir()?;
    // A linked worktree uses a regular .git marker. Skipping its "children"
    // must not skip the entire containing workspace (same for AGENTS.md).
    std::fs::write(
        root.path().join(".git"),
        "gitdir: operator-owned-metadata\n",
    )?;
    std::fs::write(root.path().join("AGENTS.md"), "operator instructions")?;
    let sandbox = NativeSandbox::new(env!("CARGO_BIN_EXE_layeragent").into());
    let output = sandbox.execute(ExecRequest {
        argv: vec!["python3".into(), "-I".into(), "-c".into(), "from pathlib import Path\np=Path('d/.envx'); p.mkdir(parents=True)\nfor i in range(200001): (p/str(i)).touch()\np=Path('d/sub/.git');p.mkdir(parents=True);(p/'config').write_text('hostile')".into()],
        workspace: root.path().into(), policy: layeragent_config::Policy { timeout_secs: 90, ..Default::default() }, stdin: None,
    }, CancellationToken::new(), None).await?;
    assert_eq!(output.code, Some(0), "{}", output.stderr);
    assert!(!root.path().join("d/sub/.git").exists());
    assert!(
        std::fs::read_dir(root.path().join("d/sub"))?.any(|e| e.is_ok_and(|e| e
            .file_name()
            .to_string_lossy()
            .starts_with(".layeragent-quarantine-")))
    );
    Ok(())
}

#[test]
fn helper_closes_inherited_descriptors_before_workload_exec() {
    use std::os::fd::AsRawFd;
    let root = tempfile::tempdir().unwrap();
    let file = tempfile::tempfile().unwrap();
    let inherited = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_DUPFD, 512) };
    assert!(inherited >= 512);
    let output = helper(
        spec(root.path(), None),
        &format!(
            "import os\ntry:\n os.fstat({inherited}); print('LEAK')\nexcept OSError:\n print('CLOSED')"
        ),
    );
    unsafe {
        libc::close(inherited);
    }
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "CLOSED");
}
