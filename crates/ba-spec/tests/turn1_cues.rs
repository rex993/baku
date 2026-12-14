//! The turn-1 cues agents relied on stay in what MCP sends before the first call: the primer
//! (the server's instructions) and script.run's summary. Each was dropped once, and the
//! benchmark showed the cost: Node-style fs calls, `new Matrix`, `Array.from(im.pixels)`, raw
//! `Image.save()`, no reused helper modules, a separate render_frame per round and no
//! image-based camera refinement.

use ba_spec::SpecRegistry;
use ba_spec::guide::mcp_primer;

/// The primer's lines joined as the server sends them (indentation trimmed).
fn primer() -> String {
    mcp_primer()
        .lines()
        .map(str::trim_start)
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn the_primer_keeps_every_turn_one_cue() {
    let text = primer();
    for cue in [
        // fs methods, and the append recipe instead of Node's appendFile.
        "fs.read, fs.write, fs.list,\nfs.exists, fs.stat",
        "No writeFile or appendFile",
        "fs.write(p,(fs.exists(p)?fs.read(p):'')+text)",
        // One round is one script_run that saves and renders.
        "One round = one script_run: edit, await ba.session.save, await ba.render.frame;",
        "no separate render_frame",
        // Helper modules reused through root and module_paths.
        "root=dir, module_paths=[dir], fs.write('h.js',src) once, then import {f} from './h.js'",
        // mathutils call form.
        "Matrix, Euler, Quaternion and Color are functions, no new; m.row(i), m.col(i)",
        // Typed pixels and the image.save command.
        "const px=new Float32Array(im.pixels.length); im.pixels.foreach_get(px)",
        "await ba.image.save({image:im.name,path}), not im.save()",
        // Image-based camera refinement.
        "await ba.camera.fit({reference:target, render:lastPng, apply:true})",
        "rms_px",
    ] {
        assert!(text.contains(cue), "the MCP primer lost {cue:?}:\n{text}");
    }
}

#[test]
fn script_run_names_its_fs_methods_and_its_module_paths() {
    let registry = SpecRegistry::load_all();
    let spec = registry.get("script.run").expect("script.run");
    assert!(
        spec.summary
            .contains("fs.read, fs.write, fs.list, fs.exists and fs.stat"),
        "{}",
        spec.summary
    );
    let title = spec.params_schema["properties"]["module_paths"]["title"]
        .as_str()
        .expect("module_paths has a title");
    assert!(title.contains("[root]"), "{title}");
}

#[test]
fn camera_fit_titles_its_points_and_reference() {
    let registry = SpecRegistry::load_all();
    let props = &registry
        .get("camera.fit")
        .expect("camera.fit")
        .params_schema["properties"];
    let points = props["points"]["title"]
        .as_str()
        .expect("points has a title");
    assert!(
        points.contains("pose needs 4+") && points.contains("pose_lens 6+"),
        "{points}"
    );
    let reference = props["reference"]["title"]
        .as_str()
        .expect("reference has a title");
    assert!(reference.contains("needs render"), "{reference}");
}
