//! snapshot.* handlers: checkpoints in the session's scratch dir, undo and scene diff.
//!
//! Snapshots are plain .blend copies written with the direct C ABI
//! (ba_file_save/ba_file_open), so every snapshot is a complete scene that can
//! also be recovered after a daemon restart. Every datablock in the saved file is
//! hashed once (crate::blend_digest) and stored with the snapshot, so snapshot.diff
//! only has to hash the live scene.

use crate::blend_digest::{diff_id_digests, digest_blend_ids};
use crate::handlers::session::map_shim_err;
use crate::state::SnapshotMeta;
use crate::{CommandContext, HandlerRegistry, SessionState};
use ba_protocol::{CommandError, ErrorCode};
use blender_sys::BlenderEngine;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// Datablock kinds other than objects and materials that snapshot.diff reports, in order.
const OTHER_KINDS: [&str; 10] = [
    "scenes",
    "lights",
    "cameras",
    "meshes",
    "actions",
    "worlds",
    "collections",
    "armatures",
    "node_trees",
    "other",
];

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

fn now_epoch() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// RFC 3339 UTC timestamp without pulling in a date-time crate.
fn iso_utc(epoch: f64) -> String {
    let secs = epoch.floor() as i64;
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = sod / 3_600;
    let minute = (sod % 3_600) / 60;
    let second = sod % 60;
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        year, month, day, hour, minute, second
    )
}

/// Howard Hinnant's civil_from_days (days since 1970-01-01 -> Y/M/D).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    let year = year + i64::from(month <= 2);
    (year, month as u32, day as u32)
}

/// Filesystem-safe file stem: keeps ASCII alphanumerics, '.', '_', '-' and
/// collapses everything else into single underscores.
fn safe_filename(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut last_was_sep = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || ch == '.' || ch == '_' || ch == '-' {
            out.push(ch);
            last_was_sep = false;
        } else if !last_was_sep {
            out.push('_');
            last_was_sep = true;
        }
    }
    let trimmed = out.trim_matches(|c| c == '.' || c == '_');
    if trimmed.is_empty() {
        "snap".to_string()
    } else {
        trimmed.to_string()
    }
}

fn next_auto_name(state: &mut SessionState) -> String {
    loop {
        state.snapshot_seq += 1;
        let candidate = format!("snap-{:04}", state.snapshot_seq);
        if !state.snapshots.contains_key(&candidate) {
            return candidate;
        }
    }
}

fn snapshot_not_found(state: &SessionState, name: &str) -> CommandError {
    let available: Vec<&String> = state
        .snapshot_order
        .iter()
        .rev()
        .take(50)
        .filter(|n| state.snapshots.contains_key(*n))
        .collect();
    CommandError::new(
        ErrorCode::NotFound,
        format!("Snapshot '{}' not found", name),
    )
    .with_hint("Run session.info to see available snapshots, or snapshot.save to create one; snapshot.restore steps=-1 steps back one snapshot.")
    .with_details(json!({"name": name, "available": available}))
}

/// The params are valid but the session has no current snapshot to default to:
/// a state error, not a params error.
fn no_current_snapshot(state: &SessionState, message: &str) -> CommandError {
    CommandError::new(ErrorCode::InvalidState, message)
        .with_hint("Save a snapshot first with snapshot.save, or pass name.")
        .with_details(json!({
            "current_snapshot": Value::Null,
            "snapshots": state.snapshot_order,
        }))
}

fn require_snapshot<'a>(
    state: &'a SessionState,
    name: &str,
) -> Result<&'a SnapshotMeta, CommandError> {
    state
        .snapshots
        .get(name)
        .ok_or_else(|| snapshot_not_found(state, name))
}

fn object_count(ids: &BTreeMap<(String, String), u64>) -> usize {
    ids.keys().filter(|(code, _)| code == "OB").count()
}

fn find_previous(state: &SessionState, current: Option<&str>) -> Option<String> {
    if let Some(current) = current
        && let Some(meta) = state.snapshots.get(current)
        && let Some(parent) = meta.parent.as_deref()
        && state.snapshots.contains_key(parent)
    {
        return Some(parent.to_string());
    }
    let order = &state.snapshot_order;
    let start = current.and_then(|c| order.iter().position(|n| n == c));
    let candidates: Box<dyn Iterator<Item = &String>> = match start {
        Some(idx) => Box::new(order[..idx].iter().rev()),
        None => Box::new(order.iter().rev()),
    };
    for candidate in candidates {
        if Some(candidate.as_str()) != current && state.snapshots.contains_key(candidate) {
            return Some(candidate.clone());
        }
    }
    None
}

fn walk_back(state: &SessionState, steps: i64) -> Result<String, CommandError> {
    let steps = steps.max(1);
    let mut cursor = match state.current_snapshot.as_ref() {
        Some(current) => current.clone(),
        None => {
            let newest = state.snapshot_order.last().cloned().ok_or_else(|| {
                CommandError::new(ErrorCode::NotFound, "No previous snapshot to undo to")
                    .with_hint("Create a checkpoint with snapshot.save before making changes.")
            })?;
            if steps == 1 {
                return Ok(newest);
            }
            newest
        }
    };

    let remaining = if state.current_snapshot.is_some() {
        steps
    } else {
        steps - 1
    };
    for _ in 0..remaining {
        cursor = find_previous(state, Some(&cursor)).ok_or_else(|| {
            CommandError::new(ErrorCode::NotFound, "No previous snapshot to undo to")
                .with_hint("Create more checkpoints with snapshot.save.")
                .with_details(json!({"current_snapshot": state.current_snapshot, "steps": steps}))
        })?;
    }
    Ok(cursor)
}

// ---------------------------------------------------------------------------
// Core operations
// ---------------------------------------------------------------------------

pub fn save(
    engine: &BlenderEngine,
    state: &mut SessionState,
    params: &Value,
) -> Result<Value, CommandError> {
    let requested = params
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if params.get("name").and_then(Value::as_str).is_some() && requested.is_none() {
        return Err(CommandError::new(
            ErrorCode::ValidationError,
            "Snapshot name must not be empty",
        )
        .with_hint("Omit 'name' for an auto-generated snap-NNNN, or pass a non-empty name."));
    }
    let auto_named = requested.is_none();
    let name = match requested {
        Some(name) => name.to_string(),
        None => next_auto_name(state),
    };
    let note = params
        .get("note")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let path = state
        .scratch_dir
        .join(format!("{}.blend", safe_filename(&name)));
    if let Some((other, _)) = state
        .snapshots
        .iter()
        .find(|(other_name, meta)| *other_name != &name && meta.path == path)
    {
        return Err(CommandError::new(
            ErrorCode::ValidationError,
            format!(
                "Snapshot name '{}' maps to the same file as existing snapshot '{}'",
                name, other
            ),
        )
        .with_hint(
            "Choose a more distinct name (ASCII letters, digits, '.', '_' and '-' are kept).",
        )
        .with_details(json!({"name": name, "conflict": other, "path": path.to_string_lossy()})));
    }

    let parent = match state.snapshots.get(&name) {
        Some(existing) => existing.parent.clone(),
        None => state.current_snapshot.clone(),
    };

    let t0 = Instant::now();
    let bytes = engine.file_save_exact(&path).map_err(|e| {
        map_shim_err(e).with_hint(format!(
            "Snapshots are written to {}. Check free space and permissions there (the runtime folder's scratch dir; set BAKU_RUNTIME_DIR to move it).",
            state.scratch_dir.display()
        ))
    })?;
    let save_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let raw = std::fs::read(&path).map_err(|e| {
        CommandError::new(
            ErrorCode::BlenderError,
            format!("Could not read back snapshot '{}': {e}", path.display()),
        )
    })?;
    let id_digest = digest_blend_ids(&raw).map_err(|message| {
        CommandError::new(
            ErrorCode::BlenderError,
            format!("Could not digest snapshot '{}': {message}", path.display()),
        )
    })?;
    let objects = object_count(&id_digest);
    let created_at = now_epoch();

    state.snapshots.insert(
        name.clone(),
        SnapshotMeta {
            name: name.clone(),
            path: path.clone(),
            parent: parent.clone(),
            note: note.clone(),
            created_at,
            bytes,
            objects,
            id_digest,
            file_seq: state.files.next_seq(),
        },
    );
    // A snapshot replaced under its name may have been the oldest restore point for files.
    state.forget_files();
    if !state.snapshot_order.contains(&name) {
        state.snapshot_order.push(name.clone());
    }
    state.current_snapshot = Some(name.clone());

    if auto_named
        && let Some((_, suffix)) = name.rsplit_once('-')
        && let Ok(seq) = suffix.parse::<u64>()
    {
        state.snapshot_seq = state.snapshot_seq.max(seq);
    }

    Ok(json!({
        "name": name,
        "path": path.to_string_lossy(),
        "parent": parent,
        "note": if note.is_empty() { Value::Null } else { json!(note) },
        "created_at": iso_utc(created_at),
        "bytes": bytes,
        "object_count": objects,
        "elapsed_ms": (save_ms * 100.0).round() / 100.0,
    }))
}

fn restore_to(
    engine: &BlenderEngine,
    state: &mut SessionState,
    name: &str,
    file_cap: u64,
) -> Result<Value, CommandError> {
    let (path, exists, file_seq) = {
        let meta = require_snapshot(state, name)?;
        (meta.path.clone(), meta.path.is_file(), meta.file_seq)
    };
    if !exists {
        return Err(CommandError::new(
            ErrorCode::NotFound,
            format!("Snapshot file for '{}' is missing on disk", name),
        )
        .with_hint("Delete the stale entry and save a fresh snapshot.")
        .with_details(json!({"name": name, "path": path.to_string_lossy()})));
    }

    // The .blend the session has open, not the snapshot copy it opens to restore the scene.
    let prev_fp = engine.file_path();
    // The files Baku wrote since the snapshot: decided (and their current bytes kept, refusing
    // inside an atomic run when they cannot be) before anything changes; written back only once
    // the snapshot opened. New files stay: a restore is a scene undo, not a delete.
    let refuse = state.file_run.is_some();
    let plan = state.plan_files(file_seq, file_cap, false, refuse)?;

    let t0 = Instant::now();
    let objects = engine.file_open_copy(&path).map_err(|e| {
        map_shim_err(e).with_hint("The snapshot .blend may be corrupt; save a fresh checkpoint.")
    })?;
    let restore_ms = t0.elapsed().as_secs_f64() * 1000.0;
    // The snapshot reports the file it was taken in; bpy.data.filepath stays the session's own
    // file (empty when it has none).
    let _ = engine.file_set_filepath((!prev_fp.is_empty()).then_some(prev_fp.as_str()));

    state.current_snapshot = Some(name.to_string());
    state.dirty = false;
    let files = state.apply_files(plan);
    let changed = files.changed_paths();
    crate::file_rollback::reload_images(&changed);
    crate::file_rollback::rebase_inputs(&mut state.inputs, &changed);

    let mut out = json!({
        "name": name,
        "object_count": objects,
        "elapsed_ms": (restore_ms * 100.0).round() / 100.0,
    });
    if !files.is_empty() {
        out["files"] = files.to_json();
    }
    Ok(out)
}

pub fn restore(
    engine: &BlenderEngine,
    state: &mut SessionState,
    params: &Value,
    file_cap: u64,
) -> Result<Value, CommandError> {
    let name_param = params
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let steps = params.get("steps").and_then(Value::as_i64);
    if name_param.is_some() && steps.is_some() {
        return Err(CommandError::new(
            ErrorCode::ValidationError,
            "Pass either 'name' or 'steps', not both",
        )
        .with_hint("name restores that snapshot; steps=-1 steps back one snapshot."));
    }

    let target = if let Some(raw) = name_param {
        if !state.snapshots.contains_key(raw) {
            return Err(snapshot_not_found(state, raw));
        }
        raw.to_string()
    } else if let Some(steps) = steps {
        walk_back(state, -steps)?
    } else {
        state.current_snapshot.clone().ok_or_else(|| {
            no_current_snapshot(
                state,
                "No 'name' or 'steps' given and there is no current snapshot to restore",
            )
        })?
    };

    restore_to(engine, state, &target, file_cap)
}

/// Rows session.info reports: every snapshot in creation order.
pub(crate) fn snapshot_rows(state: &SessionState) -> Vec<Value> {
    let mut seen = BTreeSet::new();
    let mut rows = Vec::new();
    let push = |name: &String, rows: &mut Vec<Value>| {
        let Some(meta) = state.snapshots.get(name) else {
            return;
        };
        rows.push(json!({
            "name": meta.name,
            "note": if meta.note.is_empty() { Value::Null } else { json!(meta.note) },
            "created_at": iso_utc(meta.created_at),
            "bytes": meta.bytes,
            "object_count": meta.objects,
            "current": state.current_snapshot.as_deref() == Some(name.as_str()),
        }));
    };
    for name in &state.snapshot_order {
        if seen.insert(name.clone()) {
            push(name, &mut rows);
        }
    }
    for name in state.snapshots.keys() {
        if seen.insert(name.clone()) {
            push(name, &mut rows);
        }
    }
    rows
}

/// Added, removed and changed names of one datablock kind.
fn change_block(names: Option<&crate::blend_digest::IdDigestCategory>) -> Value {
    match names {
        Some(category) => {
            let mut added = category.added.clone();
            let mut removed = category.removed.clone();
            let mut changed = category.changed.clone();
            added.sort();
            removed.sort();
            changed.sort();
            json!({
                "added": added.len(),
                "removed": removed.len(),
                "changed": changed.len(),
                "added_names": added,
                "removed_names": removed,
                "changed_names": changed,
            })
        }
        None => json!({
            "added": 0,
            "removed": 0,
            "changed": 0,
        }),
    }
}

fn name_list(names: Option<&crate::blend_digest::IdDigestCategory>) -> Value {
    let mut list = names
        .map(|category| category.changed.clone())
        .unwrap_or_default();
    list.sort();
    json!(list)
}

fn added_list(names: Option<&crate::blend_digest::IdDigestCategory>) -> Value {
    let mut list = names.map(|c| c.added.clone()).unwrap_or_default();
    list.sort();
    json!(list)
}

fn removed_list(names: Option<&crate::blend_digest::IdDigestCategory>) -> Value {
    let mut list = names.map(|c| c.removed.clone()).unwrap_or_default();
    list.sort();
    json!(list)
}

/// Hash the live scene through one temporary uncompressed save, then remove it.
fn capture_ids(
    engine: &BlenderEngine,
    state: &SessionState,
) -> Result<BTreeMap<(String, String), u64>, CommandError> {
    let path = state.scratch_dir.join("snapshot-diff.blend");
    let saved = engine.file_save_exact(&path).and_then(|_| {
        std::fs::read(&path).map_err(|e| blender_sys::ShimError {
            code: blender_sys::BA_ERR_INVALID_STATE,
            message: format!("Could not read back {}: {e}", path.display()),
        })
    });
    let _ = std::fs::remove_file(&path);
    let raw = saved.map_err(map_shim_err)?;
    digest_blend_ids(&raw).map_err(|message| {
        CommandError::new(
            ErrorCode::InternalError,
            format!("Could not digest the live scene: {message}"),
        )
    })
}

pub fn diff(
    engine: &BlenderEngine,
    state: &SessionState,
    params: &Value,
) -> Result<Value, CommandError> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| state.current_snapshot.clone())
        .ok_or_else(|| {
            no_current_snapshot(
                state,
                "No snapshot specified and there is no current snapshot to diff against",
            )
        })?;
    let meta = require_snapshot(state, &name)?;
    let after = capture_ids(engine, state)?;
    let diff = diff_id_digests(&meta.id_digest, &after);

    let unchanged = meta
        .id_digest
        .iter()
        .filter(|(key, hash)| after.get(*key) == Some(*hash))
        .count();
    let objects = diff.category("objects");
    let materials = diff.category("materials");
    let mut datablocks = Map::new();
    for kind in OTHER_KINDS {
        datablocks.insert(kind.to_string(), change_block(diff.category(kind)));
    }
    let count = |value: &Value, key: &str| value.get(key).and_then(Value::as_u64).unwrap_or(0);
    let objects_json = json!({
        "added": added_list(objects),
        "removed": removed_list(objects),
        "changed": name_list(objects),
    });
    let materials_json = json!({
        "added": added_list(materials),
        "removed": removed_list(materials),
        "changed": name_list(materials),
    });
    let added = objects_json["added"].as_array().map_or(0, Vec::len)
        + materials_json["added"].as_array().map_or(0, Vec::len)
        + OTHER_KINDS
            .iter()
            .map(|kind| count(&datablocks[*kind], "added") as usize)
            .sum::<usize>();
    let removed = objects_json["removed"].as_array().map_or(0, Vec::len)
        + materials_json["removed"].as_array().map_or(0, Vec::len)
        + OTHER_KINDS
            .iter()
            .map(|kind| count(&datablocks[*kind], "removed") as usize)
            .sum::<usize>();
    let changed = objects_json["changed"].as_array().map_or(0, Vec::len)
        + materials_json["changed"].as_array().map_or(0, Vec::len)
        + OTHER_KINDS
            .iter()
            .map(|kind| count(&datablocks[*kind], "changed") as usize)
            .sum::<usize>();

    Ok(json!({
        "snapshot": name,
        "objects": objects_json,
        "materials": materials_json,
        "datablocks": Value::Object(datablocks),
        "unchanged": unchanged,
        "summary": {
            "added": added,
            "removed": removed,
            "changed": changed,
            "unchanged": unchanged,
        },
    }))
}

// ---------------------------------------------------------------------------
// Command handlers
// ---------------------------------------------------------------------------

fn handle_save(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    save(ctx.engine, ctx.state, params)
}

fn handle_restore(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    restore(
        ctx.engine,
        ctx.state,
        params,
        ctx.config.file_rollback_max_bytes,
    )
}

fn handle_diff(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    diff(ctx.engine, ctx.state, params)
}

pub fn register(reg: &mut HandlerRegistry) {
    // Handler names are independent of the CommandSpec registry owned by ba-spec;
    // dispatch validates params against those specs.
    reg.register("snapshot.save", handle_save);
    reg.register("snapshot.restore", handle_restore);
    reg.register("snapshot.diff", handle_diff);
}
