//! Scene inspection, deep object introspection, and pure-Rust health validation.
//!
//! `scene.inspect` has two data paths:
//! - overview (no object-selecting parameter): the structural digest of the file, from one
//!   `scene_overview` shim walk plus the scene's own render, output, marker and shot facts.
//!   Objects are grouped (counts, the collection tree, the parent forest) instead of listed
//!   one row each, so a thousand-object scene still reads as a structure.
//! - rows (`detail`, a filter or `include_bounds`): one summary row per object from the
//!   `scene_full` shim walk. All filtering, rounding, bbox math and shaping is Rust.
//!
//! `scene.validate` rules are 100% Rust. It reads `ba_scene_inspect_json` for objects and
//! the shared health facts (drivers, images, lights, mesh counts, samples).
#![allow(dead_code)]

use crate::{CommandContext, HandlerRegistry};
use ba_protocol::{CommandError, ErrorCode};
use blender_sys::BlenderEngine;
use serde_json::{Map, Value, json};

use super::health::health_facts;
use super::session::map_shim_err;

// ---------------------------------------------------------------------------
// Shared helpers (also used by the objects and mesh handler modules)
// ---------------------------------------------------------------------------

/// Convert a `blender_sys::ShimError` into a protocol `CommandError`.
pub(crate) fn shim_err(e: blender_sys::ShimError) -> CommandError {
    map_shim_err(e)
}

pub(crate) fn rna_key(name: &str) -> String {
    let escaped = name.replace('\\', "\\\\").replace('"', "\\\"");
    format!("objects[\"{escaped}\"]")
}

/// Read an RNA path, returning `None` when the path resolves to nothing or is invalid.
pub(crate) fn rna_opt(engine: &BlenderEngine, path: &str) -> Option<Value> {
    engine
        .rna_get_json(path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
}

fn rna_of(engine: &BlenderEngine, path: &str) -> Result<Value, CommandError> {
    match rna_opt(engine, path) {
        Some(v) => Ok(v),
        None => Err(CommandError::new(
            ErrorCode::BlenderError,
            format!("Blender RNA path did not resolve: {path}"),
        )
        .with_hint("The datablock may have been deleted or renamed; re-run `scene.inspect`.")),
    }
}

/// Round to five decimals, matching the daemon's stable JSON shape.
pub(crate) fn r5(x: f64) -> f64 {
    if !x.is_finite() {
        return 0.0;
    }
    let r = (x * 100_000.0).round() / 100_000.0;
    if r == 0.0 { 0.0 } else { r }
}

pub(crate) fn round_vec3(v: impl IntoIterator<Item = f64>) -> Value {
    Value::Array(v.into_iter().map(|x| json!(r5(x))).collect())
}

/// Recursively round floating-point JSON values to the daemon's five-decimal shape.
pub(crate) fn round_json_value(value: &mut Value) {
    match value {
        Value::Number(number) => {
            if number.is_f64()
                && let Some(f) = number.as_f64()
            {
                *value = if f.is_finite() {
                    json!(r5(f))
                } else {
                    Value::Null
                };
            }
        }
        Value::Array(items) => {
            for item in items {
                round_json_value(item);
            }
        }
        Value::Object(map) => {
            for item in map.values_mut() {
                round_json_value(item);
            }
        }
        _ => {}
    }
}

pub(crate) fn as_vec3(v: &Value) -> Option<[f64; 3]> {
    let arr = v.as_array()?;
    if arr.len() != 3 {
        return None;
    }
    Some([arr[0].as_f64()?, arr[1].as_f64()?, arr[2].as_f64()?])
}

/// Read `objects["Name"].<prop>` as a 3-vector.
pub(crate) fn object_vec3(
    engine: &BlenderEngine,
    name: &str,
    prop: &str,
) -> Result<[f64; 3], CommandError> {
    let value = rna_of(engine, &format!("{}.{}", rna_key(name), prop))?;
    as_vec3(&value).ok_or_else(|| {
        CommandError::new(
            ErrorCode::BlenderError,
            format!("Blender returned a non-vector value for {name}.{prop}"),
        )
    })
}

/// Read an object's world matrix (row-major 4x4).
pub(crate) fn object_world_matrix(
    engine: &BlenderEngine,
    name: &str,
) -> Result<[[f64; 4]; 4], CommandError> {
    let value = rna_of(engine, &format!("{}.matrix_world", rna_key(name)))?;
    matrix_from_flat(&value).ok_or_else(|| {
        CommandError::new(
            ErrorCode::BlenderError,
            format!("Blender returned an invalid world matrix for '{name}'"),
        )
    })
}

/// The object followed by its parents, nearest first.
pub(crate) fn object_and_ancestors(engine: &BlenderEngine, name: &str) -> Vec<String> {
    let mut chain = vec![name.to_string()];
    while chain.len() <= 1024 {
        let last = &chain[chain.len() - 1];
        match rna_opt(engine, &format!("{}.parent", rna_key(last)))
            .and_then(|v| v.as_str().map(str::to_string))
        {
            Some(parent) if !chain.contains(&parent) => chain.push(parent),
            _ => break,
        }
    }
    chain
}

/// Run `f` on an evaluated depsgraph in which `names` are enabled in viewports. The
/// depsgraph skips objects with hide_viewport, so their evaluated state (matrix_world,
/// constraints) would be stale; the flags are restored afterwards (objects `f` deleted are
/// skipped).
pub(crate) fn with_viewport_enabled<T>(
    engine: &BlenderEngine,
    names: &[String],
    f: impl FnOnce() -> Result<T, CommandError>,
) -> Result<T, CommandError> {
    let mut hidden: Vec<&str> = Vec::new();
    for name in names {
        let path = format!("{}.hide_viewport", rna_key(name));
        if !hidden.contains(&name.as_str()) && rna_opt(engine, &path) == Some(Value::Bool(true)) {
            engine.rna_set_bool(&path, false).map_err(shim_err)?;
            hidden.push(name);
        }
    }
    let result = if hidden.is_empty() {
        f()
    } else {
        engine
            .depsgraph_update()
            .map_err(shim_err)
            .and_then(|_| f())
    };
    for name in hidden {
        if object_type(engine, name).is_some() {
            engine
                .rna_set_bool(&format!("{}.hide_viewport", rna_key(name)), true)
                .map_err(shim_err)?;
        }
    }
    result
}

/// Read an object's matrix_parent_inverse (row-major 4x4).
pub(crate) fn object_parent_inverse(
    engine: &BlenderEngine,
    name: &str,
) -> Result<[[f64; 4]; 4], CommandError> {
    let value = rna_of(engine, &format!("{}.matrix_parent_inverse", rna_key(name)))?;
    matrix_from_flat(&value).ok_or_else(|| {
        CommandError::new(
            ErrorCode::BlenderError,
            format!("Blender returned an invalid parent inverse matrix for '{name}'"),
        )
    })
}

pub(crate) fn matrix_from_flat(value: &Value) -> Option<[[f64; 4]; 4]> {
    let flat: Vec<f64> = value.as_array()?.iter().filter_map(Value::as_f64).collect();
    if flat.len() != 16 {
        return None;
    }
    let mut m = [[0.0f64; 4]; 4];
    for r in 0..4 {
        for c in 0..4 {
            m[r][c] = flat[c * 4 + r];
        }
    }
    Some(m)
}

/// Return the object type (`MESH`, `EMPTY`, ...) or `None` when it does not exist.
pub(crate) fn object_type(engine: &BlenderEngine, name: &str) -> Option<String> {
    rna_opt(engine, &format!("{}.type", rna_key(name))).and_then(|v| v.as_str().map(str::to_string))
}

#[derive(Debug, Clone)]
pub(crate) struct SceneObject {
    pub name: String,
    pub ty: String,
}

/// Snapshot of the objects in the active scene, from `ba_scene_inspect_json`.
#[derive(Debug, Clone)]
pub(crate) struct SceneView {
    pub camera: Option<String>,
    pub objects: Vec<SceneObject>,
}

impl SceneView {
    pub(crate) fn get(&self, name: &str) -> Option<&SceneObject> {
        self.objects.iter().find(|o| o.name == name)
    }

    pub(crate) fn of_type(&self, ty: &str) -> Vec<&SceneObject> {
        self.objects.iter().filter(|o| o.ty == ty).collect()
    }
}

pub(crate) fn scene_view(engine: &BlenderEngine) -> Result<SceneView, CommandError> {
    let raw = engine.scene_inspect_json().map_err(shim_err)?;
    let parsed: Value = serde_json::from_str(&raw).map_err(|e| {
        CommandError::new(
            ErrorCode::InternalError,
            format!("scene.inspect returned invalid JSON: {e}"),
        )
    })?;
    let camera = parsed
        .get("camera")
        .and_then(Value::as_str)
        .map(str::to_string);
    let mut objects = Vec::new();
    if let Some(list) = parsed.get("objects").and_then(Value::as_array) {
        for item in list {
            objects.push(SceneObject {
                name: item
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                ty: item
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            });
        }
    }
    Ok(SceneView { camera, objects })
}

/// Names of the objects currently in the file (bounded for error details).
pub(crate) fn available_objects(engine: &BlenderEngine) -> Vec<String> {
    let mut out: Vec<String> = engine
        .scene_inspect_json()
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|v| v.get("objects").and_then(Value::as_array).cloned())
        .map(|rows| {
            rows.iter()
                .filter_map(|o| o.get("name").and_then(Value::as_str).map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    out.truncate(50);
    out
}

/// Look up an object by name, producing an agent-friendly NOT_FOUND error.
pub(crate) fn require_object(engine: &BlenderEngine, name: &str) -> Result<String, CommandError> {
    match object_type(engine, name) {
        Some(t) => Ok(t),
        None => Err(
            CommandError::new(ErrorCode::NotFound, format!("Object '{name}' not found"))
                .with_hint("Run `scene.inspect` to list object names.")
                .with_details(json!({"object": name, "available": available_objects(engine)})),
        ),
    }
}

/// Full 4x4 inverse (Gauss-Jordan), used for `matrix_parent_inverse` compensation.
pub(crate) fn invert4(m: [[f64; 4]; 4]) -> Option<[[f64; 4]; 4]> {
    let mut a = [[0.0f64; 8]; 4];
    for r in 0..4 {
        for c in 0..4 {
            a[r][c] = m[r][c];
        }
        a[r][4 + r] = 1.0;
    }
    for col in 0..4 {
        let mut pivot = col;
        for r in col + 1..4 {
            if a[r][col].abs() > a[pivot][col].abs() {
                pivot = r;
            }
        }
        if a[pivot][col].abs() < 1e-12 {
            return None;
        }
        a.swap(col, pivot);
        let d = a[col][col];
        for cell in &mut a[col] {
            *cell /= d;
        }
        let pivot_row = a[col];
        for (r, row) in a.iter_mut().enumerate() {
            if r == col {
                continue;
            }
            let f = row[col];
            for (cell, &p) in row.iter_mut().zip(pivot_row.iter()) {
                *cell -= f * p;
            }
        }
    }
    let mut out = [[0.0f64; 4]; 4];
    for r in 0..4 {
        for c in 0..4 {
            out[r][c] = a[r][4 + c];
        }
    }
    Some(out)
}

/// Flatten a row-major matrix into Blender's column-major RNA float array.
pub(crate) fn matrix_to_rna(m: [[f64; 4]; 4]) -> Vec<f32> {
    let mut v = vec![0.0f32; 16];
    for r in 0..4 {
        for c in 0..4 {
            v[c * 4 + r] = m[r][c] as f32;
        }
    }
    v
}

pub(crate) fn mat4_mul(a: [[f64; 4]; 4], b: [[f64; 4]; 4]) -> [[f64; 4]; 4] {
    let mut out = [[0.0f64; 4]; 4];
    for r in 0..4 {
        for c in 0..4 {
            let mut s = 0.0;
            for k in 0..4 {
                s += a[r][k] * b[k][c];
            }
            out[r][c] = s;
        }
    }
    out
}

pub(crate) fn identity4() -> [[f64; 4]; 4] {
    let mut m = [[0.0f64; 4]; 4];
    for (i, row) in m.iter_mut().enumerate() {
        row[i] = 1.0;
    }
    m
}

/// Set `matrix_parent_inverse` on an object.
pub(crate) fn set_parent_inverse(
    engine: &BlenderEngine,
    name: &str,
    matrix: [[f64; 4]; 4],
) -> Result<(), CommandError> {
    engine
        .rna_set_f32_array(
            &format!("{}.matrix_parent_inverse", rna_key(name)),
            &matrix_to_rna(matrix),
        )
        .map_err(shim_err)
}

/// Compact per-object summary returned by mutating object commands.
///
pub(crate) fn object_summary(engine: &BlenderEngine, name: &str) -> Result<Value, CommandError> {
    summary_from_detail(engine, name, object_detail(engine, json!({"name": name}))?)
}

/// `object_summary` from the original object, leaving the depsgraph evaluation pending; the
/// same as `object_summary` for an object without animation, drivers or constraints.
pub(crate) fn object_summary_unevaluated(
    engine: &BlenderEngine,
    state: &mut crate::SessionState,
    name: &str,
) -> Result<Value, CommandError> {
    let detail = object_detail(engine, json!({"name": name, "evaluate": false}))?;
    crate::eval::mark_if_deferred(state, &detail, crate::eval::Pending::Tagged);
    summary_from_detail(engine, name, detail)
}

fn object_detail(engine: &BlenderEngine, payload: Value) -> Result<Value, CommandError> {
    let raw = engine
        .inspect_op_json("object_detail", &payload.to_string())
        .map_err(shim_err)?;
    serde_json::from_str(&raw).map_err(|e| {
        CommandError::new(
            ErrorCode::InternalError,
            format!("Invalid object_detail JSON: {e}"),
        )
    })
}

fn summary_from_detail(
    engine: &BlenderEngine,
    name: &str,
    detail: Value,
) -> Result<Value, CommandError> {
    let tr = detail.get("transform").cloned().unwrap_or(json!({}));
    let loc = tr
        .get("location")
        .cloned()
        .unwrap_or(json!([0.0, 0.0, 0.0]));
    let rot = tr
        .get("rotation_euler")
        .cloned()
        .unwrap_or(json!([0.0, 0.0, 0.0]));
    let sc = tr.get("scale").cloned().unwrap_or(json!([1.0, 1.0, 1.0]));
    let mut out = json!({
        "name": detail.get("name").cloned().unwrap_or(json!(name)),
        "type": detail.get("type").cloned().unwrap_or(json!("EMPTY")),
        "location": loc,
        "rotation_euler": rot,
        "scale": sc,
        "rotation_mode": rna_opt(engine, &format!("{}.rotation_mode", rna_key(name))).unwrap_or(json!("XYZ")),
        "parent": detail.get("parent").cloned().unwrap_or(Value::Null),
        "hide_viewport": detail.get("hide_viewport").cloned().unwrap_or(json!(false)),
        "hide_render": detail.get("hide_render").cloned().unwrap_or(json!(false)),
        "materials": detail.get("materials").cloned().unwrap_or(json!([])),
        "custom_props": detail.get("custom_props").cloned().unwrap_or(json!({})),
        "collections": detail.get("collections").cloned().unwrap_or(json!(["Scene Collection"])),
        "collection": detail
            .get("collections")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .cloned()
            .unwrap_or(json!("Scene Collection")),
        "data": rna_opt(engine, &format!("{}.data", rna_key(name))).unwrap_or(Value::Null),
    });
    if let Some(m) = detail.get("mesh").and_then(Value::as_object) {
        out["vertices"] = m.get("vertices").cloned().unwrap_or(json!(0));
        out["edges"] = m.get("edges").cloned().unwrap_or(json!(0));
        out["polygons"] = m.get("polygons").cloned().unwrap_or(json!(0));
        out["smooth"] = m.get("smooth").cloned().unwrap_or(json!(false));
    }
    Ok(out)
}

pub(crate) fn shape_object_summary(mut row: Value, primitive: Option<&str>) -> Value {
    if let Some(obj) = row.as_object_mut() {
        for key in ["location", "rotation_euler", "scale"] {
            if let Some(v) = obj.get(key).and_then(as_vec3) {
                obj.insert(key.to_string(), round_vec3(v));
            }
        }
        if let Some(rot) = obj.get("rotation_euler").and_then(as_vec3) {
            obj.insert(
                "rotation_degrees".to_string(),
                round_vec3(rot.iter().map(|v| v.to_degrees())),
            );
        }
        if let Some(props) = obj.get_mut("custom_props") {
            round_json_value(props);
        }
        if let Some(collections) = obj.get("collections").and_then(Value::as_array) {
            let first = collections
                .first()
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            obj.insert("collection".to_string(), Value::String(first));
        }
        if let Some(p) = primitive {
            obj.insert("primitive".to_string(), Value::String(p.to_string()));
        }
    }
    row
}

/// Shared Python prelude: imports and data-extraction helpers (no command logic).
fn scene_samples(engine: &BlenderEngine, engine_id: &str) -> Option<i64> {
    let path = if engine_id == "CYCLES" {
        "scene.cycles.samples"
    } else {
        "scene.eevee.taa_render_samples"
    };
    rna_opt(engine, path).and_then(|v| v.as_i64())
}

fn filter_object_rows(rows: &mut Vec<Value>, params: &Value) {
    let type_filter: Option<Vec<String>> = match params.get("type_filter") {
        Some(Value::String(s)) => Some(vec![s.to_uppercase()]),
        Some(Value::Array(items)) => Some(
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_uppercase)
                .collect(),
        ),
        _ => None,
    };
    let prefix = params.get("name_prefix").and_then(Value::as_str);
    if let Some(types) = type_filter {
        rows.retain(|row| {
            row.get("type")
                .and_then(Value::as_str)
                .map(|t| types.iter().any(|wanted| wanted == &t.to_uppercase()))
                .unwrap_or(false)
        });
    }
    if let Some(prefix) = prefix {
        rows.retain(|row| {
            row.get("name")
                .and_then(Value::as_str)
                .map(|n| n.starts_with(prefix))
                .unwrap_or(false)
        });
    }
    if let Some(limit) = params.get("limit").and_then(Value::as_i64) {
        let limit = limit.max(0) as usize;
        rows.truncate(limit);
    }
}

// ---------------------------------------------------------------------------
// scene.inspect
// ---------------------------------------------------------------------------

/// Rich gather: scene-level facts plus one summary row per scene object.
///
pub(crate) fn gather_scene_full(engine: &BlenderEngine) -> Result<Value, CommandError> {
    let raw = engine
        .inspect_op_json("scene_full", &json!({"include_bounds": false}).to_string())
        .map_err(shim_err)?;
    serde_json::from_str(&raw).map_err(|e| {
        CommandError::new(
            ErrorCode::InternalError,
            format!("Invalid scene_full JSON: {e}"),
        )
    })
}

fn gather_scene_bounds(engine: &BlenderEngine, names: &[String]) -> Result<Value, CommandError> {
    let raw = engine
        .inspect_op_json("scene_full", &json!({"include_bounds": true}).to_string())
        .map_err(shim_err)?;
    let full: Value = serde_json::from_str(&raw).map_err(|e| {
        CommandError::new(
            ErrorCode::InternalError,
            format!("Invalid scene_full bounds JSON: {e}"),
        )
    })?;
    let mut map = Map::new();
    if let Some(objs) = full.get("objects").and_then(Value::as_array) {
        for o in objs {
            if let Some(n) = o.get("name").and_then(Value::as_str)
                && (names.is_empty() || names.iter().any(|x| x == n))
                && let Some(bb) = o.get("world_bbox")
            {
                map.insert(n.to_string(), bb.clone());
            }
        }
    }
    Ok(Value::Object(map))
}

fn attach_bounds(engine: &BlenderEngine, rows: &mut [Value]) -> Result<(), CommandError> {
    let names: Vec<String> = rows
        .iter()
        .filter_map(|row| row.get("name").and_then(Value::as_str).map(str::to_string))
        .collect();
    if names.is_empty() {
        return Ok(());
    }
    let bounds = gather_scene_bounds(engine, &names)?;
    for row in rows.iter_mut() {
        let Some(obj) = row.as_object_mut() else {
            continue;
        };
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if let Some(b) = bounds.get(&name) {
            let mut b = b.clone();
            round_json_value(&mut b);
            obj.insert("world_bbox".into(), b);
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// scene.inspect overview
// ---------------------------------------------------------------------------

/// The shim's one-pass structural walk of the file (counts, collections, parents, armatures,
/// actions, cameras, lights, materials, custom properties, anchors, libraries).
fn gather_scene_overview(engine: &BlenderEngine) -> Result<Value, CommandError> {
    let raw = engine
        .inspect_op_json("scene_overview", "{}")
        .map_err(shim_err)?;
    serde_json::from_str(&raw).map_err(|e| {
        CommandError::new(
            ErrorCode::InternalError,
            format!("Invalid scene_overview JSON: {e}"),
        )
    })
}

/// Nest the shim's breadth-first collection list (each node with its parent).
fn collection_tree(flat: Vec<Value>) -> Vec<Value> {
    let mut nodes: Vec<(Option<String>, Value)> = Vec::with_capacity(flat.len());
    for mut node in flat {
        let parent = node
            .get("parent")
            .and_then(Value::as_str)
            .map(str::to_string);
        if let Some(map) = node.as_object_mut() {
            map.remove("parent");
            if map.get("objects").and_then(Value::as_i64) == Some(0) {
                map.remove("objects");
            }
            if map
                .get("names")
                .and_then(Value::as_object)
                .is_some_and(Map::is_empty)
            {
                map.remove("names");
            }
        }
        nodes.push((parent, node));
    }
    // Deepest first, so a node already carries its own children when it is attached.
    let mut roots: Vec<Value> = Vec::new();
    while let Some((parent, node)) = nodes.pop() {
        match parent {
            None => roots.push(node),
            Some(parent) => match nodes.iter_mut().find(|(_, n)| n["name"] == parent.as_str()) {
                Some((_, holder)) => holder
                    .as_object_mut()
                    .expect("collection node")
                    .entry("children")
                    .or_insert_with(|| json!([]))
                    .as_array_mut()
                    .expect("children array")
                    .insert(0, node),
                // A parent the walk did not reach: keep the node rather than drop it.
                None => roots.push(node),
            },
        }
    }
    roots.reverse();
    roots
}

/// An anchor as the overview reports it: its name with the value and type of its "anchor"
/// property, without the UI-only metadata a control panel needs.
fn shape_anchors(anchors: &mut Value) {
    let Some(items) = anchors.as_array_mut() else {
        return;
    };
    for item in items.iter_mut() {
        let Some(entry) = item.as_object_mut() else {
            continue;
        };
        let Some(anchor) = entry.remove("anchor") else {
            continue;
        };
        if let Some(value) = anchor.get("value") {
            entry.insert("value".into(), value.clone());
        }
        if let Some(kind) = anchor.get("type") {
            entry.insert("type".into(), kind.clone());
        }
    }
}

/// An object whose only custom property is its "anchor" is an anchor and is listed once,
/// under `anchors`; one that carries more keeps its whole control panel in `custom_props`.
fn drop_anchor_only_controls(controls: &mut Value) {
    let Some(items) = controls.as_array_mut() else {
        return;
    };
    items.retain(|entry| {
        entry
            .get("props")
            .and_then(Value::as_object)
            .is_none_or(|props| props.keys().any(|key| key != "anchor"))
    });
}

/// The overview's grouped sections: the shim's structural walk, shaped and without its empty
/// classes, plus the scene's output settings, markers and shots.
fn overview_sections(
    engine: &BlenderEngine,
    scene: &mut Map<String, Value>,
    objects: &[Value],
    compact: bool,
) -> Result<(), CommandError> {
    let frame_start = scene
        .get("frame_start")
        .and_then(Value::as_i64)
        .unwrap_or(1);
    let frame_end = scene
        .get("frame_end")
        .and_then(Value::as_i64)
        .unwrap_or(250);
    let mut raw = gather_scene_overview(engine)?;
    let mut out = Map::new();
    if let Some(map) = raw.as_object_mut() {
        // Both shim walks use Main order. Join by object name (not data name) without
        // evaluating the graph or reading RNA once per light.
        for (key, kind) in [("cameras", "CAMERA"), ("lights", "LIGHT")] {
            if let Some(items) = map.get_mut(key).and_then(Value::as_array_mut) {
                let mut rows = objects.iter().filter(|row| row["type"] == kind);
                for item in items {
                    if let Some(row) = rows.find(|row| row["name"] == item["name"]) {
                        for field in ["location", "rotation_euler"] {
                            if let Some(v) = as_vec3(&row[field]) {
                                item[field] = round_vec3(v);
                            }
                        }
                        item["parent"] = row["parent"].clone();
                    }
                }
            }
        }
        if let Some(anchors) = map.get_mut("anchors") {
            shape_anchors(anchors);
        }
        let mut controls = map
            .remove("custom_props")
            .unwrap_or_else(|| Value::Array(Vec::new()));
        drop_anchor_only_controls(&mut controls);
        for (key, value) in std::mem::take(map) {
            let empty = match &value {
                Value::Array(items) => items.is_empty(),
                Value::Object(fields) => fields.is_empty(),
                _ => false,
            };
            if !empty {
                out.insert(key, value);
            }
        }
        if controls.as_array().is_some_and(|items| !items.is_empty()) {
            out.insert("custom_props".into(), controls);
        }
    }
    let mut output = Map::new();
    if let Some(path) = rna_opt(engine, "scene.render.filepath").filter(|v| v.as_str() != Some(""))
    {
        output.insert("path".into(), path);
    }
    if let Some(format) = rna_opt(engine, "scene.render.image_settings.file_format") {
        output.insert("format".into(), format);
    }
    if rna_opt(engine, "scene.render.film_transparent")
        .as_ref()
        .and_then(Value::as_bool)
        == Some(true)
    {
        output.insert("film_transparent".into(), json!(true));
    }
    if !output.is_empty() {
        out.insert("output".into(), Value::Object(output));
    }
    // Only a non-integer frame rate needs its base (fps 24000 with base 1001 is 23.976).
    if let Some(base) = rna_opt(engine, "scene.render.fps_base")
        .as_ref()
        .and_then(Value::as_f64)
        && (base - 1.0).abs() > 1e-6
    {
        out.insert("fps_base".into(), json!(r5(base)));
    }
    let markers = crate::shots::read_markers(engine);
    if !markers.is_empty() {
        out.insert(
            "markers".into(),
            json!(
                markers
                    .iter()
                    .map(crate::shots::Marker::to_json)
                    .collect::<Vec<_>>()
            ),
        );
    }
    let (shots, _) = crate::shots::scene_shots(engine, frame_start as i32, frame_end as i32);
    if !shots.is_empty() {
        out.insert(
            "shots".into(),
            json!(
                shots
                    .iter()
                    .map(crate::shots::Shot::to_json)
                    .collect::<Vec<_>>()
            ),
        );
    }
    for entry in out
        .get_mut("custom_props")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        if let Some(props) = entry.get_mut("props") {
            shape_control_props(props);
        }
    }
    for control in out
        .get_mut("armatures")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
        .filter_map(|arm| arm.get_mut("controls"))
        .filter_map(Value::as_array_mut)
        .flatten()
    {
        if let Some(props) = control.get_mut("props") {
            shape_control_props(props);
        }
    }
    let mut sections = Value::Object(out);
    round_json_value(&mut sections);
    drop_unset_deep(&mut sections);
    let Value::Object(out) = sections else {
        unreachable!("sections stay an object")
    };
    scene.extend(out);
    if compact {
        // Budget the flat walk: even one root can contain the entire file.
        crate::compact::bound_overview(scene);
    }
    if let Some(Value::Array(flat)) = scene.remove("collections") {
        scene.insert("collections".into(), Value::Array(collection_tree(flat)));
    }
    Ok(())
}

/// Bounds this far out are Blender's "no limit" sentinels, not a range an agent can drive.
const NO_BOUND: f64 = 1e30;

/// A control property as the overview reports it: what it takes to drive it (value, bounds,
/// default, description, subtype), without the UI-only step and precision, without soft
/// bounds that repeat the hard ones, without an unset bound and without a default that
/// repeats the value.
fn shape_control_props(props: &mut Value) {
    let Some(props) = props.as_object_mut() else {
        return;
    };
    for prop in props.values_mut() {
        let Some(prop) = prop.as_object_mut() else {
            continue;
        };
        prop.remove("step");
        prop.remove("precision");
        if prop.get("subtype").and_then(Value::as_str) == Some("NONE") {
            prop.remove("subtype");
        }
        if prop.get("type").and_then(Value::as_str) == Some("FLOAT") {
            prop.remove("type");
        }
        for (soft, hard) in [("soft_min", "min"), ("soft_max", "max")] {
            if prop.get(soft) == prop.get(hard) {
                prop.remove(soft);
            }
        }
        for key in ["min", "max", "soft_min", "soft_max"] {
            if prop
                .get(key)
                .and_then(Value::as_f64)
                .is_some_and(|v| v.abs() >= NO_BOUND)
            {
                prop.remove(key);
            }
        }
        if prop.get("default") == prop.get("value") {
            prop.remove("default");
        }
    }
}

/// Drop the nulls and empty lists a shaped section carries (an unbound marker's camera).
fn drop_unset_deep(value: &mut Value) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(drop_unset_deep),
        Value::Object(fields) => {
            fields.retain(|_, v| !matches!(v, Value::Null));
            fields.values_mut().for_each(drop_unset_deep);
        }
        _ => {}
    }
}

/// Parameters that pick objects, so the result lists object rows instead of the overview.
const ROW_PARAMS: [&str; 3] = ["type_filter", "name_prefix", "limit"];

pub fn handle_inspect(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let include_bounds = params
        .get("include_bounds")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    // Rows are what the call asks for with detail, a filter or bounds to attach; a call that
    // selects no objects gets the overview.
    let rows = crate::compact::wants_detail(params)
        || include_bounds
        || ROW_PARAMS.iter().any(|key| params.get(*key).is_some());

    if !rows {
        let base_raw = ctx.engine.scene_inspect_json().map_err(shim_err)?;
        let base: Value = serde_json::from_str(&base_raw).map_err(|e| {
            CommandError::new(ErrorCode::InternalError, format!("scene inspect JSON: {e}"))
        })?;
        let mut out = Map::new();
        for key in [
            "scene_name",
            "frame_current",
            "frame_start",
            "frame_end",
            "fps",
            "engine",
            "resolution",
        ] {
            if let Some(value) = base.get(key) {
                out.insert(key.to_string(), value.clone());
            }
        }
        if let Some(camera) = base.get("camera").filter(|v| !v.is_null()) {
            out.insert("camera".into(), camera.clone());
        }
        let engine_id = out.get("engine").and_then(Value::as_str).unwrap_or("");
        out.insert(
            "samples".into(),
            json!(scene_samples(ctx.engine, engine_id).unwrap_or(0)),
        );
        let objects = base["objects"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        overview_sections(ctx.engine, &mut out, objects, true)?;
        return Ok(Value::Object(out));
    }

    let mut raw = gather_scene_full(ctx.engine)?;
    let Value::Array(mut rows) = raw["objects"].take() else {
        return Err(CommandError::new(
            ErrorCode::InternalError,
            "Missing scene objects",
        ));
    };
    rows.iter_mut().for_each(round_json_value);
    filter_object_rows(&mut rows, params);
    if include_bounds {
        attach_bounds(ctx.engine, &mut rows)?;
    }
    let mut out = raw;
    if let Some(world) = out.get_mut("world") {
        round_json_value(world);
    }
    if let Some(obj) = out.as_object_mut() {
        // The scene's collections are reported as the overview's tree, which a whole-scene
        // call gets below; the flat per-collection object lists are not a second shape.
        obj.remove("collections");
        obj.entry("objects_total").or_insert(json!(0));
        // The shim's scene facts carry EEVEE samples whatever the engine.
        let engine_id = obj.get("engine").and_then(Value::as_str).unwrap_or("");
        let samples = scene_samples(ctx.engine, engine_id).unwrap_or(0);
        obj.insert("samples".into(), json!(samples));
        // detail on the whole scene is everything: the overview's grouped sections next to
        // the rows. A call that already picked objects stays the rows it asked for.
        if !include_bounds && !ROW_PARAMS.iter().any(|key| params.get(*key).is_some()) {
            overview_sections(ctx.engine, obj, &rows, false)?;
        }
        obj.insert("objects".into(), Value::Array(rows));
    }
    Ok(out)
}
// ---------------------------------------------------------------------------
// scene.object_inspect
// ---------------------------------------------------------------------------

/// scene.object_inspect's objects/frames form: evaluated rows per object per frame.
fn inspect_rows(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let strings = |key: &str| -> Option<Vec<String>> {
        params.get(key).and_then(Value::as_array).map(|list| {
            list.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
    };
    let objects = match (
        params.get("name").and_then(Value::as_str),
        strings("objects"),
    ) {
        (Some(_), Some(_)) => {
            return Err(CommandError::new(
                ErrorCode::ValidationError,
                "Pass either 'name' (one object) or 'objects', not both",
            )
            .with_hint("Put every object in 'objects'."));
        }
        (Some(name), None) => Some(vec![name.to_string()]),
        (None, objects) => objects.filter(|list| !list.is_empty()),
    };
    let frames: Vec<f64> = match (params.get("frame"), params.get("frames")) {
        (Some(_), Some(_)) => {
            return Err(CommandError::new(
                ErrorCode::ValidationError,
                "Pass either 'frame' or 'frames', not both",
            )
            .with_hint("Put every frame in 'frames'."));
        }
        (Some(frame), None) => frame.as_f64().into_iter().collect(),
        (None, Some(frames)) => frames
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_f64)
            .collect(),
        (None, None) => Vec::new(),
    };
    let bones = params.get("bones").and_then(Value::as_bool) == Some(true);
    crate::handlers::anim::evaluate_rows(ctx.engine, objects.as_deref(), &frames, bones)
}

pub fn handle_object_inspect(
    ctx: &mut CommandContext<'_>,
    params: &Value,
) -> Result<Value, CommandError> {
    let many = params.get("objects").is_some()
        || params.get("frames").is_some()
        || params.get("bones").and_then(Value::as_bool) == Some(true);
    if many || params.get("name").is_none() {
        return inspect_rows(ctx, params);
    }
    let name = params.get("name").and_then(Value::as_str).ok_or_else(|| {
        CommandError::new(
            ErrorCode::ValidationError,
            "scene.object_inspect requires 'name'",
        )
        .with_hint("Pass the exact object name, for example \"HeroHead\".")
    })?;
    require_object(ctx.engine, name)?;

    let requested_frame = params
        .get("frame")
        .and_then(Value::as_i64)
        .map(|f| f as i32);
    let previous_frame = ctx
        .engine
        .scene_inspect_json()
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|v| v.get("frame_current").and_then(Value::as_i64))
        .unwrap_or(1) as i32;
    let changed = requested_frame.is_some_and(|f| f != previous_frame);
    // Setting the frame evaluates it, which writes animated and driven values into the
    // original properties: a read of a frame does it even when the scene is on that frame
    // already, or an unevaluated write (a raw property write, a keyframe just inserted)
    // would be reported as the frame's value.
    if let Some(frame) = requested_frame {
        ctx.engine.scene_set_frame(frame).map_err(shim_err)?;
    }
    let gathered = object_inspect_facts(ctx.engine, name);
    if changed {
        let _ = ctx.engine.scene_set_frame(previous_frame);
    }
    let mut out = gathered?;

    if let Some(obj) = out.as_object_mut() {
        let tr = obj.get("transform").cloned().unwrap_or(Value::Null);
        let location = obj
            .get("location")
            .or_else(|| tr.get("location"))
            .and_then(as_vec3)
            .unwrap_or([0.0; 3]);
        let rotation = obj
            .get("rotation_euler")
            .or_else(|| tr.get("rotation_euler"))
            .and_then(as_vec3)
            .unwrap_or([0.0; 3]);
        let scale = obj
            .get("scale")
            .or_else(|| tr.get("scale"))
            .and_then(as_vec3)
            .unwrap_or([1.0; 3]);
        let rotation_mode = obj
            .get("rotation_mode")
            .or_else(|| tr.get("rotation_mode"))
            .cloned()
            .unwrap_or(json!("XYZ"));
        obj.insert(
            "transform".into(),
            json!({
                "location": round_vec3(location),
                "rotation_euler": round_vec3(rotation),
                "rotation_degrees": round_vec3(rotation.iter().map(|v| v.to_degrees())),
                "rotation_mode": rotation_mode,
                "scale": round_vec3(scale),
            }),
        );
        for key in ["location", "rotation_euler", "scale", "rotation_mode"] {
            obj.remove(key);
        }
        if let Some(rows) = obj.get("world_matrix").and_then(Value::as_array).cloned() {
            let rounded: Vec<Value> = rows
                .iter()
                .map(|row| {
                    let vals: Vec<f64> = row
                        .as_array()
                        .map(|a| a.iter().filter_map(Value::as_f64).collect())
                        .unwrap_or_default();
                    round_vec3(vals)
                })
                .collect();
            obj.insert("world_matrix".into(), Value::Array(rounded));
        }
    }
    round_json_value(&mut out);
    Ok(out)
}

/// Deep object facts (transform, bounds, mesh stats, custom-prop metadata, drivers, fcurves).
///
fn object_inspect_facts(engine: &BlenderEngine, name: &str) -> Result<Value, CommandError> {
    let raw = engine
        .inspect_op_json("object_detail", &json!({"name": name}).to_string())
        .map_err(shim_err)?;
    let mut val: Value = serde_json::from_str(&raw).map_err(|e| {
        CommandError::new(
            ErrorCode::InternalError,
            format!("Invalid object_detail JSON: {e}"),
        )
    })?;
    if let Ok(cp_raw) = engine.custom_props_op_json("inspect", name, "{}")
        && let Ok(cp_val) = serde_json::from_str::<Value>(&cp_raw)
        && let Some(obj) = val.as_object_mut()
    {
        obj.insert("custom_props".to_string(), cp_val);
    }
    if let Some(mesh) = val.get_mut("mesh") {
        super::canonical_mesh_counts(mesh);
    }
    Ok(val)
}

fn validate_facts(engine: &BlenderEngine) -> Result<Value, CommandError> {
    let raw = engine
        .inspect_op_json("validate_facts", "{}")
        .map_err(shim_err)?;
    let v: Value = serde_json::from_str(&raw).map_err(|e| {
        CommandError::new(
            ErrorCode::InternalError,
            format!("Invalid validate_facts JSON: {e}"),
        )
    })?;
    let inspect_raw = engine.scene_inspect_json().map_err(shim_err)?;
    let inspect: Value = serde_json::from_str(&inspect_raw).unwrap_or(json!({}));
    let mut lights = Map::new();
    if let Some(arr) = v.get("zero_energy_lights").and_then(Value::as_array) {
        for x in arr {
            if let Some(n) = x.as_str() {
                lights.insert(n.to_string(), json!(0.0));
            }
        }
    }
    let mut meshes = Map::new();
    if let Some(arr) = v.get("empty_meshes").and_then(Value::as_array) {
        for x in arr {
            if let Some(n) = x.as_str() {
                meshes.insert(n.to_string(), json!([0, 0]));
            }
        }
    }
    let engine_id = v.get("engine").cloned().unwrap_or(json!("BLENDER_EEVEE"));
    let samples = scene_samples(engine, engine_id.as_str().unwrap_or(""))
        .map(Value::from)
        .or_else(|| v.get("samples").cloned());
    Ok(json!({
        "camera": inspect.get("camera").cloned().unwrap_or(Value::Null),
        "lights": Value::Object(lights),
        "meshes": Value::Object(meshes),
        "resolution": inspect.get("resolution").cloned().unwrap_or(json!([1920, 1080, 100])),
        "samples": samples.unwrap_or(json!(16)),
        "engine": engine_id,
    }))
}

fn health_items<'a>(health: &'a Value, key: &str) -> impl Iterator<Item = &'a Value> {
    health
        .get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}

/// The `problems` block of a result: counts by severity and up to 3 of the most severe, those
/// with a fix first; None when there are none.
pub(crate) fn problems(mut issues: Vec<Value>, more: Option<&str>) -> Option<Value> {
    if issues.is_empty() {
        return None;
    }
    let rank = |issue: &Value| match issue["severity"].as_str() {
        Some("error") => 0,
        Some("warning") => 1,
        _ => 2,
    };
    issues.sort_by_key(|issue| (rank(issue), issue.get("fix_hint").is_none()));
    let count = |r: u8| issues.iter().filter(|i| rank(i) == r).count();
    let (errors, warnings, info) = (count(0), count(1), count(2));
    // Notes (info) only lead when there is nothing worse.
    let shown = if errors + warnings > 0 {
        errors + warnings
    } else {
        info
    };
    let mut block = json!({
        "errors": errors,
        "warnings": warnings,
        "info": info,
        "top": issues.iter().take(shown.min(3)).collect::<Vec<_>>(),
    });
    if let Some(more) = more {
        block["more"] = json!(more);
    }
    Some(block)
}

/// scene.validate issues for the shared health facts (see handlers::health).
pub(crate) fn push_health_issues(_engine: &BlenderEngine, issues: &mut Vec<Value>, health: &Value) {
    let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    for drv in health_items(health, "invalid_drivers") {
        let (id, path, reason) = (s(drv, "id"), s(drv, "data_path"), s(drv, "reason"));
        let index = drv.get("index").and_then(Value::as_i64).unwrap_or(0);
        let variable = match (
            drv.get("variable").and_then(Value::as_str),
            drv.get("target"),
        ) {
            (Some(v), Some(target)) => format!(": variable '{v}' {}", target_text(target)),
            (Some(v), None) => format!(" (variable '{v}')"),
            _ => String::new(),
        };
        let expression = match drv.get("expression").and_then(Value::as_str) {
            // ChannelDriver.expression is char[256]: a full buffer means truncation.
            Some(e) if e.len() >= 255 => format!(
                ": {e:?} (expression is at Blender's 255-character limit, so it was probably \
                 truncated)"
            ),
            Some(e) => format!(": {e:?}"),
            None => String::new(),
        };
        push_issue(
            issues,
            "error",
            "invalid_driver",
            Some(&id),
            format!("Driver {id}.{path}[{index}] is invalid ({reason}{variable}){expression}"),
        );
        if let (Some(rna_path), Some(issue)) = (
            drv.get("rna_path").and_then(Value::as_str),
            issues.last_mut(),
        ) {
            issue["fix_hint"] = json!(format!(
                "Repair {rna_path} from script.run (the D/C binding), then run scene.validate."
            ));
        }
    }
    for cycle in health_items(health, "cycles") {
        let ids: Vec<&str> = cycle
            .get("ids")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let ops: Vec<&str> = cycle
            .get("operations")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        push_issue(
            issues,
            "warning",
            "dependency_cycle",
            ids.first().copied(),
            format!(
                "Dependency cycle between {}; Blender ignores '{}' and evaluates the loop in an \
                 arbitrary order: {}",
                ids.join(", "),
                s(cycle, "relation"),
                ops.join(" -> ")
            ),
        );
    }
    for image in health_items(health, "missing_images") {
        let (name, path, reason) = (s(image, "name"), s(image, "filepath"), s(image, "reason"));
        push_issue(
            issues,
            "warning",
            "missing_image",
            Some(&name),
            format!("Image '{name}' points to a missing file ({reason}): {path}"),
        );
    }
    for name in health_items(health, "no_material").filter_map(Value::as_str) {
        push_issue(
            issues,
            "info",
            "no_material",
            Some(name),
            format!(
                "Object '{name}' is visible in renders but has no material, so it renders with the default material"
            ),
        );
    }
    for item in health_items(health, "compositor") {
        let name = s(item, "node_group");
        let (code, message, params) = if s(item, "reason") == "unbound" {
            (
                "compositor_unbound",
                format!(
                    "Compositor node tree '{name}' has nodes but no scene effect uses it, so renders skip it"
                ),
                json!({"compositing_node_group": name}),
            )
        } else {
            (
                "compositor_disabled",
                format!(
                    "Compositor node tree '{name}' is bound but compositing is off for renders"
                ),
                json!({"render.use_compositing": true}),
            )
        };
        push_issue(issues, "warning", code, Some(&name), message);
        if let Some(issue) = issues.last_mut() {
            issue["fix_hint"] = json!(format!(
                "Set {params} on the scene from script.run (the D/C binding), then run scene.validate."
            ));
        }
    }
    for item in health_items(health, "compositor_unlinked_image") {
        let (tree, node, idname) = (s(item, "tree"), s(item, "node"), s(item, "idname"));
        push_issue(
            issues,
            "warning",
            "compositor_unlinked_image_input",
            Some(&node),
            format!(
                "Compositor node '{node}' ({idname}) in tree '{tree}' has no Image input linked; outputs are flat constants"
            ),
        );
        if let Some(issue) = issues.last_mut() {
            issue["fix_hint"] = json!(
                "Link Render Layers (or an Image) into the node's Image input in script.run, then run scene.validate."
            );
        }
    }
    for item in health_items(health, "zero_scale") {
        let name = s(item, "object");
        let axes: Vec<&str> = ["X", "Y", "Z"]
            .iter()
            .enumerate()
            .filter(|(i, _)| {
                item.get("scale")
                    .and_then(|v| v.get(*i))
                    .and_then(Value::as_f64)
                    .is_some_and(|x| x.abs() <= 1e-8)
            })
            .map(|(_, a)| *a)
            .collect();
        push_issue(
            issues,
            "info",
            "zero_scale",
            Some(&name),
            format!(
                "Object '{name}' has zero scale on axis {}. If that is meant to hide it, \
                 hide_render / hide_viewport hide it without changing its transform",
                axes.join(",")
            ),
        );
    }
}

/// What an invalid driver target points at, e.g. `targets Crate["lfit"], which does not resolve`.
fn target_text(target: &Value) -> String {
    let field = |k: &str| {
        target
            .get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    };
    let Some(id) = field("id") else {
        return "has no target datablock".to_string();
    };
    let shown = match (field("data_path"), field("bone")) {
        (Some(dp), _) if dp.starts_with('[') => format!("{id}{dp}"),
        (Some(dp), _) => format!("{id}.{dp}"),
        (None, Some(bone)) => format!("{id} bone '{bone}'"),
        (None, None) => id.to_string(),
    };
    format!("targets {shown}, which does not resolve")
}

fn push_issue(
    issues: &mut Vec<Value>,
    severity: &str,
    code: &str,
    object: Option<&str>,
    message: String,
) {
    issues.push(json!({
        "severity": severity,
        "code": code,
        "object": object,
        "message": message,
    }));
}

pub fn handle_validate(
    ctx: &mut CommandContext<'_>,
    _params: &Value,
) -> Result<Value, CommandError> {
    // Drivers, cycles, images, zero scale and missing materials: the same facts python runs report.
    let health = health_facts(ctx.engine, 0)?;
    let inspect: Value = serde_json::from_str(&ctx.engine.scene_inspect_json().map_err(shim_err)?)
        .map_err(|e| {
            CommandError::new(ErrorCode::InternalError, format!("scene inspect JSON: {e}"))
        })?;
    let facts = validate_facts(ctx.engine)?;
    let mut issues: Vec<Value> = Vec::new();

    let camera_name = facts.get("camera").and_then(Value::as_str);
    let objects: Vec<&Value> = inspect
        .get("objects")
        .and_then(Value::as_array)
        .map(|rows| rows.iter().collect())
        .unwrap_or_default();
    let find = |name: &str| {
        objects
            .iter()
            .copied()
            .find(|row| row.get("name").and_then(Value::as_str) == Some(name))
    };

    match camera_name {
        None => push_issue(
            &mut issues,
            "error",
            "missing_camera",
            None,
            "Scene has no active camera; rendering will fail".to_string(),
        ),
        Some(cam) => {
            let cam_type = find(cam)
                .and_then(|row| row.get("type"))
                .and_then(Value::as_str);
            if cam_type != Some("CAMERA") {
                push_issue(
                    &mut issues,
                    "error",
                    "missing_camera",
                    Some(cam),
                    format!(
                        "Active camera '{cam}' is a {}, not a CAMERA object",
                        cam_type.unwrap_or("UNKNOWN")
                    ),
                );
            }
        }
    }

    for row in objects {
        let name = row.get("name").and_then(Value::as_str).unwrap_or("");
        let kind = row.get("type").and_then(Value::as_str).unwrap_or("");
        if kind == "LIGHT"
            && let Some(energy) = facts
                .get("lights")
                .and_then(|l| l.get(name))
                .and_then(Value::as_f64)
            && energy <= 0.0
        {
            push_issue(
                &mut issues,
                "warning",
                "zero_energy_light",
                Some(name),
                format!("Light '{name}' has energy {energy} and contributes no light"),
            );
        }
        if kind == "MESH"
            && let Some(stats) = facts.get("meshes").and_then(|m| m.get(name))
            && let Some(arr) = stats.as_array()
            && arr.len() >= 2
        {
            let verts = arr[0].as_u64().unwrap_or(0);
            let polys = arr[1].as_u64().unwrap_or(0);
            if verts == 0 && polys == 0 {
                push_issue(
                    &mut issues,
                    "warning",
                    "empty_mesh",
                    Some(name),
                    format!("Mesh object '{name}' has no geometry"),
                );
            }
        }
    }

    push_health_issues(ctx.engine, &mut issues, &health);

    let resolution: Vec<i64> = facts
        .get("resolution")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default();
    if resolution.len() == 3 && resolution.iter().any(|v| *v <= 0) {
        push_issue(
            &mut issues,
            "error",
            "invalid_resolution",
            None,
            format!(
                "Render resolution must be positive, got {}x{} at {}%",
                resolution[0], resolution[1], resolution[2]
            ),
        );
    }
    let samples = facts.get("samples").and_then(Value::as_i64).unwrap_or(0);
    let engine_id = facts
        .get("engine")
        .and_then(Value::as_str)
        .unwrap_or("BLENDER_EEVEE");
    if samples <= 0 {
        push_issue(
            &mut issues,
            "error",
            "invalid_samples",
            None,
            format!("Render samples for engine '{engine_id}' must be positive, got {samples}"),
        );
    }

    let error_count = issues
        .iter()
        .filter(|i| i.get("severity").and_then(Value::as_str) == Some("error"))
        .count();
    let warning_count = issues
        .iter()
        .filter(|i| i.get("severity").and_then(Value::as_str) == Some("warning"))
        .count();
    let info_count = issues.len() - error_count - warning_count;
    Ok(json!({
        "ok": error_count == 0,
        "error_count": error_count,
        "warning_count": warning_count,
        "info_count": info_count,
        "issues": issues,
    }))
}

pub fn register(reg: &mut HandlerRegistry) {
    reg.register("scene.inspect", handle_inspect);
    reg.register("scene.object_inspect", handle_object_inspect);
    reg.register("scene.validate", handle_validate);
}
