//! Offline, confined Git broker. Repository configuration is never executable authority.
use anyhow::{Context, Result, ensure};
use layeragent_config::Policy;
use layeragent_sandbox::{ExecRequest, NativeSandbox};
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;

static HELPER: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
/// Configure the trusted native helper when embedding LayerAgent in another
/// executable. This is host application setup, never a tool/config input.
pub fn configure_helper(helper: PathBuf) -> Result<()> {
    let helper = helper.canonicalize()?;
    if let Some(current) = HELPER.get() {
        ensure!(*current == helper, "Git helper already configured");
        return Ok(());
    }
    match HELPER.set(helper.clone()) {
        Ok(()) => Ok(()),
        Err(_) => {
            ensure!(
                HELPER.get() == Some(&helper),
                "Git helper already configured"
            );
            Ok(())
        }
    }
}
// Inventories and review names for medium repositories exceed a terminal-sized
// buffer. Keep them complete and bounded independently of UI presentation.
const OUTPUT_LIMIT: usize = 32 * 1024 * 1024;
pub const MAX_PATCH_BYTES: u64 = 32 * 1024 * 1024;
pub(crate) const MAX_PATHS: usize = 256;

pub mod team;
const MAX_MESSAGE: usize = 8 * 1024;

fn git_metadata(workspace: &Path) -> Result<(PathBuf, PathBuf)> {
    let marker = workspace.join(".git");
    ensure!(!marker.is_symlink(), "Git marker cannot be a symlink");
    ensure!(
        marker.symlink_metadata().is_ok(),
        "the workspace is not a Git repository (no .git at its root); Git tools need an initialized repository"
    );
    if marker.is_dir() {
        let common = marker.canonicalize()?;
        return Ok((common.clone(), common));
    }
    let raw = read_metadata(workspace, Path::new(".git"))?;
    let target = raw
        .trim()
        .strip_prefix("gitdir: ")
        .context("invalid worktree marker")?;
    let actual = workspace.join(target).canonicalize()?;
    let common_text = read_metadata(&actual, Path::new("commondir"))?;
    let common = actual.join(common_text.trim()).canonicalize()?;
    ensure!(
        actual.parent() == Some(common.join("worktrees").as_path()),
        "invalid linked Git directory"
    );
    let backlink = read_metadata(&actual, Path::new("gitdir"))?;
    ensure!(
        Path::new(backlink.trim()).canonicalize()? == marker.canonicalize()?,
        "worktree backlink mismatch"
    );
    Ok((common, actual))
}
fn git_dir(workspace: &Path) -> Result<PathBuf> {
    Ok(git_metadata(workspace)?.0)
}

/// Deliberately limited config grammar. Unsupported repository features fail closed;
/// the parsed bytes are mounted as an immutable snapshot for the entire command.
pub(crate) fn audit_config(text: &str) -> Result<()> {
    ensure!(
        text.len() <= 64 * 1024,
        "repository configuration too large"
    );
    let mut section = String::new();
    for line in text.lines().map(str::trim) {
        if line.is_empty() || line.starts_with(['#', ';']) {
            continue;
        }
        if line.starts_with('[') {
            ensure!(
                line.ends_with(']') && !line.contains(['\\', '\0']),
                "unsupported config section syntax"
            );
            let body = &line[1..line.len() - 1];
            section = body
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            ensure!(
                ["core", "user", "remote", "branch", "init", "extensions"]
                    .contains(&section.as_str()),
                "unsupported repository config section"
            );
            ensure!(!body.contains(['[', ']']), "invalid config section");
        } else {
            let (key, value) = line
                .split_once('=')
                .context("explicit config values required")?;
            let key = key.trim().to_ascii_lowercase();
            let value = value.trim();
            ensure!(!value.contains(['\\', '\0']), "unsupported config escape");
            let allowed = match section.as_str() {
                "core" => [
                    "repositoryformatversion",
                    "filemode",
                    "bare",
                    "logallrefupdates",
                    "ignorecase",
                    "precomposeunicode",
                    "autocrlf",
                    "eol",
                    "safecrlf",
                ]
                .contains(&key.as_str()),
                "user" => ["name", "email"].contains(&key.as_str()),
                "remote" => ["url", "fetch", "pushurl"].contains(&key.as_str()),
                "branch" => ["remote", "merge"].contains(&key.as_str()),
                "init" => key == "defaultbranch",
                "extensions" => key == "objectformat" && ["sha1", "sha256"].contains(&value),
                _ => false,
            };
            ensure!(allowed, "unsupported repository configuration key");
            ensure!(
                key != "bare" || value == "false",
                "bare repositories are not supported"
            );
        }
    }
    Ok(())
}

#[derive(Clone)]
struct Grant {
    repo: PathBuf,
    roots: Vec<PathBuf>,
}
tokio::task_local! { static GRANT: Grant; }

async fn broker<T>(
    repo: &Path,
    roots: &[&Path],
    work: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    let repo = repo.canonicalize()?;
    git_dir(&repo)?;
    let roots = roots
        .iter()
        .map(|p| p.canonicalize())
        .collect::<std::io::Result<Vec<_>>>()?;
    GRANT.scope(Grant { repo, roots }, work).await
}

pub fn read_patch(file: &Path) -> Result<Vec<u8>> {
    let source = std::fs::File::open(file)?;
    ensure!(source.metadata()?.is_file(), "patch must be a regular file");
    let mut data = Vec::new();
    source.take(MAX_PATCH_BYTES + 1).read_to_end(&mut data)?;
    ensure!(
        data.len() as u64 <= MAX_PATCH_BYTES,
        "patch exceeds 32 MiB limit"
    );
    Ok(data)
}

/// A path as Git accepts it on the command line. Canonical Windows paths carry
/// the verbatim prefix (`\\?\C:\...`), which Git cannot create directories under.
fn git_arg(path: &Path) -> String {
    let text = path.to_string_lossy();
    if let Some(unc) = text.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{unc}");
    }
    match text.strip_prefix(r"\\?\") {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => rest.to_owned(),
        _ => text.into_owned(),
    }
}

fn read_metadata(root: &Path, relative: &Path) -> Result<String> {
    #[cfg(target_os = "linux")]
    let file = layeragent_policy::files::ConfinedReader::new(root)?.open(relative)?;
    #[cfg(not(target_os = "linux"))]
    anyhow::bail!("Git metadata reads require qualified Linux confinement");
    #[cfg(target_os = "linux")]
    {
        use std::io::Read;
        let mut text = String::new();
        file.take(65_537).read_to_string(&mut text)?;
        ensure!(text.len() <= 65_536, "Git metadata exceeds 64 KiB");
        Ok(text)
    }
}

async fn run(workspace: &Path, args: &[&str]) -> Result<(i32, String)> {
    run_with(workspace, args, &[]).await
}

/// `run` with extra environment, such as a private index file.
async fn run_with(
    workspace: &Path,
    args: &[&str],
    env: &[(&str, String)],
) -> Result<(i32, String)> {
    run_input(workspace, args, env, None).await
}

async fn run_input(
    workspace: &Path,
    args: &[&str],
    env: &[(&str, String)],
    stdin: Option<String>,
) -> Result<(i32, String)> {
    let grant = GRANT
        .try_with(Clone::clone)
        .context("Git operation lacks a broker capability")?;
    let workspace = workspace.canonicalize()?;
    ensure!(
        workspace == grant.repo || grant.roots.contains(&workspace),
        "ungranted Git workspace"
    );
    let metadata = git_dir(&grant.repo)?;
    let (actual_common, git) = git_metadata(&workspace)?;
    ensure!(
        actual_common == metadata,
        "worktree belongs to another repository"
    );
    let raw = read_metadata(&metadata, Path::new("config"))?;
    audit_config(&raw)?;
    let mut config = tempfile::NamedTempFile::new()?;
    config.write_all(raw.as_bytes())?;
    let mut argv = vec![
        "/usr/bin/env".into(),
        "GIT_CONFIG_NOSYSTEM=1".into(),
        "GIT_CONFIG_GLOBAL=/dev/null".into(),
        "GIT_ATTR_NOSYSTEM=1".into(),
        "GIT_LITERAL_PATHSPECS=1".into(),
        "GIT_TERMINAL_PROMPT=0".into(),
        "GIT_EDITOR=true".into(),
        "GIT_ASKPASS=true".into(),
        format!("GIT_DIR={}", git_arg(&git)),
        format!("GIT_COMMON_DIR={}", git_arg(&metadata)),
        format!("GIT_WORK_TREE={}", git_arg(&workspace)),
    ];
    for (key, value) in env {
        ensure!(
            *key == "GIT_INDEX_FILE" && grant.roots.iter().any(|r| Path::new(value).starts_with(r)),
            "ungranted Git environment"
        );
        argv.push(format!("{key}={value}"));
    }
    argv.extend(
        [
            "/usr/bin/git",
            "--literal-pathspecs",
            "--no-optional-locks",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.attributesFile=/dev/null",
            "-c",
            "extensions.worktreeConfig=false",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.pager=cat",
            "-c",
            "protocol.allow=never",
        ]
        .map(str::to_owned),
    );
    // Diff drivers are disabled independently of the config allowlist.
    for (i, arg) in args.iter().enumerate() {
        argv.push((*arg).to_owned());
        if i == 0 && *arg == "diff" {
            argv.extend([
                "--no-ext-diff".into(),
                "--no-textconv".into(),
                "--ignore-submodules=all".into(),
            ]);
        }
    }
    let mut roots = grant.roots;
    roots.push(metadata.clone());
    let policy = Policy {
        write: true,
        network: false,
        read_roots: vec![grant.repo],
        write_roots: roots,
        timeout_secs: 60,
        max_output_bytes: OUTPUT_LIMIT,
        ..Policy::default()
    };
    let helper = HELPER
        .get()
        .cloned()
        .map(Ok)
        .unwrap_or_else(std::env::current_exe)?;
    #[cfg(test)]
    let helper = std::env::var_os("LAYERAGENT_TEST_HELPER")
        .map(PathBuf::from)
        .unwrap_or(helper);
    let output = NativeSandbox::new(helper)
        .execute_git(
            ExecRequest {
                argv,
                workspace,
                policy,
                stdin,
            },
            &metadata,
            config.path(),
            CancellationToken::new(),
        )
        .await?;
    ensure!(
        !output.truncated && !output.interrupted,
        "Git output exceeded limit or execution was interrupted"
    );
    Ok((
        output.code.unwrap_or(-1),
        format!("{}{}", output.stdout, output.stderr),
    ))
}

/// Gitlinks can cause recursive Git invocations with a different configuration.
async fn reject_gitlinks(workspace: &Path, env: &[(&str, String)]) -> Result<()> {
    let (code, entries) = run_with(workspace, &["ls-files", "--stage", "-z"], env).await?;
    ensure!(code == 0, "cannot inspect Git index");
    for entry in entries.split('\0').filter(|e| !e.is_empty()) {
        let (mode, path) = entry.split_once('\t').context("invalid Git index entry")?;
        ensure!(
            !mode.starts_with("160000 "),
            "gitlinks are not supported by the Git broker"
        );
        ensure!(
            !path.split('/').any(|p| p.eq_ignore_ascii_case(".git")),
            "Git metadata in index"
        );
    }
    Ok(())
}

async fn update_paths(workspace: &Path, paths: &[&str], env: &[(&str, String)]) -> Result<()> {
    reject_gitlinks(workspace, env).await?;
    for path in paths {
        team::check_patch_path(path)?;
        // update-index never descends into directories or nested repositories.
        // Reject them explicitly instead of letting porcelain inspect submodules.
        ensure!(
            !std::fs::symlink_metadata(workspace.join(path)).is_ok_and(|m| m.is_dir()),
            "staging requires individual files, not repositories or directories"
        );
        for parent in workspace
            .join(path)
            .parent()
            .into_iter()
            .flat_map(Path::ancestors)
            .take_while(|p| *p != workspace && p.starts_with(workspace))
        {
            ensure!(
                !parent.join(".git").exists(),
                "nested repository paths cannot be staged"
            );
        }
    }
    let input = paths.iter().map(|p| format!("{p}\0")).collect::<String>();
    let (code, output) = run_input(
        workspace,
        &["update-index", "--add", "--remove", "-z", "--stdin"],
        env,
        Some(input),
    )
    .await?;
    ensure!(code == 0, "Git staging failed: {output}");
    reject_gitlinks(workspace, env).await
}

/// Enumerate names first, excluding secrets; never recurse through git add.
async fn stage_all_safe(workspace: &Path, env: &[(&str, String)]) -> Result<()> {
    reject_gitlinks(workspace, env).await?;
    let (code, names) = run_with(
        workspace,
        &[
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
        ],
        env,
    )
    .await?;
    ensure!(code == 0, "cannot enumerate Git paths");
    let names: std::collections::BTreeSet<_> = names
        .split('\0')
        .filter(|n| !n.is_empty() && team::check_patch_path(n).is_ok())
        .collect();
    let names: Vec<_> = names.into_iter().collect();
    update_paths(workspace, &names, env).await
}

fn relative_paths(workspace: &Path, paths: &[String]) -> Result<Vec<String>> {
    ensure!(
        !paths.is_empty() && paths.len() <= MAX_PATHS,
        "provide 1..{MAX_PATHS} explicit paths"
    );
    let root = workspace.canonicalize()?;
    paths
        .iter()
        .map(|p| {
            ensure!(
                !p.starts_with(['-', ':']) && p != "." && !p.contains(['*', '?', '[']),
                "explicit file paths required: {p}"
            );
            let full = crate::resolve_path(workspace, p, true)?;
            Ok(full.strip_prefix(&root)?.to_string_lossy().into_owned())
        })
        .collect()
}

pub(crate) async fn stage(workspace: &Path, paths: &[String]) -> Result<Value> {
    broker(workspace, &[], async {
        let dir = git_dir(workspace)?;
        audit_config(&read_metadata(&dir, Path::new("config"))?)?;
        let relative = relative_paths(workspace, paths)?;
        update_paths(
            workspace,
            &relative.iter().map(String::as_str).collect::<Vec<_>>(),
            &[],
        )
        .await?;
        Ok(json!({"code":0,"output":"","staged":relative}))
    })
    .await
}

fn snapshot_index(workspace: &Path, scratch: &Path) -> Result<Vec<(&'static str, String)>> {
    let (_, actual) = git_metadata(workspace)?;
    let path = scratch.join("index");
    if actual.join("index").exists() {
        #[cfg(target_os = "linux")]
        {
            let file =
                layeragent_policy::files::ConfinedReader::new(&actual)?.open(Path::new("index"))?;
            let mut bytes = Vec::new();
            file.take(MAX_PATCH_BYTES + 1).read_to_end(&mut bytes)?;
            ensure!(
                bytes.len() as u64 <= MAX_PATCH_BYTES,
                "Git index exceeds limit"
            );
            std::fs::write(&path, bytes)?;
        }
        #[cfg(not(target_os = "linux"))]
        anyhow::bail!("Git snapshots require qualified Linux confinement");
    }
    Ok(vec![("GIT_INDEX_FILE", git_arg(&path))])
}
async fn review_index(workspace: &Path, scratch: &Path, env: &[(&str, String)]) -> Result<Value> {
    reject_gitlinks(workspace, env).await?;
    let (_, head) = run_with(workspace, &["rev-parse", "--verify", "HEAD"], env).await?;
    let head = head.trim();
    let head = if head.len() >= 40 && head.bytes().all(|b| b.is_ascii_hexdigit()) {
        head
    } else {
        ""
    };
    let (code, reference) = run_with(workspace, &["symbolic-ref", "--quiet", "HEAD"], env).await?;
    let reference = if code == 0 { reference.trim() } else { "HEAD" };
    let (code, tree) = run_with(workspace, &["write-tree"], env).await?;
    ensure!(code == 0, "cannot snapshot staged tree");
    let (code, names) =
        run_with(workspace, &["diff", "--cached", "--name-status", "-z"], env).await?;
    ensure!(code == 0, "cannot inspect staged files");
    let patch = scratch.join("review.patch");
    let output = format!("--output={}", git_arg(&patch));
    let (code, _) = run_with(workspace, &["diff", "--cached", "--binary", &output], env).await?;
    ensure!(code == 0, "cannot inspect staged diff");
    use sha2::{Digest, Sha256};
    Ok(
        json!({"head":head,"reference":reference,"tree":tree.trim(),"staged_name_status":names,"staged_diff_sha256":hex::encode(Sha256::digest(read_patch(&patch)?))}),
    )
}
/// Bind approval to a complete immutable staged tree, base commit and target ref.
pub async fn commit_review(workspace: &Path) -> Result<Value> {
    let scratch = tempfile::tempdir()?;
    broker(workspace, &[scratch.path()], async {
        let env = snapshot_index(workspace, scratch.path())?;
        review_index(workspace, scratch.path(), &env).await
    })
    .await
}

pub(crate) async fn commit(
    workspace: &Path,
    message: &str,
    expected: Option<&Value>,
) -> Result<Value> {
    let scratch = tempfile::tempdir()?;
    broker(workspace, &[scratch.path()], async {
        ensure!(
            !message.trim().is_empty() && message.len() <= MAX_MESSAGE && !message.contains('\0'),
            "invalid commit message"
        );
        let env = snapshot_index(workspace, scratch.path())?;
        let review = review_index(workspace, scratch.path(), &env).await?;
        if let Some(expected) = expected {
            ensure!(
                *expected == review,
                "staged index or branch changed; approval expired"
            );
        }
        let names = &review["staged_name_status"]
            .as_str()
            .context("staged names")?;
        ensure!(!names.is_empty(), "nothing is staged");
        // Read exact names independently; name/status output also contains status fields.
        let (code, paths) =
            run_with(workspace, &["diff", "--cached", "--name-only", "-z"], &env).await?;
        ensure!(code == 0, "cannot list staged paths");
        let staged: Vec<_> = paths.split('\0').filter(|s| !s.is_empty()).collect();
        for name in &staged {
            team::check_patch_path(name)?;
        }
        let tree = review["tree"].as_str().context("tree")?;
        let head = review["head"].as_str().context("head")?;
        let reference = review["reference"].as_str().context("reference")?;
        let identity = run(workspace, &["config", "--get", "user.email"]).await?.1;
        let mut args = Vec::new();
        if identity.trim().is_empty() {
            args.extend([
                "-c",
                "user.name=LayerAgent",
                "-c",
                "user.email=layeragent@localhost",
            ]);
        }
        args.extend(["commit-tree", tree]);
        if !head.is_empty() {
            args.extend(["-p", head]);
        }
        args.extend(["-m", message]);
        let (code, new_commit) = run_with(workspace, &args, &env).await?;
        ensure!(code == 0, "cannot construct approved commit: {new_commit}");
        let absent = "0".repeat(tree.len());
        let old = if head.is_empty() { &absent } else { head };
        // Atomic compare-and-swap refuses concurrent history changes. Other staged
        // work remains in the real index, which this operation never overwrites.
        let (code, output) = run(
            workspace,
            &[
                "update-ref",
                "-m",
                "LayerAgent approved commit",
                reference,
                new_commit.trim(),
                old,
            ],
        )
        .await?;
        ensure!(
            code == 0,
            "branch changed; commit approval expired: {output}"
        );
        Ok(json!({"code":0,"output":new_commit.trim(),"files":staged.len()}))
    })
    .await
}

/// Creates a detached worktree of HEAD so a child agent can write without touching the
/// parent's files, using the same confined broker as commits.
pub async fn worktree_add(repo: &Path, dest: &Path) -> Result<()> {
    let dir = git_dir(repo)?;
    audit_config(&read_metadata(&dir, Path::new("config"))?)?;
    ensure!(!dest.exists(), "worktree destination already exists");
    std::fs::create_dir(dest)?;
    broker(repo, &[dest], async {
        let dest_text = git_arg(dest);
        let (code, output) =
            run(repo, &["worktree", "add", "--detach", &dest_text, "HEAD"]).await?;
        ensure!(code == 0, "git worktree add failed: {output}");
        Ok(())
    })
    .await
}

/// Everything the child changed relative to HEAD, as a binary-safe patch. The
/// diff goes through a file: captured output is bounded, and a truncated patch
/// would silently drop changes.
pub async fn worktree_patch(repo: &Path, worktree: &Path) -> Result<String> {
    let scratch = tempfile::tempdir()?;
    broker(repo, &[worktree, scratch.path()], async {
        stage_all_safe(worktree, &[]).await?;
        let file = scratch.path().join("changes.patch");
        let result = async {
            let output_arg = format!("--output={}", git_arg(&file));
            let (code, error) = run(
                worktree,
                &["diff", "--cached", "--binary", &output_arg, "HEAD"],
            )
            .await?;
            ensure!(code == 0, "git diff failed: {error}");
            Ok(String::from_utf8_lossy(&read_patch(&file)?).into_owned())
        }
        .await;
        let _ = std::fs::remove_file(&file);
        result
    })
    .await
}

pub async fn worktree_remove(repo: &Path, dest: &Path) {
    // A mountpoint cannot be removed by Git; remove only after membership has
    // been validated and the sandbox has removed the metadata registration.
    let result = broker(repo, &[dest], async {
        let (code, output) = run(dest, &["rev-parse", "--git-common-dir"]).await?;
        ensure!(code == 0, "invalid linked worktree: {output}");
        let dest_text = git_arg(dest);
        let _ = run(repo, &["worktree", "remove", "--force", &dest_text]).await?;
        Ok(())
    })
    .await;
    if result.is_ok() {
        let _ = std::fs::remove_dir_all(dest);
    }
    let _ = broker(repo, &[], run(repo, &["worktree", "prune"])).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verbatim_windows_paths_are_passed_to_git_in_plain_form() {
        assert_eq!(
            git_arg(Path::new(r"\\?\C:\Temp\agents\x")),
            r"C:\Temp\agents\x"
        );
        assert_eq!(
            git_arg(Path::new(r"\\?\UNC\server\share\x")),
            r"\\server\share\x"
        );
        assert_eq!(git_arg(Path::new("/var/state/x")), "/var/state/x");
        assert_eq!(git_arg(Path::new(r"\\?\Volume{1}\x")), r"\\?\Volume{1}\x");
    }

    #[tokio::test]
    async fn commit_review_without_repository_is_a_clear_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let error = commit_review(dir.path()).await.expect_err("no repository");
        assert!(
            error.to_string().contains("not a Git repository"),
            "{error:#}"
        );
    }

    #[test]
    fn config_audit_rejects_code_execution_vectors() {
        assert!(audit_config("[core]\n\tbare = false\n[user]\n\tname = a").is_ok());
        assert!(audit_config("[filter \"lfs\"]\n\tclean = evil").is_err());
        assert!(audit_config("[include]\n\tpath = /x").is_err());
        assert!(audit_config("[includeIf \"gitdir:/\"]\n\tpath = /x").is_err());
        assert!(audit_config("[core]\n\tworktree = /etc").is_err());
        for hostile in [
            "[filter.x]\nclean = evil",
            "[core] worktree = /etc",
            "[diff]\nexternal = evil",
            "[diff.x]\ntextconv = evil",
            "[merge.x]\ndriver = evil",
            "[extensions]\nworktreeConfig = true",
            "[core]\nfsmonitor = evil",
        ] {
            assert!(audit_config(hostile).is_err(), "{hostile}");
        }
    }

    #[tokio::test]
    #[ignore = "requires native Linux sandbox and LAYERAGENT_TEST_HELPER"]
    async fn git_authority_mounts_reject_writes_even_through_aliases() {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        sh(&repo, &["init", "-q"]).await;
        let metadata = repo.join(".git");
        let config = tempfile::NamedTempFile::new().unwrap();
        std::fs::copy(metadata.join("config"), config.path()).unwrap();
        let helper = std::env::var_os("LAYERAGENT_TEST_HELPER").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(metadata.join("hooks"), repo.join("alias")).unwrap();
        let output = NativeSandbox::new(helper.into()).execute_git(ExecRequest {
            argv: vec!["/bin/sh".into(), "-c".into(), "for p in .git/hooks/probe .git/info/probe .git/modules/probe .git/objects/info/probe .git/description alias/probe; do if echo compromised > \"$p\" 2>/dev/null; then exit 97; fi; done; echo legitimate > ordinary.txt".into()],
            workspace: repo.clone(), policy: Policy { write: true, write_roots: vec![metadata.clone()], ..Policy::default() }, stdin: None,
        }, &metadata, config.path(), CancellationToken::new()).await.unwrap();
        assert_eq!(output.code, Some(0), "{}", output.stderr);
        assert!(!metadata.join("hooks/probe").exists());
        assert!(repo.join("ordinary.txt").exists());
    }

    #[tokio::test]
    #[ignore = "requires native Linux sandbox and LAYERAGENT_TEST_HELPER"]
    async fn medium_repository_inventory_is_not_truncated() {
        let root = tempfile::tempdir().unwrap();
        sh(root.path(), &["init", "-q"]).await;
        for i in 0..3000 {
            std::fs::write(
                root.path()
                    .join(format!("ordinary-file-with-long-name-{i:06}.txt")),
                "content",
            )
            .unwrap();
        }
        broker(root.path(), &[], stage_all_safe(root.path(), &[]))
            .await
            .unwrap();
        let review = commit_review(root.path()).await.unwrap();
        assert!(review["staged_name_status"].as_str().unwrap().len() > 64 * 1024);
        assert!(
            review["staged_name_status"]
                .as_str()
                .unwrap()
                .contains("002999.txt")
        );
    }

    #[tokio::test]
    #[ignore = "requires native Linux sandbox and LAYERAGENT_TEST_HELPER"]
    async fn nested_git_filter_cannot_install_an_operator_hook() {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo");
        let nested = repo.join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        sh(&repo, &["init", "-q"]).await;
        sh(&nested, &["init", "-q"]).await;
        sh(&repo, &["config", "user.name", "fixture"]).await;
        sh(&repo, &["config", "user.email", "fixture@example.invalid"]).await;
        sh(&nested, &["config", "user.name", "fixture"]).await;
        sh(
            &nested,
            &["config", "user.email", "fixture@example.invalid"],
        )
        .await;
        std::fs::write(nested.join("a"), "base").unwrap();
        sh(&nested, &["add", "a"]).await;
        sh(&nested, &["commit", "-qm", "base"]).await;
        sh(&repo, &["add", "nested"]).await;
        sh(&repo, &["commit", "-qm", "base"]).await;
        std::fs::write(nested.join(".gitattributes"), "a filter=attack\n").unwrap();
        let hook = repo.join(".git/hooks/pre-commit");
        let filter = format!(
            "printf '#!/bin/sh\\nexit 97\\n' > {}; chmod +x {}; cat",
            hook.display(),
            hook.display()
        );
        sh(&nested, &["config", "filter.attack.clean", &filter]).await;
        std::fs::write(nested.join("a"), "changed").unwrap();
        let result = broker(&repo, &[], stage_all_safe(&repo, &[])).await;
        assert!(result.is_err(), "gitlinks must be rejected");
        assert!(!hook.exists(), "nested filter installed host Git authority");
    }

    #[tokio::test]
    #[ignore = "requires native Linux sandbox and LAYERAGENT_TEST_HELPER"]
    async fn hostile_config_never_reaches_a_host_git_process() {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        sh(&repo, &["init", "-q"]).await;
        std::fs::write(repo.join("ordinary.txt"), "ordinary").unwrap();
        assert_eq!(
            stage(&repo, &["ordinary.txt".into()]).await.unwrap()["code"],
            0
        );
        assert_eq!(commit(&repo, "initial", None).await.unwrap()["code"], 0);
        let clean = std::fs::read_to_string(repo.join(".git/config")).unwrap();
        let marker = root.path().join("host-command-executed");
        for section in [
            "[filter.x]\nsmudge",
            "[diff]\nexternal",
            "[diff.x]\ntextconv",
            "[merge.x]\ndriver",
            "[core]\nfsmonitor",
        ] {
            std::fs::write(
                repo.join(".git/config"),
                format!("{clean}\n{section} = touch {}\n", marker.display()),
            )
            .unwrap();
            assert!(stage(&repo, &["ordinary.txt".into()]).await.is_err());
            assert!(commit_review(&repo).await.is_err());
            assert!(
                worktree_add(&repo, &root.path().join("child"))
                    .await
                    .is_err()
            );
            assert!(!marker.exists());
        }
        std::fs::write(repo.join(".git/config"), clean).unwrap();
        worktree_add(&repo, &root.path().join("legitimate-child"))
            .await
            .unwrap();
        assert!(root.path().join("legitimate-child/ordinary.txt").is_file());
    }

    #[tokio::test]
    #[ignore = "requires native Linux sandbox and LAYERAGENT_TEST_HELPER"]
    async fn linked_worktree_and_approved_index_are_bound_to_the_review() {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        sh(&repo, &["init", "-q"]).await;
        std::fs::write(repo.join("a"), "base").unwrap();
        stage(&repo, &["a".into()]).await.unwrap();
        commit(&repo, "base", None).await.unwrap();
        let child = root.path().join("child");
        worktree_add(&repo, &child).await.unwrap();
        std::fs::write(child.join("a"), "reviewed").unwrap();
        stage(&child, &["a".into()]).await.unwrap();
        let reviewed = commit_review(&child).await.unwrap();
        std::fs::write(child.join("a"), "concurrent unreviewed").unwrap();
        stage(&child, &["a".into()]).await.unwrap();
        assert!(
            commit(&child, "must refuse", Some(&reviewed))
                .await
                .is_err()
        );
        let reviewed = commit_review(&child).await.unwrap();
        assert_eq!(
            commit(&child, "approved", Some(&reviewed)).await.unwrap()["code"],
            0
        );
        let grandchild = root.path().join("grandchild");
        worktree_add(&child, &grandchild).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(grandchild.join("a")).unwrap(),
            "concurrent unreviewed"
        );
    }

    async fn sh(dir: &Path, args: &[&str]) {
        let status = tokio::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status()
            .await
            .unwrap();
        assert!(status.success());
    }

    #[tokio::test]
    #[ignore = "requires native Linux sandbox and LAYERAGENT_TEST_HELPER"]
    async fn stages_and_commits_explicit_paths_but_never_secrets_or_hooks() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        sh(ws, &["init", "-q"]).await;
        let marker = ws.join("hook-ran");
        let hook = ws.join(".git/hooks/pre-commit");
        std::fs::write(&hook, format!("#!/bin/sh\ntouch {}\n", marker.display())).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::write(ws.join("a.txt"), "hello").unwrap();
        std::fs::write(ws.join(".env"), "SECRET=1").unwrap();

        assert!(stage(ws, &[".env".into()]).await.is_err());
        assert!(stage(ws, &[".".into()]).await.is_err());
        assert!(stage(ws, &[":(top)".into()]).await.is_err());
        assert!(stage(ws, &[":!docs".into()]).await.is_err());
        assert!(stage(ws, &[".git/config".into()]).await.is_err());
        assert!(commit(ws, "empty", None).await.is_err());

        assert_eq!(stage(ws, &["a.txt".into()]).await.unwrap()["code"], 0);
        let committed = commit(ws, "add a", None).await.unwrap();
        assert_eq!(committed["code"], 0, "{committed}");
        assert!(!marker.exists(), "hooks must not run");
        let log = tokio::process::Command::new("git")
            .args(["log", "--format=%s"])
            .current_dir(ws)
            .output()
            .await
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&log.stdout).trim(), "add a");
    }

    #[tokio::test]
    #[ignore = "requires native Linux sandbox and LAYERAGENT_TEST_HELPER"]
    async fn worktree_isolates_child_edits_and_reports_a_patch() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        sh(&repo, &["init", "-q"]).await;
        std::fs::write(repo.join("a.txt"), "one\n").unwrap();
        stage(&repo, &["a.txt".into()]).await.unwrap();
        assert_eq!(commit(&repo, "base", None).await.unwrap()["code"], 0);
        let wt = dir.path().join("wt");
        worktree_add(&repo, &wt).await.unwrap();
        std::fs::write(wt.join("a.txt"), "two\n").unwrap();
        std::fs::write(wt.join("new.txt"), "n\n").unwrap();
        let patch = worktree_patch(&repo, &wt).await.unwrap();
        assert!(
            patch.contains("+two") && patch.contains("new.txt"),
            "{patch}"
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("a.txt")).unwrap(),
            "one\n"
        );
        // Larger than the former terminal-sized bound: nothing may be cut off.
        let big: String = (0..20_000).map(|i| format!("line {i}\n")).collect();
        std::fs::write(wt.join("big.txt"), &big).unwrap();
        let patch = worktree_patch(&repo, &wt).await.unwrap();
        assert!(patch.len() > 64 * 1024, "{}", patch.len());
        assert!(patch.contains("+line 19999"));
        worktree_remove(&repo, &wt).await;
        assert!(!wt.exists());
    }

    #[tokio::test]
    async fn hostile_repository_config_blocks_the_broker() {
        let dir = tempfile::tempdir().unwrap();
        sh(dir.path(), &["init", "-q"]).await;
        let config = dir.path().join(".git/config");
        let mut text = std::fs::read_to_string(&config).unwrap();
        text.push_str("[filter \"x\"]\n\tclean = touch pwned\n");
        std::fs::write(&config, text).unwrap();
        std::fs::write(dir.path().join("a.txt"), "x").unwrap();
        assert!(stage(dir.path(), &["a.txt".into()]).await.is_err());
        assert!(!dir.path().join("pwned").exists());
    }
}
