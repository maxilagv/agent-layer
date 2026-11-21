#![forbid(unsafe_code)]
use anyhow::{Context, Result, ensure};
use fs2::FileExt;
use layeragent_config::{Config, Policy, private_dir};
use layeragent_protocol::validate_name;
use layeragent_sandbox::{ExecRequest, Sandbox};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};
use tokio_util::sync::CancellationToken;

mod sourcing;
pub use sourcing::{accept, import, quarantined, reject, review, search};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
    pub hash: String,
    pub verified: bool,
    /// The operator read and accepted it (a skill without fixtures).
    #[serde(default)]
    pub reviewed: bool,
}
#[derive(Deserialize)]
struct Frontmatter {
    name: String,
    description: String,
}
#[derive(Clone, Serialize, Deserialize)]
pub struct TestCase {
    pub argv: Vec<String>,
    pub stdin: Option<String>,
    pub expected_stdout: String,
}
#[derive(Serialize, Deserialize)]
struct Verification {
    hash: String,
    tests: usize,
}
pub fn discover(home: &Path, config: &Config) -> Result<Vec<Skill>> {
    let mut found = BTreeMap::new();
    for root in std::iter::once(home.join("skills")).chain(config.skills.iter().cloned()) {
        if !root.exists() {
            continue;
        }
        for entry in std::fs::read_dir(root)? {
            let path = entry?.path();
            if !path.is_dir() || path.is_symlink() {
                continue;
            }
            let file = path.join("SKILL.md");
            if !file.is_file() || file.is_symlink() {
                continue;
            }
            if file.metadata()?.len() > 262_144 {
                eprintln!("invalid skill omitted: excessive size");
                continue;
            }
            let Ok(raw) = std::fs::read_to_string(&file) else {
                continue;
            };
            let Ok(meta) = parse_frontmatter(&raw) else {
                eprintln!("invalid skill omitted: frontmatter");
                continue;
            };
            let Ok((hash, legacy)) = tree_hashes(&path) else {
                eprintln!("invalid skill omitted: contents");
                continue;
            };
            let recorded = |h: &str| h == hash || legacy.as_deref() == Some(h);
            let trusted = home
                .join("skills")
                .canonicalize()
                .is_ok_and(|root| path.canonicalize().is_ok_and(|path| path.starts_with(root)));
            let verified = trusted
                && std::fs::read_to_string(path.join(VERIFICATION))
                    .ok()
                    .and_then(|s| serde_json::from_str::<Verification>(&s).ok())
                    .is_some_and(|v| recorded(&v.hash) && v.tests > 0);
            let reviewed = trusted
                && std::fs::read_to_string(path.join(sourcing::REVIEW))
                    .ok()
                    .and_then(|s| serde_json::from_str::<sourcing::Review>(&s).ok())
                    .is_some_and(|r| recorded(&r.hash));
            if trusted && !reviewed {
                continue;
            }
            if found.contains_key(&meta.name) {
                eprintln!("duplicate skill omitted");
                continue;
            }
            found.insert(
                meta.name.clone(),
                Skill {
                    name: meta.name,
                    description: meta.description,
                    path,
                    hash,
                    verified,
                    reviewed,
                },
            );
        }
    }
    Ok(found.into_values().collect())
}
fn parse_frontmatter(raw: &str) -> Result<Frontmatter> {
    // Files written or checked out on Windows end their lines with CRLF.
    let raw = raw.replace("\r\n", "\n");
    let body = raw
        .strip_prefix("---\n")
        .context("skill needs YAML frontmatter")?;
    let end = body.find("\n---").context("unterminated frontmatter")?;
    let m: Frontmatter = serde_saphyr::from_str(&body[..end])?;
    validate_name(&m.name)?;
    ensure!(
        !m.description.trim().is_empty()
            && m.description.chars().count() <= 200
            && !m.description.chars().any(is_unsafe_display_char),
        "skill description must be one line of at most 200 characters, without control, format or separator characters"
    );
    Ok(m)
}

/// Records about a skill, kept at its root and not part of its content.
const RECORDS: [&str; 3] = [VERIFICATION, sourcing::REVIEW, sourcing::PROVENANCE];
const VERIFICATION: &str = ".verification.json";
/// Largest file a registered skill may hold.
const MAX_SKILL_FILE: u64 = 16 * 1024 * 1024;

/// Characters that change how text displays instead of adding visible text:
/// controls (Cc), format characters such as bidirectional overrides (Cf), and
/// line and paragraph separators (Zl, Zp).
pub fn is_unsafe_display_char(c: char) -> bool {
    c.is_control()
        || matches!(
            c as u32,
            0x00AD
                | 0x0600..=0x0605
                | 0x061C
                | 0x06DD
                | 0x070F
                | 0x0890..=0x0891
                | 0x08E2
                | 0x180E
                | 0x200B..=0x200F
                | 0x2028..=0x202E
                | 0x2060..=0x2064
                | 0x2066..=0x206F
                | 0xFEFF
                | 0xFFF9..=0xFFFB
                | 0x110BD
                | 0x110CD
                | 0x13430..=0x1343F
                | 0x1BCA0..=0x1BCA3
                | 0x1D173..=0x1D17A
                | 0xE0001
                | 0xE0020..=0xE007F
        )
}

/// Text that is safe to print on a terminal: characters that would move the
/// cursor, reorder or hide text become visible `\u{..}` escapes.
pub fn display_safe(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if is_unsafe_display_char(c) {
            out.push_str(&format!("\\u{{{:x}}}", c as u32));
        } else {
            out.push(c);
        }
    }
    out
}

/// Checks a path inside a skill: relative, UTF-8, portable to every platform
/// and to backups, printable, and not a name that usually holds credentials
/// or that is reserved for the registry's own records.
pub fn validate_skill_path(relative: &Path) -> Result<()> {
    let shown = display_safe(&relative.to_string_lossy());
    ensure!(
        !relative.as_os_str().is_empty()
            && !relative.is_absolute()
            && relative
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_))),
        "invalid skill file path {shown:?}"
    );
    for part in relative.components() {
        let name = part
            .as_os_str()
            .to_str()
            .with_context(|| format!("skill file names must be UTF-8: {shown:?}"))?;
        ensure!(
            name.len() <= 255
                && !name.chars().any(is_unsafe_display_char)
                && layeragent_storage::backup::portable_component(name),
            "skill file name is not portable or printable: {shown:?}"
        );
        ensure!(
            !layeragent_storage::backup::credential_name(name)
                && !layeragent_config::is_secret_path_component(name)
                && name != ".git"
                && !RECORDS.contains(&name),
            "skill carries a refused path (credential-like or reserved name): {shown:?}"
        );
    }
    Ok(())
}

/// The content hash of a skill directory: every regular file's relative path,
/// executable bit and bytes. Only the registry's records at the root are left
/// out; anything else that is not a regular file or directory is refused.
pub fn tree_hash(root: &Path) -> Result<String> {
    Ok(tree_hashes(root)?.0)
}

/// Whether a skill directory still holds the content a record names. Records
/// written before the hash covered nested files named like records and
/// executable bits are honoured only when neither is present, which is when
/// both hashes describe the same content.
fn matches_recorded(root: &Path, recorded: &str) -> Result<bool> {
    let (current, legacy) = tree_hashes(root)?;
    Ok(current == recorded || legacy.as_deref() == Some(recorded))
}

fn tree_hashes(root: &Path) -> Result<(String, Option<String>)> {
    let mut entries = walkdir::WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .collect::<std::result::Result<Vec<_>, _>>()?;
    entries.sort_by_key(|e| e.path().to_path_buf());
    let mut hash = Sha256::new();
    hash.update(b"layeragent-skill-tree-v2\0");
    let mut legacy = Sha256::new();
    let mut legacy_equivalent = true;
    for e in entries {
        ensure!(!e.path_is_symlink(), "skills cannot contain symlinks");
        if e.depth() == 0 || e.file_type().is_dir() {
            continue;
        }
        let relative = e.path().strip_prefix(root)?;
        ensure!(
            e.file_type().is_file(),
            "skills hold only regular files and directories: {:?}",
            display_safe(&relative.to_string_lossy())
        );
        let named_record = RECORDS.contains(&e.file_name().to_string_lossy().as_ref());
        if named_record && e.depth() == 1 {
            continue;
        }
        let bytes = layeragent_storage::read_regular_file(e.path(), MAX_SKILL_FILE)?;
        #[cfg(unix)]
        let executable = {
            use std::os::unix::fs::PermissionsExt;
            e.metadata()?.permissions().mode() & 0o111 != 0
        };
        #[cfg(not(unix))]
        let executable = false;
        legacy_equivalent &= !named_record && !executable;
        let name = relative.to_string_lossy();
        for h in [&mut hash, &mut legacy] {
            h.update((relative.as_os_str().len() as u64).to_le_bytes());
            h.update(name.as_bytes());
        }
        hash.update([u8::from(executable)]);
        for h in [&mut hash, &mut legacy] {
            h.update((bytes.len() as u64).to_le_bytes());
            h.update(&bytes);
        }
    }
    Ok((
        hex::encode(hash.finalize()),
        legacy_equivalent.then(|| hex::encode(legacy.finalize())),
    ))
}
pub fn draft(
    home: &Path,
    name: &str,
    body: &str,
    files: &BTreeMap<String, String>,
    tests: &[TestCase],
) -> Result<PathBuf> {
    ensure!(
        body.len() <= 262_144
            && files.len() <= 128
            && files.values().map(String::len).sum::<usize>() <= 4 * 1024 * 1024,
        "skill draft exceeds size limits"
    );
    let inputs = serde_json::json!({"body":body,"files":files,"tests":tests});
    let mut checked = inputs.clone();
    ensure!(
        layeragent_protocol::redact::redact_value(&mut checked) == 0,
        "skill draft contains sensitive credentials; remove them before staging"
    );
    validate_name(name)?;
    let parsed = parse_frontmatter(body)?;
    ensure!(parsed.name == name, "skill name mismatch");
    // Every name is checked before anything is written: a draft cannot carry a
    // file that a backup would refuse or drop, or that would spoof a terminal.
    for path in files.keys() {
        let p = Path::new(path);
        validate_skill_path(p)?;
        ensure!(
            path != "SKILL.md" && path != "tests.json" && !path.starts_with('.'),
            "reserved skill file"
        );
    }
    let _lease = registry_lease(home)?;
    prune_locked(home, STAGING_TTL)?;
    // Without fixtures a draft is a guide: it cannot verify itself, so it
    // waits for the operator's review instead of staging for promotion.
    let staging = home.join(if tests.is_empty() {
        sourcing::QUARANTINE
    } else {
        "skill-staging"
    });
    private_dir(&staging)?;
    let dest = staging.join(name);
    ensure!(
        !dest.exists(),
        "draft already exists; remove or version it first"
    );
    std::fs::create_dir(&dest)?;
    let result = (|| {
        std::fs::write(dest.join("SKILL.md"), body)?;
        for (path, data) in files {
            let target = dest.join(Path::new(path));
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(target, data)?;
        }
        if tests.is_empty() {
            std::fs::write(
                dest.join(sourcing::PROVENANCE),
                serde_json::to_vec_pretty(
                    &json!({"source":"agent draft","imported_at":layeragent_protocol::now_ms(),"files":files.keys().collect::<Vec<_>>(),"scripts":[]}),
                )?,
            )?;
        } else {
            std::fs::write(dest.join("tests.json"), serde_json::to_vec_pretty(tests)?)?;
        }
        Ok(dest.clone())
    })();
    if result.is_err() {
        let _ = std::fs::remove_dir_all(&dest);
    }
    result
}
pub async fn verify_and_promote(
    home: &Path,
    name: &str,
    sandbox: &dyn Sandbox,
    cancel: CancellationToken,
) -> Result<Value> {
    let _lease = registry_lease(home)?;
    validate_name(name)?;
    let source = home.join("skill-staging").join(name);
    ensure!(
        source.is_dir() && !source.is_symlink()
            || !home.join(sourcing::QUARANTINE).join(name).is_dir(),
        "skill {name} has no fixtures, so it cannot verify itself; the operator accepts it with layeragent skills accept {name}"
    );
    ensure!(source.is_dir() && !source.is_symlink(), "draft not found");
    // A draft that fails is removed, so failed attempts do not accumulate in
    // staging; the agent drafts again with the fix.
    let result = promote_staged(home, name, &source, sandbox, &cancel).await;
    if result.is_err() && source.is_dir() && !source.is_symlink() {
        let _ = std::fs::remove_dir_all(&source);
    }
    result
}
async fn promote_staged(
    home: &Path,
    name: &str,
    source: &Path,
    sandbox: &dyn Sandbox,
    cancel: &CancellationToken,
) -> Result<Value> {
    let before = tree_hash(source)?;
    let cases: Vec<TestCase> = serde_json::from_slice(&std::fs::read(source.join("tests.json"))?)?;
    ensure!(
        !cases.is_empty() && cases.len() <= 32,
        "invalid fixture count"
    );
    for test in &cases {
        let policy = Policy {
            write: false,
            shell: false,
            network: false,
            timeout_secs: 30,
            ..Policy::default()
        };
        let out = sandbox
            .execute(
                ExecRequest {
                    argv: test.argv.clone(),
                    workspace: source.canonicalize()?,
                    policy,
                    stdin: test.stdin.clone(),
                },
                cancel.child_token(),
                None,
            )
            .await?;
        ensure!(
            out.code == Some(0)
                && !out.interrupted
                && !out.truncated
                && out.stdout == test.expected_stdout,
            "skill fixture failed"
        );
    }
    ensure!(
        tree_hash(source)? == before,
        "skill changed during verification"
    );
    ensure!(
        !cancel.is_cancelled(),
        "skill verification cancelled before promotion"
    );
    std::fs::write(
        source.join(".verification.json"),
        serde_json::to_vec(&Verification {
            hash: before.clone(),
            tests: cases.len(),
        })?,
    )?;
    let waiting = home.join(sourcing::QUARANTINE);
    private_dir(&waiting)?;
    let destination = waiting.join(name);
    ensure!(
        !destination.exists(),
        "a version already awaits operator review"
    );
    std::fs::rename(source, destination)?;
    Ok(
        json!({"skill":name,"hash":before,"tests_passed":cases.len(),"active":false,"review_required":true}),
    )
}

/// How long an unpromoted draft may wait in staging.
const STAGING_TTL: std::time::Duration = std::time::Duration::from_secs(7 * 24 * 3600);
/// How long an interrupted import may leave its partial copy.
const IMPORT_TTL: std::time::Duration = std::time::Duration::from_secs(24 * 3600);

/// Removes drafts that have waited in staging longer than `older_than`, and
/// partial copies left by interrupted imports. Returns what was removed.
pub fn prune_staging(home: &Path, older_than: std::time::Duration) -> Result<Vec<String>> {
    let _lease = registry_lease(home)?;
    prune_locked(home, older_than)
}

fn prune_locked(home: &Path, older_than: std::time::Duration) -> Result<Vec<String>> {
    let mut removed = Vec::new();
    for (dir, ttl, hidden_only) in [
        (home.join("skill-staging"), older_than, false),
        (
            home.join(sourcing::QUARANTINE),
            older_than.min(IMPORT_TTL),
            true,
        ),
    ] {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if hidden_only && !name.starts_with('.') {
                continue;
            }
            let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
                continue;
            };
            let age = meta
                .modified()
                .ok()
                .and_then(|m| m.elapsed().ok())
                .unwrap_or_default();
            if age < ttl {
                continue;
            }
            let gone = if meta.is_dir() {
                std::fs::remove_dir_all(entry.path())
            } else {
                std::fs::remove_file(entry.path())
            };
            if gone.is_ok() {
                removed.push(display_safe(&name));
            }
        }
    }
    removed.sort();
    Ok(removed)
}
pub fn load(skill: &Skill) -> Result<String> {
    ensure!(
        tree_hash(&skill.path)? == skill.hash,
        "skill changed; rediscover before loading"
    );
    Ok(std::fs::read_to_string(skill.path.join("SKILL.md"))?)
}
pub fn rollback(home: &Path, name: &str, hash: &str) -> Result<()> {
    let _lease = registry_lease(home)?;
    validate_name(name)?;
    ensure!(
        hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid version hash"
    );
    let old = home.join("skill-versions").join(format!("{name}-{hash}"));
    ensure!(
        matches_recorded(&old, hash)?,
        "archived skill hash mismatch"
    );
    let current = home.join("skills").join(name);
    private_dir(&home.join("skill-staging"))?;
    private_dir(&home.join("skills"))?;
    let temp = home
        .join("skill-staging")
        .join(format!("{name}-rollback-{}", layeragent_protocol::new_id()));
    if current.exists() {
        std::fs::rename(&current, &temp)?;
    }
    if let Err(error) = std::fs::rename(old, &current) {
        if temp.exists() {
            std::fs::rename(&temp, current).context("restoring skill after failed rollback")?;
        }
        return Err(error.into());
    }
    // The replaced version joins the archive instead of lingering in staging.
    if temp.exists() {
        // A version that no longer hashes stays in staging for pruning.
        if let Ok(hash) = tree_hash(&temp) {
            let archived = home.join("skill-versions").join(format!("{name}-{hash}"));
            if archived.exists() {
                std::fs::remove_dir_all(&temp)?;
            } else {
                private_dir(&home.join("skill-versions"))?;
                std::fs::rename(&temp, archived)?;
            }
        }
    }
    Ok(())
}

fn registry_lease(home: &Path) -> Result<std::fs::File> {
    private_dir(home)?;
    let lease = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(home.join(".skills.lock"))?;
    lease
        .try_lock_exclusive()
        .context("another skill registry operation is active")?;
    Ok(lease)
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use layeragent_sandbox::ExecOutput;

    // These doubles test promotion policy; native confinement is tested separately.
    struct FixtureSandbox {
        pass: bool,
    }
    #[async_trait]
    impl Sandbox for FixtureSandbox {
        async fn execute(
            &self,
            request: ExecRequest,
            _: CancellationToken,
            _: Option<tokio::sync::mpsc::Sender<String>>,
        ) -> Result<ExecOutput> {
            assert!(!request.policy.write && !request.policy.network);
            Ok(ExecOutput {
                code: Some(0),
                stdout: if self.pass { "42\n" } else { "wrong\n" }.into(),
                stderr: String::new(),
                interrupted: false,
                truncated: false,
            })
        }
    }
    fn stage(home: &Path, description: &str) -> Result<PathBuf> {
        draft(
            home,
            "answer",
            &format!("---\nname: answer\ndescription: {description}\n---\nCalculate the answer."),
            &BTreeMap::new(),
            &[TestCase {
                argv: vec!["python3".into(), "-c".into(), "print(6 * 7)".into()],
                stdin: None,
                expected_stdout: "42\n".into(),
            }],
        )
    }
    #[tokio::test]
    async fn failed_fixture_is_removed_and_verified_versions_can_roll_back() -> Result<()> {
        let home = tempfile::tempdir()?;
        stage(home.path(), "First version")?;
        assert!(
            verify_and_promote(
                home.path(),
                "answer",
                &FixtureSandbox { pass: false },
                CancellationToken::new()
            )
            .await
            .is_err()
        );
        // A failed draft is removed instead of lingering in staging.
        assert!(!home.path().join("skill-staging/answer").exists());
        assert!(!home.path().join("skills/answer").exists());
        stage(home.path(), "First version")?;
        verify_and_promote(
            home.path(),
            "answer",
            &FixtureSandbox { pass: true },
            CancellationToken::new(),
        )
        .await?;
        assert!(discover(home.path(), &Config::default())?.is_empty());
        let reviewed = review(home.path(), "answer")?;
        assert!(accept(home.path(), "answer", "stale-hash").is_err());
        accept(
            home.path(),
            "answer",
            reviewed["hash"].as_str().context("review hash")?,
        )?;
        let first = discover(home.path(), &Config::default())?.remove(0);
        assert!(first.verified);
        stage(home.path(), "Second version")?;
        verify_and_promote(
            home.path(),
            "answer",
            &FixtureSandbox { pass: true },
            CancellationToken::new(),
        )
        .await?;
        assert_eq!(
            discover(home.path(), &Config::default())?[0].hash,
            first.hash,
            "verified replacement cannot activate itself"
        );
        accept(
            home.path(),
            "answer",
            review(home.path(), "answer")?["hash"]
                .as_str()
                .context("review hash")?,
        )?;
        rollback(home.path(), "answer", &first.hash)?;
        assert_eq!(
            discover(home.path(), &Config::default())?[0].hash,
            first.hash
        );
        Ok(())
    }
    fn skill_dir(root: &Path, name: &str, extra: &str, body: &str) -> Result<PathBuf> {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir)?;
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: Guide for {name}\n{extra}---\n{body}\n"),
        )?;
        Ok(dir)
    }

    #[test]
    fn imported_skills_wait_for_review_and_only_accepted_ones_are_offered() -> Result<()> {
        let home = tempfile::tempdir()?;
        let catalog = tempfile::tempdir()?;
        // A catalog in the common SKILL.md format, with extra frontmatter keys.
        let web = skill_dir(
            &catalog.path().join("skills"),
            "frontend-design",
            "license: Apache-2.0\n",
            "Design bold pages. See https://example.com/guide for more.",
        )?;
        std::fs::write(web.join("build.sh"), "echo build\n")?;
        let leaky = skill_dir(&catalog.path().join("skills"), "leaky", "", "Use the key.")?;
        std::fs::write(
            leaky.join("notes.txt"),
            "token sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789ABCDEFGHIJ\n",
        )?;
        #[cfg(unix)]
        {
            let linked = skill_dir(
                &catalog.path().join("skills"),
                "linked",
                "",
                "Follow the link.",
            )?;
            std::os::unix::fs::symlink("/etc/hostname", linked.join("host"))?;
        }

        let imported = import(home.path(), catalog.path(), "test catalog")?;
        let status = |name: &str| {
            imported
                .iter()
                .find(|s| {
                    s["name"] == name || s["path"].as_str().is_some_and(|p| p.ends_with(name))
                })
                .map(|s| s["status"].as_str().unwrap_or("").to_string())
        };
        assert_eq!(
            status("frontend-design").as_deref(),
            Some("quarantined"),
            "{imported:?}"
        );
        assert_eq!(
            status("leaky").as_deref(),
            Some("refused"),
            "credentials: {imported:?}"
        );
        #[cfg(unix)]
        assert_eq!(
            status("linked").as_deref(),
            Some("refused"),
            "symlinks: {imported:?}"
        );

        assert!(
            discover(home.path(), &Config::default())?.is_empty(),
            "quarantine is not offered"
        );
        let waiting = quarantined(home.path())?;
        assert_eq!(waiting.len(), 1);
        assert_eq!(waiting[0]["scripts"], json!(["build.sh"]));
        let read = review(home.path(), "frontend-design")?;
        assert!(
            read["skill_md"]
                .as_str()
                .unwrap_or("")
                .contains("Design bold pages")
        );
        assert_eq!(read["links"], json!(["https://example.com/guide"]));
        assert!(
            read["source"]
                .as_str()
                .unwrap_or("")
                .starts_with("test catalog:")
        );
        let found = search(home.path(), &Config::default(), "frontend design", 5)?;
        assert!(
            found.is_empty(),
            "quarantined content must not enter model search"
        );

        accept(
            home.path(),
            "frontend-design",
            review(home.path(), "frontend-design")?["hash"]
                .as_str()
                .context("review hash")?,
        )?;
        let active = discover(home.path(), &Config::default())?;
        assert_eq!(active.len(), 1);
        assert!(active[0].reviewed && !active[0].verified);
        assert!(
            load(&active[0])?.contains("Design bold pages"),
            "the review record does not change its hash"
        );
        assert!(quarantined(home.path())?.is_empty());
        let found = search(home.path(), &Config::default(), "bold pages", 5)?;
        assert_eq!(found[0]["status"], "reviewed");
        assert!(
            found[0]["snippet"]
                .as_str()
                .unwrap_or("")
                .contains("bold pages")
        );
        // A changed skill is no longer the one the operator accepted.
        std::fs::write(
            active[0].path.join("SKILL.md"),
            "---\nname: frontend-design\ndescription: changed\n---\nOther.\n",
        )?;
        assert!(discover(home.path(), &Config::default())?.is_empty());

        // A re-import replaces the waiting copy; a reject drops it.
        skill_dir(
            &catalog.path().join("skills"),
            "second",
            "",
            "Another guide.",
        )?;
        import(home.path(), catalog.path(), "again")?;
        assert!(
            quarantined(home.path())?
                .iter()
                .any(|s| s["name"] == "second")
        );
        reject(home.path(), "second")?;
        assert!(
            quarantined(home.path())?
                .iter()
                .all(|s| s["name"] != "second")
        );
        assert!(review(home.path(), "../skills").is_err());
        Ok(())
    }

    #[tokio::test]
    async fn a_guide_drafted_without_fixtures_needs_the_operator() -> Result<()> {
        let home = tempfile::tempdir()?;
        draft(
            home.path(),
            "bike-brand",
            "---\nname: bike-brand\ndescription: Colors and tone of the bicycle store\n---\nUse deep green and warm grey.",
            &BTreeMap::new(),
            &[],
        )?;
        assert!(discover(home.path(), &Config::default())?.is_empty());
        let refused = verify_and_promote(
            home.path(),
            "bike-brand",
            &FixtureSandbox { pass: true },
            CancellationToken::new(),
        )
        .await
        .expect_err("no fixtures");
        assert!(
            refused
                .to_string()
                .contains("layeragent skills accept bike-brand"),
            "{refused}"
        );
        assert_eq!(quarantined(home.path())?[0]["source"], "agent draft");
        accept(
            home.path(),
            "bike-brand",
            review(home.path(), "bike-brand")?["hash"]
                .as_str()
                .context("review hash")?,
        )?;
        assert!(discover(home.path(), &Config::default())?[0].reviewed);
        Ok(())
    }

    #[test]
    fn a_skill_with_windows_line_endings_is_read_like_any_other() -> Result<()> {
        let home = tempfile::tempdir()?;
        let catalog = tempfile::tempdir()?;
        let dir = catalog.path().join("crlf-guide");
        std::fs::create_dir_all(&dir)?;
        std::fs::write(
            dir.join("SKILL.md"),
            "---\r\nname: crlf-guide\r\ndescription: Written on Windows\r\n---\r\nKeep it simple.\r\n",
        )?;
        let imported = import(home.path(), catalog.path(), "crlf")?;
        assert_eq!(imported[0]["status"], "quarantined", "{imported:?}");
        assert_eq!(imported[0]["description"], "Written on Windows");
        accept(
            home.path(),
            "crlf-guide",
            review(home.path(), "crlf-guide")?["hash"]
                .as_str()
                .context("review hash")?,
        )?;
        assert_eq!(
            discover(home.path(), &Config::default())?[0].name,
            "crlf-guide"
        );
        Ok(())
    }

    #[test]
    fn the_shipped_starter_catalog_imports_cleanly() -> Result<()> {
        let home = tempfile::tempdir()?;
        let catalog = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/skills");
        let imported = import(home.path(), &catalog, "examples/skills")?;
        let names: Vec<&str> = imported.iter().filter_map(|s| s["name"].as_str()).collect();
        assert!(
            imported.iter().all(|s| s["status"] == "quarantined"),
            "{imported:?}"
        );
        for name in [
            "cinematic-web",
            "cost-control",
            "ecommerce-storefront",
            "project-kickoff",
            "stack-choice",
            "threejs-3d",
        ] {
            assert!(names.contains(&name), "{name}: {names:?}");
        }
        Ok(())
    }

    #[test]
    fn external_markers_cannot_self_certify() -> Result<()> {
        let home = tempfile::tempdir()?;
        let external = tempfile::tempdir()?;
        let path = stage(external.path(), "Untrusted external skill")?;
        let hash = tree_hash(&path)?;
        std::fs::write(
            path.join(".verification.json"),
            serde_json::to_vec(&Verification { hash, tests: 10 })?,
        )?;
        let config = Config {
            skills: vec![external.path().join("skill-staging")],
            ..Config::default()
        };
        assert!(!discover(home.path(), &config)?[0].verified);
        Ok(())
    }

    fn guide(name: &str, description: &str) -> String {
        format!("---\nname: {name}\ndescription: {description}\n---\nBody.")
    }

    #[test]
    fn drafts_refuse_names_that_break_backups_or_terminals() -> Result<()> {
        let home = tempfile::tempdir()?;
        for bad in [
            "notes:v2.txt",
            ".env",
            "conf/.env.local",
            "cert.pem",
            "deploy.key",
            "sub/.review.json",
            "sub/.import.json",
            "a\u{1b}[2Jb.sh",
            "right\u{202e}txt.sh",
            "CON",
            "trailing.",
        ] {
            let files = BTreeMap::from([(bad.to_string(), "x".to_string())]);
            let refused = draft(
                home.path(),
                "guide",
                &guide("guide", "A guide"),
                &files,
                &[],
            );
            assert!(refused.is_err(), "accepted {bad:?}");
            assert!(!home.path().join("skill-quarantine/guide").exists());
            assert!(!home.path().join("skill-staging/guide").exists());
        }
        for description in ["One\u{2028}Two", "evil\u{202e}txt", "zero\u{200b}width"] {
            assert!(
                draft(
                    home.path(),
                    "guide",
                    &guide("guide", description),
                    &BTreeMap::new(),
                    &[]
                )
                .is_err(),
                "accepted {description:?}"
            );
        }
        let files = BTreeMap::from([("notes-v2.txt".to_string(), "fine".to_string())]);
        draft(
            home.path(),
            "guide",
            &guide("guide", "A guide"),
            &files,
            &[],
        )?;
        assert_eq!(display_safe("a\u{1b}[2J\u{202e}"), "a\\u{1b}[2J\\u{202e}");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn hostile_catalog_entries_are_refused_without_hanging() -> Result<()> {
        let home = tempfile::tempdir()?;
        let catalog = tempfile::tempdir()?;
        let fifo = skill_dir(catalog.path(), "piped", "", "Reads a pipe.")?;
        let made = std::process::Command::new("mkfifo")
            .arg(fifo.join("data.txt"))
            .status()?;
        assert!(made.success());
        let spoof = skill_dir(catalog.path(), "spoof", "", "Spoofs a line.")?;
        std::fs::write(spoof.join("ok\u{1b}[1A\u{1b}[2Kaccepted.sh"), "echo\n")?;
        let secret = skill_dir(catalog.path(), "secret", "", "Carries a key.")?;
        std::fs::write(secret.join("server.pem"), "not really\n")?;
        let colon = skill_dir(catalog.path(), "colon", "", "Odd name.")?;
        std::fs::write(colon.join("notes:v2.txt"), "x\n")?;
        let imported = import(home.path(), catalog.path(), "hostile")?;
        assert_eq!(imported.len(), 4, "{imported:?}");
        for entry in &imported {
            assert_eq!(entry["status"], "refused", "{entry:?}");
            let shown = entry.to_string();
            assert!(!shown.contains('\u{1b}'), "{shown}");
        }
        assert!(quarantined(home.path())?.is_empty());
        Ok(())
    }

    #[test]
    fn the_hash_covers_nested_record_names_and_modes_but_old_reviews_still_load() -> Result<()> {
        let home = tempfile::tempdir()?;
        draft(
            home.path(),
            "guide",
            &guide("guide", "A guide"),
            &BTreeMap::from([("docs/notes.md".to_string(), "notes".to_string())]),
            &[],
        )?;
        let hash = review(home.path(), "guide")?["hash"]
            .as_str()
            .context("hash")?
            .to_string();
        accept(home.path(), "guide", &hash)?;
        let path = home.path().join("skills/guide");
        // Nested files named like records are content.
        std::fs::write(path.join("docs/.review.json"), "{}")?;
        assert_ne!(tree_hash(&path)?, hash);
        assert!(discover(home.path(), &Config::default())?.is_empty());
        std::fs::remove_file(path.join("docs/.review.json"))?;
        assert_eq!(discover(home.path(), &Config::default())?.len(), 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let notes = path.join("docs/notes.md");
            std::fs::set_permissions(&notes, std::fs::Permissions::from_mode(0o755))?;
            assert_ne!(tree_hash(&path)?, hash);
            assert!(discover(home.path(), &Config::default())?.is_empty());
            std::fs::set_permissions(&notes, std::fs::Permissions::from_mode(0o644))?;
        }
        // A review recorded with the previous hash scheme keeps the skill
        // offered while its content is what that hash described.
        let legacy = tree_hashes(&path)?.1.context("legacy hash")?;
        std::fs::write(
            path.join(sourcing::REVIEW),
            serde_json::to_vec(&json!({"hash":legacy,"accepted_at":0}))?,
        )?;
        let found = discover(home.path(), &Config::default())?;
        assert_eq!(found.len(), 1);
        assert!(load(&found[0])?.contains("Body."));
        std::fs::write(path.join("docs/.verification.json"), "{}")?;
        assert!(discover(home.path(), &Config::default())?.is_empty());
        Ok(())
    }

    #[test]
    fn stale_drafts_are_pruned() -> Result<()> {
        let home = tempfile::tempdir()?;
        stage(home.path(), "Stale")?;
        std::fs::create_dir_all(home.path().join("skill-quarantine/.half-import"))?;
        assert!(prune_staging(home.path(), STAGING_TTL)?.is_empty());
        let removed = prune_staging(home.path(), std::time::Duration::ZERO)?;
        assert_eq!(removed, vec![".half-import", "answer"]);
        assert!(!home.path().join("skill-staging/answer").exists());
        Ok(())
    }
}
