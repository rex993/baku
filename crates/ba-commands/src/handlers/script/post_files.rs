//! File boundaries for script.run's post steps. A regular save remaps relative assets,
//! so stage it in the destination directory. Link the finished file into place: no
//! second copy of the scene, no overwrite even if a name was taken during the edit.

use crate::CommandContext;
use crate::handlers::{
    jobs,
    script_fs::{Roots, resolved_prefix},
};
use ba_protocol::{CommandError, ErrorCode};
use serde_json::{Value, json};
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

fn invalid(message: impl Into<String>) -> CommandError {
    CommandError::new(ErrorCode::ValidationError, message)
}

fn io_error(path: &Path, error: impl std::fmt::Display) -> CommandError {
    invalid(format!("{}: {error}", path.display()))
}

/// Pin existing *directories*, including aliases such as /tmp on macOS. Never
/// canonicalise the file itself: a link there, even a dangling one, must fail.
/// The normal session.save destinations outside the script root stay available;
/// an output addressed inside the root must not follow a redirect out of it.
fn destination(path: &Path, root: Option<&str>) -> Result<PathBuf, CommandError> {
    let path = crate::normalize_path(path);
    let leaf = path
        .file_name()
        .ok_or_else(|| invalid("expected a file name"))?;
    let pinned = resolved_prefix(path.parent().expect("file name")).join(leaf);
    if let Some(root) = root {
        let real = Roots::root_param(root).map_err(invalid)?;
        if (path_key(&path).starts_with(path_key(Path::new(root)))
            || path_key(&path).starts_with(path_key(&real)))
            && !path_key(&pinned).starts_with(path_key(&real))
        {
            return Err(io_error(
                &path,
                "post path resolves outside the script root",
            ));
        }
    }
    Ok(pinned)
}

/// Recheck the pinned path at publication too. No link may replace a
/// checked directory during the edit. Missing directories are made only
/// after commit, as with fs.write and session.save.
fn check(path: &Path) -> Result<Option<Metadata>, CommandError> {
    let mut found = None;
    for part in path.ancestors() {
        if let Some(name) = part.file_name()
            && !crate::state::plain_file_name(&name.to_string_lossy())
        {
            return Err(io_error(part, "invalid file name"));
        }
        match fs::symlink_metadata(part) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(io_error(part, e)),
            Ok(m) if m.is_symlink() => return Err(io_error(part, "symlinks are refused")),
            Ok(m) if part == path && m.is_file() => found = Some(m),
            Ok(m) if part != path && m.is_dir() => {}
            Ok(_) => return Err(io_error(part, "expected a regular file under a directory")),
        }
    }
    Ok(found)
}

// Canonical Windows roots carry a verbatim prefix; default Windows and Mac
// volumes ignore case. Compare conservatively before any side effects.
fn path_key(path: &Path) -> std::borrow::Cow<'_, Path> {
    #[cfg(any(windows, target_os = "macos"))]
    return PathBuf::from(ba_supervisor::paths::display_path(path).to_lowercase()).into();
    #[cfg(not(any(windows, target_os = "macos")))]
    path.into()
}

fn separate(path: &Path, other: &Path) -> Result<(), CommandError> {
    let (a, b) = (path_key(path), path_key(other));
    if a.starts_with(&b) || b.starts_with(&a) {
        return Err(invalid(format!(
            "Conflicting post paths: {} and {}",
            path.display(),
            other.display()
        )));
    }
    Ok(())
}

/// The snapshot handler owns .blend names here; the VM and renderer also write
/// their own scratch files. In particular a result spill must not replace the log.
fn check_scratch(path: &Path, scratch: &Path) -> Result<(), CommandError> {
    if let Ok(rel) = path_key(path).strip_prefix(path_key(&resolved_prefix(scratch))) {
        let name = rel.iter().next().unwrap_or_default().to_string_lossy();
        if name.starts_with("script-")
            || name.starts_with("preview-")
            || matches!(
                name.as_ref(),
                ".render-pixels"
                    | ".baked-pixels"
                    | "shader-cache"
                    | crate::file_rollback::STORE_DIR
            )
            || name.ends_with(".blend")
        {
            return Err(io_error(
                path,
                "choose a path outside the session's private scratch files",
            ));
        }
    }
    Ok(())
}

fn fresh(path: &Path) -> Result<(), CommandError> {
    if check(path)?.is_some() {
        return Err(io_error(path, "already exists; choose a new path"));
    }
    Ok(())
}

fn unique(path: &Path, ext: &str) -> Result<PathBuf, CommandError> {
    let id = getrandom::u64().map_err(|e| io_error(path, e))?;
    Ok(path.with_file_name(format!(".ba-{id:016x}.{ext}")))
}

pub(super) struct Output {
    pub path: PathBuf,
    stage: PathBuf,
}

/// The render handler normally keeps one model preview per output. Our
/// staging names are single-use, so give them one slot in the author even
/// across renderer restarts. Never retire a trial or the saved full image.
pub(super) fn keep_review(state: &mut crate::SessionState, value: &Value) {
    let Some(path) = value["preview"]["path"].as_str().map(Path::new) else {
        return;
    };
    if path.parent() != Some(&state.scratch_dir)
        || !path
            .file_name()
            .is_some_and(|s| s.to_string_lossy().starts_with("preview-"))
    {
        return;
    }
    if let Some(old) = state.post_preview.replace(path.to_owned())
        && old != path
        && let Err(error) = fs::remove_file(&old)
        && error.kind() != io::ErrorKind::NotFound
    {
        eprintln!("[baku] remove {}: {error}", old.display());
    }
}

impl Output {
    /// Registry expansion has run; admit the normal command with its private output name.
    pub fn prepare(
        key: &str,
        args: &mut Value,
        save: Option<&Path>,
        params: &Value,
        scratch: &Path,
    ) -> Result<Self, CommandError> {
        let preview = key == "preview";
        let derived = preview && args.get("path").is_none();
        let mut path = if derived {
            save.ok_or_else(|| invalid("provide a preview path or save before logging an image"))?
                .with_extension("png")
        } else {
            let raw = args["path"]
                .as_str()
                .filter(|s| !s.trim().is_empty() && !s.ends_with(['/', '\\']))
                .ok_or_else(|| invalid("expected a file path"))?;
            let absolute = std::path::absolute(raw).map_err(|e| io_error(Path::new(raw), e))?;
            destination(&absolute, params["root"].as_str())?
        };
        if preview {
            if let Some(reference) = args["reference"].as_str() {
                let reference = Path::new(reference);
                if !reference.is_file() {
                    return Err(io_error(reference, "expected a reference image"));
                }
                ba_imaging::image_dimensions(reference).map_err(invalid)?;
            }
            let scene = args.get("preset").is_none_or(|v| v == "scene");
            if !scene && (args.get("engine").is_some() || args.get("file_format").is_some()) {
                return Err(invalid("engine and file_format require preset scene"));
            }
            // A staged image must really be in the format its public name promises,
            // including when the edit itself changes the scene's default format.
            if path.extension().is_none() {
                fresh(&path)?;
                path.set_extension(match args["file_format"].as_str() {
                    Some("JPEG") => "jpg",
                    Some("OPEN_EXR") => "exr",
                    _ => "png",
                });
            }
            let format = match path
                .extension()
                .unwrap_or_default()
                .to_ascii_lowercase()
                .to_str()
            {
                Some("png") => "PNG",
                Some("jpg" | "jpeg") => "JPEG",
                Some("exr") => "OPEN_EXR",
                _ => return Err(invalid("expected a .png, .jpg or .exr preview path")),
            };
            // Check the requested output before replacing it with the staging name.
            crate::handlers::render::check_still_path(&path, format)?;
            if (!scene && format != "PNG") || args.get("file_format").is_some_and(|v| v != format) {
                return Err(invalid(
                    "preview format must match its extension and preset",
                ));
            }
            if scene {
                args["file_format"] = json!(format);
            }
            if let Some(blend) = save {
                separate(&path, blend)?;
            }
        }
        let ext = path
            .extension()
            .and_then(|v| v.to_str())
            .unwrap_or_default();
        if !preview && !ext.eq_ignore_ascii_case("blend") {
            return Err(invalid("expected a new .blend path"));
        }
        if preview && params["post"].get("log").is_some() && !ext.eq_ignore_ascii_case("png") {
            return Err(invalid("a logged preview needs a .png path"));
        }
        check_scratch(&path, scratch)?;
        fresh(&path)?;
        let stage = unique(&path, ext)?;
        args["path"] = json!(stage);
        Ok(Self { path, stage })
    }

    pub fn publish(
        self,
        write: impl FnOnce(&Path) -> Result<Value, CommandError>,
    ) -> Result<Value, CommandError> {
        fresh(&self.path)?;
        let io = |err| io_error(&self.path, err);
        fs::create_dir_all(self.path.parent().expect("output file")).map_err(io)?;
        // Give Blender a fresh sibling, not an existing file to overwrite.
        // The link below publishes without clobbering a competing writer.
        fresh(&self.stage)?;
        let result = write(&self.stage).and_then(|mut value| {
            if jobs::is_cancelled() {
                return Err(CommandError::new(
                    ErrorCode::JobCancelled,
                    "Post step cancelled",
                ));
            }
            let meta = fs::symlink_metadata(&self.stage).map_err(io)?;
            if !meta.is_file() || meta.len() == 0 || value["bytes"] != meta.len() {
                return Err(io_error(&self.path, "incomplete output"));
            }
            fs::hard_link(&self.stage, &self.path).map_err(|e| {
                io(e).with_hint("Choose a fresh path on a filesystem supporting hard links.")
            })?;
            value["path"] = json!(self.path);
            Ok(value)
        });
        if let Err(e) = fs::remove_file(&self.stage)
            && e.kind() != io::ErrorKind::NotFound
        {
            eprintln!("[baku] remove {}: {e}", self.stage.display());
        }
        result
    }
}

pub(super) struct Log {
    path: PathBuf,
    line: String,
    existing: Option<(File, Metadata)>,
}

impl Log {
    pub fn prepare(
        ctx: &CommandContext<'_>,
        params: &Value,
        blend: Option<&Path>,
        png: Option<&Path>,
    ) -> Result<Option<Self>, CommandError> {
        let Some(log) = params["post"].get("log") else {
            return Ok(None);
        };
        let max_bytes = ctx.config.script_max_source_bytes;
        let root = params["root"]
            .as_str()
            .ok_or_else(|| invalid("requires script.run root"))?;
        let raw = log["path"]
            .as_str()
            .ok_or_else(|| invalid("expected a log path"))?;
        // resolve can canonicalise the final component of absolute paths.
        // Validate the supplied leaf as well as the root-confined result.
        let literal = Path::new(root).join(raw);
        let roots = Roots {
            root: Some(Roots::root_param(root).map_err(invalid)?),
            modules: vec![],
            max_bytes,
        };
        let resolved = roots.resolve("log", raw, true).map_err(invalid)?;
        let path = destination(&resolved, Some(root))?;
        check_scratch(&path, &ctx.state.scratch_dir)?;
        if literal != resolved && path_key(&destination(&literal, Some(root))?) != path_key(&path) {
            return Err(io_error(&literal, "log must not be a symlink"));
        }
        if raw.trim().is_empty() || raw.ends_with(['/', '\\']) {
            return Err(invalid("expected a log file path"));
        }
        let mut entry = log["entry"].clone();
        for (key, output) in [("blend", blend), ("png", png)] {
            if entry.get(key).is_some() {
                return Err(invalid(format!("entry.{key} is set by the step")));
            }
            if let Some(output) = output {
                separate(&path, output)?;
                entry[key] = json!(output);
            }
        }
        let line = format!("{entry}\n");
        let before = check(&path)?;
        if before
            .as_ref()
            .map_or(0, Metadata::len)
            .saturating_add(line.len() as u64)
            > max_bytes
        {
            return Err(io_error(
                &path,
                "log exceeds config.script_max_source_bytes",
            ));
        }
        let existing = if let Some(meta) = before {
            let mut opts = OpenOptions::new();
            opts.read(true).append(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::custom_flags(
                &mut opts,
                libc::O_NOFOLLOW | libc::O_NONBLOCK,
            );
            let file = opts.open(&path).map_err(|e| io_error(&path, e))?;
            same_log(&file, &meta, &path)?;
            let mut text = String::new();
            (&file)
                .take(meta.len() + 1)
                .read_to_string(&mut text)
                .map_err(|e| io_error(&path, e))?;
            if text.len() as u64 != meta.len()
                || !text.is_empty() && !text.ends_with('\n')
                || text
                    .lines()
                    .any(|line| !serde_json::from_str::<Value>(line).is_ok_and(|v| v.is_object()))
            {
                return Err(io_error(
                    &path,
                    "expected complete, newline-terminated JSONL objects",
                ));
            }
            Some((file, meta))
        } else {
            None
        };
        Ok(Some(Self {
            path,
            line,
            existing,
        }))
    }

    pub fn receipt(&self) -> Value {
        json!({"path":self.path,"bytes":self.line.len()})
    }

    pub fn append(self) -> Result<(), CommandError> {
        let Self {
            path,
            line,
            existing,
        } = self;
        let Some((mut file, before)) = existing else {
            let stage = unique(&path, "tmp")?;
            let out = Output { path, stage };
            return out
                .publish(|stage| {
                    File::create_new(stage)
                        .and_then(|mut file| file.write_all(line.as_bytes()))
                        .map_err(|e| io_error(stage, e))?;
                    Ok(json!({"bytes":line.len()}))
                })
                .map(|_| ());
        };
        // Never rewrite a ledger from the copy seen before a potentially long render.
        // Append to the original descriptor, only if it still names that unchanged file.
        file.try_lock().map_err(|e| io_error(&path, e))?;
        check(&path)?;
        same_log(&file, &before, &path)?;
        let n = file
            .write(line.as_bytes())
            .map_err(|e| io_error(&path, e))?;
        if n != line.len() {
            if file
                .metadata()
                .is_ok_and(|m| m.len() == before.len() + n as u64)
            {
                file.set_len(before.len())
                    .map_err(|e| io_error(&path, format!("partial log entry: {e}")))?;
            }
            return Err(io_error(
                &path,
                "short write appending log; check free space",
            ));
        }
        Ok(())
    }
}

fn same_log(file: &File, expected: &Metadata, path: &Path) -> Result<(), CommandError> {
    let actual = file.metadata().map_err(|e| io_error(path, e))?;
    #[cfg(unix)]
    let single = std::os::unix::fs::MetadataExt::nlink(&actual) == 1;
    #[cfg(windows)]
    let single = ba_supervisor::liveness::link_count(file).map_err(|e| io_error(path, e))? == 1;
    if !single {
        return Err(io_error(path, "log must not have other links"));
    }
    if !actual.is_file()
        || !ba_supervisor::liveness::locked_at(file, path)
        || actual.len() != expected.len()
        || actual.modified().ok() != expected.modified().ok()
    {
        return Err(io_error(path, "log changed during the run"));
    }
    Ok(())
}
