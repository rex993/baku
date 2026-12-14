//! Rollback of the files Baku itself writes, as a failed atomic script.run and snapshot.restore roll
//! back the scene.
//!
//! Tracked writes: image.save (also the way a bake reaches disk: Blender 5.3's object.bake writes
//! into image buffers only, even with save_mode 'EXTERNAL', object_bake_api.cc bake_init_api_data)
//! and script.run's fs.write. Rendered images, asset.export, session.save, bake.physics caches and
//! the config file persist. After commit, post.save copies, post.preview renders and append-only
//! post.log entries are also persistent and untracked. Publication directories and `.ba-*`
//! staging siblings stay outside the journal too; the publisher cleans up its own temporaries.
//! Files changed outside Baku are not tracked.
//!
//! A restore point is a snapshot or a running atomic script.run: the journal's next sequence number
//! when it was made. A tracked write keeps the file's previous state (its bytes, or that it was
//! absent) only when no write to that path was journaled since the latest restore point: that entry
//! already holds the path's state there. So without a restore point, or in a run that writes no
//! file, nothing here does any work and the store's directory is never made. A path's state at a
//! restore point is what the first journaled write after it replaced; a restore is journaled like
//! any write, so later restore points stay restorable.
//!
//! A path is journaled by its key ([`file_key`]): a symbolic link resolved to its target (the file a
//! write through it changes; the link itself is never written, replaced or removed), then the
//! canonical path of that file or of its nearest existing folder, so every spelling of one file
//! (a `..`, a symlinked folder, /tmp and /private/tmp, Windows' \\?\ form, another letter case
//! where the filesystem ignores case) is one entry. On Unix an existing file is also one entry by
//! its device and inode: a hard link, and another spelling of one directory entry on a
//! case-insensitive Linux mount (vfat, exFAT, cifs, casefold ext4 or tmpfs, where realpath keeps the
//! spelling it was given), join the entry already journaled for the file. A file with more than one
//! name is written in place (Blender's image writers do; fs.write and a restore do so then), so
//! every name sees each write and the restored bytes. Windows gives the same identity through
//! GetFileInformationByHandle (volume serial, file index, number of links).
//!
//! An in-place restore is staged: the kept bytes are first copied (and flushed) to a sibling of the
//! file, so running out of space or a read error fails before the file is touched; only then are
//! they copied into the file, and the sibling goes once that succeeded.
//!
//! A restore that fails is never forgotten. It is not taken for a write of Baku's, and it leaves a
//! stuck record with a copy of the bytes it was to put back (the sibling when the in-place copy
//! failed part way, which an interrupted process also leaves beside the file; else the stored
//! blob), reported with that copy's path. The invariant ([`FileJournal::live_stuck`],
//! [`FileJournal::retire`]):
//! - a path has at most one live stuck record, its latest failure; a new failure or any successful
//!   restore of the path retires it;
//! - a live record only lets what its failure left count as the file's current state, and retries
//!   its own failed restore, as the target, only where the journal has no entry for the path since
//!   the point asked for, and only while the file is exactly as that failure left it;
//! - retired or live, a record keeps its copy; it never drives a restore once retired.
//!
//! A staged sibling is removed only when the file holds exactly its bytes (size and hash), checked
//! at that moment ([`drop_sibling_if_redundant`]): after a success, at session end and at a park
//! alike. Any other sibling stays beside the file, and the session's end names it in the log. The
//! stored blob goes with the scratch dir when the session ends.
//!
//! Each kept state is stored once by its BLAKE3 hash in `scratch_dir/file-preimages`, copied with
//! std::fs::copy (a clone where the filesystem has one: clonefile on APFS, copy_file_range on
//! Linux, which reflinks on Btrfs and XFS; a streamed copy elsewhere, Windows included) and hashed
//! in a stream: no file is read into memory whole.
//!
//! A restore writes back only a file that still holds what Baku last wrote there (same size and
//! hash, checked again just before each replace or remove): anything else was changed outside this
//! session (by hand, another program, another session) and is left as it is and reported.

use ba_protocol::{CommandError, ErrorCode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

/// The store's directory in the session's scratch dir.
pub const STORE_DIR: &str = "file-preimages";

/// What a path held before a write.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Before {
    /// No file: the write created it, in these directories it made (outermost first).
    Absent { dirs: Vec<PathBuf> },
    /// A file of these bytes, stored under their hash.
    Blob { hash: String, size: u64 },
}

/// A file's content as Baku left it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Stamp {
    Absent,
    File {
        size: u64,
        mtime_ns: u128,
        hash: String,
    },
}

impl Stamp {
    /// The same content: size and hash (the time a tool may keep or change).
    fn same(&self, other: &Stamp) -> bool {
        match (self, other) {
            (Stamp::Absent, Stamp::Absent) => true,
            (
                Stamp::File {
                    size: a, hash: x, ..
                },
                Stamp::File {
                    size: b, hash: y, ..
                },
            ) => a == b && x == y,
            _ => false,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Event {
    seq: u64,
    path: PathBuf,
    before: Before,
}

/// A write whose previous state could not be kept (over the cap, or an I/O error) while no
/// atomic run needed it: a restore to an earlier point says it cannot restore the path.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Unkept {
    seq: u64,
    path: PathBuf,
    reason: String,
}

/// What a restore did, for the reply.
#[derive(Debug, Default)]
pub struct Restored {
    pub restored: Vec<PathBuf>,
    pub removed: Vec<PathBuf>,
    /// Made since the restore point and left in place (snapshot.restore keeps new files).
    pub kept_new: Vec<PathBuf>,
    /// Changed outside this session since Baku wrote it: left as it is.
    pub changed_outside: Vec<PathBuf>,
    /// Paths it could not restore, why, and every complete copy of their bytes still kept (the
    /// failed restore's own first, then earlier staged siblings still on disk).
    pub not_restored: Vec<(PathBuf, String, Vec<PathBuf>)>,
}

impl Restored {
    pub fn is_empty(&self) -> bool {
        self.restored.is_empty()
            && self.removed.is_empty()
            && self.kept_new.is_empty()
            && self.changed_outside.is_empty()
            && self.not_restored.is_empty()
    }

    /// The files whose content changed on disk (images showing them must reload).
    pub fn changed_paths(&self) -> Vec<PathBuf> {
        self.restored.iter().chain(&self.removed).cloned().collect()
    }

    /// The reply's `files` value: only the lists that have entries.
    pub fn to_json(&self) -> Value {
        let list = |paths: &[PathBuf]| -> Value {
            json!(
                paths
                    .iter()
                    .map(|p| p.to_string_lossy())
                    .collect::<Vec<_>>()
            )
        };
        let mut out = serde_json::Map::new();
        for (key, paths) in [
            ("restored", &self.restored),
            ("removed", &self.removed),
            ("kept_new", &self.kept_new),
            ("changed_outside", &self.changed_outside),
        ] {
            if !paths.is_empty() {
                out.insert(key.into(), list(paths));
            }
        }
        if !self.not_restored.is_empty() {
            out.insert(
                "not_restored".into(),
                json!(
                    self.not_restored
                        .iter()
                        .map(|(p, why, copies)| {
                            let mut row = json!({"path": p.to_string_lossy(), "reason": why});
                            if let Some(kept) = copies.first() {
                                row["kept"] = json!(kept.to_string_lossy());
                            }
                            if copies.len() > 1 {
                                row["copies"] = json!(
                                    copies
                                        .iter()
                                        .map(|c| c.to_string_lossy())
                                        .collect::<Vec<_>>()
                                );
                            }
                            row
                        })
                        .collect::<Vec<_>>()
                ),
            );
        }
        Value::Object(out)
    }
}

/// One path a restore will write back: what it must hold, and what it holds now (Baku's, or
/// what an earlier failed restore left).
#[derive(Debug)]
struct Step {
    path: PathBuf,
    before: Before,
    now: Stamp,
}

/// A restore that failed: what the path was to hold, what the failure left there (when it could be
/// read), the sibling holding every byte when an in-place copy failed part way, and whether it is
/// still the path's live record (see the module doc's invariant).
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Stuck {
    path: PathBuf,
    before: Before,
    left: Option<Stamp>,
    sibling: Option<PathBuf>,
    live: bool,
}

/// A restore decided and ready ([`FileJournal::plan`]): the steps, and what is already reported.
#[derive(Debug, Default)]
pub struct Plan {
    steps: Vec<Step>,
    /// Folders writes since the point made, to remove once their files are gone.
    dirs: Vec<PathBuf>,
    report: Restored,
}

/// The session's journal of tracked writes and the store of the states they replaced.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct FileJournal {
    next_seq: u64,
    events: Vec<Event>,
    /// What Baku last wrote at each journaled path.
    written: BTreeMap<PathBuf, Stamp>,
    unkept: Vec<Unkept>,
    /// Restores that failed (see the module doc).
    stuck: Vec<Stuck>,
    /// Bytes of the stored blobs.
    stored_bytes: u64,
}

fn io(context: &str, path: &Path, e: std::io::Error) -> String {
    format!("{context} {}: {e}", path.display())
}

/// BLAKE3 of a file, read in a stream.
fn hash_file(path: &Path) -> Result<String, String> {
    let mut file = std::fs::File::open(path).map_err(|e| io("open", path, e))?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = file.read(&mut buf).map_err(|e| io("read", path, e))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().to_hex().to_string())
}

/// What is at `path` now. A symbolic link where a file was is not Baku's content.
pub fn stamp(path: &Path) -> Result<Stamp, String> {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Stamp::Absent),
        Err(e) => Err(io("stat", path, e)),
        Ok(meta) if !meta.is_file() => Err(format!("{} is not a regular file", path.display())),
        Ok(meta) => Ok(Stamp::File {
            size: meta.len(),
            mtime_ns: meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or_default(),
            hash: hash_file(path)?,
        }),
    }
}

/// The file a write through `path` changes: a symbolic link (a chain of them) followed to its
/// target, which need not exist yet (writing through a dangling link creates it). Writes go there,
/// so the link itself is never replaced.
pub fn resolve_link(path: &Path) -> Result<PathBuf, String> {
    let mut at = std::path::absolute(path).map_err(|e| io("resolve", path, e))?;
    for _ in 0..40 {
        match std::fs::symlink_metadata(&at) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let target = std::fs::read_link(&at).map_err(|e| io("read link", &at, e))?;
                at = if target.is_absolute() {
                    target
                } else {
                    at.parent().unwrap_or(Path::new("")).join(target)
                };
            }
            _ => return Ok(at),
        }
    }
    Err(format!(
        "{}: too many levels of symbolic links",
        path.display()
    ))
}

/// Windows' canonical paths carry the verbatim prefix (\\?\C:\, \\?\UNC\): the plain form, so a
/// key never depends on which way the path was reached.
fn plain(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let text = path.to_string_lossy();
        if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = text.strip_prefix(r"\\?\")
            && rest.as_bytes().get(1) == Some(&b':')
        {
            return PathBuf::from(rest);
        }
    }
    path
}

/// The journal's key for the file a write to `path` changes: the link resolved ([`resolve_link`]),
/// then the canonical path of that file, or of its nearest existing folder with the rest of the
/// path (folders that do not exist yet, `..` taken lexically) after it. Canonical paths name each
/// existing component as the filesystem stores it (realpath on macOS, GetFinalPathNameByHandle on
/// Windows), so spellings that differ only in letter case meet on a case-insensitive volume and
/// stay apart on a case-sensitive one.
pub fn file_key(path: &Path) -> Result<PathBuf, String> {
    let target = resolve_link(path)?;
    if let Ok(canonical) = std::fs::canonicalize(&target) {
        return Ok(plain(canonical));
    }
    // Left to right, as the system resolves it once the write made the missing folders: each
    // existing prefix canonical (its links followed), a .. from where that leads.
    let mut key = PathBuf::new();
    for part in target.components() {
        match part {
            Component::ParentDir => {
                key.pop();
            }
            Component::CurDir => {}
            other => {
                key.push(other.as_os_str());
                if let Ok(canonical) = std::fs::canonicalize(&key) {
                    key = plain(canonical);
                }
            }
        }
    }
    Ok(key)
}

/// The file's device, inode and number of names (on Windows: volume serial, file index, links).
fn identity(path: &Path) -> Option<(u64, u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::symlink_metadata(path).ok()?;
        meta.is_file()
            .then(|| (meta.dev(), meta.ino(), meta.nlink()))
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, FILE_FLAG_OPEN_REPARSE_POINT, GetFileInformationByHandle,
        };
        let meta = std::fs::symlink_metadata(path).ok()?;
        if !meta.is_file() {
            return None;
        }
        // No access asked: the file's metadata only, whatever its permissions.
        let file = std::fs::OpenOptions::new()
            .access_mode(0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
            .ok()?;
        // SAFETY: an all-zero BY_HANDLE_FILE_INFORMATION is valid (plain integers).
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: the handle is open for the call; info is a valid out-pointer.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle() as _, &mut info) } == 0 {
            return None;
        }
        Some((
            u64::from(info.dwVolumeSerialNumber),
            (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
            u64::from(info.nNumberOfLinks),
        ))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        None
    }
}

/// Whether Baku writes the file at `path` in place: it exists and has more than one name (hard
/// links), so every name sees the write (a rename over one name would leave the others as they
/// were), or its names cannot be counted (GetFileInformationByHandle failed): the staged in-place
/// copy is right for one name too, a rename would not be for several.
pub fn in_place(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file())
        && identity(path).is_none_or(|(_, _, names)| names > 1)
}

#[cfg(feature = "test-hooks")]
thread_local! {
    static FAIL_IN_PLACE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// For this crate's tests (feature test-hooks): the next in-place copy fails after it truncated the
/// file, as a full disk or an I/O error part way would.
#[cfg(feature = "test-hooks")]
pub fn fail_next_in_place_copy() {
    FAIL_IN_PLACE.set(true);
}

/// Overwrite the file at `path` in place with what `from` reads (truncate, copy, flush to disk).
fn write_in_place(path: &Path, from: &mut impl Read) -> std::io::Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(path)?;
    #[cfg(feature = "test-hooks")]
    if FAIL_IN_PLACE.replace(false) {
        return Err(std::io::Error::other(
            "the in-place copy failed part way (injected)",
        ));
    }
    std::io::copy(from, &mut file)?;
    file.sync_all()
}

/// Copy `from` into the file at `path` in place, staged: a complete sibling copy first (flushed),
/// so running out of space or a read error fails before the file is touched; then the in-place
/// copy; the sibling goes once that succeeded. Err (message, sibling): the sibling is Some when
/// the in-place copy failed after staging, holding every byte while the file may be partial.
pub fn copy_in_place(path: &Path, from: &mut impl Read) -> Result<(), (String, Option<PathBuf>)> {
    let (staged, mut file) = new_sibling(path).map_err(|e| (io("stage beside", path, e), None))?;
    let stage = std::io::copy(from, &mut file).and_then(|_| file.sync_all());
    drop(file);
    if let Err(e) = stage {
        let _ = std::fs::remove_file(&staged);
        return Err((io("stage beside", path, e), None));
    }
    match std::fs::File::open(&staged).and_then(|mut file| write_in_place(path, &mut file)) {
        Ok(()) => {
            drop_sibling_if_redundant(path, &staged);
            Ok(())
        }
        Err(e) => Err((io("restore", path, e), Some(staged))),
    }
}

/// A new file beside `path` under a random name, never one that exists (a sibling a crashed
/// process left may be the only full copy of a file's bytes).
fn new_sibling(path: &Path) -> std::io::Result<(PathBuf, std::fs::File)> {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    loop {
        let mut random = [0u8; 8];
        getrandom::fill(&mut random).map_err(|e| std::io::Error::other(e.to_string()))?;
        let suffix: String = random.iter().map(|b| format!("{b:02x}")).collect();
        let sibling = path.with_file_name(format!(".{name}.baku-{suffix}.tmp"));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&sibling)
        {
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            opened => return opened.map(|file| (sibling, file)),
        }
    }
}

/// The one rule for a staged sibling of `path`: it goes only when the file holds exactly its bytes
/// (size and hash) now. True when it is gone (removed now, or no longer there).
fn drop_sibling_if_redundant(path: &Path, sibling: &Path) -> bool {
    if std::fs::symlink_metadata(sibling).is_err() {
        return true;
    }
    let redundant = match (stamp(sibling), stamp(path)) {
        (Ok(copy @ Stamp::File { .. }), Ok(file)) => copy.same(&file),
        _ => false,
    };
    if !redundant {
        return false;
    }
    match std::fs::remove_file(sibling) {
        Ok(()) => true,
        Err(e) => {
            eprintln!(
                "[baku] warning: could not remove the staged copy {}: {e}",
                sibling.display()
            );
            false
        }
    }
}

/// The directories `create_dir_all(dir)` would make, outermost first.
fn missing_dirs(dir: Option<&Path>) -> Vec<PathBuf> {
    let mut missing = Vec::new();
    let mut at = dir;
    while let Some(d) = at {
        if d.as_os_str().is_empty() || std::fs::symlink_metadata(d).is_ok() {
            break;
        }
        missing.push(d.to_path_buf());
        at = d.parent();
    }
    missing.reverse();
    missing
}

/// A free temporary name beside `path`.
fn temp_beside(path: &Path, what: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    path.with_file_name(format!(
        ".{name}.{what}-{}-{}.tmp",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ))
}

impl FileJournal {
    /// The sequence number a restore point made now records.
    pub fn next_seq(&self) -> u64 {
        self.next_seq
    }

    /// Whether anything was journaled at or after `point`.
    pub fn touched_since(&self, point: u64) -> bool {
        self.next_seq > point
    }

    /// The path journaled since `point` for the file at `key`, when that file is already journaled
    /// under another name: one device and inode is one file (a hard link, which every write
    /// changes in place, or another spelling of the same directory entry).
    fn journaled_as(&self, key: &Path, point: u64) -> Option<PathBuf> {
        let (dev, ino, _) = identity(key)?;
        self.events
            .iter()
            .filter(|e| e.seq >= point)
            .map(|e| &e.path)
            .chain(
                self.unkept
                    .iter()
                    .filter(|u| u.seq >= point)
                    .map(|u| &u.path),
            )
            .find(|path| {
                path.as_path() != key
                    && identity(path).is_some_and(|(d, i, _)| d == dev && i == ino)
            })
            .cloned()
    }

    /// Before Baku writes the file keyed `key`: keep what it holds when the latest restore point
    /// needs it. Returns the file's journal key: `key`, or the name it is already journaled under.
    /// `refuse`: a state that cannot be kept refuses the write (Err) before anything is touched (an
    /// atomic run needs it); otherwise the write goes ahead and a restore reports the path.
    pub fn before_write(
        &mut self,
        store: &Path,
        key: &Path,
        point: u64,
        refuse: bool,
        cap: u64,
    ) -> Result<PathBuf, CommandError> {
        let covered = self.events.iter().any(|e| e.seq >= point && e.path == key)
            || self.unkept.iter().any(|u| u.seq >= point && u.path == key);
        if covered {
            return Ok(key.to_path_buf());
        }
        if let Some(journaled) = self.journaled_as(key, point) {
            return Ok(journaled);
        }
        let seq = self.next_seq;
        match self.keep(store, key, cap) {
            Ok(before) => {
                self.events.push(Event {
                    seq,
                    path: key.to_path_buf(),
                    before,
                });
            }
            Err(reason) if refuse => {
                return Err(CommandError::new(
                    ErrorCode::InvalidState,
                    format!(
                        "Did not write '{}': the atomic run could not keep its current bytes to put back if the run fails ({reason})",
                        key.display()
                    ),
                )
                .with_hint(format!(
                    "Free space in {}, raise config file_rollback_max_bytes, or pass script.run atomic: false to write without that guarantee.",
                    store.display()
                ))
                .with_details(json!({"path": key.to_string_lossy(), "reason": reason})));
            }
            Err(reason) => self.unkept.push(Unkept {
                seq,
                path: key.to_path_buf(),
                reason,
            }),
        }
        self.next_seq += 1;
        Ok(key.to_path_buf())
    }

    /// After a tracked write (or a failed attempt): what is there now is Baku's.
    pub fn after_write(&mut self, key: &Path) {
        match stamp(key) {
            Ok(stamp) => {
                self.written.insert(key.to_path_buf(), stamp);
            }
            // Unknown content: a restore will not take it for Baku's.
            Err(_) => {
                self.written.remove(key);
            }
        }
    }

    /// The path's current state, stored.
    fn keep(&mut self, store: &Path, key: &Path, cap: u64) -> Result<Before, String> {
        let size = match std::fs::symlink_metadata(key) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Before::Absent {
                    dirs: missing_dirs(key.parent()),
                });
            }
            Err(e) => return Err(io("stat", key, e)),
            Ok(meta) if !meta.is_file() => {
                return Err(format!("{} is not a regular file", key.display()));
            }
            Ok(meta) => meta.len(),
        };
        if self.stored_bytes.saturating_add(size) > cap {
            return Err(format!(
                "{size} bytes would take the session's kept files past config file_rollback_max_bytes ({cap}); {} are kept",
                self.stored_bytes
            ));
        }
        std::fs::create_dir_all(store).map_err(|e| io("create", store, e))?;
        let tmp = temp_beside(&store.join("blob"), "keep");
        let copied = std::fs::copy(key, &tmp)
            .map_err(|e| io("copy", key, e))
            .and_then(|_| hash_file(&tmp));
        let hash = match copied {
            Ok(hash) => hash,
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(e);
            }
        };
        let blob = store.join(&hash);
        if blob.is_file() {
            let _ = std::fs::remove_file(&tmp);
        } else {
            ba_protocol::platform::replace_file(&tmp, &blob).map_err(|e| {
                let _ = std::fs::remove_file(&tmp);
                io("store", &blob, e)
            })?;
            self.stored_bytes += size;
        }
        Ok(Before::Blob { hash, size })
    }

    /// Decide how to put every path journaled at or after `point` back as it was then, and keep
    /// what each holds now against `latest_point` (a restore is a write of Baku's: later restore
    /// points may need it). Nothing is written yet. `remove_new`: a file made since the point is
    /// to be removed (a failed atomic run); else it is kept and reported. `refuse`: a state that
    /// cannot be kept fails the restore here (inside an atomic run).
    ///
    /// A path's target is its journal entry at or after the point. A restore of it that failed
    /// before only lets what that failure left count as the file's current state (as well as what
    /// Baku last wrote); its own target is used only for a path the journal has no entry for since
    /// the point (a retry of the failed restore itself).
    pub fn plan(
        &mut self,
        store: &Path,
        point: u64,
        latest_point: u64,
        remove_new: bool,
        refuse: bool,
        cap: u64,
    ) -> Result<Plan, CommandError> {
        let mut plan = Plan::default();
        let mut entries: Vec<(u64, PathBuf, Result<Before, String>)> = self
            .events
            .iter()
            .filter(|e| e.seq >= point)
            .map(|e| (e.seq, e.path.clone(), Ok(e.before.clone())))
            .chain(
                self.unkept
                    .iter()
                    .filter(|u| u.seq >= point)
                    .map(|u| (u.seq, u.path.clone(), Err(u.reason.clone()))),
            )
            .collect();
        entries.sort_by_key(|(seq, _, _)| *seq);
        // Each path once, by its first entry at or after the point; then the failed restores of
        // paths the journal has nothing for since then.
        let mut targets: Vec<(PathBuf, Result<Before, String>, bool)> = Vec::new();
        let mut seen = BTreeSet::new();
        for (_, path, before) in entries {
            if seen.insert(path.clone()) {
                targets.push((path, before, false));
            }
        }
        for stuck in self.stuck.iter().filter(|s| s.live) {
            if seen.insert(stuck.path.clone()) {
                targets.push((stuck.path.clone(), Ok(stuck.before.clone()), true));
            }
        }
        for (path, before, stuck_only) in targets {
            let before = match before {
                Ok(before) => before,
                Err(reason) => {
                    plan.report.not_restored.push((
                        path,
                        format!("its previous bytes were not kept: {reason}"),
                        Vec::new(),
                    ));
                    continue;
                }
            };
            // What counts as the file's current state: what its live failed restore left; for a
            // journal target also what Baku last wrote. Nothing else.
            let left = self.live_stuck(&path).and_then(|s| s.left.clone());
            let now = match stamp(&path) {
                Ok(now)
                    if left.as_ref().is_some_and(|left| now.same(left))
                        || (!stuck_only
                            && self.written.get(&path).is_some_and(|last| now.same(last))) =>
                {
                    now
                }
                // A failed restore whose file changed since is not retried; its copy stays kept.
                _ if stuck_only => continue,
                _ => {
                    plan.report.changed_outside.push(path);
                    continue;
                }
            };
            if let Before::Absent { dirs } = &before {
                if !remove_new {
                    if now != Stamp::Absent {
                        plan.report.kept_new.push(path);
                    }
                    continue;
                }
                plan.dirs.extend(dirs.iter().cloned());
                if now == Stamp::Absent {
                    continue;
                }
            }
            if let Before::Blob { hash, size } = &before
                && now.same(&Stamp::File {
                    size: *size,
                    mtime_ns: 0,
                    hash: hash.clone(),
                })
            {
                continue;
            }
            self.before_write(store, &path, latest_point, refuse, cap)?;
            plan.steps.push(Step { path, before, now });
        }
        Ok(plan)
    }

    /// The last failed restore of `path`.
    fn live_stuck(&self, path: &Path) -> Option<&Stuck> {
        self.stuck.iter().find(|s| s.live && s.path == path)
    }

    /// Retire the path's stuck records: they keep their copies and never drive a restore again.
    fn retire(&mut self, path: &Path) {
        for stuck in self.stuck.iter_mut().filter(|s| s.path == path) {
            stuck.live = false;
            Self::settle_sibling(stuck);
        }
    }

    /// Drop the record's sibling if it is redundant (see [`drop_sibling_if_redundant`]).
    fn settle_sibling(stuck: &mut Stuck) -> bool {
        match &stuck.sibling {
            Some(sibling) if drop_sibling_if_redundant(&stuck.path, sibling) => {
                stuck.sibling = None;
                true
            }
            Some(_) => false,
            None => true,
        }
    }

    /// The session ends (a park too): a sibling the file now holds the bytes of goes; every other
    /// one stays beside its file, and the log says where.
    pub fn end_session(&mut self) {
        for stuck in &mut self.stuck {
            if !Self::settle_sibling(stuck)
                && let Some(sibling) = &stuck.sibling
            {
                eprintln!(
                    "[baku] kept copy left beside {}: {}",
                    stuck.path.display(),
                    sibling.display()
                );
            }
        }
    }

    /// Every complete copy of bytes kept for `path` that is still on disk, after `first`.
    fn copies(&self, path: &Path, first: Option<PathBuf>) -> Vec<PathBuf> {
        let mut copies: Vec<PathBuf> = first.into_iter().collect();
        for sibling in self
            .stuck
            .iter()
            .filter(|s| s.path == path)
            .filter_map(|s| s.sibling.as_ref())
        {
            if !copies.contains(sibling) && std::fs::symlink_metadata(sibling).is_ok() {
                copies.push(sibling.clone());
            }
        }
        copies
    }

    /// Write a [`Plan`] back.
    pub fn apply(&mut self, store: &Path, plan: Plan) -> Restored {
        let Plan {
            steps,
            mut dirs,
            mut report,
        } = plan;
        for Step { path, before, now } in steps {
            // Still what the plan saw, just before it is replaced or removed.
            if !stamp(&path).is_ok_and(|again| again.same(&now)) {
                report.changed_outside.push(path);
                continue;
            }
            let mut sibling = None;
            let result = match &before {
                Before::Absent { .. } => {
                    std::fs::remove_file(&path).map_err(|e| io("remove", &path, e))
                }
                // A file with other names (or whose names cannot be counted) gets the bytes back in
                // place, so every name sees them; a rename would give them to this name only.
                Before::Blob { hash, .. } if in_place(&path) => {
                    std::fs::File::open(store.join(hash))
                        .map_err(|e| io("open kept copy of", &path, e))
                        .and_then(|mut kept| {
                            copy_in_place(&path, &mut kept).map_err(|(e, staged)| {
                                sibling = staged;
                                e
                            })
                        })
                }
                Before::Blob { hash, .. } => {
                    let tmp = temp_beside(&path, "restore");
                    let put = path
                        .parent()
                        .map_or(Ok(()), std::fs::create_dir_all)
                        .and_then(|()| std::fs::copy(store.join(hash), &tmp).map(drop))
                        .and_then(|()| ba_protocol::platform::replace_file(&tmp, &path));
                    if put.is_err() {
                        let _ = std::fs::remove_file(&tmp);
                    }
                    put.map_err(|e| io("restore", &path, e))
                }
            };
            match result {
                Ok(()) => {
                    self.after_write(&path);
                    self.retire(&path);
                    match before {
                        Before::Absent { .. } => report.removed.push(path),
                        Before::Blob { .. } => report.restored.push(path),
                    }
                }
                // Not Baku's write and never forgotten: kept, reported with its copy, retried.
                Err(e) => {
                    let kept = sibling.clone().or_else(|| match &before {
                        Before::Blob { hash, .. } => Some(store.join(hash)),
                        Before::Absent { .. } => None,
                    });
                    self.retire(&path);
                    let copies = self.copies(&path, kept);
                    report.not_restored.push((path.clone(), e, copies));
                    self.stuck.push(Stuck {
                        left: stamp(&path).ok(),
                        path,
                        before,
                        sibling,
                        live: true,
                    });
                }
            }
        }
        // The folders the writes made, deepest first, once their files are gone; only empty ones,
        // since something else may have been put there.
        dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
        dirs.dedup();
        for dir in dirs {
            let _ = std::fs::remove_dir(dir);
        }
        report
    }
    /// Drop what no restore point at or before `oldest_point` can need: every entry before it,
    /// and the blobs no entry still names; with no restore point, everything and the store.
    pub fn forget_before(&mut self, store: &Path, oldest_point: Option<u64>) {
        let Some(point) = oldest_point.or_else(|| (!self.stuck.is_empty()).then_some(u64::MAX))
        else {
            if !self.events.is_empty() || !self.unkept.is_empty() || self.stored_bytes > 0 {
                let _ = std::fs::remove_dir_all(store);
            }
            let next_seq = self.next_seq;
            *self = FileJournal {
                next_seq,
                ..FileJournal::default()
            };
            return;
        };
        let before = self.events.len() + self.unkept.len();
        self.events.retain(|e| e.seq >= point);
        self.unkept.retain(|u| u.seq >= point);
        if self.events.len() + self.unkept.len() == before {
            return;
        }
        let paths: BTreeSet<&PathBuf> = self
            .events
            .iter()
            .map(|e| &e.path)
            .chain(self.unkept.iter().map(|u| &u.path))
            .collect();
        self.written.retain(|path, _| paths.contains(path));
        // A failed restore's blob stays whatever the restore points: it may be the only copy.
        let named: BTreeSet<&str> = self
            .events
            .iter()
            .map(|e| &e.before)
            .chain(self.stuck.iter().map(|s| &s.before))
            .filter_map(|before| match before {
                Before::Blob { hash, .. } => Some(hash.as_str()),
                Before::Absent { .. } => None,
            })
            .collect();
        let Ok(entries) = std::fs::read_dir(store) else {
            return;
        };
        let mut kept = 0;
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if named.contains(name.as_ref()) {
                kept += entry.metadata().map(|m| m.len()).unwrap_or(0);
            } else {
                let _ = std::fs::remove_file(entry.path());
            }
        }
        self.stored_bytes = kept;
        if named.is_empty() {
            let _ = std::fs::remove_dir(store);
        }
    }

    /// The hashes of the stored blobs (to carry them across a park).
    pub fn blobs(&self) -> BTreeSet<String> {
        self.events
            .iter()
            .map(|e| &e.before)
            .chain(self.stuck.iter().map(|s| &s.before))
            .filter_map(|before| match before {
                Before::Blob { hash, .. } => Some(hash.clone()),
                Before::Absent { .. } => None,
            })
            .collect()
    }

    /// Restores that failed and wait for a retry.
    pub fn has_stuck(&self) -> bool {
        self.stuck.iter().any(|s| s.live)
    }

    pub fn is_empty(&self) -> bool {
        self.events.is_empty() && self.unkept.is_empty() && self.stuck.is_empty()
    }
}

/// After files were put back: the render inputs among them are as the session now reads them, so
/// the next render patches or syncs instead of refusing a changed input.
pub fn rebase_inputs(inputs: &mut crate::render_inputs::Inputs, changed: &[PathBuf]) {
    if changed.is_empty() {
        return;
    }
    let affected: Vec<PathBuf> = inputs
        .paths()
        .filter(|input| changed.iter().any(|c| same_file(c, input)))
        .map(Path::to_path_buf)
        .collect();
    for input in affected {
        inputs.loaded(&input);
    }
}
/// The same file: both canonical when both exist, else the same absolute path.
fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => std::path::absolute(a).ok() == std::path::absolute(b).ok(),
    }
}

/// Reload the images in bpy.data.images that show one of `paths` (Image.reload), so their pixels
/// are the restored file's (or the missing file's, for one that was removed). A dirty image keeps
/// its pixels: they are edits of the session's, not the file's. Returns the reloaded names.
pub fn reload_images(paths: &[PathBuf]) -> Vec<String> {
    use blender_sys::rna;
    if paths.is_empty() {
        return Vec::new();
    }
    let reload = || -> Option<Vec<String>> {
        let data = rna::root(0).ok()?;
        let coll = rna::get(data, crate::mirror::prop(data, "images")?).ok()?;
        if coll.tag != rna::HANDLE {
            return None;
        }
        let images = rna::coll_items(coll.num, |items| items.to_vec()).ok()?;
        let mut reloaded = Vec::new();
        for image in images {
            let ty = crate::mirror::descriptor(image)?;
            let (Some(dirty), Some(name), Some(file), Some(reload)) = (
                crate::mirror::index(&ty, "props", "is_dirty"),
                crate::mirror::index(&ty, "props", "name_full"),
                crate::mirror::index(&ty, "funcs", "filepath_from_user"),
                crate::mirror::index(&ty, "funcs", "reload"),
            ) else {
                continue;
            };
            if rna::get(image, dirty).is_ok_and(|v| v.num != 0.0) {
                continue;
            }
            let Ok(shown) = rna::call(image, file, &[]) else {
                continue;
            };
            let shown = PathBuf::from(shown.text().into_owned());
            if shown.as_os_str().is_empty() || !paths.iter().any(|p| same_file(p, &shown)) {
                continue;
            }
            if rna::call(image, reload, &[]).is_ok()
                && let Ok(name) = rna::get(image, name)
            {
                reloaded.push(name.text().into_owned());
            }
        }
        Some(reloaded)
    };
    crate::mirror::with_scope(|| Ok(reload().unwrap_or_default())).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("ba-file-rollback-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::canonicalize(&d).unwrap()
    }

    /// A tracked write against `point`, as the session makes one.
    fn write(j: &mut FileJournal, store: &Path, path: &Path, text: &str, point: u64) {
        let key = file_key(path).unwrap();
        j.before_write(store, &key, point, true, u64::MAX).unwrap();
        std::fs::write(&key, text).unwrap();
        j.after_write(&key);
    }

    fn restore(j: &mut FileJournal, store: &Path, point: u64, latest: u64) -> Restored {
        let plan = j.plan(store, point, latest, true, false, u64::MAX).unwrap();
        j.apply(store, plan)
    }

    #[test]
    fn a_restore_puts_each_path_back_as_it_was_at_the_point() {
        let d = dir("points");
        let store = d.join(STORE_DIR);
        let (a, b) = (d.join("a.txt"), d.join("sub/b.txt"));
        std::fs::write(&a, "a0").unwrap();
        let mut j = FileJournal::default();
        let s1 = j.next_seq();
        write(&mut j, &store, &a, "a1", s1);
        let s2 = j.next_seq();
        write(&mut j, &store, &a, "a2", s2);
        write(&mut j, &store, &a, "a3", s2);
        let key = file_key(&b).unwrap();
        j.before_write(&store, &key, s2, true, u64::MAX).unwrap();
        std::fs::create_dir_all(b.parent().unwrap()).unwrap();
        std::fs::write(&b, "b").unwrap();
        j.after_write(&key);
        let back = restore(&mut j, &store, s2, s2);
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "a1");
        assert!(!b.exists() && !b.parent().unwrap().exists());
        assert_eq!((back.restored.len(), back.removed.len()), (1, 1));
        // The earlier point is still there, after the later restore.
        restore(&mut j, &store, s1, s2);
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "a0");
    }

    #[test]
    fn every_spelling_of_one_file_is_one_key() {
        let d = dir("keys");
        std::fs::create_dir_all(d.join("real")).unwrap();
        std::fs::write(d.join("real/t.png"), "o").unwrap();
        let key = file_key(&d.join("real/t.png")).unwrap();
        assert_eq!(file_key(&d.join("real/../real/./t.png")).unwrap(), key);
        assert_eq!(file_key(&d.join("missing/../real/t.png")).unwrap(), key);
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(d.join("real"), d.join("link")).unwrap();
            std::os::unix::fs::symlink(d.join("real/t.png"), d.join("alias.png")).unwrap();
            assert_eq!(file_key(&d.join("link/t.png")).unwrap(), key);
            assert_eq!(file_key(&d.join("alias.png")).unwrap(), key);
            // A dangling link: the file a write through it creates.
            std::os::unix::fs::symlink(d.join("real/new.png"), d.join("dangling.png")).unwrap();
            assert_eq!(
                file_key(&d.join("dangling.png")).unwrap(),
                file_key(&d.join("real/new.png")).unwrap()
            );
        }
        // Not there yet, under folders that are not there yet.
        assert_eq!(
            file_key(&d.join("real/../x/y/../z.txt")).unwrap(),
            d.join("x/z.txt")
        );
    }

    #[test]
    fn a_file_changed_outside_is_left_and_reported() {
        let d = dir("outside");
        let store = d.join(STORE_DIR);
        let a = d.join("a.txt");
        std::fs::write(&a, "a0").unwrap();
        let mut j = FileJournal::default();
        let s = j.next_seq();
        write(&mut j, &store, &a, "a1", s);
        std::fs::write(&a, "edited by hand").unwrap();
        let back = restore(&mut j, &store, s, s);
        assert_eq!(back.changed_outside, vec![a.clone()]);
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "edited by hand");
    }

    #[test]
    fn new_files_are_kept_when_asked() {
        let d = dir("kept");
        let store = d.join(STORE_DIR);
        let a = d.join("new.txt");
        let mut j = FileJournal::default();
        let s = j.next_seq();
        write(&mut j, &store, &a, "made", s);
        let plan = j.plan(&store, s, s, false, false, u64::MAX).unwrap();
        let back = j.apply(&store, plan);
        assert_eq!(back.kept_new, vec![a.clone()]);
        assert!(a.is_file());
    }

    #[test]
    fn over_the_cap_a_refusing_write_or_restore_touches_nothing() {
        let d = dir("cap");
        let store = d.join(STORE_DIR);
        let a = d.join("a.txt");
        std::fs::write(&a, "0123456789").unwrap();
        let mut j = FileJournal::default();
        let s = j.next_seq();
        let key = file_key(&a).unwrap();
        let err = j.before_write(&store, &key, s, true, 4).unwrap_err();
        assert!(err.message.contains("file_rollback_max_bytes"), "{err:?}");
        assert!(!store.exists());
        j.before_write(&store, &key, s, false, 4).unwrap();
        std::fs::write(&a, "x").unwrap();
        j.after_write(&key);
        let back = restore(&mut j, &store, s, s);
        assert_eq!(back.not_restored.len(), 1, "{back:?}");
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "x");
    }

    #[test]
    fn forgetting_drops_entries_and_blobs_no_point_needs() {
        let d = dir("forget");
        let store = d.join(STORE_DIR);
        let a = d.join("a.txt");
        std::fs::write(&a, "a0").unwrap();
        let mut j = FileJournal::default();
        let s = j.next_seq();
        write(&mut j, &store, &a, "a1", s);
        assert_eq!(std::fs::read_dir(&store).unwrap().count(), 1);
        j.forget_before(&store, None);
        assert!(j.is_empty() && !store.exists());
    }
}
