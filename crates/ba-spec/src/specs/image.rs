//! Image file specs: an Image written to a file (image.save), as stock Image.save_render
//! writes it.

use crate::schema::{CommandExample, CommandPlane, CommandSpec};
use serde_json::json;

pub fn specs() -> Vec<CommandSpec> {
    vec![CommandSpec {
        name: "image.save".into(),
        category: "image".into(),
        summary: "Writes an Image from bpy.data.images (a bake, a generated or loaded image) to a file, as Blender's Image.save_render does.".into(),
        description: "A colour image gets the scene's view transform, look and display device; a Non-Color (data) image is written as it is. Bit depth, compression, quality and dither are the scene's render output settings for the path's format.".into(),
        side_effects: "Writes or overwrites the file; the scene and the image are unchanged. A failed atomic script.run puts back what it overwrote and removes what it made, a snapshot.restore what it overwrote, unless the file changed outside Baku since.".into(),
        cost_hint: "Grows with the image's pixels.".into(),
        params_schema: json!({
            "type": "object",
            "properties": {
                "image": {"type": "string", "minLength": 1, "description": "Image name in bpy.data.images."},
                "path": {"type": "string", "minLength": 1, "description": "Destination file; its extension picks the format: .png, .exr, .jpg/.jpeg, .webp, .tif/.tiff."}
            },
            "required": ["image", "path"],
            "additionalProperties": false
        }),
        result_schema: json!({
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "format": {"type": "string"},
                "bytes": {"type": "integer"},
                "elapsed_ms": {"type": "number"}
            },
            "required": ["path", "format", "bytes", "elapsed_ms"],
            "additionalProperties": false
        }),
        examples: vec![CommandExample {
            params: json!({"image": "AtlasBake", "path": "/tmp/bake/atlas.png"}),
            note: "A baked atlas as PNG, view transform applied".into(),
        }],
        mutating: false,
        scene_write: crate::schema::SceneWrite::Never,
        returns_image: false,
        plane: CommandPlane::Scene,
    }]
}
