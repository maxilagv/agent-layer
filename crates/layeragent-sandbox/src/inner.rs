//! The in-namespace helper stage: Landlock, resource limits, seccomp and the
//! loopback bridge to the host-side network proxy.
#[cfg(not(windows))]
use crate::InnerSpec;
#[cfg(not(windows))]
use anyhow::Result;
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
use anyhow::bail;
#[cfg(unix)]
use anyhow::ensure;
#[cfg(unix)]
use layeragent_config::Limits;
#[cfg(target_os = "linux")]
use std::path::Path;

#[cfg(target_os = "linux")]
pub(crate) const PROXY_PORT: u16 = 3128;

#[cfg(target_os = "linux")]
pub fn inner(spec: &InnerSpec, argv: &[String]) -> Result<()> {
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    ensure!(!argv.is_empty(), "empty inner command");
    // No inherited broker descriptor survives workload exec (including PTYs).
    ensure!(
        unsafe { libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, 4u32) } == 0,
        "cannot seal inherited descriptors"
    );
    let Some(socket) = spec.proxy_socket.as_deref() else {
        confine(spec)?;
        let error = std::process::Command::new(&argv[0]).args(&argv[1..]).exec();
        return Err(error.into());
    };
    // Bind before forking so the child can connect immediately; no threads exist yet,
    // which keeps the post-fork confinement free of allocator-lock hazards.
    let listener = std::net::TcpListener::bind(("127.0.0.1", PROXY_PORT))?;
    let proxy = format!("http://127.0.0.1:{PROXY_PORT}");
    let mut command = std::process::Command::new(&argv[0]);
    command.args(&argv[1..]);
    for key in [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "http_proxy",
        "https_proxy",
        "ALL_PROXY",
    ] {
        command.env(key, &proxy);
    }
    command.env_remove("NO_PROXY").env_remove("no_proxy");
    let child_spec = spec.clone();
    // SAFETY: runs in the single-threaded forked child before exec.
    unsafe {
        command.pre_exec(move || {
            confine(&child_spec).map_err(|e| std::io::Error::other(e.to_string()))
        });
    }
    let mut child = command.spawn()?;
    let socket = socket.to_path_buf();
    std::thread::spawn(move || bridge(listener, &socket));
    let status = child.wait()?;
    std::process::exit(
        status
            .code()
            .unwrap_or_else(|| 128 + status.signal().unwrap_or(0)),
    );
}

/// Forwards loopback TCP connections to the host proxy over its UNIX socket.
#[cfg(target_os = "linux")]
fn bridge(listener: std::net::TcpListener, socket: &Path) {
    use std::os::unix::net::UnixStream;
    for connection in listener.incoming().flatten() {
        if let Ok(upstream) = UnixStream::connect(socket) {
            super::browser::relay(connection, upstream);
        }
    }
}

/// `setrlimit`'s resource type differs by platform (an unsigned enum on glibc,
/// `c_int` elsewhere); naming it avoids casts that are lossy on one platform
/// and redundant on the other.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
type Resource = libc::__rlimit_resource_t;
#[cfg(all(unix, not(all(target_os = "linux", target_env = "gnu"))))]
type Resource = libc::c_int;

/// Floor for the per-process address-space backstop. JVMs reserve their default
/// heap (a quarter of host RAM) plus a 1 GiB class space up front and abort below
/// roughly 8 GiB on ordinary hosts; Node/V8 needs about 2 GiB of reservations.
#[cfg(unix)]
const ADDRESS_SPACE_FLOOR: u64 = 16 * 1024 * 1024 * 1024;

/// Per-process virtual address-space ceiling derived from `memory_bytes`.
///
/// `RLIMIT_DATA` ignores shared mappings (`MAP_SHARED|MAP_ANONYMOUS`, mapped
/// memfds), so one process could fault in far more than `memory_bytes` of
/// shmem. `RLIMIT_AS` counts every mapping. It is a backstop against a single
/// process only: the aggregate ceiling across all workload processes is the
/// cgroup/systemd scope enforced by the launcher (`policy.limits.cgroup`).
#[cfg(unix)]
pub(crate) fn address_space_limit(memory_bytes: u64) -> u64 {
    memory_bytes.saturating_mul(4).max(ADDRESS_SPACE_FLOOR)
}

/// Resource limits for workload processes: the shared limits plus the
/// address-space backstop. The managed browser keeps [`apply_rlimits`] because
/// Chromium reserves terabytes of address space for its V8 and allocator cages.
#[cfg(unix)]
pub(crate) fn apply_workload_rlimits(limits: &Limits) -> Result<()> {
    apply_rlimits(limits)?;
    if let Some(bytes) = limits.memory_bytes {
        let ceiling = address_space_limit(bytes);
        set_rlimit(libc::RLIMIT_AS, ceiling, ceiling)?;
    }
    Ok(())
}

#[cfg(unix)]
fn set_rlimit(resource: Resource, soft: u64, hard: u64) -> Result<()> {
    let limit = libc::rlimit {
        rlim_cur: soft as libc::rlim_t,
        rlim_max: hard as libc::rlim_t,
    };
    // SAFETY: plain syscall with a valid pointer.
    ensure!(
        unsafe { libc::setrlimit(resource, &limit) } == 0,
        "setrlimit failed: {}",
        std::io::Error::last_os_error()
    );
    Ok(())
}

#[cfg(unix)]
pub(crate) fn apply_rlimits(limits: &Limits) -> Result<()> {
    let set = set_rlimit;
    // A limit of 0 does not stop a pipe `core_pattern` handler (apport, systemd-
    // coredump): the kernel still runs it, as root, for a crash inside the sandbox.
    // Any non-zero limit below one page makes the kernel skip pipe dumps entirely
    // (`RLIMIT_CORE == 1` is the documented "no pipe dump" value), and a regular
    // file dump of at most one byte is never written.
    set(libc::RLIMIT_CORE, 1, 1)?;
    if let Some(bytes) = limits.memory_bytes {
        // Bound writable heap/anonymous allocations. Shared mappings are bounded by
        // RLIMIT_AS for workloads; cgroups provide the aggregate physical limit.
        set(libc::RLIMIT_DATA, bytes, bytes)?;
    }
    if let Some(n) = limits.max_pids {
        set(libc::RLIMIT_NPROC, n, n)?;
    }
    if let Some(secs) = limits.cpu_secs {
        set(libc::RLIMIT_CPU, secs, secs.saturating_add(2))?;
    }
    if let Some(bytes) = limits.file_size_bytes {
        set(libc::RLIMIT_FSIZE, bytes, bytes)?;
    }
    if let Some(n) = limits.open_files {
        set(libc::RLIMIT_NOFILE, n, n)?;
    }
    Ok(())
}

/// Applies Landlock, resource limits and seccomp to the calling (single) thread.
#[cfg(target_os = "linux")]
pub(crate) fn confine(spec: &InnerSpec) -> Result<()> {
    use landlock::{
        ABI, Access, AccessFs, PathBeneath, PathFd, Ruleset, RulesetAttr, RulesetCreatedAttr,
        RulesetStatus,
    };
    use std::collections::BTreeMap;
    apply_workload_rlimits(&spec.limits)?;
    let abi = ABI::V3;
    let mut ruleset = Ruleset::default()
        .handle_access(AccessFs::from_all(abi))?
        .create()?
        .add_rule(PathBeneath::new(
            PathFd::new("/")?,
            AccessFs::from_read(abi),
        ))?
        .add_rule(PathBeneath::new(
            PathFd::new("/tmp")?,
            AccessFs::from_all(abi),
        ))?;
    for device in ["/dev/null", "/dev/zero", "/dev/random", "/dev/urandom"] {
        ruleset = ruleset.add_rule(PathBeneath::new(
            PathFd::new(device)?,
            AccessFs::ReadFile | AccessFs::WriteFile,
        ))?;
    }
    for root in &spec.write_roots {
        ruleset = ruleset.add_rule(PathBeneath::new(
            PathFd::new(root)?,
            AccessFs::from_all(abi),
        ))?;
    }
    ensure!(
        ruleset.restrict_self()?.ruleset == RulesetStatus::FullyEnforced,
        "sandbox enforcement failed: Landlock unavailable"
    );
    // x32 shares AUDIT_ARCH_X86_64 but uses a different syscall table.
    #[cfg(target_arch = "x86_64")]
    seccompiler::apply_filter(&[
        seccompiler::sock_filter {
            code: 0x20,
            jt: 0,
            jf: 0,
            k: 0,
        },
        seccompiler::sock_filter {
            code: 0x35,
            jt: 0,
            jf: 1,
            k: 0x40000000,
        },
        seccompiler::sock_filter {
            code: 0x06,
            jt: 0,
            jf: 0,
            k: 0x00050000 | libc::EPERM as u32,
        },
        seccompiler::sock_filter {
            code: 0x06,
            jt: 0,
            jf: 0,
            k: 0x7fff0000,
        },
    ])?;
    let mut rules = BTreeMap::new();
    for syscall in [
        libc::SYS_ptrace,
        libc::SYS_process_vm_readv,
        libc::SYS_process_vm_writev,
        libc::SYS_unshare,
        libc::SYS_setns,
        libc::SYS_mount,
        libc::SYS_umount2,
        libc::SYS_pivot_root,
        libc::SYS_init_module,
        libc::SYS_finit_module,
        libc::SYS_delete_module,
        libc::SYS_bpf,
        libc::SYS_perf_event_open,
        libc::SYS_open_tree,
        libc::SYS_move_mount,
        libc::SYS_fsopen,
        libc::SYS_fsconfig,
        libc::SYS_fsmount,
        libc::SYS_mount_setattr,
        libc::SYS_userfaultfd,
        libc::SYS_io_uring_setup,
        libc::SYS_keyctl,
        libc::SYS_add_key,
        libc::SYS_request_key,
        libc::SYS_kexec_load,
        libc::SYS_reboot,
    ] {
        rules.insert(syscall, vec![]);
    }
    use seccompiler::{SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompRule};
    // clone3 arguments live behind a pointer and cannot be inspected by classic BPF.
    // ENOSYS lets libc use clone for ordinary threads; namespace flags remain denied.
    let clone3_filter: seccompiler::BpfProgram = seccompiler::SeccompFilter::new(
        BTreeMap::from([(libc::SYS_clone3, vec![])]),
        seccompiler::SeccompAction::Allow,
        seccompiler::SeccompAction::Errno(libc::ENOSYS as u32),
        std::env::consts::ARCH.try_into()?,
    )?
    .try_into()?;
    seccompiler::apply_filter(&clone3_filter)?;
    rules.insert(
        libc::SYS_clone,
        [
            libc::CLONE_NEWUSER,
            libc::CLONE_NEWNS,
            libc::CLONE_NEWPID,
            libc::CLONE_NEWNET,
            libc::CLONE_NEWIPC,
            libc::CLONE_NEWUTS,
            libc::CLONE_NEWCGROUP,
        ]
        .into_iter()
        .map(|flag| {
            SeccompRule::new(vec![SeccompCondition::new(
                0,
                SeccompCmpArgLen::Qword,
                SeccompCmpOp::MaskedEq(flag as u64),
                flag as u64,
            )?])
        })
        .collect::<std::result::Result<Vec<_>, _>>()?,
    );
    for (syscall, index) in [
        (libc::SYS_chmod, 1),
        (libc::SYS_fchmod, 1),
        (libc::SYS_fchmodat, 2),
        (libc::SYS_creat, 1),
        (libc::SYS_open, 2),
        (libc::SYS_openat, 3),
        (libc::SYS_mknod, 1),
        (libc::SYS_mknodat, 2),
    ] {
        let mut conditions = Vec::new();
        for bit in [0o4000, 0o2000] {
            let mut mode_conditions = vec![SeccompCondition::new(
                index,
                SeccompCmpArgLen::Dword,
                SeccompCmpOp::MaskedEq(bit),
                bit,
            )?];
            if syscall == libc::SYS_open || syscall == libc::SYS_openat {
                mode_conditions.push(SeccompCondition::new(
                    index - 1,
                    SeccompCmpArgLen::Dword,
                    SeccompCmpOp::MaskedEq(libc::O_CREAT as u64),
                    libc::O_CREAT as u64,
                )?);
            }
            conditions.push(SeccompRule::new(mode_conditions.clone())?);
            if syscall == libc::SYS_open || syscall == libc::SYS_openat {
                mode_conditions.pop();
                mode_conditions.push(SeccompCondition::new(
                    index - 1,
                    SeccompCmpArgLen::Dword,
                    SeccompCmpOp::MaskedEq(libc::O_TMPFILE as u64),
                    libc::O_TMPFILE as u64,
                )?);
                conditions.push(SeccompRule::new(mode_conditions)?);
            }
        }
        rules.insert(syscall, conditions);
    }
    // fchmodat2 is not uniformly exposed by libc; fail closed on Linux generic nr.
    rules.insert(452, vec![]);
    // openat2 hides creation mode behind a pointer, so use ordinary openat.
    rules.insert(libc::SYS_openat2, vec![]);
    // AF_UNIX stays blocked except for the private-snapshot language-server mode.
    // The network proxy bridge lives in the helper, outside this filter.
    let socket_rule = |index, op, value: u64| -> Result<SeccompRule> {
        Ok(SeccompRule::new(vec![SeccompCondition::new(
            index,
            SeccompCmpArgLen::Dword,
            op,
            value,
        )?])?)
    };
    let mut forbidden_families = vec![
        SeccompCondition::new(
            0,
            SeccompCmpArgLen::Dword,
            SeccompCmpOp::Ne,
            libc::AF_INET as u64,
        )?,
        SeccompCondition::new(
            0,
            SeccompCmpArgLen::Dword,
            SeccompCmpOp::Ne,
            libc::AF_INET6 as u64,
        )?,
    ];
    if spec.local_ipc {
        forbidden_families.push(SeccompCondition::new(
            0,
            SeccompCmpArgLen::Dword,
            SeccompCmpOp::Ne,
            libc::AF_UNIX as u64,
        )?);
    }
    let sockets = vec![
        socket_rule(1, SeccompCmpOp::MaskedEq(15), libc::SOCK_RAW as u64)?,
        SeccompRule::new(forbidden_families)?,
    ];
    rules.insert(libc::SYS_socket, sockets);
    let filter: seccompiler::BpfProgram = seccompiler::SeccompFilter::new(
        rules,
        seccompiler::SeccompAction::Allow,
        seccompiler::SeccompAction::Errno(libc::EPERM as u32),
        std::env::consts::ARCH.try_into()?,
    )?
    .try_into()?;
    seccompiler::apply_filter(&filter)?;
    Ok(())
}

/// macOS: Seatbelt is applied by the parent via `sandbox-exec`; this stage only adds
/// resource limits and the proxy environment before replacing itself with the workload.
#[cfg(target_os = "macos")]
pub fn inner(spec: &InnerSpec, argv: &[String]) -> Result<()> {
    use std::os::unix::process::CommandExt;
    ensure!(!argv.is_empty(), "empty inner command");
    apply_workload_rlimits(&spec.limits)?;
    let mut command = std::process::Command::new(&argv[0]);
    command.args(&argv[1..]);
    if let Some(port) = spec.proxy_port {
        let proxy = format!("http://127.0.0.1:{port}");
        for key in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "http_proxy",
            "https_proxy",
            "ALL_PROXY",
        ] {
            command.env(key, &proxy);
        }
    }
    Err(command.exec().into())
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub fn inner(_spec: &InnerSpec, _argv: &[String]) -> Result<()> {
    bail!("native helper is unavailable on this platform")
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt;

    #[test]
    fn address_space_backstop_scales_with_memory_but_keeps_runtimes_usable() {
        assert_eq!(address_space_limit(1 << 30), ADDRESS_SPACE_FLOOR);
        assert_eq!(address_space_limit(8 << 30), 32 << 30);
        assert_eq!(address_space_limit(u64::MAX), u64::MAX);
    }

    /// Core dumps must be disabled with a limit of exactly 1 (not 0): only that
    /// value stops the kernel from running a host pipe `core_pattern` handler.
    /// The address-space ceiling must also bound shared mappings.
    #[test]
    fn workload_limits_disable_pipe_core_handlers_and_bound_address_space() {
        let limits = Limits {
            memory_bytes: Some(1 << 30),
            ..Limits::default()
        };
        let first = limits.clone();
        let mut command = std::process::Command::new("/bin/sh");
        command.args(["-c", "ulimit -c; ulimit -H -c; ulimit -v; ulimit -H -v"]);
        // SAFETY: setrlimit is async-signal-safe; the closure allocates only for errors.
        unsafe {
            command.pre_exec(move || {
                apply_workload_rlimits(&first).map_err(|e| std::io::Error::other(e.to_string()))
            });
        }
        let output = command.output().unwrap();
        assert!(output.status.success());
        let kib = (ADDRESS_SPACE_FLOOR / 1024).to_string();
        let lines: Vec<_> = std::str::from_utf8(&output.stdout)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        // `ulimit -c` reports 512-byte blocks: one byte rounds down to 0 there,
        // so check the exact value through /proc instead.
        assert_eq!(lines[2], kib);
        assert_eq!(lines[3], kib);
        let limits_again = limits.clone();
        let mut command = std::process::Command::new("/bin/cat");
        command.arg("/proc/self/limits");
        // SAFETY: as above.
        unsafe {
            command.pre_exec(move || {
                apply_workload_rlimits(&limits_again)
                    .map_err(|e| std::io::Error::other(e.to_string()))
            });
        }
        let table = String::from_utf8(command.output().unwrap().stdout).unwrap();
        let core = table
            .lines()
            .find(|l| l.starts_with("Max core file size"))
            .unwrap();
        assert_eq!(
            core.split_whitespace().collect::<Vec<_>>()[4..6],
            ["1", "1"],
            "{core}"
        );
        // A shared anonymous mapping larger than the ceiling is refused outright.
        let limits = Limits {
            memory_bytes: Some(1 << 30),
            ..Limits::default()
        };
        let mut command = std::process::Command::new("/usr/bin/python3");
        command.args([
            "-c",
            "import mmap,sys\ntry:\n mmap.mmap(-1, 17<<30)\nexcept (OSError, OverflowError, MemoryError):\n sys.exit(7)\n",
        ]);
        // SAFETY: as above.
        unsafe {
            command.pre_exec(move || {
                apply_workload_rlimits(&limits).map_err(|e| std::io::Error::other(e.to_string()))
            });
        }
        if let Ok(status) = command.status() {
            assert_eq!(status.code(), Some(7));
        }
    }

    /// The browser keeps the shared limits but no address-space ceiling.
    #[test]
    fn browser_limits_do_not_cap_address_space() {
        let mut command = std::process::Command::new("/bin/sh");
        command.args(["-c", "ulimit -v"]);
        // SAFETY: as above.
        unsafe {
            command.pre_exec(|| {
                apply_rlimits(&Limits::default()).map_err(|e| std::io::Error::other(e.to_string()))
            });
        }
        let output = command.output().unwrap();
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "unlimited");
    }
}
