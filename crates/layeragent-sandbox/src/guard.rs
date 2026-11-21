//! Platform-independent decisions about what a sandbox must hide or freeze.
// Only the Linux mount plan resolves roots and scans guards; other platforms use
// the shared types only, in production and in test builds alike.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]
use anyhow::{Result, ensure};
use layeragent_config::Policy;
use std::path::{Path, PathBuf};

const INVENTORY_LIMIT: usize = 200_000;
/// Entries buffered for one directory while walking; bounds walker memory.
#[cfg(target_os = "linux")]
const DIRECTORY_LIMIT: usize = 1_000_000;
/// Longest absolute path used as a mount target. Bubblewrap prefixes targets with
/// its staging root and resolves them as strings, so stay well below `PATH_MAX`.
#[cfg(target_os = "linux")]
const MASKABLE_PATH: usize = 2048;
const DEFAULT_PROTECTED: [&str; 5] = [".git", ".agents", ".layeragent", "AGENTS.md", "GEMINI.md"];

#[derive(Clone, Debug)]
pub(crate) struct RootSpec {
    pub path: PathBuf,
    pub write: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum GuardKind {
    /// Must be unreadable and unwritable.
    Secret,
    /// Must stay readable but immutable.
    Protected,
}

#[derive(Clone, Debug)]
pub(crate) struct Guard {
    pub path: PathBuf,
    pub kind: GuardKind,
    pub dir: bool,
}

fn canonical_root(path: &Path) -> Result<PathBuf> {
    let path = path.canonicalize()?;
    ensure!(
        path.is_dir() && path.parent().is_some(),
        "sandbox roots must be existing non-root directories: {}",
        path.display()
    );
    ensure!(
        !["/proc", "/sys", "/dev", "/run"]
            .iter()
            .any(|special| path.starts_with(special)),
        "sandbox root {} is a special filesystem",
        path.display()
    );
    Ok(path)
}

/// Workspace plus extra roots, read-only ones first so nested writable roots win.
pub(crate) fn resolve_roots(workspace: &Path, policy: &Policy) -> Result<Vec<RootSpec>> {
    let mut roots = vec![RootSpec {
        path: canonical_root(workspace)?,
        write: policy.write,
    }];
    for path in &policy.read_roots {
        roots.push(RootSpec {
            path: canonical_root(path)?,
            write: false,
        });
    }
    for path in &policy.write_roots {
        roots.push(RootSpec {
            path: canonical_root(path)?,
            write: true,
        });
    }
    roots.sort_by_key(|root| root.write);
    Ok(roots)
}

fn is_secret(name: &str) -> bool {
    layeragent_config::is_secret_path_component(name)
}

/// A protected entry is either a bare name matching anywhere, or a path relative to its root.
fn is_protected(name: &str, relative: &Path, extra: &[String]) -> bool {
    name.starts_with(".layeragent-quarantine-")
        || DEFAULT_PROTECTED.contains(&name)
        || extra.iter().any(|entry| {
            if entry.contains('/') {
                relative == Path::new(entry.trim_matches('/'))
            } else {
                entry == name
            }
        })
}

/// One directory entry seen by [`walk`]. `parent` is an open handle on the
/// directory that contains it, so callers can act on the entry with `*at`
/// system calls whatever its depth.
#[cfg(target_os = "linux")]
pub(crate) struct Entry<'a> {
    pub parent: &'a std::fs::File,
    pub name: &'a std::ffi::OsStr,
    pub relative: &'a Path,
    pub file_type: std::fs::FileType,
}

/// A readable, length-bounded form of a workspace-relative path for errors.
fn describe(relative: &Path) -> String {
    const SHOWN: usize = 160;
    let text = relative.to_string_lossy();
    if text.len() <= SHOWN {
        return text.into_owned();
    }
    let mut cut = SHOWN;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}... ({} bytes)", &text[..cut], text.len())
}

/// Path of an open descriptor that the kernel resolves from the descriptor itself,
/// never from the (possibly longer than `PATH_MAX`) directory name.
#[cfg(target_os = "linux")]
fn fd_path(dir: &std::fs::File, name: &std::ffi::OsStr) -> PathBuf {
    use std::os::fd::AsRawFd;
    Path::new("/proc/self/fd")
        .join(dir.as_raw_fd().to_string())
        .join(name)
}

#[cfg(target_os = "linux")]
fn open_dir_at(dir: &std::fs::File, name: &std::ffi::OsStr) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(fd_path(dir, name))
}

#[cfg(target_os = "linux")]
fn identity(dir: &std::fs::File) -> std::io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let metadata = dir.metadata()?;
    Ok((metadata.dev(), metadata.ino()))
}

/// Walks `root` without following symlinks, using directory descriptors rather
/// than full paths, so trees deeper than `PATH_MAX` are still audited. Only one
/// directory descriptor is held at a time: the walk returns to a parent through
/// `..` and verifies its identity, failing if the tree is moved underneath it.
/// `visit` returns whether to descend into a directory entry.
#[cfg(target_os = "linux")]
pub(crate) fn walk(
    root: &std::fs::File,
    mut visit: impl FnMut(&Entry) -> Result<bool>,
) -> Result<()> {
    use anyhow::Context;
    use std::ffi::{OsStr, OsString};
    struct Frame {
        identity: (u64, u64),
        pending: Vec<(OsString, std::fs::FileType)>,
    }
    let list = |dir: &std::fs::File, relative: &Path| -> Result<Frame> {
        let unreadable = || {
            format!(
                "cannot inventory workspace directory '{}'; fix its permissions or remove it",
                describe(relative)
            )
        };
        let mut pending = Vec::new();
        for entry in std::fs::read_dir(fd_path(dir, OsStr::new("."))).with_context(unreadable)? {
            let entry = entry.with_context(unreadable)?;
            ensure!(
                pending.len() < DIRECTORY_LIMIT,
                "workspace directory '{}' holds more than {DIRECTORY_LIMIT} entries; remove generated files",
                describe(relative)
            );
            pending.push((
                entry.file_name(),
                entry.file_type().with_context(unreadable)?,
            ));
        }
        // Visit in name order so audits are reproducible.
        pending.sort_by(|a, b| b.0.cmp(&a.0));
        Ok(Frame {
            identity: identity(dir)?,
            pending,
        })
    };
    let mut relative = PathBuf::new();
    let mut current = root.try_clone()?;
    let mut stack = vec![list(&current, &relative)?];
    while let Some(frame) = stack.last_mut() {
        let Some((name, file_type)) = frame.pending.pop() else {
            stack.pop();
            if let Some(parent) = stack.last() {
                let up = open_dir_at(&current, OsStr::new(".."))?;
                ensure!(
                    identity(&up)? == parent.identity,
                    "workspace directory '{}' moved during inventory; retry when no other tool is running",
                    describe(&relative)
                );
                relative.pop();
                current = up;
            }
            continue;
        };
        relative.push(&name);
        let descend = visit(&Entry {
            parent: &current,
            name: &name,
            relative: &relative,
            file_type,
        })?;
        if descend && file_type.is_dir() {
            let child = open_dir_at(&current, &name).with_context(|| {
                format!(
                    "cannot open workspace directory '{}'; fix its permissions or remove it",
                    describe(&relative)
                )
            })?;
            let frame = list(&child, &relative)?;
            current = child;
            stack.push(frame);
        } else {
            relative.pop();
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn open_root(path: &Path) -> Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    Ok(std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?)
}

/// Finds secrets and protected metadata inside every root. Symlinked guards are refused
/// because they could redirect a mask onto an unrelated target.
#[cfg(target_os = "linux")]
pub(crate) fn scan_guards(roots: &[RootSpec], policy: &Policy) -> Result<Vec<Guard>> {
    use anyhow::Context;
    let mut budget = INVENTORY_LIMIT;
    let mut guards = Vec::new();
    for root in roots {
        ensure!(
            !root.path.join(".layeragent-quarantine-required").exists(),
            "workspace requires operator review after incomplete metadata quarantine; inspect it before removing .layeragent-quarantine-required"
        );
        // Relative directories hidden wholesale because a guard below them is too
        // deep to address with a mount.
        let mut hidden: Vec<PathBuf> = Vec::new();
        walk(&open_root(&root.path)?, |entry| {
            if hidden.iter().any(|h| entry.relative.starts_with(h)) {
                return Ok(false);
            }
            ensure!(
                budget > 0,
                "sandbox inventory exceeds 200000 entries; the operator must narrow the workspace or remove generated files"
            );
            budget -= 1;
            let name = entry.name.to_string_lossy();
            let kind = if is_secret(&name) {
                GuardKind::Secret
            } else if is_protected(&name, entry.relative, &policy.protected_paths) {
                GuardKind::Protected
            } else {
                return Ok(true);
            };
            ensure!(
                !entry.file_type.is_symlink(),
                "guarded path is a symlink; the operator must remove the link before tools can start"
            );
            let path = root.path.join(entry.relative);
            if path.as_os_str().len() <= MASKABLE_PATH {
                let dir = entry.file_type.is_dir();
                guards.push(Guard { path, kind, dir });
                return Ok(false);
            }
            // Masks are bubblewrap mounts addressed by absolute path, which the
            // kernel cannot resolve beyond PATH_MAX. Hide the deepest ancestor that
            // can be mounted instead: stricter than the guard, and never a wedge.
            let ancestor = maskable_ancestor(&root.path, entry.relative).with_context(|| {
                format!(
                    "guarded path '{}' cannot be masked; move or remove it",
                    describe(entry.relative)
                )
            })?;
            eprintln!(
                "LayerAgent: '{}' is nested too deeply to mask on its own; hiding '{}' from tools",
                describe(entry.relative),
                describe(&ancestor)
            );
            guards.push(Guard {
                path: root.path.join(&ancestor),
                kind: GuardKind::Secret,
                dir: true,
            });
            hidden.push(ancestor);
            Ok(false)
        })?;
    }
    Ok(guards)
}

/// Longest proper ancestor of `relative` (below `root`) whose absolute path a
/// mount can still address.
#[cfg(target_os = "linux")]
fn maskable_ancestor(root: &Path, relative: &Path) -> Result<PathBuf> {
    let mut ancestor = PathBuf::new();
    let mut fitting = None;
    let parent = relative.parent().unwrap_or(Path::new(""));
    for component in parent.components() {
        ancestor.push(component);
        if root.join(&ancestor).as_os_str().len() > MASKABLE_PATH {
            break;
        }
        fitting = Some(ancestor.clone());
    }
    fitting.ok_or_else(|| {
        anyhow::anyhow!("no ancestor below the sandbox root fits the mount path limit")
    })
}

/// Preserve newly created nested Git metadata under a non-executable, protected
/// name when a writable workload ends (including cancellation). Existing operator
/// repositories are never moved. This is defense in depth; broker Git is confined.
#[cfg(target_os = "linux")]
pub(crate) struct MetadataAudit {
    roots: Vec<(std::fs::File, PathBuf)>,
    known: std::collections::BTreeSet<PathBuf>,
    absent: std::collections::BTreeSet<PathBuf>,
    finished: std::cell::Cell<bool>,
}
#[cfg(target_os = "linux")]
impl MetadataAudit {
    pub fn capture(workspace: &Path, policy: &Policy) -> Result<Self> {
        use std::os::unix::fs::OpenOptionsExt;
        let roots = resolve_roots(workspace, policy)?;
        let known = scan_guards(&roots, policy)?
            .into_iter()
            .filter(|g| g.path.file_name().is_some_and(|n| n == ".git"))
            .map(|g| g.path)
            .collect();
        let absent = roots
            .iter()
            .filter(|r| r.write)
            .flat_map(|r| [".git", ".agents", ".layeragent"].map(|n| r.path.join(n)))
            .filter(|p| !p.exists())
            .collect();
        let roots = roots
            .into_iter()
            .filter(|r| r.write)
            .map(|r| {
                Ok((
                    std::fs::OpenOptions::new()
                        .read(true)
                        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
                        .open(&r.path)?,
                    r.path,
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            roots,
            known,
            absent,
            finished: std::cell::Cell::new(false),
        })
    }
    pub fn finish(&self) -> Result<()> {
        if self.finished.get() {
            return Ok(());
        }
        use std::os::fd::AsRawFd;
        for (root, path) in &self.roots {
            let mut count = 0usize;
            // Each entry is handled through its parent directory descriptor, which
            // the walker opened beneath `root` without following symlinks; no full
            // path is resolved, so arbitrarily deep trees are audited too.
            walk(root, |entry| {
                count += 1;
                if count == INVENTORY_LIMIT + 1 {
                    eprintln!(
                        "LayerAgent: post-execution inventory exceeds launch limit; completing metadata quarantine. Narrow the workspace before the next launch."
                    );
                }
                let name = entry.name.to_string_lossy();
                if name != ".git" {
                    // Masked or frozen subtrees were immutable during the run.
                    return Ok(!(is_secret(&name) || is_protected(&name, Path::new(""), &[])));
                }
                if self.known.contains(&path.join(entry.relative)) {
                    return Ok(false);
                }
                let parent = entry.parent.as_raw_fd();
                // Bubblewrap creates an empty host mountpoint for a missing root
                // .git. Remove only that empty directory, preserving any contents.
                // SAFETY: valid directory descriptor and NUL-terminated name.
                if entry.relative == Path::new(".git")
                    && unsafe { libc::unlinkat(parent, c".git".as_ptr(), libc::AT_REMOVEDIR) } == 0
                {
                    return Ok(false);
                }
                let destination = std::ffi::CString::new(format!(
                    ".layeragent-quarantine-{}",
                    layeragent_protocol::new_id()
                ))?;
                // SAFETY: valid directory descriptors and NUL-terminated names.
                let result = unsafe {
                    libc::renameat2(
                        parent,
                        c".git".as_ptr(),
                        parent,
                        destination.as_ptr(),
                        libc::RENAME_NOREPLACE,
                    )
                };
                ensure!(
                    result == 0,
                    "new Git metadata at '{}' could not be quarantined; operator review required",
                    describe(entry.relative)
                );
                eprintln!(
                    "LayerAgent: newly created Git metadata preserved under a .layeragent-quarantine-* name; operator review required before restoring it."
                );
                Ok(false)
            })?;
            for name in [".git", ".agents", ".layeragent"] {
                if self.absent.contains(&path.join(name)) {
                    let name = std::ffi::CString::new(name)?;
                    // Only remove empty mountpoint directories absent at launch.
                    unsafe {
                        libc::unlinkat(root.as_raw_fd(), name.as_ptr(), libc::AT_REMOVEDIR);
                    }
                }
            }
        }
        self.finished.set(true);
        Ok(())
    }
}
#[cfg(target_os = "linux")]
impl Drop for MetadataAudit {
    fn drop(&mut self) {
        if let Err(error) = self.finish() {
            use std::os::unix::fs::OpenOptionsExt;
            for (_, root) in &self.roots {
                let _ = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(root.join(".layeragent-quarantine-required"));
            }
            eprintln!("LayerAgent: {error}; workspace blocked pending operator metadata review");
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    /// Builds `dd/dd/...` deeper than `PATH_MAX` through directory descriptors,
    /// as a workload inside the sandbox can with relative `mkdir`/`chdir`.
    fn deep(root: &Path, levels: usize) -> std::fs::File {
        let mut dir = open_root(root).unwrap();
        for _ in 0..levels {
            std::fs::create_dir(fd_path(&dir, OsStr::new("dd"))).unwrap();
            dir = open_dir_at(&dir, OsStr::new("dd")).unwrap();
        }
        dir
    }
    const BEYOND_PATH_MAX: usize = 1600;

    #[test]
    fn trees_deeper_than_path_max_are_inventoried() {
        let ws = tempfile::tempdir().unwrap();
        let bottom = deep(ws.path(), BEYOND_PATH_MAX);
        std::fs::write(fd_path(&bottom, OsStr::new("file")), "x").unwrap();
        let roots = resolve_roots(ws.path(), &Policy::default()).unwrap();
        assert!(scan_guards(&roots, &Policy::default()).unwrap().is_empty());
        let mut deepest = 0;
        walk(&open_root(ws.path()).unwrap(), |entry| {
            deepest = deepest.max(entry.relative.components().count());
            Ok(true)
        })
        .unwrap();
        assert_eq!(deepest, BEYOND_PATH_MAX + 1);
    }

    #[test]
    fn secrets_too_deep_to_mount_over_hide_their_deepest_mountable_ancestor() {
        let ws = tempfile::tempdir().unwrap();
        std::fs::write(ws.path().join(".env"), "SECRET").unwrap();
        let bottom = deep(ws.path(), BEYOND_PATH_MAX);
        std::fs::write(fd_path(&bottom, OsStr::new(".env")), "SECRET").unwrap();
        std::fs::write(fd_path(&bottom, OsStr::new("id_rsa")), "SECRET").unwrap();
        let roots = resolve_roots(ws.path(), &Policy::default()).unwrap();
        let guards = scan_guards(&roots, &Policy::default()).unwrap();
        // The shallow secret is masked itself; both deep ones share one ancestor mask.
        assert_eq!(guards.len(), 2, "{guards:?}");
        let root = &roots[0].path;
        assert_eq!(guards[0].path, root.join(".env"));
        let hidden = &guards[1];
        assert!(hidden.dir && hidden.kind == GuardKind::Secret);
        assert!(hidden.path.as_os_str().len() <= MASKABLE_PATH);
        assert!(hidden.path.as_os_str().len() > MASKABLE_PATH - 3);
        assert!(hidden.path.starts_with(root.join("dd/dd")));
    }

    #[test]
    fn deep_new_git_metadata_is_quarantined_without_wedging_the_workspace() {
        let ws = tempfile::tempdir().unwrap();
        let policy = Policy::default();
        let audit = MetadataAudit::capture(ws.path(), &policy).unwrap();
        let bottom = deep(ws.path(), BEYOND_PATH_MAX);
        std::fs::create_dir(fd_path(&bottom, OsStr::new(".git"))).unwrap();
        std::fs::write(fd_path(&bottom, OsStr::new(".git")).join("config"), "x").unwrap();
        audit.finish().unwrap();
        drop(audit);
        let names: Vec<_> = std::fs::read_dir(fd_path(&bottom, OsStr::new(".")))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names.len(), 1, "{names:?}");
        assert!(names[0].starts_with(".layeragent-quarantine-"), "{names:?}");
        assert!(!ws.path().join(".layeragent-quarantine-required").exists());
        // The next launch still works: the deep quarantined copy is hidden.
        let roots = resolve_roots(ws.path(), &policy).unwrap();
        let guards = scan_guards(&roots, &policy).unwrap();
        assert_eq!(guards.len(), 1);
        assert!(guards[0].path.as_os_str().len() <= MASKABLE_PATH);
    }

    #[test]
    fn walker_refuses_to_follow_symlinked_directories() {
        let ws = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret"), "x").unwrap();
        std::os::unix::fs::symlink(outside.path(), ws.path().join("link")).unwrap();
        let mut seen = Vec::new();
        walk(&open_root(ws.path()).unwrap(), |entry| {
            seen.push(entry.relative.to_path_buf());
            Ok(true)
        })
        .unwrap();
        assert_eq!(seen, vec![PathBuf::from("link")]);
    }
}
