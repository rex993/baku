use crate::schema::{CommandExample, CommandPlane, CommandSpec};
use serde_json::{Value, json};

/// Name lists of one changed kind.
fn names_schema(description: &str) -> Value {
    json!({
        "type": "object",
        "description": description,
        "properties": {
            "added": {"type": "array", "items": {"type": "string"}},
            "removed": {"type": "array", "items": {"type": "string"}},
            "changed": {"type": "array", "items": {"type": "string"}}
        },
        "required": ["added", "removed", "changed"],
        "additionalProperties": false
    })
}

/// Counts plus capped names of one datablock kind.
fn counts_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "added": {"type": "integer", "minimum": 0},
            "removed": {"type": "integer", "minimum": 0},
            "changed": {"type": "integer", "minimum": 0},
            "added_names": {"type": "array", "items": {"type": "string"}},
            "removed_names": {"type": "array", "items": {"type": "string"}},
            "changed_names": {"type": "array", "items": {"type": "string"}}
        },
        "required": ["added", "removed", "changed"],
        "additionalProperties": false
    })
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        CommandSpec {
            name: "snapshot.save".into(),
            category: "snapshot".into(),
            summary: "Saves an in-memory snapshot of the live scene for restore and diff. → session.save: a durable .blend.".into(),
            description: "Writes to the session's snapshot directory (in the runtime folder's scratch dir); active filepath unchanged.\nBecomes the current snapshot; the previous current snapshot becomes its parent, which snapshot.restore steps back through.\nThe saved file is hashed once (every datablock: objects, materials, lights, cameras, meshes, actions, worlds, collections, armatures, node trees, scenes), and snapshot.diff re-hashes only the live scene.\nRe-using an existing name overwrites that snapshot in place and keeps its parent.".into(),
            side_effects: "Creates or overwrites a .blend in the snapshot directory, updates the current snapshot, and consumes RAM.".into(),
            cost_hint: "Grows with scene size.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "minLength": 1, "maxLength": 128, "description": "Snapshot name; letters, digits, '.', '_' and '-' are kept, other characters become '_'. Auto-generated as snap-NNNN when omitted."},
                    "note": {"type": "string", "maxLength": 1024, "description": "Human-readable note stored with the snapshot."}
                },
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "path": {"type": "string"},
                    "parent": {"type": ["string", "null"]},
                    "note": {"type": ["string", "null"]},
                    "created_at": {"type": "string"},
                    "bytes": {"type": "integer", "minimum": 0},
                    "object_count": {"type": "integer", "minimum": 0},
                    "elapsed_ms": {"type": "number", "description": "Wall time spent saving."}
                },
                "required": ["name", "path", "parent", "note", "created_at", "bytes", "object_count", "elapsed_ms"]
            }),
            examples: vec![
                CommandExample { params: json!({}), note: "Auto-named checkpoint (snap-0001) of the current scene.".into() },
                CommandExample { params: json!({"name": "base", "note": "Clean blockout before detail pass"}), note: "Named checkpoint with a note, later restorable via snapshot.restore name='base'.".into() },
            ],
            mutating: true,
            scene_write: crate::schema::SceneWrite::Never,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
        CommandSpec {
            name: "snapshot.restore".into(),
            category: "snapshot".into(),
            summary: "Restores the scene from a named snapshot or N steps back. → session.open: an unrelated file.".into(),
            description: "Opens the snapshot's .blend in the daemon.\nWith neither name nor steps, reloads the current snapshot; INVALID_STATE when there is none.\nNOT_FOUND when the target or a further undo step does not exist.".into(),
            side_effects: "Replaces all in-memory scene data, clears the dirty flag; unsaved changes since the snapshot are lost and snapshot files are untouched. Files image.save and fs.write overwrote since the snapshot are put back, unless changed outside Baku; files they made stay.".into(),
            cost_hint: "Reloads an in-memory .blend; grows with scene size.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "minLength": 1, "description": "Snapshot name."},
                    "steps": {"type": "integer", "minimum": -100, "maximum": -1, "description": "Walk back this many snapshots from the current one, along parents then creation order."}
                },
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "Snapshot that was restored."},
                    "object_count": {"type": "integer", "minimum": 0},
                    "elapsed_ms": {"type": "number", "description": "Wall time spent loading."},
                    "files": {"type": "object", "description": "Files put back: restored; kept_new (made since, left), changed_outside (left as they are), not_restored."}
                },
                "required": ["name", "object_count", "elapsed_ms"]
            }),
            examples: vec![
                CommandExample { params: json!({"name": "base"}), note: "Return to the named 'base' checkpoint.".into() },
                CommandExample { params: json!({"steps": -1}), note: "Undo one snapshot.".into() },
            ],
            mutating: true,
            scene_write: crate::schema::SceneWrite::Always,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
        CommandSpec {
            name: "snapshot.diff".into(),
            category: "snapshot".into(),
            summary: "Lists data-blocks added, removed or changed since a snapshot. → snapshot.restore: revert.".into(),
            description: "Saves one temporary uncompressed .blend of the live scene, hashes every datablock exactly as snapshot.save did, and removes the temporary file.\nObjects and materials are reported by name; every other kind (scenes, lights, cameras, meshes, actions, worlds, collections, armatures, node trees, other) by counts with their name lists.\nunchanged counts the datablocks whose hash is identical; summary totals all kinds.".into(),
            side_effects: "Writes and removes one temporary .blend in the session's snapshot directory.".into(),
            cost_hint: "Grows with scene size (one save and one hash pass).".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "minLength": 1, "description": "Snapshot to compare against. Defaults to the current snapshot; INVALID_STATE when there is none."}
                },
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "snapshot": {"type": "string"},
                    "objects": names_schema("Objects added, removed or changed, in name order."),
                    "materials": names_schema("Materials added, removed or changed, in name order."),
                    "datablocks": {
                        "type": "object",
                        "description": "Every other datablock kind, each with counts and name lists.",
                        "properties": {
                            "scenes": counts_schema(),
                            "lights": counts_schema(),
                            "cameras": counts_schema(),
                            "meshes": counts_schema(),
                            "actions": counts_schema(),
                            "worlds": counts_schema(),
                            "collections": counts_schema(),
                            "armatures": counts_schema(),
                            "node_trees": counts_schema(),
                            "other": counts_schema()
                        },
                        "required": ["scenes", "lights", "cameras", "meshes", "actions", "worlds", "collections", "armatures", "node_trees", "other"],
                        "additionalProperties": false
                    },
                    "unchanged": {"type": "integer", "minimum": 0, "description": "Datablocks whose hash is identical."},
                    "summary": {
                        "type": "object",
                        "properties": {
                            "added": {"type": "integer", "minimum": 0},
                            "removed": {"type": "integer", "minimum": 0},
                            "changed": {"type": "integer", "minimum": 0},
                            "unchanged": {"type": "integer", "minimum": 0}
                        },
                        "required": ["added", "removed", "changed", "unchanged"],
                        "additionalProperties": false
                    }
                },
                "required": ["snapshot", "objects", "materials", "datablocks", "unchanged", "summary"]
            }),
            examples: vec![
                CommandExample { params: json!({}), note: "Compare the live scene to the current snapshot.".into() },
                CommandExample { params: json!({"name": "base"}), note: "Compare against the named 'base' checkpoint.".into() },
            ],
            mutating: false,
            scene_write: crate::schema::SceneWrite::Never,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
    ]
}
