//! Bubblewrap argument planning. Pure with respect to process state so the
//! resulting mount layout can be unit-tested without namespaces.
use crate::{
    InnerSpec,
    guard::{GuardKind, resolve_roots, scan_guards},
};
use anyhow::Result;
use layeragent_config::Policy;
use std::{ffi::OsString, path::Path};

pub(crate) const PROXY_SOCKET_IN_SANDBOX: &str = "/run/layeragent-proxy.sock";

/// Local IPC is permitted only with private regular-file snapshots of every
/// operator root. Host sockets, symlinks, devices and FIFOs are never mounted.
/// openat2 resolves each source beneath its held directory fd without symlinks.
pub(crate) fn private_ipc_plan(
    helper: &Path,
    request: &crate::ExecRequest,
) -> Result<(Plan, tempfile::TempDir)> {
    use anyhow::ensure;
    use std::{
        io::Read,
        os::{
            fd::{AsRawFd, FromRawFd},
            unix::fs::OpenOptionsExt,
        },
    };
    let roots = resolve_roots(&request.workspace, &request.policy)?;
    let guards = scan_guards(&roots, &request.policy)?;
    let snapshot = tempfile::tempdir()?;
    let mut plan = plan(
        helper,
        &request.workspace,
        &request.policy,
        &request.argv,
        None,
    )?;
    let mut total = 0u64;
    let mut entries = 0usize;
    let started = std::time::Instant::now();
    for (i, root) in roots.iter().enumerate() {
        let destination = snapshot.path().join(i.to_string());
        std::fs::create_dir(&destination)?;
        let directory = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&root.path)?;
        for entry in walkdir::WalkDir::new(&root.path).follow_links(false) {
            let entry = entry?;
            entries += 1;
            ensure!(
                entries <= 200_000 && started.elapsed().as_secs() < 60,
                "private IPC snapshot limit"
            );
            let relative = entry.path().strip_prefix(&root.path)?;
            if relative.as_os_str().is_empty()
                || relative.components().any(|p| {
                    layeragent_config::is_secret_path_component(&p.as_os_str().to_string_lossy())
                })
            {
                continue;
            }
            let target = destination.join(relative);
            if entry.file_type().is_dir() {
                std::fs::create_dir_all(&target)?;
                continue;
            }
            if !entry.file_type().is_file() {
                continue;
            }
            #[repr(C)]
            struct OpenHow {
                flags: u64,
                mode: u64,
                resolve: u64,
            }
            let name = std::ffi::CString::new(relative.as_os_str().as_encoded_bytes())?;
            let how = OpenHow {
                flags: (libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NONBLOCK) as u64,
                mode: 0,
                resolve: 0x08 | 0x04,
            };
            // SAFETY: held directory fd, valid C string and open_how with exact size.
            let fd = unsafe {
                libc::syscall(
                    libc::SYS_openat2,
                    directory.as_raw_fd(),
                    name.as_ptr(),
                    &how,
                    std::mem::size_of::<OpenHow>(),
                )
            };
            ensure!(
                fd >= 0,
                "private IPC snapshot cannot safely open source: {}",
                std::io::Error::last_os_error()
            );
            // SAFETY: successful openat2 returned a new owned fd.
            let source = unsafe { std::fs::File::from_raw_fd(fd as i32) };
            let metadata = source.metadata()?;
            ensure!(metadata.is_file(), "private IPC source changed type");
            let remaining = (4 * 1024 * 1024 * 1024u64).saturating_sub(total);
            let mut output = std::fs::File::create(&target)?;
            let copied = std::io::copy(&mut source.take(remaining + 1), &mut output)?;
            ensure!(copied <= remaining, "private IPC snapshot size limit");
            total += copied;
            std::fs::set_permissions(&target, metadata.permissions())?;
        }
        // Mask targets must exist before the snapshot is mounted read-only.
        // Create empty placeholders, never copy secret contents into the snapshot.
        for guard in &guards {
            if let Ok(relative) = guard.path.strip_prefix(&root.path) {
                let target = destination.join(relative);
                if !target.exists() {
                    if guard.dir {
                        std::fs::create_dir_all(&target)?;
                    } else {
                        if let Some(parent) = target.parent() {
                            std::fs::create_dir_all(parent)?;
                        }
                        std::fs::File::create(&target)?;
                    }
                }
            }
        }
        for n in 0..plan.args.len().saturating_sub(2) {
            if plan.args[n] == "--ro-bind" {
                let original = std::path::PathBuf::from(&plan.args[n + 1]);
                if let Ok(relative) = original.strip_prefix(&root.path) {
                    let private = destination.join(relative);
                    if private.exists() {
                        plan.args[n + 1] = private.into();
                    } else if original != root.path {
                        plan.args[n + 1] = "/dev/null".into();
                    }
                }
            }
        }
    }
    plan.spec.local_ipc = true;
    let position = plan
        .args
        .iter()
        .position(|a| a == "__sandbox_inner")
        .ok_or_else(|| anyhow::anyhow!("missing inner stage"))?;
    plan.args[position + 1] = serde_json::to_string(&plan.spec)?.into();
    Ok((plan, snapshot))
}

/// Only trusted broker callers can make this exact metadata root writable.
/// Every normal tool retains the ordinary immutable Git mount.
pub(crate) fn git_plan(
    helper: &Path,
    request: &crate::ExecRequest,
    metadata: &Path,
    config: &Path,
) -> Result<Plan> {
    anyhow::ensure!(
        !request.policy.network && metadata.is_dir() && config.is_file(),
        "invalid Git broker grant"
    );
    let metadata = metadata.canonicalize()?;
    anyhow::ensure!(
        request.policy.write_roots.iter().any(|p| p == &metadata),
        "Git metadata must have an explicit write grant"
    );
    let mut result = plan(
        helper,
        &request.workspace,
        &request.policy,
        &request.argv,
        None,
    )?;
    let mut i = 0;
    while i + 2 < result.args.len() {
        if result.args[i] == "--ro-bind"
            && result.args[i + 1] == metadata.as_os_str()
            && result.args[i + 2] == metadata.as_os_str()
        {
            result.args.drain(i..i + 3);
        } else {
            i += 1;
        }
    }
    let mut n = 0;
    while n + 3 < result.args.len() {
        let target = std::path::PathBuf::from(&result.args[n + 1]);
        if result.args[n] == "--tmpfs"
            && result.args[n + 2] == "--remount-ro"
            && target
                .file_name()
                .is_some_and(|p| [".git", ".agents", ".layeragent"].iter().any(|n| p == *n))
            && !target.exists()
        {
            result.args.drain(n..n + 4);
        } else {
            n += 1;
        }
    }
    let position = result
        .args
        .iter()
        .position(|p| p == "--chdir")
        .ok_or_else(|| anyhow::anyhow!("missing broker directory"))?;
    result.args.splice(
        position..position,
        [
            OsString::from("--ro-bind"),
            config.as_os_str().to_owned(),
            metadata.join("config").into_os_string(),
        ],
    );
    // The broker may update objects, refs and indexes, but never executable or
    // redirecting metadata. Freeze even absent directories against creation.
    let protected = [metadata.clone()];
    let position = result
        .args
        .iter()
        .position(|p| p == "--chdir")
        .ok_or_else(|| anyhow::anyhow!("missing broker directory"))?;
    let mut mounts = Vec::<OsString>::new();
    for root in protected {
        let description = root.join("description");
        anyhow::ensure!(!description.is_symlink(), "Git description symlink refused");
        if description.exists() {
            anyhow::ensure!(description.is_file(), "invalid Git description");
            mounts.extend([
                "--ro-bind".into(),
                description.clone().into(),
                description.into(),
            ]);
        } else {
            mounts.extend(["--ro-bind".into(), "/dev/null".into(), description.into()]);
        }
        for name in ["hooks", "info", "modules", "objects/info"] {
            let path = root.join(name);
            anyhow::ensure!(!path.is_symlink(), "Git authority path cannot be a symlink");
            if path.exists() {
                anyhow::ensure!(path.is_dir(), "Git authority path must be a directory");
                mounts.extend(["--ro-bind".into(), path.clone().into(), path.into()]);
            } else {
                mounts.extend([
                    "--tmpfs".into(),
                    path.clone().into(),
                    "--remount-ro".into(),
                    path.into(),
                ]);
            }
        }
    }
    let roots = resolve_roots(&request.workspace, &request.policy)?;
    for guard in scan_guards(&roots, &request.policy)? {
        if guard.path.file_name().is_some_and(|n| n == ".git")
            && guard.path != metadata
            && guard.path != request.workspace.join(".git")
            && !request
                .policy
                .read_roots
                .iter()
                .any(|r| guard.path == r.join(".git"))
        {
            if guard.dir {
                mounts.extend([
                    "--tmpfs".into(),
                    guard.path.clone().into(),
                    "--remount-ro".into(),
                    guard.path.into(),
                ]);
            } else {
                mounts.extend(["--ro-bind".into(), "/dev/null".into(), guard.path.into()]);
            }
        }
    }
    result.args.splice(position..position, mounts);
    Ok(result)
}

pub(crate) struct Plan {
    pub runtime_files: tempfile::TempDir,
    pub args: Vec<OsString>,
    #[cfg_attr(not(test), allow(dead_code))]
    pub spec: InnerSpec,
}

pub(crate) fn plan(
    helper: &Path,
    workspace: &Path,
    policy: &Policy,
    argv: &[String],
    proxy_socket: Option<&Path>,
) -> Result<Plan> {
    let roots = resolve_roots(workspace, policy)?;
    let workspace = roots
        .iter()
        .find(|r| r.path == workspace.canonicalize().unwrap_or_default())
        .map_or_else(|| workspace.to_path_buf(), |r| r.path.clone());
    let guards = scan_guards(&roots, policy)?;
    let mut args: Vec<OsString> = [
        "--unshare-all",
        "--die-with-parent",
        "--new-session",
        "--cap-drop",
        "ALL",
        "--proc",
        "/proc",
        "--dev",
        "/dev",
        "--size",
        "536870912",
        "--tmpfs",
        "/tmp",
        "--dir",
        "/run",
        "--dir",
        "/home",
    ]
    .map(OsString::from)
    .into();
    for path in [
        "/usr",
        "/bin",
        "/sbin",
        "/lib",
        "/lib64",
        "/etc/ld.so.cache",
        "/etc/alternatives",
        "/etc/ssl",
    ] {
        if Path::new(path).exists() {
            args.extend(["--ro-bind".into(), path.into(), path.into()]);
        }
    }
    let runtime_files = tempfile::tempdir()?;
    let uid = unsafe { libc::geteuid() };
    let gid = unsafe { libc::getegid() };
    std::fs::write(
        runtime_files.path().join("passwd"),
        format!("operator:x:{uid}:{gid}:LayerAgent:/tmp:/bin/sh\n"),
    )?;
    std::fs::write(
        runtime_files.path().join("group"),
        format!("operator:x:{gid}:\n"),
    )?;
    for name in ["passwd", "group"] {
        args.extend([
            "--ro-bind".into(),
            runtime_files.path().join(name).into(),
            format!("/etc/{name}").into(),
        ]);
    }
    args.extend([
        "--ro-bind".into(),
        "/dev/null".into(),
        "/proc/1/cmdline".into(),
    ]);
    for root in &roots {
        args.extend([
            if root.write { "--bind" } else { "--ro-bind" }.into(),
            root.path.clone().into(),
            root.path.clone().into(),
        ]);
    }
    // Ancestors are mountpoints too: a workload cannot rename an ancestor
    // to move an unmasked secret into a path covered by an earlier inventory.
    let mut ancestors = std::collections::BTreeSet::new();
    for guard in &guards {
        for root in &roots {
            if guard.path.starts_with(&root.path) {
                for parent in guard
                    .path
                    .parent()
                    .into_iter()
                    .flat_map(Path::ancestors)
                    .take_while(|p| *p != root.path && p.starts_with(&root.path))
                {
                    ancestors.insert(parent.to_path_buf());
                }
            }
        }
    }
    for ancestor in ancestors {
        args.extend(["--bind".into(), ancestor.clone().into(), ancestor.into()]);
    }
    for root in &roots {
        for name in [".git", ".agents", ".layeragent"] {
            let absent = root.path.join(name);
            if root.write && !absent.exists() {
                args.extend([
                    "--tmpfs".into(),
                    absent.clone().into(),
                    "--remount-ro".into(),
                    absent.into(),
                ]);
            }
        }
    }
    for guard in &guards {
        match (guard.kind, guard.dir) {
            (GuardKind::Secret, true) => args.extend([
                "--tmpfs".into(),
                guard.path.clone().into(),
                "--remount-ro".into(),
                guard.path.clone().into(),
            ]),
            (GuardKind::Secret, false) => args.extend([
                "--ro-bind".into(),
                "/dev/null".into(),
                guard.path.clone().into(),
            ]),
            (GuardKind::Protected, _) => args.extend([
                "--ro-bind".into(),
                guard.path.clone().into(),
                guard.path.clone().into(),
            ]),
        }
    }
    let mut spec = InnerSpec {
        local_ipc: false,
        write_roots: roots
            .iter()
            .filter(|root| root.write)
            .map(|root| root.path.clone())
            .collect(),
        limits: policy.limits.clone(),
        proxy_socket: None,
        proxy_port: None,
    };
    if policy.network {
        let host_socket = proxy_socket
            .ok_or_else(|| anyhow::anyhow!("network policy requires the confined proxy"))?;
        args.extend([
            "--bind".into(),
            host_socket.into(),
            PROXY_SOCKET_IN_SANDBOX.into(),
        ]);
        spec.proxy_socket = Some(PROXY_SOCKET_IN_SANDBOX.into());
    }
    args.extend([
        "--ro-bind".into(),
        helper.into(),
        "/layeragent-helper".into(),
    ]);
    args.extend(["--chdir".into(), workspace.into(), "--".into()]);
    args.extend([
        "/layeragent-helper".into(),
        "__sandbox_inner".into(),
        serde_json::to_string(&spec)?.into(),
        "--".into(),
    ]);
    args.extend(argv.iter().map(OsString::from));
    Ok(Plan {
        args,
        spec,
        runtime_files,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rendered(plan: &Plan) -> Vec<String> {
        plan.args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }
    fn has_pair(args: &[String], flag: &str, path: &Path) -> bool {
        let path = path.to_string_lossy();
        args.windows(3)
            .any(|w| w[0] == flag && w[1] == path && w[2] == path)
    }

    #[test]
    fn multiple_roots_get_the_right_modes_and_protections() {
        let ws = tempfile::tempdir().unwrap();
        let docs = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        std::fs::create_dir(ws.path().join(".git")).unwrap();
        std::fs::create_dir_all(docs.path().join("private")).unwrap();
        std::fs::write(docs.path().join("private/key.pem"), "x").unwrap();
        std::fs::write(cache.path().join(".env"), "SECRET").unwrap();
        let policy = Policy {
            read_roots: vec![docs.path().into()],
            write_roots: vec![cache.path().into()],
            protected_paths: vec!["private".into()],
            ..Policy::default()
        };
        let p = plan(Path::new("/h"), ws.path(), &policy, &["true".into()], None).unwrap();
        let args = rendered(&p);
        let (ws_c, docs_c, cache_c) = (
            ws.path().canonicalize().unwrap(),
            docs.path().canonicalize().unwrap(),
            cache.path().canonicalize().unwrap(),
        );
        assert!(has_pair(&args, "--bind", &ws_c));
        assert!(has_pair(&args, "--ro-bind", &docs_c));
        assert!(has_pair(&args, "--bind", &cache_c));
        assert!(has_pair(&args, "--ro-bind", &ws_c.join(".git")));
        assert!(has_pair(&args, "--ro-bind", &docs_c.join("private")));
        assert!(args.windows(3).any(|w| w[0] == "--ro-bind"
            && w[1] == "/dev/null"
            && w[2] == cache_c.join(".env").to_string_lossy()));
        assert_eq!(p.spec.write_roots, vec![ws_c.clone(), cache_c.clone()]);
        // Read-only mounts precede writable ones.
        let ro = args
            .iter()
            .position(|a| *a == docs_c.to_string_lossy())
            .unwrap();
        let rw = args
            .iter()
            .position(|a| *a == cache_c.to_string_lossy())
            .unwrap();
        assert!(ro < rw);
    }

    #[test]
    fn read_only_policy_has_no_workspace_write_root() {
        let ws = tempfile::tempdir().unwrap();
        let policy = Policy {
            write: false,
            ..Policy::default()
        };
        let p = plan(Path::new("/h"), ws.path(), &policy, &["true".into()], None).unwrap();
        assert!(p.spec.write_roots.is_empty());
    }

    #[test]
    fn network_requires_proxy_and_binds_its_socket() {
        let ws = tempfile::tempdir().unwrap();
        let policy = Policy {
            network: true,
            allow_domains: vec!["example.com".into()],
            ..Policy::default()
        };
        assert!(plan(Path::new("/h"), ws.path(), &policy, &["true".into()], None).is_err());
        let p = plan(
            Path::new("/h"),
            ws.path(),
            &policy,
            &["true".into()],
            Some(Path::new("/tmp/x.sock")),
        )
        .unwrap();
        assert_eq!(
            p.spec.proxy_socket.as_deref(),
            Some(Path::new(PROXY_SOCKET_IN_SANDBOX))
        );
        assert!(rendered(&p).iter().any(|a| a == "--unshare-all"));
    }

    #[test]
    fn special_filesystems_and_filesystem_root_are_rejected() {
        let ws = tempfile::tempdir().unwrap();
        for bad in ["/", "/proc", "/sys"] {
            let policy = Policy {
                read_roots: vec![bad.into()],
                ..Policy::default()
            };
            assert!(plan(Path::new("/h"), ws.path(), &policy, &["true".into()], None).is_err());
        }
    }
}
