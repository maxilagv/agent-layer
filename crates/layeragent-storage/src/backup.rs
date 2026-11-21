//! Offline, authenticated whole-home snapshots. Archives contain only the documented
//! state allowlist; runtime sockets, environment files, keyrings and caches are omitted.
//! Callers must retain `runtime_lease` for the lifetime of every runtime using a home.
use age::{secrecy::ExposeSecret, x25519};
use anyhow::{Context, Result, ensure};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use fs2::FileExt;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Component, Path, PathBuf},
};
use zeroize::Zeroize;

const MAGIC: &[u8] = b"LAYERAGENT-BACKUP-2\n";
const MAX_MANIFEST: u64 = 16 * 1024 * 1024;
const MAX_FILES: usize = 100_000;
const MAX_BYTES: u64 = 16 * 1024 * 1024 * 1024;
const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024 * 1024;
/// Plaintext snapshot staged inside the source home while archiving.
const CREATE_STAGE: &str = ".layeragent-backup-stage-";
/// Ciphertext being written next to the final archive.
const PARTIAL_ARCHIVE: &str = ".layeragent-backup-partial-";
/// Plaintext restore staged next to the destination until it is published.
const RESTORE_STAGE: &str = ".layeragent-restore-stage-";
/// Databases decrypted by `verify` for their integrity check.
const VERIFY_STAGE: &str = ".layeragent-verify-stage-";
/// Leftovers that might belong to a concurrent run are kept for this long.
const STALE_AFTER: std::time::Duration = std::time::Duration::from_secs(24 * 3600);
/// No genuine archive is smaller: age header, one X25519 stanza, the signed
/// manifest and an authenticated payload chunk.
const MIN_ARCHIVE_BYTES: u64 = 300;
const AGE_HEADER: &[u8] = b"age-encryption.org/v1\n";

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub format: u32,
    pub created_ms: i64,
    pub schema_version: i64,
    pub files: Vec<Entry>,
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub path: String,
    pub bytes: u64,
    pub sha256: String,
}

fn private_dir(path: &Path) -> Result<()> {
    if !path.exists() {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty())
            && !parent.exists()
        {
            private_dir(parent)?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            fs::DirBuilder::new().mode(0o700).create(path)?;
        }
        #[cfg(not(unix))]
        fs::create_dir(path)?;
    }
    ensure!(
        !fs::symlink_metadata(path)?.file_type().is_symlink(),
        "symlink directory refused"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}
/// A private staging directory with one of this module's prefixes. It is
/// removed on drop; an interrupted run leaves it for `sweep` on the next run.
fn stage_dir(prefix: &str, parent: &Path) -> Result<tempfile::TempDir> {
    let stage = tempfile::Builder::new().prefix(prefix).tempdir_in(parent)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(stage.path(), fs::Permissions::from_mode(0o700))?;
    }
    Ok(stage)
}
/// Removes leftovers of interrupted runs: entries in `parent` named with
/// `prefix`, owned by the same user as `owner`, and at least `older_than` old.
/// Symlinks are never followed. Best effort: an entry that vanishes or cannot
/// be removed does not fail the run that found it.
fn sweep(
    parent: &Path,
    prefix: &str,
    owner: &Path,
    older_than: std::time::Duration,
    legacy: bool,
) -> Result<()> {
    #[cfg(unix)]
    let uid = {
        use std::os::unix::fs::MetadataExt;
        fs::symlink_metadata(owner)?.uid()
    };
    #[cfg(not(unix))]
    let _ = owner;
    for entry in fs::read_dir(parent)? {
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        if path == owner {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        // Earlier versions staged plaintext snapshots as `.tmpXXXXXX` in the home.
        let legacy_stage = legacy
            && name.len() == 10
            && name.starts_with(".tmp")
            && name[4..].bytes().all(|b| b.is_ascii_alphanumeric());
        if !name.starts_with(prefix) && !legacy_stage {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.uid() != uid {
                continue;
            }
        }
        let age = meta
            .modified()
            .ok()
            .and_then(|m| m.elapsed().ok())
            .unwrap_or_default();
        if age < older_than {
            continue;
        }
        if meta.is_dir() {
            let _ = fs::remove_dir_all(&path);
        } else if meta.is_file() && name.starts_with(prefix) {
            let _ = fs::remove_file(&path);
        }
    }
    Ok(())
}
fn private_file(path: &Path) -> Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).read(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    Ok(options.open(path)?)
}
fn reject_symlink_ancestors(path: &Path) -> Result<()> {
    for ancestor in path.ancestors() {
        if let Ok(meta) = fs::symlink_metadata(ancestor) {
            ensure!(!meta.file_type().is_symlink(), "symlink ancestor refused");
        }
    }
    Ok(())
}
/// Shared for runtimes, exclusive for a snapshot. Locking is advisory; unrelated
/// programs must not mutate this private home while it is being snapshotted.
fn home_lease(home: &Path, exclusive: bool) -> Result<File> {
    reject_symlink_ancestors(home)?;
    private_dir(home)?;
    let path = home.join(".backup.lock");
    ensure!(!path.is_symlink(), "symlink lock refused");
    let mut options = OpenOptions::new();
    options.create(true).truncate(false).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    if exclusive {
        file.try_lock_exclusive()
            .context("stop all LayerAgent runtimes before backup")?;
    } else {
        FileExt::try_lock_shared(&file).context("home is being backed up")?;
    }
    Ok(file)
}
pub fn runtime_lease(home: &Path) -> Result<File> {
    home_lease(home, false)
}

/// Offline maintenance must not race active turns or artifact consumers.
pub fn maintenance_lease(home: &Path) -> Result<File> {
    home_lease(home, true)
}

/// Generate a native age identity without printing its secret. Keep it outside
/// the runtime home and store a separate offline copy; lost keys cannot be recovered.
pub fn keygen(path: &Path) -> Result<String> {
    reject_symlink_ancestors(path)?;
    let identity = x25519::Identity::generate();
    let mut output = private_file(path)?;
    writeln!(output, "{}", identity.to_string().expose_secret())?;
    output.sync_all()?;
    Ok(identity.to_public().to_string())
}
/// Separate signing authority. Publish the returned public key through a trusted channel.
pub fn signing_keygen(path: &Path) -> Result<String> {
    reject_symlink_ancestors(path)?;
    let mut secret = [0u8; 32];
    getrandom::fill(&mut secret).map_err(|_| anyhow::anyhow!("secure randomness unavailable"))?;
    let key = SigningKey::from_bytes(&secret);
    let mut output = private_file(path)?;
    output.write_all(&secret)?;
    output.sync_all()?;
    secret.zeroize();
    Ok(hex::encode(key.verifying_key().as_bytes()))
}
fn signing_key(path: &Path) -> Result<SigningKey> {
    reject_symlink_ancestors(path)?;
    let meta = path.metadata()?;
    ensure!(meta.is_file() && meta.len() == 32, "invalid signing key");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            meta.permissions().mode() & 0o077 == 0,
            "signing key must have mode 0600"
        );
    }
    let mut secret = [0u8; 32];
    File::open(path)?.read_exact(&mut secret)?;
    let key = SigningKey::from_bytes(&secret);
    secret.zeroize();
    Ok(key)
}
fn trusted_key(value: &str) -> Result<VerifyingKey> {
    let bytes: [u8; 32] = hex::decode(value)?
        .try_into()
        .map_err(|_| anyhow::anyhow!("trusted signer must be 32 bytes"))?;
    Ok(VerifyingKey::from_bytes(&bytes)?)
}
fn identity(path: &Path) -> Result<x25519::Identity> {
    reject_symlink_ancestors(path)?;
    let meta = fs::symlink_metadata(path)?;
    ensure!(meta.is_file() && meta.len() < 4096, "invalid identity file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            meta.permissions().mode() & 0o077 == 0,
            "identity permissions must be private (chmod 600)"
        );
    }
    fs::read_to_string(path)?
        .trim()
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid age identity"))
}
/// Whether one path component restores on every supported platform: no
/// separators, drive or stream markers, control characters, trailing dots or
/// spaces, or reserved Windows device names.
pub fn portable_component(component: &str) -> bool {
    let stem = component
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    !component.is_empty()
        && component != "."
        && component != ".."
        && !component.contains(['/', '\\', ':'])
        && !component.ends_with(['.', ' '])
        && !component.chars().any(char::is_control)
        && !matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        && !(stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && matches!(stem.as_bytes()[3], b'1'..=b'9'))
}
/// File names that usually hold credentials. Backups never carry them, so
/// state that must survive a restore cannot use them.
pub fn credential_name(name: &str) -> bool {
    name == ".env"
        || name.starts_with(".env.")
        || name == "service.env"
        || name == "credentials.json"
        || name == "secrets.json"
        || name.ends_with(".pem")
        || name.ends_with(".key")
}
fn parts(path: &str) -> Result<Vec<&str>> {
    ensure!(
        !path.is_empty() && !path.contains('\\') && !path.contains(':') && !path.contains('\0'),
        "invalid backup path {path:?}"
    );
    ensure!(
        Path::new(path)
            .components()
            .all(|c| matches!(c, Component::Normal(_))),
        "unsafe backup path {path:?}"
    );
    let p = path.split('/').collect::<Vec<_>>();
    ensure!(
        p.iter().all(|p| !p.is_empty() && *p != "." && *p != ".."),
        "invalid backup path {path:?}"
    );
    ensure!(
        p.iter().all(|c| portable_component(c)),
        "nonportable backup path {path:?}"
    );
    Ok(p)
}
fn audit_key(p: &[&str]) -> bool {
    matches!(p, ["data", _, "tenants", _, "audit-hmac.key"])
}
/// Skill trees are restored whole: dropping one file changes the skill's hash.
fn skill_tree(p: &[&str]) -> bool {
    matches!(
        p,
        ["skills" | "skill-versions", _, ..]
            | [
                "data",
                _,
                "tenants",
                _,
                "principals",
                _,
                "skills" | "skill-versions",
                _,
                ..
            ]
    )
}
fn allowed(path: &str) -> Result<bool> {
    let p = parts(path)?;
    // This private integrity key is restored only from the signed encrypted archive.
    if audit_key(&p) {
        return Ok(true);
    }
    if p.iter().any(|name| credential_name(name)) {
        return Ok(false);
    }
    Ok(state_shape(&p))
}
/// The documented state allowlist, by path shape only.
fn state_shape(p: &[&str]) -> bool {
    match p {
        ["config.toml"] | ["SOUL.md"] => true,
        ["profiles", name] => name.ends_with(".toml"),
        ["skills" | "skill-versions", _, ..] => true,
        ["data", _, "tenants", _, "state.db"] => true,
        ["data", _, "tenants", _, "artifacts", _, ..] => true,
        ["data", _, "tenants", _, "principals", _, "SOUL.md"] => true,
        [
            "data",
            _,
            "tenants",
            _,
            "principals",
            _,
            "skills" | "skill-versions",
            _,
            ..,
        ] => true,
        _ => false,
    }
}
fn database_path(path: &str) -> Result<bool> {
    Ok(matches!(
        parts(path)?.as_slice(),
        ["data", _, "tenants", _, "state.db"]
    ))
}
fn collect(home: &Path, dir: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
    for child in fs::read_dir(dir)? {
        let child = child?;
        let path = child.path();
        let relative = path.strip_prefix(home)?;
        let utf8 = relative.to_str().is_some();
        let rel = relative.to_string_lossy().replace('\\', "/");
        // Do not descend into excluded top-level material (including credentials).
        let top = rel.split('/').next().unwrap_or_default();
        if !matches!(
            top,
            "config.toml" | "SOUL.md" | "profiles" | "skills" | "skill-versions" | "data"
        ) {
            continue;
        }
        let meta = fs::symlink_metadata(&path)?;
        // A symlinked directory could hide state that belongs in the archive.
        ensure!(
            !meta.file_type().is_symlink(),
            "backup refuses symlinks in included trees: {rel:?}"
        );
        if meta.is_dir() {
            collect(home, &path, files)?;
            continue;
        }
        // Decide inclusion first: material outside the allowlist (quarantined
        // drafts, caches) is never archived, so its names cannot fail a backup.
        let shape = rel.split('/').collect::<Vec<_>>();
        if !audit_key(&shape) && !state_shape(&shape) {
            continue;
        }
        if !audit_key(&shape) && shape.iter().any(|name| credential_name(name)) {
            ensure!(
                !skill_tree(&shape),
                "backup cannot archive {rel:?}: credential-like file names are never archived, and a skill restored without it would no longer match its review. Remove or rename the file"
            );
            continue;
        }
        ensure!(utf8, "backup cannot archive non-UTF-8 path {rel:?}");
        parts(&rel).with_context(|| format!("backup cannot archive {rel:?}"))?;
        ensure!(meta.is_file(), "nonregular file refused: {rel:?}");
        ensure!(files.len() < MAX_FILES, "backup file count limit exceeded");
        files.push(path);
    }
    Ok(())
}
fn hash(reader: &mut dyn Read, writer: &mut dyn Write, length: u64) -> Result<String> {
    let mut hasher = Sha256::new();
    let mut left = length;
    let mut buffer = [0; 64 * 1024];
    while left > 0 {
        let n = reader.read(&mut buffer[..left.min(65536) as usize])?;
        ensure!(n > 0, "truncated backup payload");
        writer.write_all(&buffer[..n])?;
        hasher.update(&buffer[..n]);
        left -= n as u64;
    }
    Ok(hex::encode(hasher.finalize()))
}
/// Create a new encrypted archive; never overwrite an existing archive. Output
/// must be outside the source home. Retention is a separate explicit operation.
pub fn create(home: &Path, output: &Path, recipient: &str, signer: &Path) -> Result<Manifest> {
    let signer = signing_key(signer)?;
    reject_symlink_ancestors(home)?;
    let home = home.canonicalize()?;
    reject_symlink_ancestors(output)?;
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    ensure!(
        !parent.canonicalize()?.starts_with(&home),
        "backup output must be outside source home"
    );
    ensure!(!output.exists(), "backup output already exists");
    let _lease = home_lease(&home, true)?;
    // Also detect older daemons that predate the home lease.
    let mut legacy = Vec::new();
    let runtime = home.join("runtime");
    if runtime.is_dir() {
        ensure!(!runtime.is_symlink(), "symlink runtime refused");
        for entry in fs::read_dir(runtime)? {
            let path = entry?.path();
            if path.extension().is_some_and(|s| s == "lock") {
                ensure!(!path.is_symlink(), "symlink runtime lock refused");
                let file = OpenOptions::new().read(true).write(true).open(path)?;
                file.try_lock_exclusive()
                    .context("stop the daemon before backup")?;
                legacy.push(file);
            }
        }
    }
    let public: x25519::Recipient = recipient
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid age recipient"))?;
    // Under the exclusive lease no other snapshot is running: anything staged
    // in this home is plaintext left by an interrupted run.
    let stage = stage_dir(CREATE_STAGE, &home)?;
    sweep(
        &home,
        CREATE_STAGE,
        stage.path(),
        std::time::Duration::ZERO,
        true,
    )?;
    let mut sources = Vec::new();
    collect(&home, &home, &mut sources)?;
    sources.sort();
    let mut files = Vec::new();
    let mut total = 0_u64;
    for source in sources {
        let relative = source.strip_prefix(&home)?;
        let dest = stage.path().join(relative);
        private_dir(dest.parent().context("snapshot parent missing")?)?;
        if database_path(
            relative
                .to_str()
                .context("invalid database path")?
                .replace('\\', "/")
                .as_str(),
        )? {
            let db = Connection::open_with_flags(&source, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            let mut snapshot = Connection::open(&dest)?;
            rusqlite::backup::Backup::new(&db, &mut snapshot)?.run_to_completion(
                128,
                std::time::Duration::from_millis(5),
                None,
            )?;
            let check: String = snapshot.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
            ensure!(check == "ok", "SQLite snapshot integrity check failed");
            drop(snapshot);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&dest, fs::Permissions::from_mode(0o600))?;
            }
        } else {
            let mut input = File::open(&source)?;
            let mut out = private_file(&dest)?;
            std::io::copy(
                &mut std::io::Read::by_ref(&mut input).take(MAX_FILE_BYTES + 1),
                &mut out,
            )?;
        }
        let bytes = dest.metadata()?.len();
        ensure!(bytes <= MAX_FILE_BYTES, "backup file size limit exceeded");
        total = total.checked_add(bytes).context("backup size overflow")?;
        ensure!(total <= MAX_BYTES, "backup total size limit exceeded");
        let digest = hash(&mut File::open(&dest)?, &mut std::io::sink(), bytes)?;
        files.push(Entry {
            path: relative
                .to_str()
                .context("invalid path")?
                .replace('\\', "/"),
            bytes,
            sha256: digest,
        });
    }
    let manifest = Manifest {
        format: 2,
        created_ms: layeragent_protocol::now_ms(),
        schema_version: crate::SCHEMA_VERSION,
        files,
    };
    let encoded = serde_json::to_vec(&manifest)?;
    ensure!(
        encoded.len() as u64 <= MAX_MANIFEST,
        "manifest size limit exceeded"
    );
    // Temporary ciphertext is private and only installed after age authentication
    // has been finalized and fsync has completed.
    let mut ciphertext = tempfile::Builder::new()
        .prefix(PARTIAL_ARCHIVE)
        .tempfile_in(parent)?;
    sweep(
        parent,
        PARTIAL_ARCHIVE,
        ciphertext.path(),
        STALE_AFTER,
        false,
    )?;
    let encryptor =
        age::Encryptor::with_recipients(std::iter::once(&public as &dyn age::Recipient))?;
    let mut writer = encryptor.wrap_output(ciphertext.as_file_mut())?;
    writer.write_all(MAGIC)?;
    writer.write_all(&(encoded.len() as u64).to_be_bytes())?;
    writer.write_all(&encoded)?;
    let mut signed = MAGIC.to_vec();
    signed.extend_from_slice(&encoded);
    writer.write_all(&signer.sign(&signed).to_bytes())?;
    for entry in &manifest.files {
        let digest = hash(
            &mut File::open(stage.path().join(&entry.path))?,
            &mut writer,
            entry.bytes,
        )?;
        ensure!(digest == entry.sha256, "snapshot changed while archiving");
    }
    writer.finish()?;
    ciphertext.as_file().sync_all()?;
    ciphertext.persist_noclobber(output).map_err(|e| e.error)?;
    sync_dir(parent)?;
    Ok(manifest)
}
fn sync_dir(path: &Path) -> Result<()> {
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}
fn read_manifest(reader: &mut dyn Read, signer: &VerifyingKey) -> Result<Manifest> {
    let mut magic = vec![0; MAGIC.len()];
    reader.read_exact(&mut magic)?;
    ensure!(magic == MAGIC, "unsupported backup format");
    let mut size = [0; 8];
    reader.read_exact(&mut size)?;
    let size = u64::from_be_bytes(size);
    ensure!(size <= MAX_MANIFEST, "manifest size limit exceeded");
    let mut bytes = vec![0; size as usize];
    reader.read_exact(&mut bytes)?;
    let mut signature = [0u8; 64];
    reader.read_exact(&mut signature)?;
    let mut signed = MAGIC.to_vec();
    signed.extend_from_slice(&bytes);
    signer
        .verify_strict(&signed, &Signature::from_bytes(&signature))
        .context("backup signer is not trusted or manifest changed")?;
    let manifest: Manifest = serde_json::from_slice(&bytes)?;
    ensure!(
        manifest.format == 2 && manifest.schema_version <= crate::SCHEMA_VERSION,
        "unsupported backup version"
    );
    ensure!(
        manifest.files.len() <= MAX_FILES,
        "file count limit exceeded"
    );
    let mut paths = BTreeSet::new();
    let mut total = 0_u64;
    for entry in &manifest.files {
        ensure!(
            allowed(&entry.path)?,
            "backup entry outside state allowlist"
        );
        ensure!(paths.insert(&entry.path), "duplicate backup path");
        ensure!(
            entry.bytes <= MAX_FILE_BYTES,
            "backup file size limit exceeded"
        );
        ensure!(
            entry.sha256.len() == 64 && entry.sha256.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid digest"
        );
        total = total
            .checked_add(entry.bytes)
            .context("backup size overflow")?;
        ensure!(total <= MAX_BYTES, "backup total size limit exceeded");
    }
    Ok(manifest)
}
/// Where decrypted entries go: every file (restore), or only the databases
/// whose integrity is checked (verify).
#[derive(Clone, Copy)]
enum Target<'a> {
    All(&'a Path),
    Databases(&'a Path),
}
fn unpack(
    archive: &Path,
    key: &Path,
    target: Target<'_>,
    trusted_signer: &str,
) -> Result<Manifest> {
    reject_symlink_ancestors(archive)?;
    let archive_meta = archive.metadata()?;
    ensure!(
        archive_meta.is_file(),
        "backup archive must be a regular file"
    );
    ensure!(
        archive_meta.len() <= MAX_BYTES + MAX_MANIFEST + 16 * 1024 * 1024,
        "archive size limit exceeded"
    );
    // Generated archives have one short X25519 recipient stanza. Bound the
    // unauthenticated age header before handing it to the general parser.
    let mut header = Vec::new();
    File::open(archive)?.take(65_536).read_to_end(&mut header)?;
    ensure!(
        header.windows(5).any(|bytes| bytes == b"\n--- "),
        "age header size limit exceeded"
    );
    let identity = identity(key)?;
    let decryptor = age::Decryptor::new(File::open(archive)?)?;
    let mut reader = decryptor.decrypt(std::iter::once(&identity as &dyn age::Identity))?;
    let manifest = read_manifest(&mut reader, &trusted_key(trusted_signer)?)?;
    for entry in &manifest.files {
        let base = match target {
            Target::All(base) => Some(base),
            Target::Databases(base) if database_path(&entry.path)? => Some(base),
            Target::Databases(_) => None,
        };
        let mut target: Box<dyn Write> = if let Some(base) = base {
            let path = base.join(&entry.path);
            private_dir(path.parent().context("restore parent missing")?)?;
            Box::new(private_file(&path)?)
        } else {
            Box::new(std::io::sink())
        };
        let digest = hash(&mut reader, target.as_mut(), entry.bytes)?;
        ensure!(digest == entry.sha256, "backup checksum mismatch");
        target.flush()?;
    }
    // Read to authenticated EOF; no restored directory is published before this.
    let mut extra = [0];
    ensure!(
        reader.read(&mut extra)? == 0,
        "unexpected trailing backup payload"
    );
    Ok(manifest)
}
/// The checks a restore applies to decrypted content before publishing it.
/// `verify` runs the same ones, so an archive it accepts also restores.
fn check_unpacked(stage: &Path, manifest: &Manifest) -> Result<()> {
    for entry in &manifest.files {
        if database_path(&entry.path)? {
            let db = Connection::open_with_flags(
                stage.join(&entry.path),
                OpenFlags::SQLITE_OPEN_READ_ONLY,
            )?;
            let check: String = db.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
            ensure!(
                check == "ok",
                "restored database integrity check failed: {:?}",
                entry.path
            );
            let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
            ensure!(
                version <= crate::SCHEMA_VERSION,
                "restored database has an unsupported schema: {:?}",
                entry.path
            );
        }
    }
    Ok(())
}
/// Decrypts and authenticates the whole archive and checks its databases as a
/// restore would. Databases are staged privately and removed afterwards.
pub fn verify(archive: &Path, key: &Path, trusted_signer: &str) -> Result<Manifest> {
    let temp = std::env::temp_dir();
    let stage = stage_dir(VERIFY_STAGE, &temp)?;
    sweep(&temp, VERIFY_STAGE, stage.path(), STALE_AFTER, false)?;
    let manifest = unpack(
        archive,
        key,
        Target::Databases(stage.path()),
        trusted_signer,
    )?;
    check_unpacked(stage.path(), &manifest)?;
    Ok(manifest)
}
/// Restore into a new, nonexistent home. Never merges with existing data and
/// never replaces an existing home, even if it is empty. Secrets must be reconnected.
pub fn restore(
    archive: &Path,
    key: &Path,
    destination: &Path,
    trusted_signer: &str,
) -> Result<Manifest> {
    reject_symlink_ancestors(destination)?;
    ensure!(
        !destination.exists(),
        "restore requires a new, nonexistent destination"
    );
    let parent = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    // Lock the parent to prevent competing LayerAgent restores; this also
    // makes every restore stage left in it a leftover of an interrupted run.
    // The home parent must be private to the operator, not writable by
    // another user.
    let guard_path = parent.join(".layeragent-restore.lock");
    ensure!(!guard_path.is_symlink(), "symlink restore lock refused");
    let mut options = OpenOptions::new();
    options.create(true).truncate(false).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let guard = options.open(guard_path)?;
    guard
        .try_lock_exclusive()
        .context("another restore is active")?;
    let stage = stage_dir(RESTORE_STAGE, parent)?;
    sweep(
        parent,
        RESTORE_STAGE,
        stage.path(),
        std::time::Duration::ZERO,
        false,
    )?;
    let manifest = unpack(archive, key, Target::All(stage.path()), trusted_signer)?;
    check_unpacked(stage.path(), &manifest)?;
    for entry in &manifest.files {
        let path = stage.path().join(&entry.path);
        OpenOptions::new().write(true).open(path)?.sync_all()?;
    }
    let mut directories = BTreeSet::new();
    directories.insert(stage.path().to_path_buf());
    for entry in &manifest.files {
        let restored = stage.path().join(&entry.path);
        for directory in restored.parent().into_iter().flat_map(Path::ancestors) {
            if !directory.starts_with(stage.path()) {
                break;
            }
            directories.insert(directory.to_path_buf());
        }
    }
    for directory in directories.into_iter().rev() {
        sync_dir(&directory)?;
    }
    // Refuse an existing destination again immediately before rename.
    ensure!(
        !destination.exists(),
        "restore destination appeared during verification"
    );
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    rustix::fs::renameat_with(
        rustix::fs::CWD,
        stage.path(),
        rustix::fs::CWD,
        destination,
        rustix::fs::RenameFlags::NOREPLACE,
    )?;
    #[cfg(target_os = "windows")]
    fs::rename(stage.path(), destination)?;
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    anyhow::bail!("atomic non-overwriting restore is unsupported on this platform");
    sync_dir(parent)?;
    Ok(manifest)
}
/// Prune only archives created with LayerAgent's exact retention naming format.
/// An explicit directory and count prevent deleting arbitrary `.age` files.
pub fn retain(directory: &Path, keep: usize) -> Result<usize> {
    ensure!(keep > 0, "retention must keep at least one archive");
    reject_symlink_ancestors(directory)?;
    let mut archives = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        // Only files that look like LayerAgent archives count toward the
        // retained set, so stray or truncated files cannot evict real ones.
        if let Some(id) = name
            .strip_prefix("layeragent-backup-")
            .and_then(|s| s.strip_suffix(".age"))
            && id.len() == 20
            && id.bytes().all(|b| b.is_ascii_digit())
            && id.parse::<u128>().is_ok_and(|stamp| {
                stamp <= (layeragent_protocol::now_ms().max(0) as u128) * 1_000_000
            })
            && entry.file_type()?.is_file()
            && looks_like_archive(&entry.path())?
        {
            archives.push((name, entry.path()));
        }
    }
    archives.sort();
    let remove = archives.len().saturating_sub(keep);
    for (_, path) in archives.into_iter().take(remove) {
        fs::remove_file(path)?;
    }
    Ok(remove)
}

/// An age file with an X25519 recipient, large enough to hold a backup.
fn looks_like_archive(path: &Path) -> Result<bool> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() || meta.len() < MIN_ARCHIVE_BYTES {
        return Ok(false);
    }
    let mut header = Vec::new();
    File::open(path)?.take(4096).read_to_end(&mut header)?;
    Ok(header.starts_with(AGE_HEADER)
        && header.windows(10).any(|w| w == b"\n-> X25519")
        && header.windows(5).any(|w| w == b"\n--- "))
}

#[cfg(test)]
mod tests {
    fn test_signer() -> String {
        hex::encode(
            ed25519_dalek::SigningKey::from_bytes(&[7; 32])
                .verifying_key()
                .as_bytes(),
        )
    }
    fn create(
        home: &std::path::Path,
        output: &std::path::Path,
        recipient: &str,
    ) -> anyhow::Result<super::Manifest> {
        let key = tempfile::NamedTempFile::new()?;
        std::fs::write(key.path(), [7; 32])?;
        super::create(home, output, recipient, key.path())
    }
    fn verify(archive: &std::path::Path, key: &std::path::Path) -> anyhow::Result<super::Manifest> {
        super::verify(archive, key, &test_signer())
    }
    fn restore(
        archive: &std::path::Path,
        key: &std::path::Path,
        dest: &std::path::Path,
    ) -> anyhow::Result<super::Manifest> {
        super::restore(archive, key, dest, &test_signer())
    }
    use super::*;
    fn test_dir() -> Result<tempfile::TempDir> {
        // macOS /var is a system symlink; fixture paths use its physical parent.
        Ok(tempfile::tempdir_in(std::env::temp_dir().canonicalize()?)?)
    }
    fn fixture() -> Result<(tempfile::TempDir, PathBuf, PathBuf, String)> {
        let root = test_dir()?;
        let home = root.path().join("source");
        private_dir(&home)?;
        fs::write(
            home.join("config.toml"),
            "instructions = 'backup fixture'\n",
        )?;
        let dbpath = home.join("data/default/tenants/default/state.db");
        private_dir(dbpath.parent().context("parent")?)?;
        let db = Connection::open(dbpath)?;
        db.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE test(value TEXT); INSERT INTO test VALUES('persisted');")?;
        let key = root.path().join("identity");
        let recipient = keygen(&key)?;
        Ok((root, home, key, recipient))
    }
    #[test]
    fn recipient_knowledge_cannot_forge_a_trusted_backup() -> Result<()> {
        let (root, home, identity, recipient) = fixture()?;
        let archive = root.path().join("valid.age");
        create(&home, &archive, &recipient)?;
        assert!(verify(&archive, &identity).is_ok());
        let attacker = tempfile::NamedTempFile::new()?;
        std::fs::write(attacker.path(), [8; 32])?;
        let forged = root.path().join("forged.age");
        super::create(&home, &forged, &recipient, attacker.path())?;
        assert!(verify(&forged, &identity).is_err());
        let destination = root.path().join("must-not-restore");
        assert!(restore(&forged, &identity, &destination).is_err());
        assert!(!destination.exists());
        let wrong = hex::encode(
            ed25519_dalek::SigningKey::from_bytes(&[9; 32])
                .verifying_key()
                .as_bytes(),
        );
        assert!(super::verify(&archive, &identity, &wrong).is_err());
        Ok(())
    }

    #[test]
    fn encrypted_roundtrip_verifies_sqlite_and_excludes_secrets() -> Result<()> {
        let (root, home, key, recipient) = fixture()?;
        fs::write(home.join("service.env"), "TOKEN=must-not-back-up")?;
        private_dir(&home.join("skills/example"))?;
        fs::write(home.join("skills/example/SKILL.md"), "test skill")?;
        fs::write(home.join("skills/example/.env"), "TOKEN=also-excluded")?;
        let archive = root.path().join("snapshot.age");
        // A skill would lose a file on restore: the backup names it and stops.
        let refused = create(&home, &archive, &recipient).expect_err("must be refused");
        assert!(
            format!("{refused:#}").contains("skills/example/.env"),
            "{refused:#}"
        );
        assert!(!archive.exists());
        fs::remove_file(home.join("skills/example/.env"))?;
        let manifest = create(&home, &archive, &recipient)?;
        assert_eq!(manifest.files.len(), 3);
        assert!(!fs::read(&archive)?.windows(9).any(|w| w == b"persisted"));
        assert_eq!(verify(&archive, &key)?.files.len(), 3);
        let dest = root.path().join("restored");
        restore(&archive, &key, &dest)?;
        let db = Connection::open(dest.join("data/default/tenants/default/state.db"))?;
        assert_eq!(
            db.query_row("SELECT value FROM test", [], |r| r.get::<_, String>(0))?,
            "persisted"
        );
        assert!(!dest.join("service.env").exists());
        assert!(!dest.join("skills/example/.env").exists());
        assert!(restore(&archive, &key, &dest).is_err());
        assert!(create(&home, &archive, &recipient).is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(dest.metadata()?.permissions().mode() & 0o777, 0o700);
            assert_eq!(
                dest.join("config.toml").metadata()?.permissions().mode() & 0o777,
                0o600
            );
        }
        Ok(())
    }
    #[test]
    fn active_runtime_wrong_key_tamper_and_truncation_fail_closed() -> Result<()> {
        let (root, home, key, recipient) = fixture()?;
        let archive = root.path().join("snapshot.age");
        let lease = runtime_lease(&home)?;
        assert!(create(&home, &archive, &recipient).is_err());
        drop(lease);
        create(&home, &archive, &recipient)?;
        let wrong = root.path().join("wrong");
        keygen(&wrong)?;
        assert!(verify(&archive, &wrong).is_err());
        let mut bytes = fs::read(&archive)?;
        let last = bytes.len() - 1;
        bytes[last] ^= 1;
        fs::write(&archive, &bytes)?;
        let dest = root.path().join("destination");
        assert!(restore(&archive, &key, &dest).is_err());
        assert!(!dest.exists());
        bytes.truncate(bytes.len() / 2);
        fs::write(&archive, bytes)?;
        assert!(verify(&archive, &key).is_err());
        fs::write(&archive, vec![b'a'; 65_537])?;
        assert!(verify(&archive, &key).is_err());
        assert!(verify(root.path(), &key).is_err());
        Ok(())
    }
    fn malicious(
        root: &Path,
        recipient: &str,
        manifest: &Manifest,
        payload: &[u8],
    ) -> Result<PathBuf> {
        let archive = root.join("malicious.age");
        let key: x25519::Recipient = recipient
            .parse()
            .map_err(|_| anyhow::anyhow!("recipient"))?;
        let mut encrypted =
            age::Encryptor::with_recipients(std::iter::once(&key as &dyn age::Recipient))?
                .wrap_output(File::create(&archive)?)?;
        let bytes = serde_json::to_vec(manifest)?;
        encrypted.write_all(MAGIC)?;
        encrypted.write_all(&(bytes.len() as u64).to_be_bytes())?;
        encrypted.write_all(&bytes)?;
        encrypted.write_all(payload)?;
        encrypted.finish()?;
        Ok(archive)
    }
    #[test]
    fn authenticated_malicious_manifest_and_extra_payload_rejected() -> Result<()> {
        let (root, _, key, recipient) = fixture()?;
        for path in [
            "../escape",
            "/absolute",
            "skills/x/../../escape",
            "skills/x/evil\\file",
            "runtime/token.json",
            "skills/x/.env",
            "profiles/C:evil.toml",
            "skills/x/CON",
            "skills/x/PRN.txt",
            "skills/x/a.",
        ] {
            let manifest = Manifest {
                format: 1,
                created_ms: 0,
                schema_version: 1,
                files: vec![Entry {
                    path: path.into(),
                    bytes: 0,
                    sha256: hex::encode(Sha256::digest([])),
                }],
            };
            let archive = malicious(root.path(), &recipient, &manifest, &[])?;
            assert!(verify(&archive, &key).is_err(), "accepted {path}");
        }
        let mut manifest = Manifest {
            format: 1,
            created_ms: 0,
            schema_version: 1,
            files: vec![],
        };
        let archive = malicious(root.path(), &recipient, &manifest, b"extra")?;
        assert!(verify(&archive, &key).is_err());
        manifest.files.push(Entry {
            path: "config.toml".into(),
            bytes: MAX_FILE_BYTES + 1,
            sha256: "a".repeat(64),
        });
        let archive = malicious(root.path(), &recipient, &manifest, b"")?;
        assert!(verify(&archive, &key).is_err());
        manifest.files[0].bytes = 0;
        manifest.files[0].sha256 = hex::encode(Sha256::digest([]));
        manifest.files.push(Entry {
            path: "config.toml".into(),
            bytes: 0,
            sha256: hex::encode(Sha256::digest([])),
        });
        let archive = malicious(root.path(), &recipient, &manifest, b"")?;
        assert!(verify(&archive, &key).is_err());
        Ok(())
    }
    #[cfg(unix)]
    #[test]
    fn symlink_and_overpermissive_identity_rejected() -> Result<()> {
        use std::os::unix::{fs::PermissionsExt, fs::symlink};
        let (root, home, key, recipient) = fixture()?;
        private_dir(&home.join("skills/x"))?;
        symlink(&key, home.join("skills/x/key"))?;
        assert!(create(&home, &root.path().join("archive.age"), &recipient).is_err());
        fs::remove_file(home.join("skills/x/key"))?;
        let archive = root.path().join("archive.age");
        create(&home, &archive, &recipient)?;
        fs::set_permissions(&key, fs::Permissions::from_mode(0o644))?;
        assert!(verify(&archive, &key).is_err());
        Ok(())
    }
    #[test]
    fn retention_preserves_unrelated_files() -> Result<()> {
        let (root, home, _, recipient) = fixture()?;
        let dir = root.path().join("archives");
        private_dir(&dir)?;
        for stamp in 1..=2 {
            create(
                &home,
                &dir.join(format!("layeragent-backup-{stamp:020}.age")),
                &recipient,
            )?;
        }
        for name in ["other.age", "layeragent-backup-not-a-timestamp.age"] {
            fs::copy(
                dir.join("layeragent-backup-00000000000000000001.age"),
                dir.join(name),
            )?;
        }
        // Validly named files that are not archives neither count nor go.
        for stamp in 3..=5 {
            fs::write(
                dir.join(format!("layeragent-backup-{stamp:020}.age")),
                "encrypted",
            )?;
        }
        assert_eq!(retain(&dir, 1)?, 1);
        assert!(
            !dir.join("layeragent-backup-00000000000000000001.age")
                .exists()
        );
        assert!(
            dir.join("layeragent-backup-00000000000000000002.age")
                .exists()
        );
        assert!(
            dir.join("layeragent-backup-00000000000000000005.age")
                .exists()
        );
        assert!(dir.join("other.age").exists());
        assert!(dir.join("layeragent-backup-not-a-timestamp.age").exists());
        assert!(retain(&dir, 0).is_err());
        Ok(())
    }
    #[test]
    fn excluded_names_never_fail_a_backup_and_included_ones_are_named() -> Result<()> {
        let (root, home, key, recipient) = fixture()?;
        // A quarantined draft is not archived, so its name cannot break backups.
        let draft = home.join("data/default/tenants/default/principals/p/skill-quarantine/x");
        private_dir(&draft)?;
        fs::write(draft.join("notes:v2.txt"), "draft")?;
        let archive = root.path().join("snapshot.age");
        let manifest = create(&home, &archive, &recipient)?;
        assert!(
            manifest
                .files
                .iter()
                .all(|f| !f.path.contains("quarantine"))
        );
        verify(&archive, &key)?;
        // An accepted skill with such a name is reported by path.
        private_dir(&home.join("skills/x"))?;
        fs::write(home.join("skills/x/notes:v2.txt"), "skill")?;
        let refused = create(&home, &root.path().join("second.age"), &recipient)
            .expect_err("must be refused");
        assert!(
            format!("{refused:#}").contains("skills/x/notes:v2.txt"),
            "{refused:#}"
        );
        Ok(())
    }
    #[test]
    fn interrupted_runs_leave_no_plaintext_behind() -> Result<()> {
        let (root, home, key, recipient) = fixture()?;
        // Plaintext left by an interrupted snapshot, old and new naming.
        for stale in [".layeragent-backup-stage-abc123", ".tmpAbC123"] {
            private_dir(&home.join(stale).join("data"))?;
            fs::write(home.join(stale).join("config.toml"), "secret state")?;
        }
        let archive = root.path().join("snapshot.age");
        create(&home, &archive, &recipient)?;
        assert!(!home.join(".layeragent-backup-stage-abc123").exists());
        assert!(!home.join(".tmpAbC123").exists());
        let leftovers = |dir: &Path, prefix: &str| -> Result<usize> {
            Ok(fs::read_dir(dir)?
                .filter_map(Result::ok)
                .filter(|e| e.file_name().to_string_lossy().starts_with(prefix))
                .count())
        };
        assert_eq!(leftovers(&home, CREATE_STAGE)?, 0);
        assert_eq!(leftovers(root.path(), PARTIAL_ARCHIVE)?, 0);
        // A restore stage left by an interrupted restore is swept by the next one.
        let stale = root.path().join(format!("{RESTORE_STAGE}old"));
        private_dir(&stale)?;
        fs::write(stale.join("config.toml"), "secret state")?;
        restore(&archive, &key, &root.path().join("restored"))?;
        assert!(!stale.exists());
        assert_eq!(leftovers(root.path(), RESTORE_STAGE)?, 0);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let stage = stage_dir(RESTORE_STAGE, root.path())?;
            assert_eq!(stage.path().metadata()?.permissions().mode() & 0o777, 0o700);
        }
        Ok(())
    }
    #[test]
    fn verify_rejects_what_restore_rejects() -> Result<()> {
        let (root, _, key, recipient) = fixture()?;
        let payload = b"not a sqlite database at all, but authenticated";
        let manifest = Manifest {
            format: 2,
            created_ms: 0,
            schema_version: 1,
            files: vec![Entry {
                path: "data/default/tenants/default/state.db".into(),
                bytes: payload.len() as u64,
                sha256: hex::encode(Sha256::digest(payload)),
            }],
        };
        let archive = root.path().join("signed.age");
        let public: x25519::Recipient = recipient
            .parse()
            .map_err(|_| anyhow::anyhow!("recipient"))?;
        let mut encrypted =
            age::Encryptor::with_recipients(std::iter::once(&public as &dyn age::Recipient))?
                .wrap_output(File::create(&archive)?)?;
        let bytes = serde_json::to_vec(&manifest)?;
        encrypted.write_all(MAGIC)?;
        encrypted.write_all(&(bytes.len() as u64).to_be_bytes())?;
        encrypted.write_all(&bytes)?;
        let mut signed = MAGIC.to_vec();
        signed.extend_from_slice(&bytes);
        encrypted.write_all(&SigningKey::from_bytes(&[7; 32]).sign(&signed).to_bytes())?;
        encrypted.write_all(payload)?;
        encrypted.finish()?;
        let destination = root.path().join("restored");
        assert!(restore(&archive, &key, &destination).is_err());
        assert!(!destination.exists());
        assert!(verify(&archive, &key).is_err());
        Ok(())
    }
}
