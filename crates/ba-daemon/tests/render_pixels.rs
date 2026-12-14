//! Render pixels after scene edits: a warm GPU renderer shows the author's scene, a fresh one
//! shows the same, and an edit made in Edit mode is not rendered as the old geometry.
//!
//! One GPU session (gpu_slots = 1, max_gpu_sessions = 1, a private slot prefix) authors a small
//! EEVEE scene on the CPU and renders it on its renderer child. After every edit class the
//! decoded frame must change visibly; repeating a render without an edit must be bit for bit
//! the same. Covered: a material node, a modifier, a mesh written with foreach_set, dirty image
//! pixels, world, light, camera.fit, render settings, visibility, snapshot.restore, a failing
//! script's rollback, asset.load, session.open/reset, and a CPU render followed by a transform
//! patch. The last edit is made inside Edit mode and rendered before leaving it: that frame must
//! equal the one after mode_set OBJECT and differ from before the edit (this is the regression:
//! an unflushed copy draws the old mesh).
//!
//! The renderer child is SIGKILLed and the same state rendered on a fresh child. EEVEE is not
//! reproducible across processes, so that pair is checked with PixelTolerance::CROSS_PROCESS;
//! Workbench is, so the same warm/fresh pair of the whole edited scene is checked with EXACT.
//!
//!   cargo test -p ba-daemon --test render_pixels -- --ignored
//!
//! `patched_loops_match_a_forced_exact_sync` covers the loop the review measured: a UV
//! foreach_set, a BMesh scale, an in-script render and a keyed frame_set, each patched onto the
//! one warm renderer and equal to an exact full sync of the same author scene.
//! `a_copy_save_keeps_the_warm_renderer_patching` covers a light edit and a `copy: true` save
//! before the frame (top-level, in a script, and inline): still one patched ID, equal to an exact
//! reload.

use ba_imaging::{PixelDiff, PixelTolerance, diff_rgba8};
use ba_supervisor::{SessionClient, SessionManager};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

mod common;

const SESSION: &str = "teartest-pixels";
const WIDTH: i64 = 64;
const HEIGHT: i64 = 36;
/// A change below this is not a scene edit reaching the frame, only renderer noise.
const VISIBLE: u8 = 24;

/// The test's runtime, daemons and workers: removed on drop, after a panic too.
struct Guard {
    root: PathBuf,
    manager: SessionManager,
    pids: Arc<Mutex<Vec<u32>>>,
}

impl Drop for Guard {
    fn drop(&mut self) {
        for record in self.manager.list_records() {
            let _ = self.manager.stop(&record.session_id);
        }
        let pids = self.pids.lock().unwrap_or_else(|e| e.into_inner()).clone();
        for pid in &pids {
            let _ = kill(*pid);
        }
        for pid in &pids {
            let _ = common::wait_for(Duration::from_secs(10), || common::process_gone(*pid));
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// SIGKILL a pid, which this test started. False only when it is already gone.
#[cfg(unix)]
fn kill(pid: u32) -> bool {
    // SAFETY: the test targets a process it started.
    unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) == 0 }
}

#[cfg(windows)]
fn kill(pid: u32) -> bool {
    use windows_sys::Win32::{
        Foundation::CloseHandle,
        System::Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess},
    };
    // SAFETY: the test targets a process it started and closes the handle it opened.
    unsafe {
        let handle = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if handle.is_null() {
            return false;
        }
        let done = TerminateProcess(handle, 1) != 0;
        CloseHandle(handle);
        done
    }
}

fn remember(pids: &Arc<Mutex<Vec<u32>>>, pid: u32) {
    let mut pids = pids.lock().unwrap_or_else(|e| e.into_inner());
    if !pids.contains(&pid) {
        pids.push(pid);
    }
}

fn manager(root: &Path, prefix: &Path) -> SessionManager {
    let config = root.join("config.json");
    std::fs::write(
        &config,
        json!({ "gpu": true, "gpu_slots": 1, "gpu_min_free_mib": 0, "gpu_slot_prefix": prefix.display().to_string(),
                "max_gpu_sessions": 1, "idle_shutdown_secs": 3600 }).to_string(),
    )
    .unwrap();
    let base = ba_supervisor::ba_protocol::BaConfig {
        cache_dir: Some(root.join("cache")),
        idle_shutdown_secs: 3600,
        gpu_slots: 1,
        gpu_slot_prefix: Some(prefix.to_path_buf()),
        max_gpu_sessions: 1,
        ..Default::default()
    };
    let mut manager = SessionManager::new(Some(root.join("rt")), base);
    manager.set_daemon_launcher(
        ba_supervisor::DaemonLauncher::new(env!("CARGO_BIN_EXE_ba-daemon"))
            .env("BAKU_CONFIG", config.as_os_str())
            .env("BAKU_GPU_SLOTS", "1")
            .env("BAKU_GPU_MIN_FREE_MIB", "0")
            .env("BAKU_GPU_SLOT_PREFIX", prefix.as_os_str())
            .env("HOME", root.join("home").as_os_str())
            .env("XDG_CACHE_HOME", root.join("cache").as_os_str()),
    );
    manager.set_init_gpu(true);
    manager
}

fn call(client: &SessionClient, cmd: &str, params: Value) -> Value {
    client
        .call(cmd, params.clone())
        .unwrap_or_else(|e| panic!("{cmd} {params}: {e}"))
}

/// Runs a program in the author and returns its result.
fn script(client: &SessionClient, code: &str) -> Value {
    call(client, "script.run", json!({"code": code}))["result"].clone()
}

/// A rendered frame, decoded back to RGBA8.
struct Shot {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
    path: PathBuf,
}

impl Shot {
    fn read(path: &Path) -> Self {
        let image = image::open(path)
            .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
            .to_rgba8();
        let (width, height) = (image.width(), image.height());
        Self {
            width,
            height,
            pixels: image.into_raw(),
            path: path.to_path_buf(),
        }
    }
}

/// Renders frame 1 of the author's scene through the session's renderer, and decodes it.
fn render(client: &SessionClient, path: &Path) -> Shot {
    call(client, "render.frame", json!({"frame": 1, "path": path}));
    Shot::read(path)
}

fn difference(a: &Shot, b: &Shot) -> PixelDiff {
    assert_eq!(
        (a.width, a.height),
        (b.width, b.height),
        "{} and {} differ in size",
        a.path.display(),
        b.path.display()
    );
    diff_rgba8(&a.pixels, &b.pixels, a.width, true)
}

fn assert_changed(label: &str, before: &Shot, after: &Shot) {
    let diff = difference(before, after);
    assert!(
        diff.max >= VISIBLE,
        "{label}: the edit did not reach the frame (first x,y,a,b: {:?}); {} vs {}",
        diff.first,
        before.path.display(),
        after.path.display()
    );
}

fn assert_same(label: &str, a: &Shot, b: &Shot, tolerance: PixelTolerance) {
    let diff = difference(a, b);
    assert!(
        tolerance.allows(&diff),
        "{label}: {} vs {}: {diff:?} is beyond {tolerance:?}",
        a.path.display(),
        b.path.display()
    );
}

/// Renders the author's current frame, as the documented edit → render loop does.
fn render_current(client: &SessionClient, path: &Path) -> Shot {
    call(client, "render.frame", json!({"path": path}));
    Shot::read(path)
}

/// What the renderer's last sync applied: how many IDs it patched, or null for a fresh base.
fn applied_ids(client: &SessionClient) -> Value {
    call(client, "session.info", json!({}))["gpu"]["mirror"]["changed_ids"].clone()
}

/// One patched loop step: renders the author's edited current frame, checks it is a visible
/// change, one patched ID, and the frame a forced exact full sync draws, and returns it.
fn patched_loop(label: &str, client: &SessionClient, before: &Shot, dir: &Path) -> Shot {
    let shot = render_current(client, &dir.join(format!("{label}.png")));
    assert_patched(label, client, before, &shot, dir);
    shot
}

/// Differ from the frame before, one patched ID (not a fresh base), and equal to the same
/// author scene through an exact sync fenced by a no-op write the mirror cannot replay.
fn assert_patched(label: &str, client: &SessionClient, before: &Shot, patched: &Shot, dir: &Path) {
    assert_changed(label, before, patched);
    assert_eq!(applied_ids(client), json!(1), "{label}: not one patched ID");
    script(
        client,
        "C.scene.render.film_transparent = C.scene.render.film_transparent; return true;",
    );
    let synced = render_current(client, &dir.join(format!("{label}-synced.png")));
    assert_eq!(applied_ids(client), Value::Null, "{label}: not a base");
    assert_same(label, patched, &synced, PixelTolerance::EXACT);
}

/// The renderer child of this author, as session.ping reports it.
fn worker(client: &SessionClient) -> u32 {
    let view = client.ping().expect("session.ping");
    view["gpu"]["worker_pid"]
        .as_u64()
        .and_then(|pid| u32::try_from(pid).ok())
        .unwrap_or_else(|| panic!("gpu.worker_pid is not a pid: {view}"))
}

/// Kills the renderer child and waits until it is gone; the next render starts a fresh one.
fn kill_worker(client: &SessionClient, pids: &Arc<Mutex<Vec<u32>>>) -> u32 {
    let victim = worker(client);
    remember(pids, victim);
    assert!(kill(victim), "cannot SIGKILL the renderer child {victim}");
    assert!(
        common::wait_for(Duration::from_secs(10), || common::process_gone(victim)),
        "the renderer child {victim} did not exit"
    );
    victim
}

#[test]
#[ignore = "needs the GPU"]
fn edits_reach_pixels_on_a_warm_and_a_fresh_renderer() {
    let root = common::root("pixels");
    std::fs::create_dir_all(root.join("home")).unwrap();
    let prefix = root.join("slots").join("gpu-slot");
    let manager = manager(&root, &prefix);
    let pids = Arc::new(Mutex::new(Vec::new()));
    let _guard = Guard {
        root: root.clone(),
        manager: manager.clone(),
        pids: pids.clone(),
    };
    let out = |name: &str| root.join(name);

    let client = manager.ensure_running(SESSION).expect("author");
    let author = manager
        .liveness(SESSION)
        .unwrap()
        .pid()
        .expect("the author's pid");
    remember(&pids, author);

    // A library file for asset.load: one bright object, saved before the main scene exists.
    let asset = out("asset.blend");
    call(
        &client,
        "session.reset",
        json!({"width": WIDTH, "height": HEIGHT, "samples": 4}),
    );
    script(
        &client,
        r#"
const sc = C.scene;
sc.render.engine = 'BLENDER_EEVEE';
await bpy.ops.mesh.primitive_uv_sphere_add({radius: 0.7, location: [0, 0, 0.9]});
const ball = C.active_object;
ball.name = 'AssetBall';
ball.color = [0.1, 0.9, 0.2, 1];
const mat = D.materials.new('AssetMat');
mat.use_nodes = true;
mat.diffuse_color = [0.1, 0.9, 0.2, 1];
const bsdf = mat.node_tree.nodes.get('Principled BSDF');
bsdf.inputs.get('Base Color').default_value = [0.1, 0.9, 0.2, 1];
bsdf.inputs.get('Emission Color').default_value = [0.1, 0.9, 0.2, 1];
bsdf.inputs.get('Emission Strength').default_value = 2;
ball.data.materials.append(mat);
return true;
"#,
    );
    call(
        &client,
        "session.save",
        json!({"path": &asset, "copy": true}),
    );

    // The main scene: one lit, red cube through a camera, at a size where an edit is a large
    // share of the frame.
    call(
        &client,
        "session.reset",
        json!({"width": WIDTH, "height": HEIGHT, "samples": 4}),
    );
    script(
        &client,
        r#"
const sc = C.scene;
sc.render.engine = 'BLENDER_EEVEE';
sc.eevee.taa_render_samples = 4;
sc.render.resolution_x = 64;
sc.render.resolution_y = 36;
sc.render.resolution_percentage = 100;
sc.render.film_transparent = false;
sc.render.dither_intensity = 0;
sc.view_settings.view_transform = 'Standard';
sc.view_settings.look = 'None';
sc.frame_start = 1;
sc.frame_end = 1;
if (!sc.world) sc.world = D.worlds.new('World');
sc.world.use_nodes = true;
const bg = sc.world.node_tree.nodes.get('Background');
bg.inputs.get('Color').default_value = [0.02, 0.02, 0.03, 1];
bg.inputs.get('Strength').default_value = 1;
const cam = D.objects.new('Cam', D.cameras.new('Cam'));
sc.collection.objects.link(cam);
cam.location = [4.5, -4.5, 3.0];
cam.rotation_euler = Vector([0, 0, 0]).sub(cam.location).to_track_quat('-Z', 'Y').to_euler();
sc.camera = cam;
await bpy.ops.mesh.primitive_cube_add({size: 1.4});
const cube = C.active_object;
cube.name = 'Cube';
cube.color = [0.8, 0.2, 0.2, 1];
const mat = D.materials.new('M');
mat.use_nodes = true;
mat.diffuse_color = [0.8, 0.2, 0.2, 1];
const bsdf = mat.node_tree.nodes.get('Principled BSDF');
bsdf.inputs.get('Base Color').default_value = [0.8, 0.2, 0.2, 1];
bsdf.inputs.get('Roughness').default_value = 0.4;
cube.data.materials.append(mat);
const light = D.objects.new('Key', D.lights.new('Key', 'POINT'));
sc.collection.objects.link(light);
light.data.energy = 800;
light.data.color = [1, 0.95, 0.85];
light.location = [3, -2, 4];
return true;
"#,
    );

    let r0 = render(&client, &out("00-scene.png"));
    let first_worker = worker(&client);
    remember(&pids, first_worker);

    // Material node: a lit red cube becomes a lit cyan one.
    script(
        &client,
        r#"
const nodes = D.materials.get('M').node_tree.nodes;
const bsdf = nodes.get('Principled BSDF');
bsdf.inputs.get('Base Color').default_value = [0, 0.8, 1, 1];
bsdf.inputs.get('Roughness').default_value = 0.2;
return true;
"#,
    );
    let r1 = render(&client, &out("01-material.png"));
    assert_changed("a material node edit", &r0, &r1);
    let repeat = render(&client, &out("01-material-again.png"));
    assert_same(
        "the same state on the same warm renderer",
        &r1,
        &repeat,
        PixelTolerance::EXACT,
    );

    // Modifier: a subdivided cube shrinks its silhouette.
    script(
        &client,
        r#"
const sub = D.objects.get('Cube').modifiers.new('Sub', 'SUBSURF');
sub.levels = 1;
sub.render_levels = 2;
return true;
"#,
    );
    let r2 = render(&client, &out("02-modifier.png"));
    assert_changed("a modifier edit", &r1, &r2);

    // foreach_set: move every base vertex up through the mesh's own arrays.
    script(
        &client,
        r#"
const mesh = D.objects.get('Cube').data;
const co = new Float32Array(mesh.vertices.length * 3);
mesh.vertices.foreach_get('co', co);
for (let i = 0; i < co.length; i += 3) co[i + 2] += 0.45;
mesh.vertices.foreach_set('co', co);
mesh.update();
return mesh.vertices.length;
"#,
    );
    let r3 = render(&client, &out("03-foreach-set.png"));
    assert_changed("a foreach_set mesh edit", &r2, &r3);

    // Dirty pixels: an unsaved, in-memory image is an emitter, then its pixels change again.
    script(
        &client,
        r#"
const img = D.images.new('Paint', 4, 4);
const px = new Float32Array(img.pixels.length);
for (let i = 0; i < px.length; i += 4) {
  px[i] = 1; px[i + 1] = 0; px[i + 2] = 0; px[i + 3] = 1;
}
img.pixels.foreach_set(px);
img.update();
const mat = D.materials.new('PaintMat');
mat.use_nodes = true;
const tree = mat.node_tree;
tree.nodes.clear();
const out = tree.nodes.new('ShaderNodeOutputMaterial');
const emission = tree.nodes.new('ShaderNodeEmission');
const texture = tree.nodes.new('ShaderNodeTexImage');
texture.image = img;
tree.links.new(texture.outputs.get('Color'), emission.inputs.get('Color'));
tree.links.new(emission.outputs.get('Emission'), out.inputs.get('Surface'));
const cube = D.objects.get('Cube');
cube.data.materials.clear();
cube.data.materials.append(mat);
return true;
"#,
    );
    let r4 = render(&client, &out("04-dirty-red.png"));
    assert_changed("dirty image pixels", &r3, &r4);
    script(
        &client,
        r#"
const img = D.images.get('Paint');
const px = new Float32Array(img.pixels.length);
for (let i = 0; i < px.length; i += 4) {
  px[i] = 0; px[i + 1] = 1; px[i + 2] = 0; px[i + 3] = 1;
}
img.pixels.foreach_set(px);
img.update();
return true;
"#,
    );
    let r5 = render(&client, &out("05-dirty-green.png"));
    assert_changed("changed dirty image pixels", &r4, &r5);
    let repeat = render(&client, &out("05-dirty-again.png"));
    assert_same(
        "dirty pixels on the same warm renderer",
        &r5,
        &repeat,
        PixelTolerance::EXACT,
    );
    script(
        &client,
        r#"
const cube = D.objects.get('Cube');
cube.data.materials.clear();
cube.data.materials.append(D.materials.get('M'));
D.materials.remove(D.materials.get('PaintMat'));
D.images.remove(D.images.get('Paint'));
return true;
"#,
    );
    let material_back = render(&client, &out("05-material-back.png"));
    assert_same(
        "removing the pixel material returns the frame before it",
        &r3,
        &material_back,
        PixelTolerance::EXACT,
    );

    // World and light.
    script(
        &client,
        r#"
const bg = C.scene.world.node_tree.nodes.get('Background');
bg.inputs.get('Color').default_value = [0.05, 0.1, 0.6, 1];
bg.inputs.get('Strength').default_value = 2;
return true;
"#,
    );
    let r6 = render(&client, &out("06-world.png"));
    assert_changed("a world edit", &material_back, &r6);
    script(
        &client,
        r#"
const light = D.objects.get('Key').data;
light.energy = 2500;
light.color = [1, 0.2, 0.2];
return true;
"#,
    );
    let r7 = render(&client, &out("07-light.png"));
    assert_changed("a light edit", &r6, &r7);

    // Camera through the public camera command.
    call(
        &client,
        "camera.fit",
        json!({"camera": "Cam", "objects": ["Cube"], "fill": 0.8, "mode": "lens", "apply": true}),
    );
    let r8 = render(&client, &out("08-camera.png"));
    assert_changed("a camera.fit edit", &r7, &r8);

    // Render settings: resolution, then back; and film transparency, then back.
    script(
        &client,
        "C.scene.render.resolution_x = 96; C.scene.render.resolution_y = 54; return true;",
    );
    let wide = render(&client, &out("09-wide.png"));
    assert_eq!(
        (wide.width, wide.height),
        (96, 54),
        "a resolution edit did not reach the frame"
    );
    script(
        &client,
        "C.scene.render.resolution_x = 64; C.scene.render.resolution_y = 36; return true;",
    );
    let r9 = render(&client, &out("09-resolution-back.png"));
    assert_same(
        "restoring the resolution returns the earlier frame",
        &r8,
        &r9,
        PixelTolerance::EXACT,
    );
    script(
        &client,
        "C.scene.render.film_transparent = true; return true;",
    );
    let transparent = render(&client, &out("10-transparent.png"));
    assert_changed("a film transparency edit", &r9, &transparent);
    script(
        &client,
        "C.scene.render.film_transparent = false; return true;",
    );
    let r10 = render(&client, &out("10-transparent-back.png"));
    assert_same(
        "restoring film transparency returns the earlier frame",
        &r9,
        &r10,
        PixelTolerance::EXACT,
    );

    // View-layer visibility.
    script(
        &client,
        "D.objects.get('Cube').hide_render = true; return true;",
    );
    let hidden = render(&client, &out("11-hidden.png"));
    assert_changed("hiding a rendered object", &r10, &hidden);
    script(
        &client,
        "D.objects.get('Cube').hide_render = false; return true;",
    );
    let r11 = render(&client, &out("11-visible.png"));
    assert_same(
        "showing the object returns the earlier frame",
        &r10,
        &r11,
        PixelTolerance::EXACT,
    );

    // A snapshot restores the scene a render is compared against.
    call(
        &client,
        "snapshot.save",
        json!({"name": "pixel-base", "note": "before the snapshot.restore probe"}),
    );
    script(
        &client,
        r#"
const cube = D.objects.get('Cube');
cube.location = [cube.location[0] + 1.5, cube.location[1], cube.location[2]];
return true;
"#,
    );
    let moved = render(&client, &out("12-snapshot-moved.png"));
    assert_changed("an edit before snapshot.restore", &r11, &moved);
    call(&client, "snapshot.restore", json!({"name": "pixel-base"}));
    let restored = render(&client, &out("12-snapshot-back.png"));
    assert_same(
        "snapshot.restore returns the earlier frame",
        &r11,
        &restored,
        PixelTolerance::EXACT,
    );

    // A failing atomic script is rolled back before the next render.
    let failed = client.call(
        "script.run",
        json!({"code": "const cube = D.objects.get('Cube');\n\
            cube.location = [cube.location[0] + 1.5, cube.location[1], cube.location[2]];\n\
            throw new Error('rollback probe');"}),
    );
    assert!(failed.is_err(), "the failing run must report an error");
    let rolled_back = render(&client, &out("13-rollback.png"));
    assert_same(
        "a failed script's rollback",
        &r11,
        &rolled_back,
        PixelTolerance::EXACT,
    );

    // asset.load: append a library object, put it in the scene, and render it.
    let loaded = call(
        &client,
        "asset.load",
        json!({"path": &asset, "datablocks": {"objects": ["AssetBall"]}}),
    );
    assert!(
        loaded["loaded_count"].as_u64().unwrap_or(0) >= 1,
        "asset.load loaded nothing: {loaded}"
    );
    script(
        &client,
        r#"
const ball = D.objects.get('AssetBall');
C.scene.collection.objects.link(ball);
ball.location = [0, 0, 0.9];
return true;
"#,
    );
    let with_asset = render(&client, &out("14-asset.png"));
    assert_changed("asset.load", &r11, &with_asset);

    // A CPU render in the author, then a transform-only patch on the warm renderer.
    call(
        &client,
        "render.frame",
        json!({"engine": "CYCLES", "device": "CPU", "samples": 2, "frame": 1,
               "path": out("15-cpu.png")}),
    );
    assert!(out("15-cpu.png").is_file(), "the CPU render wrote no file");
    let before_patch = render(&client, &out("15-eevee.png"));
    assert_same(
        "a CPU render leaves the warm renderer's scene alone",
        &with_asset,
        &before_patch,
        PixelTolerance::EXACT,
    );
    script(
        &client,
        r#"
const cube = D.objects.get('Cube');
cube.location = [cube.location[0] + 0.6, cube.location[1], cube.location[2]];
return true;
"#,
    );
    let patched = render(&client, &out("15-patch.png"));
    assert_changed(
        "a transform patch after a CPU render",
        &before_patch,
        &patched,
    );

    // session.save/open/reset: the saved edited scene renders exactly as it did before.
    let saved = out("scene.blend");
    call(
        &client,
        "session.save",
        json!({"path": &saved, "copy": true}),
    );
    let reset = call(
        &client,
        "session.reset",
        json!({"width": WIDTH, "height": HEIGHT, "samples": 4}),
    );
    assert_eq!(reset["object_count"], 0, "{reset}");
    // A render needs a camera; build a bare scene on the reset author and render that.
    script(
        &client,
        r#"
const sc = C.scene;
sc.render.engine = 'BLENDER_EEVEE';
const cam = D.objects.new('EmptyCam', D.cameras.new('EmptyCam'));
sc.collection.objects.link(cam);
cam.location = [0, -6, 2];
cam.rotation_euler = [1.3, 0, 0];
sc.camera = cam;
return true;
"#,
    );
    let empty = render(&client, &out("16-reset.png"));
    assert_changed("session.reset", &patched, &empty);
    call(&client, "session.open", json!({"path": &saved}));
    let reopened = render(&client, &out("16-reopened.png"));
    assert_same(
        "session.open restores the saved edited scene",
        &patched,
        &reopened,
        PixelTolerance::EXACT,
    );

    assert_eq!(
        worker(&client),
        first_worker,
        "the edits were not rendered by the same warm renderer"
    );

    // Warm reuse versus a fresh renderer. EEVEE is not reproducible between processes, so it
    // uses CROSS_PROCESS; Workbench is bit-exact and proves the whole edited scene round-trips.
    let warm_repeat = render(&client, &out("17-eevee-warm.png"));
    assert_same(
        "a warm EEVEE render of the same state",
        &reopened,
        &warm_repeat,
        PixelTolerance::EXACT,
    );
    let victim = kill_worker(&client, &pids);
    let fresh = render(&client, &out("17-eevee-fresh.png"));
    assert_same(
        "EEVEE on a fresh renderer after the same edits",
        &warm_repeat,
        &fresh,
        PixelTolerance::CROSS_PROCESS,
    );
    let replacement = worker(&client);
    assert_ne!(
        replacement, victim,
        "a killed renderer cannot have rendered again"
    );
    remember(&pids, replacement);
    assert_changed(
        "a fresh renderer and the edited scene against the original",
        &r0,
        &fresh,
    );

    script(
        &client,
        r#"
const sc = C.scene;
sc.render.engine = 'BLENDER_WORKBENCH';
sc.display.shading.light = 'FLAT';
sc.display.shading.color_type = 'OBJECT';
sc.display.shading.show_shadows = false;
sc.display.shading.show_cavity = false;
return sc.render.engine;
"#,
    );
    let warm_workbench = render(&client, &out("18-workbench-warm.png"));
    let repeat = render(&client, &out("18-workbench-again.png"));
    assert_same(
        "a warm Workbench render of the same state",
        &warm_workbench,
        &repeat,
        PixelTolerance::EXACT,
    );
    let victim = kill_worker(&client, &pids);
    let fresh_workbench = render(&client, &out("18-workbench-fresh.png"));
    assert_same(
        "Workbench on a fresh renderer after the same edits",
        &warm_workbench,
        &fresh_workbench,
        PixelTolerance::EXACT,
    );
    let replacement = worker(&client);
    assert_ne!(
        replacement, victim,
        "a killed renderer cannot have rendered again"
    );
    remember(&pids, replacement);

    // The regression: a mesh edit made in Edit mode, rendered before leaving it. The exact save
    // must flush the edit mesh, and a vertex patch cannot bypass that flush.
    let before_edit = render(&client, &out("19-before-edit.png"));
    script(
        &client,
        r#"
const cube = D.objects.get('Cube');
C.view_layer.objects.active = cube;
cube.select_set(true);
await bpy.ops.object.mode_set({mode: 'EDIT'}, {object: cube});
return cube.mode;
"#,
    );
    let editing = render(&client, &out("19-acknowledged.png"));
    script(
        &client,
        r#"
const m=D.objects.get("Cube").data;
const co=new Float32Array(m.vertices.length*3);
m.vertices.foreach_get("co",co);
for(let i=0;i<co.length;i+=3) co[i]+=10;
m.vertices.foreach_set("co",co);m.update();
return C.mode;
"#,
    );
    let edit_buffer = render(&client, &out("19-buffer.png"));
    assert_same(
        "the edit mesh wins over unflushed Mesh.vertices",
        &editing,
        &edit_buffer,
        PixelTolerance::EXACT,
    );
    assert!(call(&client, "session.info", json!({}))["gpu"]["mirror"]["changed_ids"].is_null());
    script(
        &client,
        r#"
await bpy.ops.mesh.select_all({action: 'SELECT'});
await bpy.ops.mesh.delete({type: 'VERT'});
return true;
"#,
    );
    let in_edit = render(&client, &out("19-edit-mode.png"));
    assert_changed("an edit made in Edit mode", &before_edit, &in_edit);
    script(
        &client,
        r#"
const cube = D.objects.get('Cube');
C.view_layer.objects.active = cube;
await bpy.ops.object.mode_set({mode: 'OBJECT'}, {object: cube});
return D.objects.get('Cube').data.vertices.length;
"#,
    );
    let in_object = render(&client, &out("19-object-mode.png"));
    assert_same(
        "leaving Edit mode renders the same pixels as staying in it",
        &in_edit,
        &in_object,
        PixelTolerance::EXACT,
    );
    assert_changed("the edit after leaving Edit mode", &before_edit, &in_object);
    // A bulk write has no reversible RNA property journal.
    script(
        &client,
        r#"
        const cube=D.objects.get("Cube");cube.modifiers.clear();
        await bulk.mesh_upload({object:'Cube',
            positions:new Float32Array([-1,-1,0, 1,-1,0, 0,1,0, 0,0,1]),
            face_vertices:new Int32Array([0,2,1,0,1,3,1,2,3,2,0,3]),
            face_sizes:new Int32Array([3,3,3,3])});
        return cube.data.vertices.length;
    "#,
    );
    let uploaded = render(&client, &out("20-bulk.png"));
    assert_changed("bulk.mesh_upload", &in_object, &uploaded);
    assert_eq!(
        call(&client, "session.info", json!({}))["gpu"]["mirror"]["changed_ids"],
        Value::Null
    );

    // An already loaded unpacked image cannot silently change at the
    // worker when a later edit requires another base.
    let texture = out("source.png");
    std::fs::copy(out("20-bulk.png"), &texture).unwrap();
    call(
        &client,
        "script.run",
        json!({"root":root,"code":"const i=D.images.load(params.path);fs.write('source.png','changed after load');return i.name;", "params":{"path":texture}}),
    );

    let err = client
        .call("render.frame", json!({"path":out("stale.png")}))
        .unwrap_err();
    assert!(err.to_string().contains("changed size"), "{err:?}");
    assert!(!out("stale.png").exists());

    eprintln!(
        "author={author}, killed={victim}, final worker={}, edit={:?}",
        worker(&client),
        out("19-object-mode.png")
    );
}

/// The loop the review measured, on one warm EEVEE renderer: a UV foreach_set under a checker
/// material, a BMesh scale, an edit rendered by ba.render.frame inside the script, and a keyed
/// frame_set, each one patched ID that must equal a forced exact sync of the same scene.
///
///   cargo test -p ba-daemon --test render_pixels -- --ignored patched_loops
#[test]
#[ignore = "needs the GPU"]
fn patched_loops_match_a_forced_exact_sync() {
    let root = common::root("pixels-loops");
    std::fs::create_dir_all(root.join("home")).unwrap();
    let prefix = root.join("slots").join("gpu-slot");
    let manager = manager(&root, &prefix);
    let pids = Arc::new(Mutex::new(Vec::new()));
    let _guard = Guard {
        root: root.clone(),
        manager: manager.clone(),
        pids: pids.clone(),
    };
    let out = |name: &str| root.join(name);

    let client = manager.ensure_running(SESSION).expect("author");
    let author = manager.liveness(SESSION).unwrap().pid().unwrap();
    remember(&pids, author);
    let size = json!({"width": WIDTH, "height": HEIGHT, "samples": 4});
    call(&client, "session.reset", size);

    // Hero: a UV sphere under a checker sampled through its UVs. Swing: keyed geometry, so a
    // frame_set moves something visible.
    let built = script(
        &client,
        r#"
const sc = C.scene;
sc.render.engine = 'BLENDER_EEVEE'; sc.eevee.taa_render_samples = 4;
sc.render.resolution_x = 64; sc.render.resolution_y = 36; sc.render.resolution_percentage = 100;
sc.render.film_transparent = false; sc.render.dither_intensity = 0;
sc.view_settings.view_transform = 'Standard'; sc.view_settings.look = 'None';
sc.frame_start = 1; sc.frame_end = 4;
if (!sc.world) sc.world = D.worlds.new('World'); sc.world.use_nodes = true;
sc.world.node_tree.nodes.get('Background').inputs.get('Color').default_value = [0.02, 0.02, 0.03, 1];
await bpy.ops.mesh.primitive_uv_sphere_add({radius: 1.1, location: [0, 0, 1.2]});
const hero = C.active_object; hero.name = 'Hero';
const ink = D.materials.new('Ink'); ink.use_nodes = true;
const tree = ink.node_tree, checker = tree.nodes.new('ShaderNodeTexChecker');
const texco = tree.nodes.new('ShaderNodeTexCoord');
checker.inputs.get('Scale').default_value = 5;
checker.inputs.get('Color1').default_value = [0.92, 0.55, 0.10, 1];
checker.inputs.get('Color2').default_value = [0.04, 0.16, 0.42, 1];
tree.links.new(texco.outputs.get('UV'), checker.inputs.get('Vector'));
tree.links.new(checker.outputs.get('Color'), tree.nodes.get('Principled BSDF').inputs.get('Base Color'));
hero.data.materials.append(ink);
await bpy.ops.mesh.primitive_cube_add({size: 0.9});
const swing = C.active_object; swing.name = 'Swing';
for (let f = 1; f <= 4; f++) {
  swing.location = [1.8, -1.2 + 2.4 * (f - 1) / 3, 0.95];
  swing.keyframe_insert('location', {frame: f});
}
const cam = D.objects.new('Cam', D.cameras.new('Cam')); sc.collection.objects.link(cam);
cam.location = [0, -8, 3.2];
cam.rotation_euler = Vector([0, 0.8, 1]).sub(cam.location).to_track_quat('-Z', 'Y').to_euler();
cam.data.lens = 45; sc.camera = cam;
const key = D.objects.new('Key', D.lights.new('Key', 'POINT')); sc.collection.objects.link(key);
key.location = [3.5, -5, 6]; key.data.energy = 2600;
C.scene.frame_set(1);
return [sc.render.engine, hero.data.uv_layers.length];
"#,
    );
    assert_eq!(built, json!(["BLENDER_EEVEE", 1]), "scene: {built}");

    let first = call(&client, "render.frame", json!({"path": out("00-base.png")}));
    assert_eq!(first["engine"], "BLENDER_EEVEE", "{first}");
    assert_eq!(first["device"], "GPU", "{first}");
    let base = Shot::read(&out("00-base.png"));
    assert_eq!(applied_ids(&client), Value::Null, "not a base");
    let warm = worker(&client);
    assert_ne!(warm, author, "the frame came from the author, not a worker");
    remember(&pids, warm);

    // UV: the layer is compressed and slid in u, so the checker's stripes move.
    script(
        &client,
        r#"
const layer = D.objects.get('Hero').data.uv_layers.get(0).data;
const uv = new Float32Array(layer.length * 2); layer.foreach_get('uv', uv);
for (let i = 0; i < uv.length; i += 2) uv[i] = uv[i] * 0.6 + 0.2;
layer.foreach_set('uv', uv);
return D.objects.get('Hero').data.loops.length;
"#,
    );
    let uv = patched_loop("uv-foreach-set", &client, &base, &root);

    // BMesh: one curated position operation on the sphere's vertices, 1.1 tall either way.
    let scaled = call(
        &client,
        "mesh.bmesh_ops",
        json!({"object": "Hero", "ops": [{"op": "scale_verts", "scale": [1.0, 1.0, 0.75]}]}),
    );
    let z = scaled["bbox"]["dimensions"][2].as_f64().unwrap_or_default();
    assert!((z - 1.65).abs() < 0.02, "z after scale_verts: {z}");
    let bmesh = patched_loop("bmesh-scale", &client, &uv, &root);

    // The documented agent loop: the edit and the render in one script, one round trip.
    let nested = out("03-nested.png");
    let reply = call(
        &client,
        "script.run",
        json!({"code": "const hero = D.objects.get('Hero'); \
                        hero.rotation_euler = [0.35, 0.2, 0.4]; \
                        const shot = await ba.render.frame({path: params.path}); return shot;",
               "params": {"path": &nested}}),
    );
    assert!(nested.is_file(), "no in-script frame: {reply}");
    let turned = Shot::read(&nested);
    assert_patched("in-script", &client, &bmesh, &turned, &root);

    // A keyed frame_set: the Swing cube moves, and the delta is only the frame transition.
    let frame = script(
        &client,
        "C.scene.frame_set(3); return C.scene.frame_current",
    );
    assert_eq!(frame, json!(3), "frame_set did not move the scene");
    let keyed = patched_loop("frame-set", &client, &turned, &root);

    assert_eq!(worker(&client), warm, "a loop left the warm renderer");
    eprintln!(
        "warm EEVEE worker {warm}: four patched loops matched, last {}",
        keyed.path.display()
    );
}
/// A single staged write has neither a rollback file nor a nested render. The
/// committed patch must still replace the old pose on the same renderer.
#[test]
#[ignore = "needs the GPU"]
fn staged_position_reaches_the_warm_renderer() {
    let root = common::root("staged-pose");
    std::fs::create_dir_all(root.join("home")).unwrap();
    let manager = manager(&root, &root.join("slots/gpu-slot"));
    let pids = Arc::new(Mutex::new(Vec::new()));
    let _guard = Guard {
        root: root.clone(),
        manager: manager.clone(),
        pids: pids.clone(),
    };
    let client = manager.ensure_running(SESSION).expect("author");
    remember(&pids, manager.liveness(SESSION).unwrap().pid().unwrap());
    call(
        &client,
        "session.reset",
        json!({"width":WIDTH,"height":HEIGHT,"samples":4}),
    );
    script(
        &client,
        r#"
        const sc=C.scene;
        sc.render.engine='BLENDER_EEVEE'; sc.eevee.taa_render_samples=4;
        sc.render.film_transparent=true; sc.render.dither_intensity=0;
        bpy.ops.mesh.primitive_cube_add({size:1.5}); C.object.name='P';
        const cam=D.objects.new('Cam',D.cameras.new('Cam'));
        sc.collection.objects.link(cam); sc.camera=cam;
        cam.location.z=10; cam.data.type='ORTHO'; cam.data.ortho_scale=8;
        return true;
    "#,
    );
    // Before the first frame no renderer has run: the fingerprint keys the session's GPU class,
    // and taking it starts none. The author never holds the GPU itself.
    let producer = || call(&client, "session.info", json!({"producer":true}));
    let cold = producer();
    assert_eq!(
        cold["producer"]["renderer"], "gpu session, nothing rendered on a GPU yet",
        "{cold}"
    );
    assert!(cold["gpu"]["worker_pid"].is_null(), "{cold}");
    assert_eq!(cold["gpu"]["authoring_enabled"], false);
    common::assert_gpu_free(manager.liveness(SESSION).unwrap().pid().unwrap());
    let base = render_current(&client, &root.join("base.png"));
    // The renderer that ran now keys the recipe; the scene part is the same.
    let first = producer();
    assert!(first["producer"]["renderer"]["gpu"].is_array(), "{first}");
    assert_ne!(first["producer"]["gpu"], cold["producer"]["gpu"], "{first}");
    assert_eq!(first["producer"]["content"], cold["producer"]["content"]);
    // A further render changes mirror state, not the fingerprint.
    render_current(&client, &root.join("again.png"));
    assert_eq!(producer()["producer"], first["producer"]);
    let warm = worker(&client);
    remember(&pids, warm);
    let edit = call(
        &client,
        "script.run",
        json!({"code":"D.objects.get('P').location.x = 2;"}),
    );
    assert_eq!(edit["changed"]["objects"]["changed_names"], json!(["P"]));
    let moved = patched_loop("staged", &client, &base, &root);
    // The edit changed the scene part; the same warm renderer still keys the GPU part.
    assert_eq!(producer()["producer"]["gpu"], first["producer"]["gpu"]);
    let path = root.join("post.png");
    // Hold this private session's only admission slot past the script budget.
    // The editor must see the renderer queue and still start the next post step.
    let slot = ba_supervisor::gpu_slot::try_acquire(&root.join("slots/gpu-slot"), 1)
        .unwrap()
        .expect("private slot");
    let budget = 2000;
    let result = std::thread::scope(|threads| {
        let request = threads.spawn(|| {
            call(
                &client,
                "script.run",
                json!({
                    "code":"D.objects.get('P').location.x = -2;",
                    "timeout_ms":budget,
                    "post":{"preview":{"path":path},"checkpoint":"approved"}
                }),
            )
        });
        let queued = common::wait_for(Duration::from_secs(30), || {
            client.ping().is_ok_and(|info| {
                info["gpu_queue"]["waited_ms"]
                    .as_u64()
                    .is_some_and(|ms| ms > budget)
            })
        });
        drop(slot);
        let reply = request.join().unwrap();
        assert!(queued, "renderer didn't report its wait: {reply}");
        reply
    });
    assert_eq!(result["post"]["checkpoint"]["name"], "approved", "{result}");
    let preview = &result["post"]["preview"];
    assert!(
        preview["gpu_wait_ms"].as_f64().unwrap_or_default() > 0.0,
        "{result}"
    );
    assert_eq!(preview["first_render_in_session"], false, "{result}");
    let post = Shot::read(&path);
    assert_patched("post", &client, &moved, &post, &root);
    assert!(
        result["post"]["preview"]["render_ms"].is_number(),
        "{result}"
    );
    assert_eq!(worker(&client), warm);
}

/// v0.6.0 bench A4:63–64: one light's energy and a `copy: true` save, then a frame. A copy save
/// changes nothing a render reads, so the warm renderer keeps its base and applies one patched
/// ID, top-level and inside a script, and every patched frame equals a forced exact reload.
#[test]
#[ignore = "needs the GPU"]
fn a_copy_save_keeps_the_warm_renderer_patching() {
    let root = common::root("save-copy");
    std::fs::create_dir_all(root.join("home")).unwrap();
    let manager = manager(&root, &root.join("slots/gpu-slot"));
    let pids = Arc::new(Mutex::new(Vec::new()));
    let _guard = Guard {
        root: root.clone(),
        manager: manager.clone(),
        pids: pids.clone(),
    };
    let client = manager.ensure_running(SESSION).expect("author");
    remember(&pids, manager.liveness(SESSION).unwrap().pid().unwrap());
    call(
        &client,
        "session.reset",
        json!({"width":WIDTH,"height":HEIGHT,"samples":4}),
    );
    script(
        &client,
        r#"
        const sc=C.scene;
        sc.render.engine='BLENDER_EEVEE'; sc.eevee.taa_render_samples=4;
        sc.render.dither_intensity=0;
        if(sc.world) sc.world.color=[0,0,0];
        bpy.ops.mesh.primitive_cube_add({size:1.5}); C.object.name='P';
        const lamp=D.objects.new('Lamp',D.lights.new('Lamp','AREA'));
        sc.collection.objects.link(lamp); lamp.location=[0,0,4]; lamp.data.energy=100;
        const cam=D.objects.new('Cam',D.cameras.new('Cam'));
        sc.collection.objects.link(cam); sc.camera=cam;
        cam.location.z=10; cam.data.type='ORTHO'; cam.data.ortho_scale=8;
        return true;
    "#,
    );
    let base = render_current(&client, &root.join("base.png"));
    let warm = worker(&client);
    remember(&pids, warm);

    // Top-level: the edit, then session.save {copy: true}, then a direct frame.
    script(&client, "D.lights.get('Lamp').energy = 1000; return true;");
    call(
        &client,
        "session.save",
        json!({"path": root.join("top.blend"), "copy": true}),
    );
    let top = patched_loop("save-top", &client, &base, &root);

    // The bench's script: the edit and the copy save together, then a direct frame.
    call(
        &client,
        "script.run",
        json!({"code": "D.lights.get('Lamp').energy = 10;
                        await ba.session.save({path: params.path, copy: true});
                        return true;",
               "params": {"path": root.join("script.blend")}}),
    );
    let direct = patched_loop("save-direct", &client, &top, &root);

    // Inline: the same, with the frame rendered inside the saving script.
    let path = root.join("save-inline.png");
    call(
        &client,
        "script.run",
        json!({"code": "D.lights.get('Lamp').energy = 400;
                        await ba.session.save({path: params.save, copy: true});
                        return await ba.render.frame({path: params.path});",
               "params": {"save": root.join("inline.blend"), "path": path}}),
    );
    let inline = Shot::read(&path);
    assert_patched("save-inline", &client, &direct, &inline, &root);
    assert_eq!(worker(&client), warm, "one warm renderer throughout");
}
