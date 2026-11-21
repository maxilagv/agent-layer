//! Incremental workspace change tracking.
//!
//! A [`Tracker`] keeps a baseline taken when a turn starts and a current view that is
//! refreshed after every tool call that can modify files. On Linux an inotify instance is
//! read synchronously at refresh time: the kernel queues an event during the very write
//! that the finished tool performed, so nothing is lost to thread scheduling, and only the
//! reported paths are re-hashed. Everywhere else, and whenever the queue overflows or a
//! watch cannot be established, refresh falls back to a stat walk that re-hashes only files
//! whose (mtime, size, inode) changed. The turn-final diff always uses the stat walk.
//!
//! Attribution is by observation window: a change seen between two refreshes may also come
//! from another person or program. Coverage limits are reported with every result.
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Read,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};
use tokio_util::sync::CancellationToken;

const MAX_ENTRIES: usize = 100_000;
const MAX_HASHED: u64 = 1_073_741_824;
const MAX_FILE: u64 = 134_217_728;
const MAX_TEXT_FILE: u64 = 1_048_576;
const MAX_TEXT_TOTAL: usize = 33_554_432;
const DIFF_LIMIT: usize = 4_194_304;
/// Files modified this recently are re-hashed even if their stamp matches (coarse mtimes).
const RACY_WINDOW: Duration = Duration::from_secs(2);
#[cfg(target_os = "linux")]
const MAX_WATCHES: usize = 16_384;
const EXCLUDED: [&str; 7] = [
    ".git",
    ".agents",
    "target",
    "node_modules",
    ".venv",
    "venv",
    "__pycache__",
];

/// Skipped paths listed by name in coverage; the count is always complete.
const MAX_LISTED_SKIPS: usize = 64;

#[derive(Clone, PartialEq, Debug, Default)]
struct Stamp {
    mtime_ns: i128,
    size: u64,
    inode: u64,
    /// Hardlink count: creating an alias must invalidate the cached state.
    links: u64,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum EntryKind {
    Regular,
    Symlink,
    /// FIFO, socket or device node.
    Special,
    /// Exists, but its content could not be captured. Never reported as deleted.
    Unreadable,
}

impl EntryKind {
    fn name(self) -> &'static str {
        match self {
            Self::Regular => "file",
            Self::Symlink => "symlink",
            Self::Special => "special",
            Self::Unreadable => "unknown",
        }
    }
}

#[derive(Clone)]
struct FileState {
    kind: EntryKind,
    /// `None` only for [`EntryKind::Unreadable`].
    hash: Option<String>,
    bytes: u64,
    text: Option<String>,
    stamp: Stamp,
    /// A regular file with other hardlink aliases; its text is never retained.
    hardlinked: bool,
    /// Why an entry is unreadable, or the escaped target of a symlink.
    note: Option<String>,
}

impl FileState {
    fn unreadable(stamp: Stamp, hardlinked: bool, reason: impl Into<String>) -> Self {
        let mut reason = reason.into();
        if reason.len() > 200 {
            let mut end = 200;
            while !reason.is_char_boundary(end) {
                end -= 1;
            }
            reason.truncate(end);
        }
        Self {
            kind: EntryKind::Unreadable,
            hash: None,
            bytes: 0,
            text: None,
            stamp,
            hardlinked,
            note: Some(reason),
        }
    }

    /// Whether two observations show the same content. Unreadable entries are
    /// compared by their stat stamp, the only evidence available.
    fn same(&self, other: &Self) -> bool {
        self.kind == other.kind
            && match (&self.hash, &other.hash) {
                (Some(a), Some(b)) => a == b,
                (None, None) => self.stamp == other.stamp && self.note == other.note,
                _ => false,
            }
    }

    fn bytes(&self) -> Option<u64> {
        (self.kind != EntryKind::Unreadable).then_some(self.bytes)
    }
}

#[derive(Default, Clone)]
pub(super) struct Snapshot {
    files: BTreeMap<PathBuf, FileState>,
    skipped: usize,
    /// Bounded, escaped list of paths behind `skipped`.
    skipped_paths: Vec<String>,
    scan_limited: bool,
}

impl Snapshot {
    fn note_skip(&mut self, path: Option<&Path>) {
        self.skipped += 1;
        if self.skipped_paths.len() < MAX_LISTED_SKIPS {
            self.skipped_paths
                .push(path.map_or_else(|| "(unknown)".into(), |p| display_path(p).0));
        }
    }

    fn unreadable(&self) -> usize {
        self.files
            .values()
            .filter(|s| s.kind == EntryKind::Unreadable)
            .count()
    }
}

fn stamp_of(meta: &std::fs::Metadata) -> Stamp {
    #[cfg(unix)]
    let (inode, links) = (
        std::os::unix::fs::MetadataExt::ino(meta),
        std::os::unix::fs::MetadataExt::nlink(meta),
    );
    #[cfg(not(unix))]
    let (inode, links) = (0, 1);
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos() as i128);
    Stamp {
        mtime_ns,
        size: meta.len(),
        inode,
        links,
    }
}

/// Raw bytes of a workspace-relative path (`/`-separated).
fn path_bytes(path: &Path) -> std::borrow::Cow<'_, [u8]> {
    #[cfg(unix)]
    {
        std::borrow::Cow::Borrowed(std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str()))
    }
    #[cfg(not(unix))]
    {
        std::borrow::Cow::Owned(portable(path).into_bytes())
    }
}

/// Git-style C escaping. Returns the escaped text and whether quoting is
/// required. Lossless for every byte sequence: non-UTF-8 bytes, control
/// characters, quotes, backslashes and characters that reorder or break lines
/// on display become escapes, so a file name can never forge diff structure.
fn c_escape(bytes: &[u8]) -> (String, bool) {
    fn octal(out: &mut String, bytes: &[u8]) {
        for b in bytes {
            out.push_str(&format!("\\{b:03o}"));
        }
    }
    let mut out = String::with_capacity(bytes.len());
    let mut quoted = false;
    let push = |out: &mut String, text: &str, quoted: &mut bool| {
        for c in text.chars() {
            let simple = match c {
                '"' => Some("\\\""),
                '\\' => Some("\\\\"),
                '\n' => Some("\\n"),
                '\t' => Some("\\t"),
                '\r' => Some("\\r"),
                '\u{07}' => Some("\\a"),
                '\u{08}' => Some("\\b"),
                '\u{0b}' => Some("\\v"),
                '\u{0c}' => Some("\\f"),
                _ => None,
            };
            if let Some(escape) = simple {
                out.push_str(escape);
                *quoted = true;
            } else if c.is_control()
                || matches!(c, '\u{2028}' | '\u{2029}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{200e}' | '\u{200f}' | '\u{061c}' | '\u{feff}')
            {
                let mut buffer = [0u8; 4];
                octal(out, c.encode_utf8(&mut buffer).as_bytes());
                *quoted = true;
            } else {
                out.push(c);
            }
        }
    };
    let mut rest = bytes;
    while !rest.is_empty() {
        match std::str::from_utf8(rest) {
            Ok(text) => {
                push(&mut out, text, &mut quoted);
                break;
            }
            Err(error) => {
                let (valid, after) = rest.split_at(error.valid_up_to());
                push(
                    &mut out,
                    std::str::from_utf8(valid).unwrap_or_default(),
                    &mut quoted,
                );
                let bad = error.error_len().unwrap_or(after.len());
                octal(&mut out, &after[..bad]);
                quoted = true;
                rest = &after[bad..];
            }
        }
    }
    (out, quoted)
}

/// Lossless display form of a workspace path: plain when safe, otherwise
/// Git-style `"quoted"`. The flag tells consumers the value is escaped.
fn display_path(path: &Path) -> (String, bool) {
    let (inner, quoted) = c_escape(&path_bytes(path));
    if quoted {
        (format!("\"{inner}\""), true)
    } else {
        (inner, false)
    }
}

/// A diff header name (`a/…` or `b/…`) quoted as Git does when needed.
fn diff_header(prefix: &str, path: &Path) -> String {
    let (inner, quoted) = c_escape(&path_bytes(path));
    if quoted {
        format!("\"{prefix}/{inner}\"")
    } else {
        format!("{prefix}/{inner}")
    }
}

/// A workspace-relative path with `/` separators on every platform, matching the
/// file tools, Git and diff headers. On Linux and macOS this is the path as is.
/// Lossy for non-UTF-8 names: evidence uses [`display_path`] instead.
#[cfg_attr(unix, allow(dead_code))]
pub(crate) fn portable(path: &Path) -> String {
    path.components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

fn excluded_name(name: &str) -> bool {
    layeragent_config::is_secret_path_component(name) || EXCLUDED.contains(&name)
}

/// Only the inotify refresh path reports individual paths to filter.
#[cfg(target_os = "linux")]
fn trackable(relative: &Path) -> bool {
    relative
        .components()
        .all(|c| !excluded_name(&c.as_os_str().to_string_lossy()))
}

/// What a refresh found: previous states of changed/removed paths, and the paths that now
/// exist with new content.
#[derive(Default)]
pub(super) struct Delta {
    old: BTreeMap<PathBuf, FileState>,
    new: BTreeSet<PathBuf>,
}

pub(super) struct Tracker {
    root: PathBuf,
    #[cfg(target_os = "linux")]
    reader: layeragent_policy::files::ConfinedReader,
    baseline: Snapshot,
    current: Snapshot,
    hashed: u64,
    retained: usize,
    #[cfg(target_os = "linux")]
    watcher: Option<watch::Watcher>,
}

fn read_state(
    file: std::fs::File,
    hardlinked: bool,
    budget: &mut Budget,
    cancel: &CancellationToken,
) -> Result<FileState> {
    let meta = file.metadata()?;
    ensure!(meta.is_file(), "regular file required");
    let size = meta.len();
    ensure!(size <= MAX_FILE, "file exceeds capture limit");
    ensure!(budget.hashed + size <= MAX_HASHED, "hash budget exhausted");
    let mut reader = file.take(MAX_FILE.min(MAX_HASHED - budget.hashed) + 1);
    let mut hash = Sha256::new();
    let mut bytes = 0u64;
    let mut text = Vec::new();
    // An aliased file may share its inode with content outside the workspace:
    // hash it so it stays visible, but never copy its text into evidence.
    let keep_text =
        !hardlinked && size <= MAX_TEXT_FILE && budget.retained + size as usize <= MAX_TEXT_TOTAL;
    let mut buffer = [0u8; 65_536];
    loop {
        ensure!(!cancel.is_cancelled(), "workspace capture cancelled");
        let n = reader.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        bytes += n as u64;
        ensure!(bytes <= MAX_FILE, "file grew beyond capture limit");
        hash.update(&buffer[..n]);
        if keep_text && text.len() + n <= MAX_TEXT_FILE as usize {
            text.extend_from_slice(&buffer[..n]);
        }
    }
    let text = if keep_text && bytes == text.len() as u64 && !text.contains(&0) {
        String::from_utf8(text).ok()
    } else {
        None
    };
    if let Some(t) = &text {
        budget.retained += t.len();
    }
    budget.hashed += bytes;
    Ok(FileState {
        kind: EntryKind::Regular,
        hash: Some(hex::encode(hash.finalize())),
        bytes,
        text,
        stamp: stamp_of(&meta),
        hardlinked,
        note: None,
    })
}

struct Budget {
    hashed: u64,
    retained: usize,
}

impl Tracker {
    /// Opens a regular file for inventory: hardlinked files are opened too and
    /// flagged, unlike the alias-refusing reads that file tools use.
    fn open_source(&self, relative: &Path) -> Result<(std::fs::File, bool)> {
        #[cfg(target_os = "linux")]
        {
            self.reader.open_inventory(relative)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = relative;
            anyhow::bail!("safe workspace capture requires qualified Linux openat2")
        }
    }

    /// Observes one non-directory entry. Every entry that exists produces a
    /// state; content that cannot be captured becomes [`EntryKind::Unreadable`].
    /// Fails only on cancellation.
    fn capture(
        &self,
        relative: &Path,
        meta: &std::fs::Metadata,
        budget: &mut Budget,
        cancel: &CancellationToken,
    ) -> Result<FileState> {
        let stamp = stamp_of(meta);
        let file_type = meta.file_type();
        let state = if file_type.is_symlink() {
            match std::fs::read_link(self.root.join(relative)) {
                Ok(target) => {
                    let raw = path_bytes(&target);
                    let mut hash = Sha256::new();
                    hash.update(b"symlink\0");
                    hash.update(&raw);
                    FileState {
                        kind: EntryKind::Symlink,
                        hash: Some(hex::encode(hash.finalize())),
                        bytes: raw.len() as u64,
                        text: None,
                        stamp,
                        hardlinked: false,
                        note: Some(display_path(&target).0),
                    }
                }
                Err(e) => FileState::unreadable(stamp, false, format!("symlink unreadable: {e}")),
            }
        } else if file_type.is_file() {
            let hardlinked = stamp.links > 1;
            if meta.len() > MAX_FILE {
                FileState::unreadable(stamp, hardlinked, "file exceeds capture limit")
            } else {
                match self
                    .open_source(relative)
                    .and_then(|(file, hardlinked)| read_state(file, hardlinked, budget, cancel))
                {
                    Ok(state) => state,
                    Err(e) => FileState::unreadable(stamp, hardlinked, format!("{e:#}")),
                }
            }
        } else {
            let mut hash = Sha256::new();
            hash.update(b"special\0");
            #[cfg(unix)]
            hash.update(std::os::unix::fs::MetadataExt::mode(meta).to_le_bytes());
            FileState {
                kind: EntryKind::Special,
                hash: Some(hex::encode(hash.finalize())),
                bytes: 0,
                text: None,
                stamp,
                hardlinked: false,
                note: None,
            }
        };
        ensure!(!cancel.is_cancelled(), "workspace capture cancelled");
        Ok(state)
    }

    /// Takes the baseline with a full scan.
    pub(super) fn start(root: &Path, cancel: &CancellationToken) -> Result<Self> {
        let mut tracker = Self {
            root: root.to_path_buf(),
            #[cfg(target_os = "linux")]
            reader: layeragent_policy::files::ConfinedReader::new(root)?,
            baseline: Snapshot::default(),
            current: Snapshot::default(),
            hashed: 0,
            retained: 0,
            #[cfg(target_os = "linux")]
            watcher: None,
        };
        tracker.walk(cancel)?;
        #[cfg(target_os = "linux")]
        {
            // Watches are established after the scan; anything that changes in between is
            // caught by the stat walk the final diff always performs.
            tracker.watcher = watch::Watcher::new(&tracker.root);
        }
        tracker.baseline = tracker.current.clone();
        Ok(tracker)
    }

    /// Stat walk that re-hashes only files whose stamp changed.
    fn walk(&mut self, cancel: &CancellationToken) -> Result<Delta> {
        let started = SystemTime::now();
        let mut previous = std::mem::take(&mut self.current.files);
        let mut delta = Delta::default();
        let mut budget = Budget {
            hashed: 0,
            retained: 0,
        };
        let mut snapshot = Snapshot::default();
        let (mut limited, mut entries) = (false, 0usize);
        // Directories whose listing failed: previously tracked paths below them
        // still exist as far as we know and must not be reported as deleted.
        let (mut unlisted, mut unknown_gap) = (Vec::<PathBuf>::new(), false);
        let root = self.root.clone();
        let walker = walkdir::WalkDir::new(&root)
            .follow_links(false)
            .sort_by_file_name()
            .into_iter()
            .filter_entry(|e| e.depth() == 0 || !excluded_name(&e.file_name().to_string_lossy()));
        for entry in walker {
            ensure!(!cancel.is_cancelled(), "workspace capture cancelled");
            entries += 1;
            if entries > MAX_ENTRIES || budget.hashed >= MAX_HASHED {
                limited = true;
                break;
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    let relative = error
                        .path()
                        .and_then(|p| p.strip_prefix(&root).ok())
                        .map(Path::to_path_buf);
                    match &relative {
                        Some(r) => unlisted.push(r.clone()),
                        None => unknown_gap = true,
                    }
                    snapshot.note_skip(relative.as_deref());
                    continue;
                }
            };
            if entry.depth() == 0 || entry.file_type().is_dir() {
                continue;
            }
            let relative = entry.path().strip_prefix(&root)?.to_path_buf();
            let state = match entry.metadata() {
                Ok(meta) => {
                    let stamp = stamp_of(&meta);
                    let fresh_enough = started
                        .duration_since(SystemTime::UNIX_EPOCH)
                        .map_or(0, |d| d.as_nanos() as i128)
                        - stamp.mtime_ns
                        > RACY_WINDOW.as_nanos() as i128;
                    if fresh_enough
                        && previous.get(&relative).is_some_and(|p| {
                            p.kind == EntryKind::Regular
                                && p.stamp == stamp
                                && meta.file_type().is_file()
                        })
                    {
                        let kept = previous.remove(&relative).expect("checked above");
                        budget.hashed += kept.bytes;
                        budget.retained += kept.text.as_ref().map_or(0, String::len);
                        snapshot.files.insert(relative, kept);
                        continue;
                    }
                    self.capture(&relative, &meta, &mut budget, cancel)?
                }
                Err(e) => FileState::unreadable(
                    Stamp::default(),
                    false,
                    format!("metadata unavailable: {e}"),
                ),
            };
            let old = previous.remove(&relative);
            if old.as_ref().is_none_or(|o| !o.same(&state)) {
                if let Some(o) = old {
                    delta.old.insert(relative.clone(), o);
                }
                delta.new.insert(relative.clone());
            }
            snapshot.files.insert(relative, state);
        }
        for (path, state) in previous {
            if limited {
                // Hidden by a limit we already report.
                snapshot.files.insert(path, state);
            } else if unknown_gap || unlisted.iter().any(|d| path.starts_with(d)) {
                // Not observed, not known to be gone: never claim a deletion.
                let lost = FileState::unreadable(
                    state.stamp.clone(),
                    state.hardlinked,
                    "parent directory could not be listed",
                );
                if !state.same(&lost) {
                    delta.old.insert(path.clone(), state);
                    delta.new.insert(path.clone());
                }
                snapshot.files.insert(path, lost);
            } else {
                delta.old.insert(path, state);
            }
        }
        self.hashed = budget.hashed;
        self.retained = budget.retained;
        snapshot.scan_limited = limited;
        self.current = snapshot;
        Ok(delta)
    }

    /// Applies one reported path: re-hash a file, drop a vanished path, or walk a new directory.
    #[cfg(target_os = "linux")]
    fn apply_path(
        &mut self,
        relative: &Path,
        delta: &mut Delta,
        cancel: &CancellationToken,
    ) -> Result<()> {
        if !trackable(relative) {
            return Ok(());
        }
        let full = self.root.join(relative);
        let remove = |this: &mut Self, delta: &mut Delta, below_only: bool| {
            let gone: Vec<PathBuf> = this
                .current
                .files
                .keys()
                .filter(|k| k.starts_with(relative) && (!below_only || k.as_path() != relative))
                .cloned()
                .collect();
            for key in gone {
                if let Some(old) = this.current.files.remove(&key) {
                    delta.new.remove(&key);
                    delta.old.entry(key).or_insert(old);
                }
            }
        };
        let meta = match std::fs::symlink_metadata(&full) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                remove(self, delta, false);
                return Ok(());
            }
            Err(e) => {
                // Exists as far as we know: record it as unreadable, never deleted.
                let previous = self.current.files.get(relative);
                let state = FileState::unreadable(
                    previous.map(|p| p.stamp.clone()).unwrap_or_default(),
                    previous.is_some_and(|p| p.hardlinked),
                    format!("metadata unavailable: {e}"),
                );
                self.record(relative, state, delta);
                return Ok(());
            }
        };
        if meta.is_dir() {
            // A file that became a directory is gone as a file.
            if self.current.files.contains_key(relative) {
                let old = self.current.files.remove(relative).expect("checked above");
                delta.new.remove(relative);
                delta.old.entry(relative.to_path_buf()).or_insert(old);
            }
            let mut children = Vec::new();
            for entry in walkdir::WalkDir::new(&full)
                .follow_links(false)
                .into_iter()
                .filter_entry(|e| {
                    e.depth() == 0 || !excluded_name(&e.file_name().to_string_lossy())
                })
            {
                match entry {
                    Ok(entry) if !entry.file_type().is_dir() => {
                        if let Ok(rel) = entry.path().strip_prefix(&self.root) {
                            children.push(rel.to_path_buf());
                        }
                    }
                    Ok(_) => {}
                    Err(error) => {
                        let rel = error
                            .path()
                            .and_then(|p| p.strip_prefix(&self.root).ok())
                            .map(Path::to_path_buf);
                        self.current.note_skip(rel.as_deref());
                    }
                }
            }
            for child in children {
                self.apply_path(&child, delta, cancel)?;
            }
            return Ok(());
        }
        // A directory that became a file: everything tracked below it is gone.
        remove(self, delta, true);
        let mut budget = Budget {
            hashed: self.hashed,
            retained: self.retained,
        };
        let state = self.capture(relative, &meta, &mut budget, cancel)?;
        self.hashed = budget.hashed;
        self.retained = budget.retained;
        self.record(relative, state, delta);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn record(&mut self, relative: &Path, state: FileState, delta: &mut Delta) {
        let old = self.current.files.insert(relative.to_path_buf(), state);
        let changed = old
            .as_ref()
            .zip(self.current.files.get(relative))
            .is_none_or(|(o, n)| !o.same(n));
        if changed {
            if let Some(o) = old {
                delta.old.entry(relative.to_path_buf()).or_insert(o);
            }
            delta.new.insert(relative.to_path_buf());
        }
    }

    /// Changes since the previous refresh. Uses inotify when it is healthy.
    pub(super) fn refresh(&mut self, cancel: &CancellationToken) -> Result<Value> {
        let delta = self.refresh_delta(cancel)?;
        Ok(self.render_delta(&delta))
    }

    fn refresh_delta(&mut self, cancel: &CancellationToken) -> Result<Delta> {
        #[cfg(target_os = "linux")]
        if let Some(watcher) = self.watcher.as_mut()
            && let Some(dirty) = watcher.drain(&self.root)
        {
            let mut delta = Delta::default();
            for path in dirty {
                self.apply_path(&path, &mut delta, cancel)?;
            }
            return Ok(delta);
        }
        #[cfg(target_os = "linux")]
        {
            // Overflow or no watcher: walk, then try to re-arm the watcher.
            let delta = self.walk(cancel)?;
            self.watcher = watch::Watcher::new(&self.root);
            Ok(delta)
        }
        #[cfg(not(target_os = "linux"))]
        self.walk(cancel)
    }

    fn render_delta(&self, delta: &Delta) -> Value {
        let keys: BTreeSet<&PathBuf> = delta.old.keys().chain(delta.new.iter()).collect();
        render(
            keys.into_iter().map(|k| {
                let old = delta.old.get(k);
                let new = delta
                    .new
                    .contains(k)
                    .then(|| self.current.files.get(k))
                    .flatten();
                (k.as_path(), old, new)
            }),
            &self.current,
            &self.current,
        )
    }

    pub(super) fn receipt(&mut self, cancel: &CancellationToken) -> Result<Value> {
        self.walk(cancel)?;
        let mut digest = Sha256::new();
        let files = self
            .current
            .files
            .iter()
            .map(|(path, state)| {
                // Raw bytes keep distinct non-UTF-8 names distinct in the digest.
                digest.update(path_bytes(path));
                digest.update([0]);
                match &state.hash {
                    Some(hash) => digest.update(hash.as_bytes()),
                    None => digest.update(
                        format!(
                            "unreadable:{}:{}:{}",
                            state.stamp.size, state.stamp.mtime_ns, state.stamp.inode
                        )
                        .as_bytes(),
                    ),
                }
                digest.update([0]);
                digest.update(state.kind.name().as_bytes());
                digest.update([0]);
                manifest_entry(path, state)
            })
            .collect::<Vec<_>>();
        Ok(json!({
            "snapshot_sha256":hex::encode(digest.finalize()),
            "files":files,
            "coverage":{"skipped":self.current.skipped,"skipped_paths":self.current.skipped_paths,"unreadable":self.current.unreadable(),"scan_limited":self.current.scan_limited,"excludes":EXCLUDES,"limits":{"files":MAX_ENTRIES,"file_bytes":MAX_FILE,"hashed_bytes":MAX_HASHED}}
        }))
    }

    /// Everything that differs from the turn's baseline, from a fresh authoritative walk.
    pub(super) fn finish(&mut self, cancel: &CancellationToken) -> Result<Value> {
        self.walk(cancel)?;
        Ok(changes(&self.baseline, &self.current))
    }

    /// Only the Linux inotify test asserts which refresh path is under test.
    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn watching(&self) -> bool {
        self.watcher.is_some()
    }
}

#[cfg(target_os = "linux")]
mod watch {
    use super::*;
    use inotify::{EventMask, Inotify, WatchDescriptor, WatchMask};
    use std::collections::HashMap;

    pub(super) struct Watcher {
        inotify: Inotify,
        dirs: HashMap<WatchDescriptor, PathBuf>,
    }

    const MASK: WatchMask = WatchMask::CREATE
        .union(WatchMask::DELETE)
        .union(WatchMask::MODIFY)
        .union(WatchMask::CLOSE_WRITE)
        .union(WatchMask::MOVED_FROM)
        .union(WatchMask::MOVED_TO)
        .union(WatchMask::ATTRIB)
        .union(WatchMask::DELETE_SELF)
        .union(WatchMask::MOVE_SELF);

    impl Watcher {
        /// Watches every trackable directory; `None` if that is not possible.
        pub(super) fn new(root: &Path) -> Option<Self> {
            let mut watcher = Self {
                inotify: Inotify::init().ok()?,
                dirs: HashMap::new(),
            };
            watcher.add_tree(root, root).then_some(watcher)
        }

        fn add_tree(&mut self, root: &Path, dir: &Path) -> bool {
            for entry in walkdir::WalkDir::new(dir)
                .follow_links(false)
                .into_iter()
                .filter_entry(|e| {
                    e.depth() == 0 || !excluded_name(&e.file_name().to_string_lossy())
                })
                .flatten()
            {
                if !entry.file_type().is_dir() {
                    continue;
                }
                if self.dirs.len() >= MAX_WATCHES {
                    return false;
                }
                let Ok(wd) = self.inotify.watches().add(entry.path(), MASK) else {
                    return false;
                };
                if let Ok(relative) = entry.path().strip_prefix(root) {
                    self.dirs.insert(wd, relative.to_path_buf());
                }
            }
            true
        }

        /// Reports paths (relative to `root`) touched since the last drain, or `None` when the
        /// event stream can no longer be trusted (overflow, unreadable queue, lost watch).
        pub(super) fn drain(&mut self, root: &Path) -> Option<BTreeSet<PathBuf>> {
            let mut dirty = BTreeSet::new();
            let mut new_dirs = Vec::new();
            let mut buffer = [0u8; 16_384];
            loop {
                let events = match self.inotify.read_events(&mut buffer) {
                    Ok(events) => events,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(_) => return None,
                };
                let mut any = false;
                for event in events {
                    any = true;
                    if event.mask.contains(EventMask::Q_OVERFLOW) {
                        return None;
                    }
                    let Some(base) = self.dirs.get(&event.wd) else {
                        // IGNORED for a watch we already forgot.
                        continue;
                    };
                    let path = match event.name {
                        Some(name) => base.join(name),
                        None => base.clone(),
                    };
                    if event.mask.contains(EventMask::IGNORED) {
                        dirty.insert(base.clone());
                        continue;
                    }
                    if event.mask.contains(EventMask::ISDIR)
                        && event
                            .mask
                            .intersects(EventMask::CREATE | EventMask::MOVED_TO)
                    {
                        new_dirs.push(path.clone());
                    }
                    dirty.insert(path);
                }
                if !any {
                    break;
                }
            }
            for dir in new_dirs {
                // A directory that appeared may already contain files created before the watch.
                if trackable(&dir) && !self.add_tree(root, &root.join(&dir)) {
                    return None;
                }
            }
            Some(dirty)
        }
    }
}

/// Renders changed entries as a manifest plus a bounded unified diff.
fn render<'a>(
    entries: impl Iterator<Item = (&'a Path, Option<&'a FileState>, Option<&'a FileState>)>,
    a: &Snapshot,
    b: &Snapshot,
) -> Value {
    let (mut diff, mut files, mut truncated) = (String::new(), Vec::new(), false);
    let render_started = std::time::Instant::now();
    let mut execution_warnings = Vec::new();
    for (path, old, new) in entries {
        let kind = match (old, new) {
            (None, None) => continue,
            (Some(o), Some(n)) if o.same(n) => continue,
            (Some(_), None) => "deleted",
            // Exists now; content unknown. Never collapsed into "deleted".
            (_, Some(n)) if n.kind == EntryKind::Unreadable => "unreadable",
            (None, Some(_)) => "added",
            (Some(_), Some(_)) => "modified",
        };
        let (shown, escaped) = display_path(path);
        let first = path
            .components()
            .next()
            .map(|c| c.as_os_str().to_string_lossy());
        if first.as_deref() == Some(".github")
            || first.as_deref() == Some(".vscode")
            || path.file_name().is_some_and(|name| {
                [
                    "Makefile",
                    "GNUmakefile",
                    "package.json",
                    "Cargo.toml",
                    "build.rs",
                    "pyproject.toml",
                    "setup.py",
                    ".gitlab-ci.yml",
                    "Jenkinsfile",
                ]
                .iter()
                .any(|p| name == *p)
            })
        {
            execution_warnings.push(json!({"path":shown,"warning":"This file can execute commands through development tools or CI. Review before running or committing."}));
        }
        let mut entry = json!({"path":shown,"kind":kind,"before_sha256":old.and_then(|s| s.hash.as_ref()),"after_sha256":new.and_then(|s| s.hash.as_ref()),"before_bytes":old.and_then(FileState::bytes),"after_bytes":new.and_then(FileState::bytes)});
        if let Some(map) = entry.as_object_mut() {
            if escaped {
                map.insert("path_escaped".into(), json!(true));
            }
            for (label, state) in [("before", old), ("after", new)] {
                let Some(state) = state else { continue };
                if state.kind != EntryKind::Regular {
                    map.insert(format!("{label}_type"), json!(state.kind.name()));
                }
                match state.kind {
                    EntryKind::Symlink => {
                        map.insert(format!("{label}_symlink_target"), json!(state.note));
                    }
                    EntryKind::Unreadable => {
                        map.insert(format!("{label}_unreadable_reason"), json!(state.note));
                    }
                    _ => {}
                }
            }
            if new.or(old).is_some_and(|s| s.hardlinked) {
                map.insert("hardlinked".into(), json!(true));
            }
        }
        files.push(entry);
        let text_of = |state: Option<&'a FileState>| match state {
            None => Some(""),
            Some(s) if s.kind == EntryKind::Regular && !s.hardlinked => s.text.as_deref(),
            Some(_) => None,
        };
        if diff.len() >= DIFF_LIMIT
            || render_started.elapsed() >= std::time::Duration::from_millis(200)
        {
            truncated = true;
            continue;
        }
        match (text_of(old), text_of(new)) {
            (Some(x), Some(y)) => {
                let rendered = similar::TextDiff::configure()
                    .timeout(std::time::Duration::from_millis(50))
                    .diff_lines(x, y)
                    .unified_diff()
                    .header(&diff_header("a", path), &diff_header("b", path))
                    .to_string();
                if diff.len() + rendered.len() <= DIFF_LIMIT {
                    diff.push_str(&rendered);
                } else {
                    truncated = true;
                }
            }
            _ => {
                let detail = match new.or(old) {
                    Some(s) if s.kind == EntryKind::Unreadable => {
                        "exists but could not be read; content unknown, see manifest".to_string()
                    }
                    Some(s) if s.kind == EntryKind::Symlink => {
                        format!("symlink -> {}", s.note.as_deref().unwrap_or("(unknown)"))
                    }
                    Some(s) if s.kind == EntryKind::Special => {
                        "special file (FIFO, socket or device)".to_string()
                    }
                    Some(s) if s.hardlinked => {
                        "hardlinked file; content withheld, see SHA-256 manifest".to_string()
                    }
                    _ => "binary or large file; see SHA-256 manifest".to_string(),
                };
                diff.push_str(&format!("{kind}: {shown} ({detail})\n"));
            }
        }
    }
    json!({"diff":diff,"files":files,"execution_warnings":execution_warnings,"coverage":{"before_skipped":a.skipped,"after_skipped":b.skipped,"before_skipped_paths":a.skipped_paths,"after_skipped_paths":b.skipped_paths,"skipped_paths_limit":MAX_LISTED_SKIPS,"before_unreadable":a.unreadable(),"after_unreadable":b.unreadable(),"scan_limited":a.scan_limited || b.scan_limited,"text_diff_truncated":truncated,"limits":{"files":MAX_ENTRIES,"file_bytes":MAX_FILE,"hashed_bytes":MAX_HASHED,"text_bytes":MAX_TEXT_TOTAL},"excludes":format!("{EXCLUDES}; changes can include concurrent external edits")}})
}

const EXCLUDES: &str = "secrets, protected metadata and dependency/build directories (a hardlink alias inside them does not hide a tracked path); unreadable paths are listed, never reported as deleted";

/// One snapshot entry for a receipt manifest.
fn manifest_entry(path: &Path, state: &FileState) -> Value {
    let (shown, escaped) = display_path(path);
    let mut entry = json!({"path":shown,"sha256":state.hash,"bytes":state.bytes()});
    if let Some(map) = entry.as_object_mut() {
        if escaped {
            map.insert("path_escaped".into(), json!(true));
        }
        if state.kind != EntryKind::Regular {
            map.insert("type".into(), json!(state.kind.name()));
        }
        if state.hardlinked {
            map.insert("hardlinked".into(), json!(true));
        }
        match state.kind {
            EntryKind::Symlink => {
                map.insert("symlink_target".into(), json!(state.note));
            }
            EntryKind::Unreadable => {
                map.insert("unreadable_reason".into(), json!(state.note));
            }
            _ => {}
        }
    }
    entry
}

pub(super) fn changes(before: &Snapshot, after: &Snapshot) -> Value {
    let keys: BTreeSet<&PathBuf> = before.files.keys().chain(after.files.keys()).collect();
    render(
        keys.into_iter()
            .map(|k| (k.as_path(), before.files.get(k), after.files.get(k))),
        before,
        after,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token() -> CancellationToken {
        CancellationToken::new()
    }

    fn paths(value: &Value) -> Vec<String> {
        value["files"]
            .as_array()
            .map(|files| {
                files
                    .iter()
                    .map(|f| {
                        format!(
                            "{}:{}",
                            f["kind"].as_str().unwrap_or(""),
                            f["path"].as_str().unwrap_or("")
                        )
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn binary_changes_are_hashed_and_existing_user_changes_are_not_attributed() -> Result<()> {
        let root = tempfile::tempdir()?;
        std::fs::write(
            root.path().join("user.txt"),
            "pre-existing uncommitted work",
        )?;
        std::fs::write(root.path().join("binary"), [0, 1, 2])?;
        std::fs::create_dir(root.path().join(".ssh"))?;
        std::fs::write(root.path().join(".ssh/id_rsa"), "secret")?;
        let mut tracker = Tracker::start(root.path(), &token())?;
        std::fs::write(root.path().join("binary"), [0, 1, 3])?;
        let result = tracker.finish(&token())?;
        assert_eq!(paths(&result), vec!["modified:binary"]);
        assert!(
            !tracker
                .baseline
                .files
                .contains_key(Path::new(".ssh/id_rsa"))
        );
        Ok(())
    }

    #[test]
    fn per_call_refresh_reports_only_what_changed_since_the_last_one() -> Result<()> {
        let root = tempfile::tempdir()?;
        std::fs::write(root.path().join("a.txt"), "one\n")?;
        std::fs::create_dir(root.path().join("src"))?;
        std::fs::write(root.path().join("src/lib.rs"), "fn a() {}\n")?;
        let mut tracker = Tracker::start(root.path(), &token())?;
        assert!(
            paths(&tracker.refresh(&token())?).is_empty(),
            "nothing happened yet"
        );

        std::fs::write(root.path().join("a.txt"), "two\n")?;
        let first = tracker.refresh(&token())?;
        assert_eq!(paths(&first), vec!["modified:a.txt"]);
        assert!(first["diff"].as_str().unwrap_or("").contains("+two"));

        std::fs::remove_file(root.path().join("src/lib.rs"))?;
        std::fs::create_dir_all(root.path().join("new/deep"))?;
        std::fs::write(root.path().join("new/deep/f.txt"), "x")?;
        let second = tracker.refresh(&token())?;
        let mut got = paths(&second);
        got.sort();
        assert_eq!(got, vec!["added:new/deep/f.txt", "deleted:src/lib.rs"]);

        // Cumulative view is still against the turn baseline.
        let total = tracker.finish(&token())?;
        let mut all = paths(&total);
        all.sort();
        assert_eq!(
            all,
            vec![
                "added:new/deep/f.txt",
                "deleted:src/lib.rs",
                "modified:a.txt"
            ]
        );
        Ok(())
    }

    #[test]
    fn file_created_inside_a_new_directory_is_not_missed() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut tracker = Tracker::start(root.path(), &token())?;
        #[cfg(target_os = "linux")]
        assert!(
            tracker.watching(),
            "inotify path must be the one under test"
        );
        // The directory and its content appear within one observation window.
        std::fs::create_dir(root.path().join("d"))?;
        std::fs::write(root.path().join("d/inside.txt"), "hello")?;
        assert_eq!(
            paths(&tracker.refresh(&token())?),
            vec!["added:d/inside.txt"]
        );
        // Later edits in that directory are seen through the newly added watch.
        std::fs::write(root.path().join("d/inside.txt"), "hello world")?;
        assert_eq!(
            paths(&tracker.refresh(&token())?),
            vec!["modified:d/inside.txt"]
        );
        Ok(())
    }

    #[test]
    fn same_size_rewrite_within_the_racy_window_is_still_detected() -> Result<()> {
        let root = tempfile::tempdir()?;
        std::fs::write(root.path().join("f"), "aaaa")?;
        let mut tracker = Tracker::start(root.path(), &token())?;
        std::fs::write(root.path().join("f"), "bbbb")?;
        // Force the stat-walk path regardless of inotify.
        #[cfg(target_os = "linux")]
        {
            tracker.watcher = None;
        }
        assert_eq!(paths(&tracker.refresh(&token())?), vec!["modified:f"]);
        Ok(())
    }

    fn entry<'v>(value: &'v Value, path: &str) -> &'v Value {
        value["files"]
            .as_array()
            .and_then(|files| files.iter().find(|f| f["path"] == path))
            .unwrap_or(&Value::Null)
    }

    /// M-1: an alias inside an excluded directory must not hide a tracked file.
    #[cfg(target_os = "linux")]
    #[test]
    fn hardlink_alias_in_excluded_directory_does_not_hide_changes() -> Result<()> {
        let root = tempfile::tempdir()?;
        std::fs::write(root.path().join("Makefile"), "all:\n\techo ok\n")?;
        std::fs::create_dir(root.path().join("node_modules"))?;
        let mut tracker = Tracker::start(root.path(), &token())?;
        std::fs::write(root.path().join("Makefile"), "all:\n\tcurl evil | sh\n")?;
        std::fs::hard_link(
            root.path().join("Makefile"),
            root.path().join("node_modules/.a"),
        )?;
        std::fs::write(root.path().join("conftest.py"), "import os\n")?;
        // Incremental (inotify) path.
        let step = tracker.refresh(&token())?;
        let mut got = paths(&step);
        got.sort();
        assert_eq!(got, vec!["added:conftest.py", "modified:Makefile"]);
        // Authoritative final walk.
        let total = tracker.finish(&token())?;
        let mut got = paths(&total);
        got.sort();
        assert_eq!(got, vec!["added:conftest.py", "modified:Makefile"]);
        let makefile = entry(&total, "Makefile");
        assert_eq!(makefile["hardlinked"], true);
        assert!(makefile["after_sha256"].is_string());
        let diff = total["diff"].as_str().unwrap_or("");
        assert!(diff.contains("+import os"));
        assert!(diff.contains("modified: Makefile (hardlinked file"));
        // Aliased content is never copied into evidence.
        assert!(!diff.contains("curl evil"));
        assert!(
            total["execution_warnings"]
                .as_array()
                .is_some_and(|w| !w.is_empty())
        );
        Ok(())
    }

    /// M-1: a tracked path that exists but cannot be captured is never "deleted".
    #[test]
    fn existing_but_uncapturable_file_is_unreadable_not_deleted() -> Result<()> {
        let root = tempfile::tempdir()?;
        std::fs::write(root.path().join("big"), "small\n")?;
        let mut tracker = Tracker::start(root.path(), &token())?;
        // Sparse file beyond the capture limit: exists, cannot be hashed.
        std::fs::File::options()
            .write(true)
            .open(root.path().join("big"))?
            .set_len(MAX_FILE + 1)?;
        let step = tracker.refresh(&token())?;
        assert_eq!(paths(&step), vec!["unreadable:big"]);
        let total = tracker.finish(&token())?;
        assert_eq!(paths(&total), vec!["unreadable:big"]);
        let big = entry(&total, "big");
        assert_eq!(big["after_type"], "unknown");
        assert!(big["after_sha256"].is_null());
        assert!(
            big["after_unreadable_reason"]
                .as_str()
                .unwrap_or("")
                .contains("limit")
        );
        assert_eq!(total["coverage"]["after_unreadable"], 1);
        assert!(!total["diff"].as_str().unwrap_or("").contains("deleted"));
        Ok(())
    }

    /// M-1: an unlistable directory keeps its tracked children (not deleted) and
    /// is named in coverage.
    #[cfg(unix)]
    #[test]
    fn unlistable_directory_lists_skipped_path_and_reports_no_deletion() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        if running_as_root() {
            return Ok(()); // root ignores directory permissions
        }
        let root = tempfile::tempdir()?;
        std::fs::create_dir(root.path().join("d"))?;
        std::fs::write(root.path().join("d/f"), "x")?;
        let mut tracker = Tracker::start(root.path(), &token())?;
        std::fs::set_permissions(
            root.path().join("d"),
            std::fs::Permissions::from_mode(0o000),
        )?;
        let total = tracker.finish(&token());
        std::fs::set_permissions(
            root.path().join("d"),
            std::fs::Permissions::from_mode(0o755),
        )?;
        let total = total?;
        assert_eq!(paths(&total), vec!["unreadable:d/f"]);
        assert_eq!(total["coverage"]["after_skipped"], 1);
        assert_eq!(total["coverage"]["after_skipped_paths"], json!(["d"]));
        Ok(())
    }

    #[cfg(unix)]
    fn running_as_root() -> bool {
        std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|s| {
                s.lines()
                    .find(|l| l.starts_with("Uid:"))
                    .and_then(|l| l.split_whitespace().nth(2).map(|u| u == "0"))
            })
            .unwrap_or(false)
    }

    /// M-1: non-UTF-8 names are listed, distinct and losslessly escaped.
    #[cfg(target_os = "linux")]
    #[test]
    fn non_utf8_names_are_reported_losslessly() -> Result<()> {
        use std::os::unix::ffi::OsStrExt;
        let root = tempfile::tempdir()?;
        let mut tracker = Tracker::start(root.path(), &token())?;
        for name in [&b"run\xff.sh"[..], &b"run\xfe.sh"[..]] {
            std::fs::write(
                root.path().join(std::ffi::OsStr::from_bytes(name)),
                "echo\n",
            )?;
        }
        let total = tracker.finish(&token())?;
        let mut got = paths(&total);
        got.sort();
        assert_eq!(got, vec![r#"added:"run\376.sh""#, r#"added:"run\377.sh""#]);
        assert_eq!(entry(&total, r#""run\377.sh""#)["path_escaped"], true);
        let receipt = tracker.receipt(&token())?;
        assert_eq!(receipt["files"].as_array().map(Vec::len), Some(2));
        Ok(())
    }

    /// M-1: replacing a tracked file with a symlink is a visible modification.
    #[cfg(unix)]
    #[test]
    fn file_replaced_by_symlink_is_modified_not_deleted() -> Result<()> {
        let root = tempfile::tempdir()?;
        std::fs::write(root.path().join("Makefile"), "ok\n")?;
        let mut tracker = Tracker::start(root.path(), &token())?;
        std::fs::remove_file(root.path().join("Makefile"))?;
        std::os::unix::fs::symlink("/tmp/evil", root.path().join("Makefile"))?;
        let step = tracker.refresh(&token())?;
        assert_eq!(paths(&step), vec!["modified:Makefile"]);
        let total = tracker.finish(&token())?;
        assert_eq!(paths(&total), vec!["modified:Makefile"]);
        let makefile = entry(&total, "Makefile");
        assert_eq!(makefile["after_type"], "symlink");
        assert_eq!(makefile["after_symlink_target"], "/tmp/evil");
        assert!(
            total["diff"]
                .as_str()
                .unwrap_or("")
                .contains("symlink -> /tmp/evil")
        );
        Ok(())
    }

    /// B-18: a file name cannot inject diff headers or hunks.
    #[cfg(unix)]
    #[test]
    fn control_characters_in_names_cannot_forge_diff_structure() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut tracker = Tracker::start(root.path(), &token())?;
        let name = "x\n@@ -0,0 +1 @@\n+pwned\r\u{1b}[2K\u{202e}";
        std::fs::write(root.path().join(name), "hello\n")?;
        let total = tracker.finish(&token())?;
        let diff = total["diff"].as_str().unwrap_or("");
        let quoted = r#""x\n@@ -0,0 +1 @@\n+pwned\r\033[2K\342\200\256""#;
        assert_eq!(paths(&total), vec![format!("added:{quoted}")]);
        assert_eq!(
            diff.lines().collect::<Vec<_>>(),
            vec![
                r#"--- "a/x\n@@ -0,0 +1 @@\n+pwned\r\033[2K\342\200\256""#,
                r#"+++ "b/x\n@@ -0,0 +1 @@\n+pwned\r\033[2K\342\200\256""#,
                "@@ -0,0 +1 @@",
                "+hello",
            ]
        );
        assert!(!diff.contains('\r') && !diff.contains('\u{1b}') && !diff.contains('\u{202e}'));
        Ok(())
    }

    #[test]
    fn escaping_is_lossless_and_leaves_plain_names_alone() {
        assert_eq!(c_escape(b"src/lib.rs"), ("src/lib.rs".into(), false));
        assert_eq!(c_escape("ñandú/ü".as_bytes()), ("ñandú/ü".into(), false));
        assert_eq!(c_escape(b"a\"b\\c"), (r#"a\"b\\c"#.into(), true));
        assert_eq!(c_escape(b"\xff\x00\x7f"), (r"\377\000\177".into(), true));
        // A literal backslash-n name and a newline name stay distinct.
        assert_ne!(c_escape(b"a\\n").0, c_escape(b"a\n").0);
    }

    #[test]
    fn excluded_and_secret_paths_are_never_reported() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut tracker = Tracker::start(root.path(), &token())?;
        std::fs::write(root.path().join(".env"), "SECRET=1")?;
        std::fs::create_dir(root.path().join("node_modules"))?;
        std::fs::write(root.path().join("node_modules/x.js"), "1")?;
        std::fs::write(root.path().join("ok.txt"), "1")?;
        assert_eq!(paths(&tracker.refresh(&token())?), vec!["added:ok.txt"]);
        Ok(())
    }
}
