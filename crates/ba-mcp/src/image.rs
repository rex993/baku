//! The MCP image blocks of a result.
//!
//! A command's pictures travel as ImageContent blocks, never as base64 in the text: the file at
//! the result's `preview.path` (render.frame, render.contact_sheet) and each file in its
//! `previews` (script.run: every image its calls rendered), in that order, each once. The daemon
//! already sized and encoded them for a model (ba_imaging::model_image); they are base64-encoded
//! as-is with no image decode here. A preview that cannot be attached (the file is gone,
//! unreadable or not an image) is reported as a warning in the result.
//!
//! Together the blocks are bounded: [`attach`] takes previews in order while the reply still
//! fits its byte budget, and the rest are named in one [`omitted_warning`]. An image is sent
//! whole or not at all; none is resized or re-encoded to fit.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};

/// Previews selected for attachment, in order and each once. A compact
/// posted review keeps the trial paths and its warning in the text.
pub fn preview_paths(result: &Value) -> Vec<String> {
    let mut paths: Vec<String> = Vec::new();
    let skip = result["post"]["preview"]["trials_omitted"]
        .as_u64()
        .unwrap_or_default();
    let listed = result["previews"]
        .as_array()
        .into_iter()
        .flatten()
        .skip(skip as usize);
    for path in std::iter::once(&result["preview"]["path"])
        .chain(listed)
        .filter_map(Value::as_str)
    {
        if !paths.iter().any(|seen| seen == path) {
            paths.push(path.to_string());
        }
    }
    paths
}

/// What [`attach`] took and left.
pub struct Attached {
    /// Each attached preview's path and image block, in order.
    pub images: Vec<(String, Value)>,
    /// One per preview that cannot be attached.
    pub warnings: Vec<String>,
    /// The previews left out to stay within the budget, in order.
    pub omitted: Vec<String>,
}

/// The image blocks of `paths`, in order, while a reply of `base` serialized bytes without
/// images stays within `budget` once the blocks, the warnings and the omission warning are
/// added. A preview's size comes from its file's size, so no block over the budget is built.
pub fn attach(paths: &[String], budget: usize, base: usize) -> Attached {
    let mut warnings = Vec::new();
    let mut sized = Vec::new();
    for path in paths {
        match encoded_len(path) {
            Ok(len) => sized.push((path.clone(), len)),
            Err(warning) => warnings.push(warning),
        }
    }
    let mut used = base + warnings.iter().map(|w| warning_cost(w)).sum::<usize>();
    let mut images = Vec::new();
    let mut next = 0;
    while next < sized.len() {
        let (path, len) = &sized[next];
        let rest: Vec<String> = sized[next + 1..].iter().map(|(p, _)| p.clone()).collect();
        let reserve = if rest.is_empty() {
            0
        } else {
            warning_cost(&omitted_warning(&rest, paths.len()))
        };
        // The block, and the comma that separates it in the content list.
        if used + len + 1 + reserve > budget {
            break;
        }
        match from_path(path) {
            Ok(image) => {
                used += serialized_len(&image) + 1;
                images.push((path.clone(), image));
            }
            Err(warning) => {
                used += warning_cost(&warning);
                warnings.push(warning);
            }
        }
        next += 1;
    }
    let omitted = sized[next..].iter().map(|(p, _)| p.clone()).collect();
    Attached {
        images,
        warnings,
        omitted,
    }
}

/// The one warning for previews left out of a reply: how many, which, and how to see them.
pub fn omitted_warning(omitted: &[String], total: usize) -> String {
    format!(
        "{} of {total} preview images not attached: they would take the reply past the {} MiB \
         MCP reply limit. Their paths, in order: {}. Each is also in previews. To view them, \
         read the files, tile them into one image with render_contact_sheet {{\"images\": \
         [...]}}, or render fewer previews per call.",
        omitted.len(),
        crate::result::MAX_REPLY_BYTES >> 20,
        omitted.join(", ")
    )
}

/// An upper bound on what one more warning adds to a reply: the warning once in
/// `structuredContent` and once, escaped again, inside the text block's JSON, plus a
/// `"warnings":[]` key when the result has none yet.
fn warning_cost(warning: &str) -> usize {
    3 * (serialized_len(&json!(warning)) + 1) + 3 * "\"warnings\":[],".len()
}

/// The serialized size of a preview's image block, from the file's size alone.
fn encoded_len(path: &str) -> Result<usize, String> {
    let file = ba_protocol::platform::expand_home(path);
    let bytes = std::fs::metadata(&file)
        .map_err(|e| format!("No image attached: cannot read {path}: {e}."))?
        .len();
    let base64 = usize::try_from(bytes.div_ceil(3).saturating_mul(4)).unwrap_or(usize::MAX);
    Ok(serialized_len(&block("", "image/jpeg")).saturating_add(base64))
}

fn from_path(path: &str) -> Result<Value, String> {
    let file = ba_protocol::platform::expand_home(path);
    let bytes =
        std::fs::read(&file).map_err(|e| format!("No image attached: cannot read {path}: {e}."))?;
    let mime = sniff_mime(&bytes)
        .ok_or_else(|| format!("No image attached: {path} is not a PNG or JPEG image."))?;
    Ok(block(&STANDARD.encode(&bytes), mime))
}

fn block(data: &str, mime: &str) -> Value {
    json!({
        "type": "image",
        "data": data,
        "mimeType": mime,
    })
}

/// The bytes `value` takes on the wire.
pub fn serialized_len(value: &Value) -> usize {
    value.to_string().len()
}

fn sniff_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        return Some("image/png");
    }
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some("image/jpeg");
    }
    None
}
