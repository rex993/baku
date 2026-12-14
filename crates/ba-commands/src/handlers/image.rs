//! Image files ("image.save"): an Image from bpy.data.images written as stock
//! Image.save_render writes it, through Blender's own save path (ba_image_save), the format the
//! path's extension names.

use crate::handlers::session::map_shim_err;
use crate::{CommandContext, HandlerRegistry};
use ba_protocol::{CommandError, ErrorCode};
use serde_json::{Value, json};
use std::path::Path;
use std::time::Instant;

/// The extensions image.save writes; each sets its format, as asset.export's do.
const EXTENSIONS: &str = ".png, .exr, .jpg, .jpeg, .webp, .tif, .tiff";

/// The file format (scene.render.image_settings.file_format) the path's extension names.
fn format_from_path(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some("PNG"),
        "exr" => Some("OPEN_EXR"),
        "jpg" | "jpeg" => Some("JPEG"),
        "webp" => Some("WEBP"),
        "tif" | "tiff" => Some("TIFF"),
        _ => None,
    }
}

fn invalid(message: impl Into<String>, hint: impl Into<String>) -> CommandError {
    CommandError::new(ErrorCode::ValidationError, message).with_hint(hint)
}

fn required_string<'a>(params: &'a Value, key: &str) -> Result<&'a str, CommandError> {
    params
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            invalid(
                format!("Missing required field '{key}'"),
                "Pass the image's name and the file to write, e.g. {\"image\": \"AtlasBake\", \"path\": \"/tmp/atlas.png\"}.",
            )
        })
}

/// image.save - write an Image to a file as Image.save_render does.
pub fn handle_save(ctx: &mut CommandContext<'_>, params: &Value) -> Result<Value, CommandError> {
    let started = Instant::now();
    let image = required_string(params, "image")?;
    // Already home-expanded by HandlerRegistry::dispatch.
    let path = std::path::absolute(required_string(params, "path")?.trim())
        .map_err(|e| invalid(format!("Invalid path: {e}"), "Pass an absolute file path."))?;
    if path.is_dir() {
        return Err(invalid(
            format!("Image save path is a directory: '{}'", path.display()),
            "Pass a file path including a supported extension, e.g. /tmp/atlas.png.",
        ));
    }
    let format = format_from_path(&path).ok_or_else(|| {
        invalid(
            format!(
                "Cannot tell the image format from '{}': the path must end in one of {EXTENSIONS}",
                path.display()
            ),
            "Use one of those extensions; the format follows from it.",
        )
    })?;
    // A write through a symbolic link goes to its target: the link itself is never replaced.
    let path = crate::file_rollback::resolve_link(&path).map_err(|e| {
        invalid(
            format!("Cannot write '{}': {e}", path.display()),
            "Pass a path whose links resolve.",
        )
    })?;
    // The file's previous state is kept first when a restore point needs it; an atomic run that
    // cannot keep it refuses the write before anything is touched.
    let tracked = ctx
        .state
        .before_file_write(&path, ctx.config.file_rollback_max_bytes)?;
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|e| {
            CommandError::new(
                ErrorCode::BlenderError,
                format!(
                    "Could not create output directory '{}': {e}",
                    parent.display()
                ),
            )
            .with_hint("Check that the destination is writable, or save to an existing directory.")
        })?;
    }
    let saved = ctx.engine.image_save(image, &path, format);
    if let Some(key) = &tracked {
        ctx.state.after_file_write(key);
    }
    saved.map_err(|e| match e.code {
            blender_sys::BA_ERR_NOT_FOUND => map_shim_err(e)
                .with_hint("Pass the exact name of an image in bpy.data.images (D.images in a script)."),
            blender_sys::BA_ERR_INVALID_STATE => map_shim_err(e).with_hint(
                "The image has no pixels yet: bake into it, set Image.pixels, or load a file into it first.",
            ),
            _ => map_shim_err(e).with_hint("Check that the destination is writable and has free space."),
        })?;
    let bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    Ok(json!({
        "path": path.to_string_lossy(),
        "format": format,
        "bytes": bytes,
        "elapsed_ms": (started.elapsed().as_secs_f64() * 1000.0 * 1000.0).round() / 1000.0,
    }))
}

pub fn register(reg: &mut HandlerRegistry) {
    reg.register("image.save", handle_save);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extension_picks_the_format() {
        for (path, format) in [
            ("/t/a.png", Some("PNG")),
            ("/t/a.PNG", Some("PNG")),
            ("/t/a.exr", Some("OPEN_EXR")),
            ("/t/a.jpg", Some("JPEG")),
            ("/t/a.jpeg", Some("JPEG")),
            ("/t/a.webp", Some("WEBP")),
            ("/t/a.tif", Some("TIFF")),
            ("/t/a.tiff", Some("TIFF")),
            ("/t/a.tga", None),
            ("/t/a", None),
        ] {
            assert_eq!(format_from_path(Path::new(path)), format, "{path}");
        }
    }
}
