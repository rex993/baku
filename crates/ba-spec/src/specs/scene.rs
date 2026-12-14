use crate::schema::{CommandExample, CommandPlane, CommandSpec};
use serde_json::{Value, json};

fn vec3() -> Value {
    json!({"type": "array", "items": {"type": "number"}, "minItems": 3, "maxItems": 3})
}

fn material_slots() -> Value {
    json!({
        "type": "array",
        "description": "Material name per slot in slot order; null for an empty slot.",
        "items": {"type": ["string", "null"]}
    })
}

fn world_bbox() -> Value {
    json!({
        "type": "object",
        "description": "Evaluated world-space axis-aligned bounding box, its corners only (centre and size are their mean and difference; script.run's ob.bound_box with ob.matrix_world gives the oriented box).",
        "properties": {
            "min": vec3(),
            "max": vec3()
        },
        "required": ["min", "max"],
        "additionalProperties": false
    })
}

fn object_summary() -> Value {
    json!({
        "type": "object",
        "properties": {
            "name": {"type": "string"},
            "type": {"type": "string", "description": "Blender object type: MESH, LIGHT, CAMERA, EMPTY, CURVE, ARMATURE, ..."},
            "location": vec3(),
            "rotation_euler": vec3(),
            "scale": vec3(),
            "parent": {"type": ["string", "null"]},
            "hide_render": {"type": "boolean"},
            "hide_viewport": {"type": "boolean"},
            "modifiers_count": {"type": "integer", "description": "In place of a long modifier list on a compact row."},
            "constraints_count": {"type": "integer", "description": "In place of a long constraint list on a compact row."},
            "custom_props_count": {"type": "integer", "description": "In place of bulky custom properties on a compact row."},
            "materials_omitted": {"type": "integer", "description": "Material slots after the listed prefix on a compact row."},
            "modifiers": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "name": {"type": "string"},
                        "type": {"type": "string"}
                    },
                    "required": ["name", "type"]
                }
            },
            "constraints": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "name": {"type": "string"},
                        "type": {"type": "string"}
                    },
                    "required": ["name", "type"]
                }
            },
            "materials": material_slots(),
            "custom_props": {
                "type": "object",
                "description": "Custom ID properties as raw JSON-serializable values.",
                "additionalProperties": true
            },
            "world_bbox": {
                "anyOf": [world_bbox(), {"type": "null"}],
                "description": "Present when include_bounds=true and the object has evaluated bounds."
            },
            "data": {
                "type": "object",
                "description": "CAMERA and LIGHT rows: the object data's properties.",
                "properties": object_data_properties()
            },
            "matrix_world": matrix_world(),
            "key_blocks_count": {"type": "integer", "description": "Shape keys of an object that has them; scene.object_inspect lists them."}
        },
        "required": ["name", "type"]
    })
}

/// One node of scene.inspect's collection tree.
fn collection_node() -> Value {
    json!({
        "type": "object",
        "properties": {
            "name": {"type": "string"},
            "objects": {"type": "integer", "description": "Objects linked into this collection directly."},
            "names": {
                "type": "object",
                "description": "The collection's own object names per Blender type.",
                "additionalProperties": {"type": "array", "items": {"type": "string"}}
            },
            "hide_render": {"type": "boolean", "description": "Present when the collection is excluded from renders."},
            "children": {"type": "array", "items": {"type": "object"}}
        },
        "required": ["name"]
    })
}

fn custom_prop_detail() -> Value {
    json!({
        "type": "object",
        "properties": {
            "value": {"description": "Current JSON-serializable value."},
            "min": {"type": ["number", "null"]},
            "max": {"type": ["number", "null"]},
            "soft_min": {"type": ["number", "null"]},
            "soft_max": {"type": ["number", "null"]},
            "default": {"description": "UI default value when one is registered."},
            "subtype": {"type": ["string", "null"]},
            "description": {"type": ["string", "null"]},
            "step": {"type": ["number", "null"]},
            "precision": {"type": ["integer", "null"]}
        },
        "required": ["value"]
    })
}

fn driver_variable() -> Value {
    json!({
        "type": "object",
        "properties": {
            "name": {"type": "string"},
            "type": {"type": "string", "description": "SINGLE_PROP, TRANSFORMS, LOC_DIFF, ROTATION_DIFF or CONTEXT_PROP."},
            "targets": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "id_type": {"type": "string"},
                        "id": {"type": ["string", "null"]},
                        "data_path": {"type": "string", "description": "SINGLE_PROP and CONTEXT_PROP."},
                        "bone_target": {"type": "string", "description": "TRANSFORMS, LOC_DIFF and ROTATION_DIFF; empty for the object itself."},
                        "transform_type": {"type": "string", "description": "TRANSFORMS."},
                        "transform_space": {"type": "string", "description": "TRANSFORMS and LOC_DIFF."},
                        "rotation_mode": {"type": "string", "description": "TRANSFORMS rotation channels."},
                        "context_property": {"type": "string", "description": "CONTEXT_PROP."},
                        "is_valid": {"type": "boolean", "description": "False when Blender could not resolve the target on the last evaluation."}
                    },
                    "required": ["id_type", "id", "is_valid"]
                }
            },
            "is_valid": {"type": "boolean", "description": "False when the variable is set up wrongly or its name is not a valid identifier."}
        },
        "required": ["name", "type", "targets", "is_valid"]
    })
}

fn driver_summary() -> Value {
    json!({
        "type": "object",
        "properties": {
            "source": {"type": "string", "description": "object, data or shape_keys."},
            "data_path": {"type": "string"},
            "index": {"type": "integer"},
            "rna_path": {"type": "string", "description": "RNA path, e.g. objects[\"Crate\"].animation_data.drivers[0]; read or repair it from script.run (D and C), appending .driver.expression or .driver.variables[0].targets[0].data_path as needed."},
            "expression": {"type": "string", "description": "Simple expression or Python expression source."},
            "is_simple_expression": {"type": "boolean", "description": "True when the expression is evaluated natively without Python."},
            "is_valid": {"type": "boolean"},
            "variables": {"type": "array", "items": driver_variable()}
        },
        "required": ["source", "data_path", "index", "rna_path", "expression", "is_simple_expression", "is_valid", "variables"]
    })
}

fn fcurve_summary() -> Value {
    json!({
        "type": "object",
        "properties": {
            "data_path": {"type": "string"},
            "index": {"type": "integer"},
            "keyframe_count": {"type": "integer"},
            "modifiers": {
                "type": "array",
                "description": "F-curve modifiers such as STEPPED, NOISE, CYCLES or LIMITS.",
                "items": {
                    "type": "object",
                    "properties": {
                        "type": {"type": "string"},
                        "mute": {"type": "boolean"},
                        "frame_step": {"type": "number"},
                        "frame_offset": {"type": "number"},
                        "strength": {"type": "number"},
                        "scale": {"type": "number"},
                        "phase": {"type": "number"}
                    },
                    "required": ["type"]
                }
            }
        },
        "required": ["data_path", "index", "keyframe_count", "modifiers"]
    })
}

fn issue() -> Value {
    json!({
        "type": "object",
        "properties": {
            "severity": {"type": "string", "enum": ["error", "warning", "info"], "description": "error makes ok false; warning and info never do. info is a plain fact about the scene that is often intentional."},
            "code": {
                "type": "string",
                "description": "Machine-readable check code: missing_camera, non_simple_driver, invalid_driver, dependency_cycle, zero_energy_light, empty_mesh, missing_image, no_material, invalid_resolution, invalid_samples, zero_scale, compositor_unbound, compositor_disabled, compositor_unlinked_image_input."
            },
            "object": {"type": ["string", "null"], "description": "Offending object or datablock name; null for scene-level issues."},
            "message": {"type": "string"},
            "fix_hint": {"type": "string", "description": "How to repair the issue in place; invalid_driver names the exact driver/variable/target RNA path."},
            "fix": {
                "type": "object",
                "description": "fix_hint as a ready-to-send command plus params object; send params as-is with --json or as the MCP tool's arguments. A value in <angle brackets> is a placeholder to replace, otherwise it is derived (e.g. the nearest property name on the driver target that resolves).",
                "properties": {
                    "command": {"type": "string"},
                    "params": {"type": "object"},
                    "cli": {"type": "string", "description": "The same call as one shell-quoted ba CLI line; present in CLI results only, omitted from MCP results."}
                },
                "required": ["command", "params"],
                "additionalProperties": false
            }
        },
        "required": ["severity", "code", "object", "message"]
    })
}

/// One object's row of scene.object_inspect's objects/frames form.
fn evaluated_row() -> Value {
    json!({
        "type": "object",
        "properties": {
            "name": {"type": "string"},
            "type": {"type": "string"},
            "location": {"type": "array", "items": {"type": "number"}, "description": "World-space translation in metres."},
            "rotation_euler": {"type": "array", "items": {"type": "number"}, "description": "World-space rotation as Euler XYZ in radians."},
            "scale": {"type": "array", "items": {"type": "number"}, "description": "World-space scale."},
            "local_location": {"type": "array", "items": {"type": "number"}},
            "local_rotation_euler": {"type": "array", "items": {"type": "number"}},
            "local_scale": {"type": "array", "items": {"type": "number"}},
            "matrix_world": {"type": "array", "items": {"type": "array"}},
            "world_bbox": {"anyOf": [world_bbox(), {"type": "null"}]},
            "custom_props": {"type": "object"},
            "bones": {
                "type": "array",
                "description": "bones=true, armatures: every pose bone in world space.",
                "items": {
                    "type": "object",
                    "properties": {
                        "name": {"type": "string"},
                        "head": {"type": "array", "items": {"type": "number"}},
                        "tail": {"type": "array", "items": {"type": "number"}},
                        "matrix_world": {"type": "array", "items": {"type": "array"}}
                    },
                    "required": ["name", "head", "tail", "matrix_world"],
                    "additionalProperties": false
                }
            }
        },
        "required": ["name", "type", "location", "rotation_euler", "scale", "custom_props"],
        "additionalProperties": false
    })
}

/// One entry of scene.inspect's parent forest.
fn parent_entry() -> Value {
    json!({
        "type": "object",
        "properties": {
            "name": {"type": "string"},
            "children": {"type": "array", "items": {"type": "string"}},
            "bones": {
                "type": "object",
                "description": "Bone-parented children, by the bone they follow.",
                "additionalProperties": {"type": "array", "items": {"type": "string"}}
            }
        },
        "required": ["name"]
    })
}

/// One armature of scene.inspect's overview.
fn armature_summary() -> Value {
    json!({
        "type": "object",
        "properties": {
            "name": {"type": "string"},
            "bones": {"type": "integer"},
            "bone_names": {"type": "array", "description": "Pose bones in hierarchy order.", "items": {"type": "string"}},
            "controls": {
                "type": "array",
                "description": "Bones carrying custom properties, with each property's value and UI range.",
                "items": {
                    "type": "object",
                    "properties": {
                        "bone": {"type": "string"},
                        "props": {"type": "object", "additionalProperties": custom_prop_detail()}
                    },
                    "required": ["bone", "props"]
                }
            },
            "action": {"type": "string"},
            "drivers": {"type": "integer"}
        },
        "required": ["name", "bones"]
    })
}

/// One action of scene.inspect's overview.
fn action_summary() -> Value {
    json!({
        "type": "object",
        "properties": {
            "name": {"type": "string"},
            "frame_start": {"type": "number"},
            "frame_end": {"type": "number"},
            "fcurves": {"type": "integer"},
            "users": {"type": "array", "items": {"type": "string"}}
        },
        "required": ["name", "frame_start", "frame_end"]
    })
}

/// An object's matrix_world when a parent or constraint moves it off its own transform.
fn matrix_world() -> Value {
    json!({
        "type": "array",
        "description": "Present when the object is not where its own location, rotation and scale put it (a parent or constraint moves it): its matrix_world, row-major; the last column is the world location.",
        "items": {"type": "array", "items": {"type": "number"}, "minItems": 4, "maxItems": 4}
    })
}

/// A camera's or light's data properties, by their bpy names (Camera / Light).
fn object_data_properties() -> Value {
    json!({
        "type": {"type": "string", "description": "Camera: PERSP, ORTHO or PANO. Light: POINT, SUN, SPOT or AREA."},
        "lens": {"type": "number", "description": "Camera focal length in mm (not ORTHO)."},
        "ortho_scale": {"type": "number", "description": "ORTHO cameras."},
        "sensor_fit": {"type": "string"},
        "sensor_width": {"type": "number", "description": "Unless sensor_fit is VERTICAL."},
        "sensor_height": {"type": "number", "description": "When sensor_fit is VERTICAL."},
        "shift_x": {"type": "number"},
        "shift_y": {"type": "number"},
        "clip_start": {"type": "number"},
        "clip_end": {"type": "number"},
        "dof": {
            "type": "object",
            "description": "Present when depth of field is enabled.",
            "properties": {
                "focus_object": {"type": "string"},
                "focus_distance": {"type": "number"},
                "aperture_fstop": {"type": "number"}
            }
        },
        "color": vec3(),
        "energy": {"type": "number"},
        "shadow_soft_size": {"type": "number", "description": "POINT and SPOT lights."},
        "spot_size": {"type": "number", "description": "SPOT lights."},
        "spot_blend": {"type": "number", "description": "SPOT lights."},
        "angle": {"type": "number", "description": "SUN lights."},
        "shape": {"type": "string", "description": "AREA lights."},
        "size": {"type": "number", "description": "AREA lights."},
        "size_y": {"type": "number", "description": "RECTANGLE and ELLIPSE area lights."}
    })
}

/// One camera or light of scene.inspect's overview: the object's name, its data's properties
/// and, for a camera, matrix_world when it is moved.
fn object_data_summary() -> Value {
    let mut properties = object_data_properties();
    properties["name"] = json!({"type": "string", "description": "The object's name."});
    properties["location"] = vec3();
    properties["rotation_euler"] = vec3();
    properties["parent"] = json!({"type": "string"});
    properties["matrix_world"] = matrix_world();
    json!({"type": "object", "properties": properties, "required": ["name", "type"]})
}

/// The scene's world as scene.inspect reports it.
fn world_summary() -> Value {
    let from_node = json!({
        "type": "object",
        "description": "The node linked into this input instead of a value.",
        "properties": {"from_node": {"type": "string"}, "bl_idname": {"type": "string"}},
        "required": ["from_node", "bl_idname"]
    });
    json!({
        "type": ["object", "null"],
        "description": "The active world and what its active output renders: a Background node's color and strength, or surface naming the node feeding the output when it is something else. Null without a world.",
        "properties": {
            "name": {"type": "string"},
            "color": {"anyOf": [{"type": "array", "items": {"type": "number"}}, from_node.clone()]},
            "strength": {"anyOf": [{"type": "number"}, from_node.clone()]},
            "surface": from_node
        },
        "required": ["name"]
    })
}

/// One object's custom properties in scene.inspect's overview.
fn control_object() -> Value {
    json!({
        "type": "object",
        "properties": {
            "object": {"type": "string"},
            "props": {"type": "object", "additionalProperties": custom_prop_detail()}
        },
        "required": ["object", "props"]
    })
}

/// One timeline marker of scene.inspect's overview.
fn marker_row() -> Value {
    json!({
        "type": "object",
        "properties": {
            "index": {"type": "integer"},
            "name": {"type": "string"},
            "frame": {"type": "integer"},
            "camera": {"type": "string"}
        },
        "required": ["index", "name", "frame"]
    })
}

/// One shot of scene.inspect's overview.
fn shot_row() -> Value {
    json!({
        "type": "object",
        "properties": {
            "name": {"type": "string"},
            "index": {"type": "integer"},
            "marker_frame": {"type": "integer"},
            "frame_start": {"type": "integer"},
            "frame_end": {"type": "integer"},
            "frame_count": {"type": "integer"},
            "camera": {"type": "string"}
        },
        "required": ["name", "camera", "frame_start", "frame_end"]
    })
}

/// Where a render would be written.
fn output_settings() -> Value {
    json!({
        "type": "object",
        "description": "Where a render would be written: the output path and image format, and film_transparent when the film is transparent.",
        "properties": {
            "path": {"type": "string"},
            "format": {"type": "string"},
            "film_transparent": {"type": "boolean"}
        }
    })
}

/// scene.inspect's result without the overview's grouped sections: the scene facts, the
/// material list and the object rows a filtered or detailed call returns.
fn inspect_result_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "scene_name": {"type": "string"},
            "frame_current": {"type": "integer"},
            "frame_start": {"type": "integer"},
            "frame_end": {"type": "integer"},
            "fps": {"type": "integer"},
            "engine": {"type": "string"},
            "resolution": {"type": "array", "description": "[width, height, percentage].", "items": {"type": "integer"}, "minItems": 3, "maxItems": 3},
            "samples": {"type": "integer", "description": "Render samples of the engine in 'engine' (Cycles samples for CYCLES, EEVEE taa_render_samples otherwise)."},
            "camera": {"type": ["string", "null"], "description": "Active camera object name."},
            "world": world_summary(),
            "materials": {
                "type": "array",
                "description": "Material names with slot counts in the overview (0 for unused); plain names with detail on a row selection.",
                "items": {"anyOf": [material_use(), {"type": "string"}]}
            },
            "objects": {
                "type": "array",
                "description": "Object rows, returned instead of the overview's grouped sections when the call selects objects (detail, type_filter, name_prefix, limit or include_bounds).",
                "items": object_summary()
            },
            "objects_total": {"type": "integer", "description": "Object count in the scene before filters."},
            "objects_omitted": {"type": "integer", "description": "Selected rows left out of the compact response, after applying filters and limit."},
            "materials_omitted": {"type": "integer", "description": "Materials left out of the compact overview."},
            "more": crate::more_schema()
        },
        "required": ["scene_name", "frame_current", "frame_start", "frame_end", "fps", "engine", "resolution", "samples"]
    })
}

/// One material and how many object slots use it.
fn material_use() -> Value {
    json!({
        "type": "object",
        "properties": {
            "name": {"type": "string"},
            "slots": {"type": "integer"}
        },
        "required": ["name", "slots"]
    })
}

/// The grouped sections scene.inspect's overview reports: how the scene is organised.
fn overview_structure() -> Value {
    json!({
        "collections": {
            "type": "array",
            "description": "The scene's collection tree: each node with the objects linked into it directly, grouped by type, and its child collections nested under it. Only a whole-scene call reports it; a call that selects objects returns rows instead.",
            "items": collection_node()
        },
        "collections_unlinked": {"type": "array", "description": "Collections in the file that this scene does not use (asset collections ready to instance).", "items": {"type": "string"}},
        "counts": {"type": "object", "description": "Object count per Blender type.", "additionalProperties": {"type": "integer"}},
        "modifiers": {"type": "object", "description": "How many objects carry a modifier of each type.", "additionalProperties": {"type": "integer"}},
        "parents": {
            "type": "array",
            "description": "The parent forest: one entry per object that has children, bone-parented children under the bone they follow.",
            "items": parent_entry()
        },
        "objects_unlinked": {"type": "array", "description": "Objects in the file that no collection of this scene links.", "items": {"type": "string"}},
        "names_omitted": {"type": "integer", "description": "Object names left out across all collections, counting each membership. Use type_filter or name_prefix to narrow."},
        "libraries": {"type": "array", "description": "The .blend files this file links datablocks from.", "items": {"type": "string"}}
    })
}

/// The grouped sections scene.inspect's overview reports: what the scene can pose, animate
/// and render.
fn overview_contents() -> Value {
    json!({
        "armatures": {
            "type": "array",
            "description": "Rigs: their bones, the bones carrying custom properties (the rig's controls) with the properties' UI ranges, the assigned action and the driver count.",
            "items": armature_summary()
        },
        "actions": {
            "type": "array",
            "description": "Actions with their frame ranges and users (an object, its data, or the scene), including unused actions.",
            "items": action_summary()
        },
        "cameras": {"type": "array", "items": object_data_summary()},
        "lights": {"type": "array", "items": object_data_summary()},
        "view_settings": {
            "type": "object",
            "description": "The scene's color management view (scene.view_settings).",
            "properties": {
                "view_transform": {"type": "string"},
                "look": {"type": "string"},
                "exposure": {"type": "number"},
                "gamma": {"type": "number"}
            }
        },
        "custom_props": {
            "type": "array",
            "description": "Objects with custom properties, their values and UI ranges. An empty whose only property is its anchor is listed under anchors only.",
            "items": control_object()
        },
        "anchors": {
            "type": "array",
            "description": "The empties carrying an \"anchor\" custom property: the rig's named points, each with the property's value and its type.",
            "items": {
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "value": {"description": "The anchor's value: a number, string, boolean or array of numbers."},
                    "type": {"type": "string", "description": "FLOAT, INT, BOOL, STRING, FLOAT_ARRAY or INT_ARRAY."}
                },
                "required": ["name", "value"]
            }
        },
        "markers": {
            "type": "array",
            "description": "Timeline markers with their frames and bound cameras.",
            "items": marker_row()
        },
        "shots": {
            "type": "array",
            "description": "The shots the camera-bound markers define over the scene frame range.",
            "items": shot_row()
        },
        "output": output_settings(),
        "fps_base": {"type": "number", "description": "Present when the frame rate is not a whole number: the true rate is fps / fps_base."}
    })
}

pub fn specs() -> Vec<CommandSpec> {
    let inspect_schema = json!({
        "type": "object",
        "properties": {
            "type_filter": {
                "anyOf": [
                    {"type": "string"},
                    {"type": "array", "items": {"type": "string"}, "minItems": 1}
                ],
                "description": "Blender object types to include (MESH, LIGHT, CAMERA, EMPTY, CURVE, ...); case-insensitive, accepts a single type or a list."
            },
            "name_prefix": {"type": "string", "description": "Only include objects whose name starts with this prefix."},
            "limit": {"type": "integer", "minimum": 0, "description": "Maximum objects returned after type_filter and name_prefix; 0 returns none."},
            "include_bounds": {"type": "boolean", "default": false, "description": "Evaluate the depsgraph and include each object's world_bbox."},
            "detail": crate::detail_param("per-object rows from the overview. Selected rows omit the file material list, unset fields and default transforms. Large replies may summarize long lists and properties or omit entries (*_omitted). Detail keeps your filters and limit.")
        },
        "additionalProperties": false
    });

    let mut inspect_result = inspect_result_schema();
    for sections in [overview_structure(), overview_contents()] {
        for (key, schema) in sections.as_object().expect("sections object") {
            inspect_result["properties"][key] = schema.clone();
            if schema["type"] == "array" {
                inspect_result["properties"][format!("{key}_omitted")] = json!({
                    "type": "integer",
                    "description": format!("Number of {key} entries omitted from the compact overview.")
                });
            }
        }
    }

    vec![
        CommandSpec {
            name: "scene.inspect".into(),
            category: "scene".into(),
            summary: "Start with {} for names, counts, cameras, lights, materials and render settings. Filter for rows; detail:true can be large. → scene.object_inspect: one name.".into(),
            description: "The overview groups objects by collection and type, with parenting, rigs and controls, actions, anchors, cameras and lights (local location and Euler radians, camera matrix_world when moved), world and view, material use, shots, output and libraries. Use object names as handles. Compact sections share a text budget: up to 48 entries per section and 24 names per type per collection; *_omitted counts the rest.\nSelecting objects (type_filter, name_prefix, limit, include_bounds) returns rows instead, up to 100 unless a limit is given and subject to the same text budget. Narrow before requesting detail:true for all selected fields and rows. Without a selection detail returns all groups and rows.\nscene.validate for health problems; snapshot.diff for changes against a baseline; session.info's file to tell whether the saved .blend changed under you.".into(),
            side_effects: "".into(),
            cost_hint: "Cheap; include_bounds adds a depsgraph evaluation.".into(),
            params_schema: inspect_schema,
            result_schema: inspect_result,
            examples: vec![
                CommandExample { params: json!({}), note: "What is in this scene: structure, rigs, actions, cameras, markers, render settings.".into() },
                CommandExample { params: json!({"type_filter": ["MESH"], "name_prefix": "Hero", "limit": 20}), note: "Rows of the first 20 hero meshes instead.".into() },
                CommandExample { params: json!({"include_bounds": true}), note: "Add evaluated world bounding boxes for layout checks.".into() },
            ],
            mutating: false,
            scene_write: crate::schema::SceneWrite::Never,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
        CommandSpec {
            name: "scene.object_inspect".into(),
            category: "scene".into(),
            summary: "Returns one object's detail at a frame (matrix, bounds, mesh stats, shape keys, properties, drivers, F-curves), or evaluated transforms of many objects at many frames.".into(),
            description: "Modes: name alone (optionally with frame) -> full detail; objects, frames or bones, or no name -> evaluated rows.\nFull detail reports the raw local transform in radians and degrees; world matrix and bounds come from the depsgraph.\nUse scene.inspect for a whole-scene overview and script.run (D and C) for RNA properties not covered here.".into(),
            side_effects: "Temporarily sets the scene frame and restores it; evaluates the depsgraph.".into(),
            cost_hint: "Cheap.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "minLength": 1, "description": "Exact, case-sensitive object name; in evaluated-rows mode it selects that single object."},
                    "frame": {"type": "integer", "description": "Evaluate at this frame. Defaults to scene.frame_current."},
                    "objects": {"type": "array", "items": {"type": "string", "minLength": 1}, "description": "Objects of the evaluated rows; empty or omitted without name means every object."},
                    "frames": {"type": "array", "items": {"type": "number"}, "minItems": 1, "description": "Frames of the evaluated rows; subframes allowed. Defaults to the current frame."},
                    "bones": {"type": "boolean", "default": false, "description": "Evaluated rows: add every pose bone of an armature in world space (head, tail, matrix_world)."}
                },
                "additionalProperties": false
            }),
            result_schema: json!({"type": "object", "oneOf": [{
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "type": {"type": "string"},
                    "frame": {"type": "integer", "description": "Frame the values were evaluated at."},
                    "parent": {"type": ["string", "null"]},
                    "hide_render": {"type": "boolean"},
                    "hide_viewport": {"type": "boolean"},
                    "transform": {
                        "type": "object",
                        "properties": {
                            "location": vec3(),
                            "rotation_euler": vec3(),
                            "rotation_degrees": vec3(),
                            "rotation_mode": {"type": "string"},
                            "scale": vec3()
                        },
                        "required": ["location", "rotation_euler", "rotation_degrees", "rotation_mode", "scale"]
                    },
                    "world_matrix": {
                        "type": "array",
                        "description": "4x4 evaluated world matrix, row-major.",
                        "items": {"type": "array", "items": {"type": "number"}, "minItems": 4, "maxItems": 4},
                        "minItems": 4,
                        "maxItems": 4
                    },
                    "world_bbox": world_bbox(),
                    "mesh": {
                        "anyOf": [
                            {
                                "type": "object",
                                "properties": {
                                    "vertices": {"type": "integer"},
                                    "edges": {"type": "integer"},
                                    "polygons": {"type": "integer"},
                                    "has_uv": {"type": "boolean"}
                                },
                                "required": ["vertices", "edges", "polygons", "has_uv"]
                            },
                            {"type": "null"}
                        ],
                        "description": "Mesh statistics; null for non-mesh objects."
                    },
                    "custom_props": {
                        "type": "object",
                        "description": "Custom properties with UI metadata (min, max, default, description), keyed by property name.",
                        "additionalProperties": custom_prop_detail()
                    },
                    "modifiers": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "name": {"type": "string"},
                                "type": {"type": "string"},
                                "show_viewport": {"type": "boolean"},
                                "show_render": {"type": "boolean"}
                            },
                            "required": ["name", "type", "show_viewport", "show_render"]
                        }
                    },
                    "constraints": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "name": {"type": "string"},
                                "type": {"type": "string"},
                                "target": {"type": ["string", "null"]},
                                "subtarget": {"type": ["string", "null"]},
                                "influence": {"type": "number"},
                                "mute": {"type": "boolean"}
                            },
                            "required": ["name", "type", "target", "influence", "mute"]
                        }
                    },
                    "materials": material_slots(),
                    "key_blocks": {
                        "type": "array",
                        "description": "Present when the object has shape keys: each key block in order.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "name": {"type": "string"},
                                "value": {"type": "number"},
                                "slider_min": {"type": "number"},
                                "slider_max": {"type": "number"}
                            },
                            "required": ["name", "value", "slider_min", "slider_max"]
                        }
                    },
                    "drivers": {"type": "array", "items": driver_summary()},
                    "fcurves": {"type": "array", "items": fcurve_summary()}
                },
                "required": ["name", "type", "frame", "parent", "transform", "world_matrix", "world_bbox", "mesh", "custom_props", "modifiers", "constraints", "materials", "drivers", "fcurves"]
            }, {
                "type": "object",
                "description": "With objects, frames or bones (or without name): evaluated rows per frame.",
                "properties": {
                    "frames": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "frame": {"type": "number"},
                                "objects": {"type": "array", "description": "One row per object, in name order.", "items": evaluated_row()}
                            },
                            "required": ["frame", "objects"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["frames"]
            }]}),
            examples: vec![
                CommandExample { params: json!({"name": "HeroHead"}), note: "Inspect an object at the current frame.".into() },
                CommandExample { params: json!({"name": "HeroHead", "frame": 48}), note: "Inspect evaluated geometry at frame 48 without leaving the scene on that frame.".into() },
                CommandExample { params: json!({"objects": ["Ball", "Paddle"], "frames": [1, 12, 24]}), note: "World transforms and bounds of two objects at three frames.".into() },
                CommandExample { params: json!({"objects": ["Rig"], "frames": [1, 2, 3], "bones": true}), note: "A rig's pose bones in world space over three frames.".into() },
            ],
            mutating: false,
            scene_write: crate::schema::SceneWrite::Never,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
        CommandSpec {
            name: "scene.validate".into(),
            category: "scene".into(),
            summary: "Runs read-only scene health checks (drivers, dependency cycles, missing images or materials, zero scale, render settings).".into(),
            description: "Every issue carries severity, code, the offending object/datablock and a message.\nDependency cycles are severity warning.\nHealth facts cover drivers, dependency cycles, missing images, missing materials and zero scale.\nUse scene.inspect for settings and objects, scene.object_inspect for one reported object.".into(),
            side_effects: "".into(),
            cost_hint: "Cheap; grows with drivers, F-curves and objects.".into(),
            params_schema: json!({"type": "object", "properties": {}, "additionalProperties": false}),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "ok": {"type": "boolean", "description": "True when error_count is 0."},
                    "error_count": {"type": "integer", "minimum": 0},
                    "warning_count": {"type": "integer", "minimum": 0},
                    "info_count": {"type": "integer", "minimum": 0, "description": "Issues with severity info; zero_scale and no_material count only here."},
                    "issues": {"type": "array", "items": issue()}
                },
                "required": ["ok", "error_count", "warning_count", "info_count", "issues"]
            }),
            examples: vec![
                CommandExample { params: json!({}), note: "Validate the current scene before rendering.".into() },
            ],
            mutating: false,
            scene_write: crate::schema::SceneWrite::Never,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
    ]
}
