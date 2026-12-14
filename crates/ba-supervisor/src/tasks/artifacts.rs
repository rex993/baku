//! Opt-in reuse of *declared* file derivatives in the task log. A hit needs the same
//! name, build, producer recipe (settings, engine/device) and the bytes of each named
//! input. Plain puts still just publish a path. No stat-based cache hits.

use super::{Artifact, State, Store, invalid, io_error};
use ba_protocol::CommandError;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;

const LIMIT: u64 = 512 << 20;
const MAX_BLOBS: usize = 256;

/// A miss carries the exact build/recipe/input key. Recompute it *after* the
/// producer runs so a concurrent edit cannot cache A's output under B's inputs.
pub(super) enum Plan {
    Miss(String),
    Ready(Box<Prepared>),
}

pub(super) struct Prepared {
    hit: bool,
    entry: super::CacheEntry,
    inputs: Vec<(String, u64)>,
    // Check live file identity again after staging and acquiring the publication lock.
    observed: Vec<(PathBuf, Identity)>,
    source_task: Option<u64>,
    /// The cache blob a hit restores from.
    blob: Option<PathBuf>,
    staged: NamedTempFile,
    destination: PathBuf,
}

/// Never treat a directory, link or special file as a stable byte input.
fn file(path: &Path, observed: &mut Vec<(PathBuf, Identity)>) -> Result<File, CommandError> {
    if path.to_str().is_none() {
        return Err(invalid(
            "Artifact paths must be representable in the task log",
        ));
    }
    let meta = fs::symlink_metadata(path).map_err(|e| io_error("cannot inspect", path, e))?;
    if !meta.is_file() {
        return Err(invalid(format!(
            "artifact cache needs a regular file: {}",
            path.display()
        )));
    }
    let reader = File::open(path).map_err(|e| io_error("cannot open", path, e))?;
    let opened = identity(&reader).map_err(|e| io_error("cannot inspect", path, e))?;
    observed.push((path.to_owned(), opened));
    Ok(reader)
}

/// The reusable identity is content based. The recording fence also binds a miss
/// to one uninterrupted set of file identities and one live scene generation.
///
/// `gpu` keys what the GPU renderer contributed: the renderer that last ran this session's
/// tasks, or the class of a session that has not rendered on one. It is part of the reuse key
/// but not of the miss ticket, so a session's first GPU render may come between its probe and
/// its record; the producer changes `fence` when a different renderer takes over.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct Producer {
    content: String,
    gpu: String,
    fence: String,
    #[serde(skip)]
    scene: Option<PathBuf>,
}

fn hash(value: impl serde::Serialize) -> String {
    blake3::hash(&serde_json::to_vec(&value).expect("serializable derivative key"))
        .to_hex()
        .to_string()
}

impl Producer {
    /// Only hashes cross the wire, never the environment or paths of linked assets.
    pub fn capture(
        context: &serde_json::Value,
        gpu: &serde_json::Value,
        generation: u64,
        mut paths: Vec<PathBuf>,
    ) -> Result<Self, CommandError> {
        let mut observed = Vec::new();
        let env = environment(&mut paths)?;
        let mut files = Vec::new();
        paths.sort();
        paths.dedup();
        for path in paths {
            if !path.is_absolute() || path.to_str().is_none() {
                return Err(invalid(
                    "Cannot resolve an external dependency; use a plain put",
                ));
            }
            let path = path
                .canonicalize()
                .map_err(|e| io_error("cannot resolve", &path, e))?;
            let digest = file_hash(&path, &mut observed)?;
            files.push((path, digest));
        }
        if !observed.iter().all(still_current) {
            return Err(invalid("An external dependency changed while hashing"));
        }
        Ok(Self {
            content: hash((context, env, files)),
            gpu: hash(gpu),
            fence: hash((generation, observed)),
            scene: None,
        })
    }

    pub fn from_info(info: &serde_json::Value) -> Result<Self, CommandError> {
        let producer: Self = serde_json::from_value(info["producer"].clone()).map_err(|_| {
            invalid("The running daemon cannot verify recipes; restart it before using recipe")
        })?;
        let session = info["session_id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or_else(|| invalid("The producer must identify its running session"))?;
        // Session identity belongs in the miss ticket, not the reusable content key.
        let none = serde_json::Value::Null;
        Self::capture(&none, &none, 0, Vec::new()).map(|host| Self {
            content: hash((producer.content, host.content)),
            gpu: producer.gpu,
            fence: hash((session, producer.fence, host.fence)),
            scene: info["filepath"]
                .as_str()
                .and_then(|p| Path::new(p).canonicalize().ok()),
        })
    }
}

fn environment(paths: &mut Vec<PathBuf>) -> Result<String, CommandError> {
    let config = ba_protocol::BaConfig::config_path();
    if config
        .try_exists()
        .map_err(|e| io_error("cannot inspect", &config, e))?
    {
        paths.push(
            std::path::absolute(&config).map_err(|e| io_error("cannot resolve", &config, e))?,
        );
    }
    let mut vars = std::collections::BTreeMap::new();
    for (key, val) in std::env::vars_os() {
        let Some(k) = key.to_str() else { continue };
        if !(k.starts_with("OCIO")
            || k.starts_with("BAKU_")
            || matches!(
                k,
                "CUDA_VISIBLE_DEVICES"
                    | "HIP_VISIBLE_DEVICES"
                    | "ROCR_VISIBLE_DEVICES"
                    | "BLENDER_SYSTEM_RESOURCES"
            ))
            || matches!(k, "BAKU_TOKEN" | "BAKU_SOCKET" | "BAKU_SESSION")
        {
            continue;
        }
        if k == "OCIO" && !val.is_empty() {
            let path = PathBuf::from(&val);
            paths.push(
                std::path::absolute(&path).map_err(|e| io_error("cannot resolve", &path, e))?,
            );
        }
        vars.insert(
            key.as_encoded_bytes().to_vec(),
            val.as_encoded_bytes().to_vec(),
        );
    }
    Ok(hash(vars.into_iter().collect::<Vec<_>>()))
}

#[derive(serde::Serialize, PartialEq)]
struct Identity {
    len: u64,
    volume: u64,
    id: [u8; 16],
    change: (i64, i64),
}

fn identity(f: &File) -> io::Result<Identity> {
    let meta = f.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(Identity {
            len: meta.len(),
            volume: meta.dev(),
            id: u128::from(meta.ino()).to_le_bytes(),
            change: (meta.ctime(), meta.ctime_nsec()),
        })
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_BASIC_INFO, FILE_ID_INFO, FileBasicInfo, FileIdInfo, GetFileInformationByHandleEx,
        };
        let mut basic = FILE_BASIC_INFO::default();
        let mut id = FILE_ID_INFO::default();
        // SAFETY: f holds the handle open. Each class receives its corresponding
        // output structure and the size of that exact structure.
        unsafe {
            if GetFileInformationByHandleEx(
                f.as_raw_handle(),
                FileBasicInfo,
                std::ptr::from_mut(&mut basic).cast(),
                std::mem::size_of_val(&basic) as u32,
            ) == 0
                || GetFileInformationByHandleEx(
                    f.as_raw_handle(),
                    FileIdInfo,
                    std::ptr::from_mut(&mut id).cast(),
                    std::mem::size_of_val(&id) as u32,
                ) == 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(Identity {
            len: meta.len(),
            volume: id.VolumeSerialNumber,
            id: id.FileId.Identifier,
            change: (basic.ChangeTime, basic.LastWriteTime),
        })
    }
    #[cfg(not(any(unix, windows)))]
    Err(io::Error::other("no reliable artifact identity"))
}

fn still_current((path, old): &(PathBuf, Identity)) -> bool {
    fs::symlink_metadata(path).is_ok_and(|v| v.is_file())
        && File::open(path)
            .and_then(|f| identity(&f))
            .is_ok_and(|new| &new == old)
}

fn file_hash(path: &Path, observed: &mut Vec<(PathBuf, Identity)>) -> Result<String, CommandError> {
    Ok(blake3::Hasher::new()
        .update_reader(file(path, observed)?)
        .map_err(|e| io_error("cannot hash", path, e))?
        .finalize()
        .to_hex()
        .to_string())
}

/// The reuse key, and the same key without the producer's GPU part for the miss ticket.
fn key(
    state: &State,
    name: &str,
    inputs: &[(String, u64)],
    producer: &Producer,
    recipe: &str,
    observed: &mut Vec<(PathBuf, Identity)>,
) -> Result<(String, String), CommandError> {
    let mut content = Vec::with_capacity(inputs.len());
    for (name, version) in inputs {
        let art = state.latest(name).expect("validated input");
        if state.stale(name, *version) || state.cancelled(art.task) {
            return Err(invalid(format!(
                "input '{name}' is stale or cancelled; publish it again"
            )));
        }
        let path = Path::new(&art.path);
        if path
            .extension()
            .is_some_and(|s| s.eq_ignore_ascii_case("blend"))
            && !producer
                .scene
                .as_ref()
                .is_some_and(|scene| path.canonicalize().is_ok_and(|p| p == *scene))
        {
            return Err(invalid(
                "A .blend input must be the producer session's own scene; open it first",
            ));
        }
        let digest = file_hash(path, observed)?;
        if art.cache.as_ref().is_some_and(|e| e.digest != digest) {
            return Err(invalid(format!(
                "input '{name}' changed on disk; publish it again"
            )));
        }
        content.push((name, digest));
    }
    // Preserve argument order: inputs may be concatenated or layered.
    let base = hash((
        std::env::consts::OS,
        std::env::consts::ARCH,
        name,
        &producer.content,
        recipe,
        content,
    ));
    Ok((hash((&base, &producer.gpu)), base))
}

/// The latest recording of `key` whose task is not cancelled. A producer that is not bit
/// reproducible (GPU sampling) records different outputs under one key: each was verified
/// against the same inputs and producer, and the latest is what a rebuild produced last.
fn lookup<'a>(state: &'a State, name: &str, key: &str) -> Option<&'a Artifact> {
    state
        .artifacts
        .get(name)?
        .iter()
        .rev()
        .find(|v| !state.cancelled(v.task) && v.cache.as_ref().is_some_and(|c| c.key == key))
}

/// A restored file this put created, to take back when its version cannot be logged: a retry
/// would otherwise find it and refuse to overwrite it.
pub(super) struct Restored(PathBuf, Identity);

impl Restored {
    /// Remove the restored file, unless something replaced it since.
    pub(super) fn undo(self) -> Result<(), CommandError> {
        let Self(path, identity) = self;
        let current = (path, identity);
        if still_current(&current) {
            fs::remove_file(&current.0).map_err(|e| io_error("cannot remove", &current.0, e))?;
        }
        Ok(())
    }
}

/// Mark a blob as used now: eviction keeps the most recently used blobs. One evicted meanwhile
/// has nothing to mark; the copy staged from it was already verified.
fn touch(blob: &Path) -> io::Result<()> {
    match File::options().write(true).open(blob) {
        Ok(f) => f.set_modified(std::time::SystemTime::now()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// A restored file is the caller's, created as any new file is: mode 0666 less the umask.
/// Cache blobs keep the staging default, owner-only.
#[cfg(unix)]
fn as_new_file(builder: &mut tempfile::Builder) {
    use std::os::unix::fs::PermissionsExt;
    builder.permissions(fs::Permissions::from_mode(0o666));
}

/// Windows files take their folder's access control either way.
#[cfg(not(unix))]
fn as_new_file(_: &mut tempfile::Builder) {}

fn sync_parent(path: &Path) -> Result<(), CommandError> {
    let dir = path
        .parent()
        .ok_or_else(|| invalid("a file path has no folder"))?;
    crate::durable::sync_dir(dir).map_err(|e| io_error("cannot sync", dir, e))
}

impl Store {
    /// Expensive reads happen outside the append lock. `publish` checks the versions
    /// again while holding it. A miss returns without creating a version or a target.
    pub(super) fn prepare(
        &self,
        name: &str,
        path: &Path,
        from: &[String],
        producer: &Producer,
        recipe: &str,
        record: Option<&str>,
    ) -> Result<Plan, CommandError> {
        if from.is_empty() {
            return Err(invalid("recipe needs at least one named input in from"));
        }
        let hit = record.is_none();
        let dir = self.dir.join("artifacts");
        let (state, _) = self.state()?;
        let inputs = state.inputs(from)?;
        let mut observed = Vec::with_capacity(inputs.len() + 1);
        let (key, base) = key(&state, name, &inputs, producer, recipe, &mut observed)?;
        let ticket = hash((&base, &producer.fence, &inputs, &observed));
        if record.is_some_and(|expected| expected != ticket) {
            return Err(invalid("recipe or inputs changed; check for reuse again"));
        }
        let mut source_task = None;
        let (source, expected) = if hit {
            if path
                .try_exists()
                .map_err(|e| io_error("cannot inspect", path, e))?
            {
                return Err(invalid(format!(
                    "reuse never overwrites {}",
                    path.display()
                )));
            }
            let Some(art) = lookup(&state, name, &key) else {
                return Ok(Plan::Miss(ticket));
            };
            source_task = art.task;
            let entry = art.cache.as_ref().expect("matched key");
            let digest = blake3::Hash::from_hex(&entry.digest)
                .map_err(|_| invalid("bad artifact digest"))?;
            let object = dir.join(digest.to_hex().as_str());
            (object, Some(digest))
        } else {
            fs::create_dir_all(&dir).map_err(|e| io_error("cannot create", &dir, e))?;
            (path.to_owned(), None)
        };
        let mut reader = if hit {
            // A simultaneous eviction is just a miss. An opened blob is checked by
            // digest below, independently of its name or subsequent eviction.
            match File::open(&source) {
                Ok(f) => f,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Plan::Miss(ticket)),
                Err(e) => return Err(io_error("cannot read", &source, e)),
            }
        } else {
            file(&source, &mut observed)?
        };
        let parent = if hit {
            path.parent()
                .ok_or_else(|| invalid("reuse needs a file path"))?
        } else {
            &dir
        };
        let mut builder = tempfile::Builder::new();
        if hit {
            as_new_file(&mut builder);
        }
        let mut staged = builder
            .tempfile_in(parent)
            .map_err(|e| io_error("cannot stage in", parent, e))?;
        let mut hash = blake3::Hasher::new();
        let mut buf = vec![0; 65536];
        let mut size = 0;
        loop {
            let n = reader
                .read(&mut buf)
                .map_err(|e| io_error("cannot read", &source, e))?;
            if n == 0 {
                break;
            }
            size += n as u64;
            if size > LIMIT {
                return Err(invalid(
                    "cache limit is 512 MiB; omit recipe to publish larger files",
                ));
            }
            hash.update(&buf[..n]);
            staged
                .write_all(&buf[..n])
                .map_err(|e| io_error("cannot stage", &source, e))?;
        }
        staged
            .as_file()
            .sync_all()
            .map_err(|e| io_error("cannot sync", &source, e))?;
        let digest = hash.finalize();
        if expected.is_some_and(|expected| expected != digest) {
            return Ok(Plan::Miss(ticket));
        }
        let digest = digest.to_hex().to_string();
        let destination = if hit {
            path.to_owned()
        } else {
            dir.join(&digest)
        };
        Ok(Plan::Ready(Box::new(Prepared {
            entry: super::CacheEntry { key, digest },
            inputs,
            staged,
            destination,
            hit,
            observed,
            source_task,
            blob: hit.then_some(source),
        })))
    }
}

impl Prepared {
    pub(super) fn publish(
        self,
        name: &str,
        state: &State,
        inputs: &[(String, u64)],
        task: Option<u64>,
    ) -> Result<(super::CacheEntry, Option<Restored>), CommandError> {
        if !self.observed.iter().all(still_current)
            || self.inputs != inputs
            || state.cancelled(task)
            || state.cancelled(self.source_task)
            || inputs.iter().any(|(n, v)| {
                state.stale(n, *v) || state.cancelled(state.latest(n).and_then(|a| a.task))
            })
        {
            return Err(invalid(
                "artifact inputs changed or task cancelled; check status before publishing",
            ));
        }
        let dst = &self.destination;
        if !self.hit {
            self.staged
                .persist(dst)
                .map_err(|e| io_error("cannot cache", dst, e.error))?;
            sync_parent(dst)?;
            prune(dst.parent().expect("store"), dst, LIMIT, MAX_BLOBS)
                .map_err(|e| io_error("cannot prune", dst, e))?;
            return Ok((self.entry, None));
        }
        if lookup(state, name, &self.entry.key).and_then(|a| a.cache.as_ref()) != Some(&self.entry)
        {
            return Err(invalid(
                "a newer output was recorded for this recipe; check for reuse again",
            ));
        }
        if let Some(blob) = &self.blob {
            touch(blob).map_err(|e| io_error("cannot mark as used", blob, e))?;
        }
        let restored = self
            .staged
            .persist_noclobber(dst)
            .map_err(|e| io_error("cannot restore", dst, e.error))?;
        let restored = Restored(
            dst.clone(),
            identity(&restored).map_err(|e| io_error("cannot inspect", dst, e))?,
        );
        if let Err(e) = sync_parent(dst) {
            restored.undo()?;
            return Err(e);
        }
        Ok((self.entry, Some(restored)))
    }
}

/// Keep the most recently recorded or reused blobs (a hit marks its blob), counting duplicate
/// contents only once. Temporary files from concurrent publishers and anything else in the
/// directory aren't blobs.
fn prune(dir: &Path, published: &Path, limit: u64, max: usize) -> io::Result<()> {
    let mut blobs = Vec::new();
    for item in fs::read_dir(dir)? {
        let f = item?;
        if blake3::Hash::from_hex(f.file_name().to_string_lossy().as_ref()).is_err()
            || !f.file_type()?.is_file()
        {
            continue;
        }
        let m = f.metadata()?;
        blobs.push((f.path() == published, m.modified()?, f.path(), m.len()));
    }
    blobs.sort_unstable();
    let mut bytes = 0;
    for (i, (_, _, path, size)) in blobs.into_iter().rev().enumerate() {
        bytes += size;
        if bytes > limit || i >= max {
            fs::remove_file(path)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn producer(build: &str) -> Producer {
        Producer {
            content: build.into(),
            gpu: "cpu session".into(),
            fence: "same generation".into(),
            scene: None,
        }
    }
    fn on(gpu: &str) -> Producer {
        Producer {
            gpu: gpu.into(),
            ..producer("build")
        }
    }

    /// A store with one input `source` and a recipe put of `image` at `path`.
    struct Fixture {
        tmp: tempfile::TempDir,
        store: Store,
    }

    impl Fixture {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let store = Store::new(tmp.path());
            let input = tmp.path().join("material.json");
            fs::write(&input, b"red").unwrap();
            store
                .put(
                    &serde_json::json!({"as":"artist","name":"source","path":input}),
                    None,
                )
                .unwrap();
            Self { tmp, store }
        }
        fn path(&self, name: &str) -> PathBuf {
            self.tmp.path().join(name)
        }
        fn image(&self, path: &Path) -> serde_json::Value {
            serde_json::json!({"as":"worker","name":"image","path":path,"from":["source"],"recipe":"eevee/64"})
        }
        fn put(&self, args: &serde_json::Value, producer: &Producer) -> serde_json::Value {
            self.store.put(args, Some(producer)).unwrap()
        }
        /// A probe at `path` that misses: the record key.
        fn miss(&self, path: &Path, producer: &Producer) -> serde_json::Value {
            let reply = self.put(&self.image(path), producer);
            assert_eq!(reply["hit"], false, "{reply}");
            reply["record"].clone()
        }
        /// Record `bytes` written at `path` under `ticket`.
        fn record(
            &self,
            path: &Path,
            bytes: &[u8],
            ticket: &serde_json::Value,
            producer: &Producer,
        ) {
            fs::write(path, bytes).unwrap();
            let mut args = self.image(path);
            args["record"] = ticket.clone();
            self.put(&args, producer);
        }
        fn blob(&self, bytes: &[u8]) -> PathBuf {
            self.store
                .dir
                .join("artifacts")
                .join(blake3::hash(bytes).to_hex().as_str())
        }
    }

    /// A session's first GPU render may come between its probe and its record: the record is
    /// kept under the renderer that produced it, and only that renderer's probes reuse it.
    #[test]
    fn a_recipe_is_kept_under_the_renderer_that_produced_it() {
        let f = Fixture::new();
        let ticket = f.miss(&f.path("a.png"), &on("no gpu render yet"));
        f.record(
            &f.path("a.png"),
            b"gpu",
            &ticket,
            &on("rtx 5090, driver 580"),
        );
        let probe = |name: &str, producer: &Producer| f.put(&f.image(&f.path(name)), producer);
        assert_eq!(probe("b.png", &on("no gpu render yet"))["hit"], false);
        assert_eq!(probe("c.png", &on("rtx 5090, driver 575"))["hit"], false);
        assert_eq!(probe("d.png", &on("rtx 5090, driver 580"))["hit"], true);
        assert_eq!(fs::read(f.path("d.png")).unwrap(), b"gpu");
    }

    /// A producer that is not bit-reproducible records two outputs under one key: the latest is
    /// reused, instead of the key missing for good.
    #[test]
    fn the_latest_of_two_outputs_under_one_key_is_reused() {
        let f = Fixture::new();
        let gpu = on("gpu");
        let ticket = f.miss(&f.path("a.png"), &gpu);
        f.record(&f.path("a.png"), b"first", &ticket, &gpu);
        f.record(&f.path("b.png"), b"second", &ticket, &gpu);
        assert_eq!(f.put(&f.image(&f.path("c.png")), &gpu)["hit"], true);
        assert_eq!(fs::read(f.path("c.png")).unwrap(), b"second");
    }

    /// A restore whose version cannot be logged is taken back, so a retry restores again instead
    /// of refusing to overwrite the file the failed put left.
    #[cfg(unix)]
    #[test]
    fn a_restore_that_cannot_be_logged_leaves_no_file() {
        use std::os::unix::fs::PermissionsExt;
        if unsafe { libc::geteuid() } == 0 {
            return; // root writes through the read-only log this test relies on
        }
        let f = Fixture::new();
        let gpu = on("gpu");
        let ticket = f.miss(&f.path("a.png"), &gpu);
        f.record(&f.path("a.png"), b"pixels", &ticket, &gpu);
        let log = f.store.log_path();
        fs::set_permissions(&log, fs::Permissions::from_mode(0o444)).unwrap();
        let target = f.path("b.png");
        let failed = f.store.put(&f.image(&target), Some(&gpu));
        fs::set_permissions(&log, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(failed.is_err(), "{failed:?}");
        assert!(!target.exists(), "the unlogged restore was left behind");
        assert_eq!(f.put(&f.image(&target), &gpu)["hit"], true);
        assert_eq!(fs::read(&target).unwrap(), b"pixels");
    }

    /// A restored file is created like any new file of the caller's: 0666 less the umask, not
    /// the owner-only mode of the cache.
    #[cfg(unix)]
    #[test]
    fn a_restored_file_has_a_new_files_mode() {
        use std::os::unix::fs::PermissionsExt;
        let f = Fixture::new();
        let gpu = on("gpu");
        let ticket = f.miss(&f.path("a.png"), &gpu);
        f.record(&f.path("a.png"), b"pixels", &ticket, &gpu);
        f.put(&f.image(&f.path("b.png")), &gpu);
        let plain = f.path("plain");
        File::create(&plain).unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&f.path("b.png")), mode(&plain));
    }

    /// Eviction keeps what is used: a reused blob outlives a newer one nobody reused.
    #[test]
    fn a_reused_blob_outlives_a_newer_unused_one() {
        let f = Fixture::new();
        let gpu = on("gpu");
        let ticket = f.miss(&f.path("a.png"), &gpu);
        f.record(&f.path("a.png"), b"reused", &ticket, &gpu);
        let other = Producer {
            content: "other scene".into(),
            ..on("gpu")
        };
        let ticket = f.miss(&f.path("b.png"), &other);
        f.record(&f.path("b.png"), b"unused", &ticket, &other);
        let hour = |n: u64| std::time::UNIX_EPOCH + std::time::Duration::from_secs(3600 * n);
        let age = |bytes: &[u8], at| {
            File::options()
                .write(true)
                .open(f.blob(bytes))
                .unwrap()
                .set_modified(at)
                .unwrap()
        };
        age(b"reused", hour(1));
        age(b"unused", hour(2));
        assert_eq!(f.put(&f.image(&f.path("c.png")), &gpu)["hit"], true);
        let newest = f.blob(b"newest");
        fs::write(&newest, b"newest").unwrap();
        prune(newest.parent().unwrap(), &newest, LIMIT, 2).unwrap();
        assert!(f.blob(b"reused").exists(), "the reused blob was evicted");
        assert!(!f.blob(b"unused").exists());
    }

    #[test]
    fn eviction_is_by_bytes_and_count_and_ignores_unpublished_files() {
        let tmp = tempfile::tempdir().unwrap();
        let path = |data: &[u8]| tmp.path().join(blake3::hash(data).to_hex().as_str());
        for data in [b"aaaa", b"bbbb", b"cccc"] {
            fs::write(path(data), data).unwrap();
        }
        let tmp_file = tmp.path().join(".pending");
        fs::write(&tmp_file, b"pending").unwrap();
        prune(tmp.path(), &path(b"aaaa"), 8, 3).unwrap();
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 3);
        prune(tmp.path(), &path(b"aaaa"), 8, 1).unwrap();
        assert!(path(b"aaaa").is_file() && tmp_file.is_file());
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 2);
    }

    #[test]
    fn reuse_checks_the_same_inputs_at_probe_publication_and_restore() {
        let tmp = tempfile::tempdir().unwrap();
        let new_store = || Store::new(tmp.path());
        let input = tmp.path().join("material.json");
        let output = tmp.path().join("preview.png");
        let put = |args| {
            new_store()
                .put(&args, Some(&producer("build-one")))
                .unwrap()
        };
        let source = serde_json::json!({"as":"artist","name":"source","path":input});
        let image = serde_json::json!({"as":"worker","name":"image","path":output,"from":["source"],"recipe":"cycles/cpu/1"});
        let miss = |request: &serde_json::Value| {
            let reply = put(request.clone());
            assert_eq!(reply["hit"], false);
            assert!(!output.exists());
            let mut publish = request.clone();
            publish["record"] = reply["record"].clone();
            publish
        };
        fs::write(&input, b"red").unwrap();
        put(source.clone());
        let publish = miss(&image);
        fs::write(&output, b"a").unwrap();
        // Same size, different content while the producer ran.
        fs::write(&input, b"tan").unwrap();
        assert!(
            new_store()
                .put(&publish, Some(&producer("build-one")))
                .is_err()
        );
        fs::write(&input, b"red").unwrap();
        assert!(
            new_store()
                .put(&publish, Some(&producer("build-one")))
                .is_err()
        );
        fs::remove_file(&output).unwrap();
        let fresh = miss(&image);
        fs::write(&output, b"a").unwrap();
        put(fresh);
        assert!(
            new_store()
                .put(&image, Some(&producer("build-one")))
                .is_err()
        );
        assert_eq!(fs::read(&output).unwrap(), b"a");
        fs::remove_file(&output).unwrap();
        fs::write(&input, b"tan").unwrap();
        put(source.clone());
        let second = miss(&image);
        fs::write(&output, b"b").unwrap();
        put(second);
        fs::remove_file(&output).unwrap();
        fs::write(&input, b"red").unwrap();
        put(source);
        let mut other = image.clone();
        other["recipe"] = serde_json::json!("cycles/cpu/2");
        miss(&other);
        assert_eq!(
            new_store()
                .put(&image, Some(&producer("build-two")))
                .unwrap()["hit"],
            false
        );
        assert_eq!(put(image.clone())["hit"], true);
        assert_eq!(fs::read(&output).unwrap(), b"a");
        fs::remove_file(&output).unwrap();
        let blob = new_store()
            .dir
            .join("artifacts")
            .join(blake3::hash(b"a").to_hex().as_str());
        fs::write(&blob, b"bad").unwrap();
        miss(&image);
        fs::remove_file(blob).unwrap();
        miss(&image);
    }

    #[test]
    fn identical_outputs_cut_off_only_recipe_consumers() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::new(tmp.path());
        let put = |args| store.put(&args, Some(&producer("build"))).unwrap();
        let file = |name: &str| tmp.path().join(name);
        let build = |name: &str, input: &str| {
            let path = file(name);
            let mut args = serde_json::json!({"as":"worker","name":name,"path":path,"from":[input],"recipe":"v1"});
            let result = put(args.clone());
            if result["hit"] == false {
                fs::write(path, b"fixed").unwrap();
                args["record"] = result["record"].clone();
                put(args);
            }
        };
        let src = serde_json::json!({"as":"artist","name":"src","path":file("src")});
        fs::write(file("src"), b"a").unwrap();
        put(src.clone());
        build("mesh", "src");
        build("preview", "mesh");
        put(
            serde_json::json!({"as":"worker","name":"plain","path":file("preview"),"from":["mesh"]}),
        );
        fs::write(file("src"), b"b").unwrap();
        put(src);
        assert!(store.state().unwrap().0.stale("preview", 1));
        fs::remove_file(file("mesh")).unwrap();
        build("mesh", "src");
        let state = store.state().unwrap().0;
        assert!(!state.stale("preview", 1));
        assert!(state.stale("plain", 1));
        fs::write(file("mesh"), b"other").unwrap();
        assert!(store.put(&serde_json::json!({"as":"worker","name":"next","path":file("next"),"from":["mesh"],"recipe":"v1"}),Some(&producer("build"))).is_err());
    }

    #[test]
    fn a_concurrent_version_or_cancelled_source_invalidates_prepared_output() {
        let tmp = tempfile::tempdir().unwrap();
        let s = Store::new(tmp.path());
        let path = tmp.path().join("part");
        fs::write(&path, b"one").unwrap();
        let put = serde_json::json!({"as":"worker","name":"part","path":path,"task":"t1"});
        s.task(&serde_json::json!({"as":"director","op":"add","title":"part"}))
            .unwrap();
        s.put(&put, Some(&producer("build"))).unwrap();
        let from = vec!["part".into()];
        let Plan::Miss(key) = s
            .prepare(
                "image",
                &tmp.path().join("missing"),
                &from,
                &producer("build"),
                "render",
                None,
            )
            .unwrap()
        else {
            panic!()
        };
        let Plan::Ready(plan) = s
            .prepare(
                "image",
                &path,
                &from,
                &producer("build"),
                "render",
                Some(&key),
            )
            .unwrap()
        else {
            panic!()
        };
        s.put(&put, Some(&producer("build"))).unwrap();
        let (state, _) = s.state().unwrap();
        assert!(
            plan.publish("image", &state, &state.inputs(&from).unwrap(), None)
                .is_err()
        );
        s.task(&serde_json::json!({"as":"director","op":"set","id":"t1","state":"cancelled"}))
            .unwrap();
        assert!(
            s.prepare(
                "image",
                &path,
                &from,
                &producer("build"),
                "render",
                Some(&key)
            )
            .is_err()
        );
    }
}
