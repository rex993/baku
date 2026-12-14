//! camera.fit with points or a reference image: the camera from 2D-3D correspondences. A parented camera with lens
//! shift and a non-default rotation mode is moved and zoomed away from a known pose; the solve
//! recovers that pose and lens from pixels that bpy_extras' world_to_camera_view gives at it
//! (so the solve's projection is the one scripts and camera.project use), reports it as the
//! camera's own properties, and apply writes exactly those. What cannot determine a camera is
//! refused with the reason. GPU-free, on the shared engine.
#![cfg(feature = "script")]

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::{BaConfig, CommandError};
use ba_spec::SpecRegistry;
use blender_sys::{BlenderEngine, shared_engine};
use serde_json::{Value, json};

struct Session<'a> {
    eng: &'a BlenderEngine,
    handlers: HandlerRegistry,
    specs: SpecRegistry,
    state: SessionState,
    cfg: BaConfig,
}

impl<'a> Session<'a> {
    fn new(eng: &'a BlenderEngine, name: &str) -> Self {
        let mut s = Self {
            eng,
            handlers: HandlerRegistry::new(),
            specs: SpecRegistry::load_all(),
            state: SessionState::new(name),
            cfg: BaConfig::default(),
        };
        s.ok("session.reset", json!({}));
        s
    }

    fn call(&mut self, cmd: &str, params: Value) -> Result<Value, CommandError> {
        self.handlers.dispatch(
            cmd,
            &params,
            self.eng,
            &mut self.state,
            &mut self.cfg,
            &self.specs,
        )
    }

    fn ok(&mut self, cmd: &str, params: Value) -> Value {
        self.call(cmd, params.clone())
            .unwrap_or_else(|e| panic!("{cmd} {params} failed: {e:?}"))
    }

    fn script(&mut self, code: &str) -> Value {
        self.ok("script.run", json!({"code": code}))["result"].take()
    }
}

fn floats(v: &Value) -> Vec<f64> {
    v.as_array()
        .unwrap_or_else(|| panic!("not a list: {v}"))
        .iter()
        .map(|x| x.as_f64().unwrap())
        .collect()
}

fn close(a: &Value, b: &Value, tol: f64, what: &str) {
    let (a, b) = (floats(a), floats(b));
    assert_eq!(a.len(), b.len(), "{what}: {a:?} vs {b:?}");
    for (x, y) in a.iter().zip(&b) {
        assert!((x - y).abs() <= tol, "{what}: {a:?} vs {b:?}");
    }
}

/// A rig empty carrying a camera (rotation mode YXZ, shift, sensor fit VERTICAL), twelve world
/// points around the origin, and their pixels from the camera at its true pose.
const BUILD: &str = r#"import { world_to_camera_view } from 'bpy_extras.object_utils';
const s = C.scene;
s.render.resolution_x = 640; s.render.resolution_y = 480; s.render.resolution_percentage = 100;
const rig = D.objects.new("Rig", null); s.collection.objects.link(rig);
rig.location = [1.0, -2.0, 0.5]; rig.rotation_euler = [0.0, 0.0, 0.4];
const cd = D.cameras.new("Cam");
cd.lens = 38.0; cd.shift_x = 0.06; cd.shift_y = -0.04; cd.sensor_fit = "VERTICAL"; cd.sensor_height = 24.0;
const cam = D.objects.new("Cam", cd); s.collection.objects.link(cam);
cam.parent = rig; cam.rotation_mode = "YXZ";
cam.location = [3.0, -6.0, 2.5]; cam.rotation_euler = [1.2, 0.3, 0.35];
s.camera = cam;
const me = D.meshes.new("Box");
me.from_pydata([[-1, -1, 0], [1, -1, 0], [1, 1, 0], [-1, 1, 0], [-1, -1, 1.5], [1, -1, 1.5], [1, 1, 1.5], [-1, 1, 1.5]], [], []);
const box = D.objects.new("Box", me); s.collection.objects.link(box);
box.location = [0.5, 0.5, 0.0];
C.view_layer.update();
const world = [[0, 0, 0], [2, 0, 0], [0, 2, 0], [-1.5, 1, 0.2], [1, -1.5, 1.8], [-0.5, -0.8, 2.4],
               [2.2, 1.7, 0.9], [-1.8, -1.2, 1.1], [0.4, 2.6, 2.0]];
const pixel = (co) => { const v = world_to_camera_view(s, cam, Vector(co)); return [v.x * 640, (1 - v.y) * 480]; };
const truth = { location: cam.location.toArray(), rotation: cam.rotation_euler.toArray(), lens: cd.lens,
  points: world.map((w) => ({ world: w, pixel: pixel(w) })),
  vertices: [0, 2, 6].map((i) => ({ object: "Box", vertex: i, pixel: pixel(box.matrix_world.matmul(me.vertices[i].co).toArray()) })) };
// The start: moved, turned and zoomed away from the truth.
cam.location = [2.2, -7.5, 1.6]; cam.rotation_euler = [1.05, 0.15, 0.6]; cd.lens = 30.0;
C.view_layer.update();
return truth;"#;

#[test]
fn points_solve_recovers_a_known_camera_and_apply_writes_it() {
    shared_engine(|eng| {
        let mut s = Session::new(eng, "teartest-camera-fit-points");
        let truth = s.script(BUILD);
        let mut points: Vec<Value> = truth["points"].as_array().unwrap().clone();
        points.extend(truth["vertices"].as_array().unwrap().iter().cloned());

        let dry = s.ok(
            "camera.fit",
            json!({"points": points, "solve": "pose_lens"}),
        );
        assert_eq!(dry["applied"], json!(false), "{dry}");
        assert_eq!(dry["rotation_mode"], json!("YXZ"), "{dry}");
        assert!(dry["rms_px"].as_f64().unwrap() < 1e-3, "{dry}");
        assert!(dry["rms_px_before"].as_f64().unwrap() > 10.0, "{dry}");
        assert_eq!(dry["residual_px"].as_array().unwrap().len(), 12, "{dry}");
        // The camera's own (parent-space) properties, as they were at the truth.
        close(&dry["location"], &truth["location"], 1e-4, "location");
        close(
            &dry["rotation_euler"],
            &truth["rotation"],
            1e-4,
            "rotation_euler",
        );
        assert!((dry["lens"].as_f64().unwrap() - 38.0).abs() < 1e-3, "{dry}");
        // A dry run leaves the camera where it was.
        let unchanged =
            s.script("return [C.scene.camera.location.toArray(), C.scene.camera.data.lens];");
        close(
            &unchanged[0],
            &json!([2.2, -7.5, 1.6]),
            1e-6,
            "dry run location",
        );

        let applied = s.ok(
            "camera.fit",
            json!({"points": points, "solve": "pose_lens", "apply": true}),
        );
        assert_eq!(applied["applied"], json!(true), "{applied}");
        let now = s.script(
            "const c = C.scene.camera; return [c.location.toArray(), c.rotation_euler.toArray(), c.data.lens];",
        );
        // apply writes what the dry run reported.
        close(&now[0], &dry["location"], 1e-4, "applied location");
        close(&now[1], &dry["rotation_euler"], 1e-4, "applied rotation");
        assert!((now[2].as_f64().unwrap() - dry["lens"].as_f64().unwrap()).abs() < 1e-3);
        // From the solved camera the points are already at their pixels.
        let again = s.ok("camera.fit", json!({"points": points, "solve": "pose"}));
        assert!(again["rms_px_before"].as_f64().unwrap() < 1e-3, "{again}");

        // Lens alone, the pose kept: zoom back to the true focal length from the true pose.
        s.script("C.scene.camera.data.lens = 50.0; return 0;");
        let lens = s.ok("camera.fit", json!({"points": points, "solve": "lens"}));
        assert!(
            (lens["lens"].as_f64().unwrap() - 38.0).abs() < 1e-3,
            "{lens}"
        );
        close(
            &lens["location"],
            &truth["location"],
            1e-4,
            "lens solve keeps the location",
        );
    });
}

#[test]
fn points_solve_refuses_what_does_not_determine_a_camera() {
    shared_engine(|eng| {
        let mut s = Session::new(eng, "teartest-camera-fit-points-refusals");
        let truth = s.script(BUILD);
        let points = truth["points"].as_array().unwrap().clone();
        let reason = |s: &mut Session, params: Value| -> String {
            let e = s
                .call("camera.fit", params.clone())
                .err()
                .unwrap_or_else(|| panic!("{params} answered"));
            format!("{:?} {}", e.code, e.message)
        };
        let few = reason(&mut s, json!({"points": points[..3]}));
        assert!(few.contains("at least 4"), "{few}");
        // Points on one plane (z = 0) with the lens free.
        let flat: Vec<Value> = points
            .iter()
            .filter(|p| p["world"][2].as_f64() == Some(0.0))
            .cloned()
            .collect();
        let mut flat6 = flat.clone();
        flat6.extend(flat.iter().map(|p| {
            let mut q = p.clone();
            q["world"][0] = json!(p["world"][0].as_f64().unwrap() + 0.5);
            q
        }));
        let plane = reason(&mut s, json!({"points": flat6, "solve": "pose_lens"}));
        assert!(plane.contains("one plane"), "{plane}");
        let line: Vec<Value> = (0..5)
            .map(|i| json!({"world": [i as f64, 0.0, 0.0], "pixel": [100.0 + 10.0 * i as f64, 200.0]}))
            .collect();
        let on_line = reason(&mut s, json!({"points": line}));
        assert!(on_line.contains("one line"), "{on_line}");
        let mixed = reason(&mut s, json!({"points": points, "objects": ["Box"]}));
        assert!(mixed.contains("objects"), "{mixed}");
        let vertex = reason(
            &mut s,
            json!({"points": [{"object": "Box", "vertex": 99, "pixel": [1, 1]}]}),
        );
        assert!(vertex.contains("vertex 99"), "{vertex}");
    });
}

/// A textured room (emission shaders with noise textures: no lights, no sampling noise) seen by
/// a camera at a known pose; the start camera is moved and turned off it.
const ROOM: &str = r#"const s = C.scene;
s.render.engine = "CYCLES"; s.cycles.samples = 4; s.cycles.device = "CPU";
s.render.resolution_x = 320; s.render.resolution_y = 240; s.render.resolution_percentage = 100;
if (s.world) { s.world.color = [0, 0, 0]; }
const textured = (name, scale) => {
  const m = D.materials.new(name);
  const nt = m.node_tree;
  const out = nt.nodes.get("Material Output");
  for (const n of [...nt.nodes]) { if (n !== out) nt.nodes.remove(n); }
  const tex = nt.nodes.new("ShaderNodeTexNoise"); tex.inputs.get("Scale").default_value = scale;
  tex.inputs.get("Detail").default_value = 15.0; tex.inputs.get("Roughness").default_value = 0.75;
  const em = nt.nodes.new("ShaderNodeEmission");
  nt.links.new(tex.outputs.get("Color"), em.inputs.get("Color"));
  nt.links.new(em.outputs.get("Emission"), out.inputs.get("Surface"));
  return m;
};
const box = (name, loc, size, scale) => {
  const me = D.meshes.new(name);
  const [x, y, z] = size;
  me.from_pydata([[-x, -y, 0], [x, -y, 0], [x, y, 0], [-x, y, 0], [-x, -y, z], [x, -y, z], [x, y, z], [-x, y, z]], [],
    [[0, 3, 2, 1], [4, 5, 6, 7], [0, 1, 5, 4], [1, 2, 6, 5], [2, 3, 7, 6], [3, 0, 4, 7]]);
  me.materials.append(textured(name, scale));
  const ob = D.objects.new(name, me); s.collection.objects.link(ob); ob.location = loc;
};
box("Floor", [0, 0, -0.1], [5, 5, 0.1], 25.0);
box("WallN", [0, 5, 0], [5, 0.1, 3], 18.0);
box("WallW", [-5, 0, 0], [0.1, 5, 3], 20.0);
box("Crate", [0.5, 0.8, 0], [0.6, 0.6, 1.2], 40.0);
box("Pillar", [-1.6, 2.2, 0], [0.3, 0.3, 2.4], 50.0);
const cd = D.cameras.new("Cam"); cd.lens = 30.0;
const cam = D.objects.new("Cam", cd); s.collection.objects.link(cam); s.camera = cam;
cam.location = [5.0, -5.5, 2.8]; cam.rotation_euler = [1.2, 0.0, 0.75];
C.view_layer.update();
return { location: cam.location.toArray(), rotation: cam.rotation_euler.toArray() };"#;

fn cpu_session<'a>(eng: &'a BlenderEngine, name: &str) -> Session<'a> {
    let mut s = Session::new(eng, name);
    s.cfg.cycles_device = "CPU".into();
    s
}

/// One reference solve from a render of an offset camera lands near the camera that rendered
/// the reference, and a second (after rendering again) closer still; the pose is measured
/// against that known camera.
#[test]
fn reference_solve_moves_the_camera_to_the_reference_view() {
    shared_engine(|eng| {
        let mut s = cpu_session(eng, "teartest-camera-fit-reference");
        let truth = s.script(ROOM);
        let dir = std::env::temp_dir().join(format!("ba_fit_reference_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = |name: &str| dir.join(name).to_string_lossy().into_owned();
        s.ok("render.frame", json!({"path": path("reference.png")}));
        s.script(
            "const c = C.scene.camera; c.location = [5.35, -5.2, 3.05]; c.rotation_euler = [1.16, 0.0, 0.81]; return 0;",
        );
        let error = |s: &mut Session| -> (f64, f64) {
            let now = s.script("const c = C.scene.camera; return [c.location.toArray(), c.rotation_euler.toArray()];");
            let d = |a: &Value, b: &Value| {
                floats(a)
                    .iter()
                    .zip(floats(b))
                    .map(|(x, y)| (x - y).powi(2))
                    .sum::<f64>()
                    .sqrt()
            };
            (
                d(&now[0], &truth["location"]),
                d(&now[1], &truth["rotation"]),
            )
        };
        let start = error(&mut s);
        let mut last = start;
        let mut fits = Vec::new();
        for round in 0..2 {
            let render = path(&format!("round{round}.png"));
            s.ok("render.frame", json!({"path": render}));
            let fit = s.ok(
                "camera.fit",
                json!({"reference": path("reference.png"), "render": render, "apply": true}),
            );
            let now = error(&mut s);
            assert!(
                now.0 < last.0 && now.1 < last.1,
                "round {round}: {last:?} -> {now:?} {fit}"
            );
            assert!(
                fit["rms_px"].as_f64().unwrap() < fit["rms_px_before"].as_f64().unwrap(),
                "{fit}"
            );
            last = now;
            fits.push(fit);
        }
        eprintln!("reference solve: start {start:?} -> {last:?}; {fits:?}");
        // Within a centimetre and a tenth of a degree of the reference camera.
        assert!(
            last.0 < 0.01 && last.1 < 0.1f64.to_radians(),
            "{start:?} -> {last:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    });
}

/// Use the last render with the current camera, then inspect the actual
/// correction. A low solver RMS alone is not a passing image check.
#[test]
fn an_image_guided_edit_closes_the_loop_in_one_call() {
    shared_engine(|eng| {
        let mut s = cpu_session(eng, "teartest-fit-checkpoint");
        s.script(ROOM);
        let work = s.state.scratch_dir.join("shot");
        s.ok("render.frame", json!({"path":work.join("target.png")}));
        s.script("C.scene.camera.location.x += 0.15;");
        s.ok("session.save", json!({"path":work.join("start.blend")}));
        let view = s.ok(
            "render.frame",
            json!({"path":"//start.png","reference":"//target.png"}),
        );
        let before = &view["reference"]["guide"];
        assert_eq!(before["geometry"], "offset", "{before}");
        let run = s.ok("script.run", json!({
            "code":"return (await ba.camera.fit({reference:'//target.png',render:'//start.png',apply:true})).rms_px;",
            "root":"//",
            "post":{"save":"//take.blend","preview":{"reference":"//target.png"},
                    "log":{"path":"takes.jsonl","entry":{"reason":"correct horizontal drift"}}}
        }));
        assert!(run["post"].get("error").is_none(), "{run}");
        assert_eq!(run["summary"]["calls"], 1);
        let after = &run["post"]["preview"]["reference"]["guide"];
        assert!(
            after["mae8"].as_f64().unwrap() < before["mae8"].as_f64().unwrap(),
            "{before} -> {after}"
        );
        assert_eq!(run["previews"].as_array().unwrap().len(), 1);
        s.ok("session.open", json!({"path":work.join("take.blend")}));
        let replay = s.ok(
            "render.frame",
            json!({"path":"//replay.png","reference":"//target.png","attach":"none"}),
        );
        assert_eq!(*after, replay["reference"]["guide"]);
    });
}

/// A reference without texture has nothing to match: refused with that reason.
#[test]
fn reference_without_texture_is_refused() {
    shared_engine(|eng| {
        let mut s = cpu_session(eng, "teartest-camera-fit-reference-flat");
        s.script(ROOM);
        let dir =
            std::env::temp_dir().join(format!("ba_fit_reference_flat_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let render = dir.join("render.png");
        let flat = dir.join("flat.png");
        s.ok("render.frame", json!({"path": render.to_string_lossy()}));
        image::RgbImage::from_pixel(320, 240, image::Rgb([128, 128, 128]))
            .save(&flat)
            .unwrap();
        let e = s
            .call(
                "camera.fit",
                json!({"reference": flat.to_string_lossy(), "render": render.to_string_lossy()}),
            )
            .expect_err("a flat reference answered");
        assert!(e.message.contains("no texture"), "{e:?}");
        let _ = std::fs::remove_dir_all(&dir);
    });
}

/// The room with a near occluder: a textured pillar 1.4 m in front of the reference camera, off
/// to the right, so its parallax disagrees with the room's when the camera moves.
const OCCLUDER: &str = r#"const cam = C.scene.camera;
const me = D.meshes.new("Pillar");
const [x, y, z] = [0.12, 0.12, 1.6];
me.from_pydata([[-x, -y, -z], [x, -y, -z], [x, y, -z], [-x, y, -z], [-x, -y, z], [x, -y, z], [x, y, z], [-x, y, z]], [],
  [[0, 3, 2, 1], [4, 5, 6, 7], [0, 1, 5, 4], [1, 2, 6, 5], [2, 3, 7, 6], [3, 0, 4, 7]]);
me.materials.append(D.materials.get("Crate"));
const pillar = D.objects.new("Pillar", me); C.scene.collection.objects.link(pillar);
pillar.location = cam.matrix_world.matmul(Vector([0.35, -0.1, -1.4]));
C.view_layer.update();
return pillar.location.toArray();"#;

/// Renders the reference from the scene's camera and returns the script prefix that names it
/// (`goal`), the far start (2.2 m and about 25 degrees off) as `far`, and the camera as `c`.
fn reference_and_far_start(s: &mut Session, reference: &str) -> String {
    s.ok("render.frame", json!({"path": reference}));
    let goal = s.script(
        "const c = C.scene.camera; return [c.location.toArray(), c.rotation_euler.to_quaternion().toArray()];",
    );
    format!(
        "const goal = {{loc: Vector({}), q: Quaternion({})}};
         const far = {{loc: goal.loc.add(Vector([-1.6, -1.2, 0.9])), q: Euler([1.45, 0.0, 0.4]).to_quaternion()}};
         const c = C.scene.camera;",
        goal[0], goal[1]
    )
}

/// From `fraction` of the way between the reference camera and the far start, rounds of render
/// and reference fit (at most five) until the camera is within a centimetre and a tenth of a
/// degree of the reference camera: the error (m, rad) before and after, and the scales of the
/// levels the first fit solved.
fn approach(
    s: &mut Session,
    poses: &str,
    reference: &str,
    render: &dyn Fn(usize) -> String,
    fraction: f64,
) -> ((f64, f64), (f64, f64), Vec<u64>) {
    s.script(&format!(
        "{poses} c.location = goal.loc.lerp(far.loc, {fraction}); c.rotation_euler = goal.q.slerp(far.q, {fraction}).to_euler(); return 0;"
    ));
    let error = |s: &mut Session| -> (f64, f64) {
        let e = s.script(&format!(
            "{poses} return [c.location.sub(goal.loc).length, 2 * Math.acos(Math.min(1, Math.abs(c.rotation_euler.to_quaternion().toArray().reduce((a, v, i) => a + v * goal.q.toArray()[i], 0))))];"
        ));
        (e[0].as_f64().unwrap(), e[1].as_f64().unwrap())
    };
    let start = error(s);
    let (mut now, mut first) = (start, None);
    for round in 0..5 {
        let path = render(round);
        s.ok("render.frame", json!({"path": path}));
        let fit = s.ok(
            "camera.fit",
            json!({"reference": reference, "render": path, "apply": true}),
        );
        first.get_or_insert_with(|| {
            fit["levels"]
                .as_array()
                .unwrap()
                .iter()
                .map(|l| l["scale"].as_u64().unwrap())
                .collect()
        });
        now = error(s);
        if now.0 < 0.01 && now.1 < 0.1f64.to_radians() {
            break;
        }
    }
    (start, now, first.unwrap())
}

/// From 5%, 10% and 20% of the way between the reference camera and a far start (2.2 m and
/// about 25 degrees off), with the near occluder in the reference's view, rounds of render and
/// reference fit land within a centimetre and a tenth of a degree of the reference camera.
#[test]
fn reference_solve_reaches_large_offsets_past_a_near_occluder() {
    shared_engine(|eng| {
        let mut s = cpu_session(eng, "teartest-camera-fit-reference-wide");
        s.script(ROOM);
        s.script(OCCLUDER);
        let dir =
            std::env::temp_dir().join(format!("ba_fit_reference_wide_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = |name: &str| dir.join(name).to_string_lossy().into_owned();
        let poses = reference_and_far_start(&mut s, &path("reference.png"));
        for fraction in [0.05, 0.1, 0.2] {
            let (start, now, _) = approach(
                &mut s,
                &poses,
                &path("reference.png"),
                &|round| path(&format!("{fraction}_{round}.png")),
                fraction,
            );
            assert!(
                now.0 < 0.01 && now.1 < 0.1f64.to_radians(),
                "{fraction} of the way: {start:?} -> {now:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    });
}

/// At 640x480 the pyramid has three levels (factors 4, 2, 1). From 1% of the way to the far
/// start the coarsest level's pose predicts every cell within the finest matcher's reach, so
/// the first fit goes from it straight to the finest; from 30% the coarsest level's residuals
/// are wider and the first fit takes every level. Both then land on the reference camera.
#[test]
fn reference_solve_skips_the_levels_between_when_the_start_is_near() {
    shared_engine(|eng| {
        let mut s = cpu_session(eng, "teartest-camera-fit-reference-levels");
        s.script(ROOM);
        s.script("C.scene.render.resolution_x = 640; C.scene.render.resolution_y = 480; return 0;");
        let dir =
            std::env::temp_dir().join(format!("ba_fit_reference_levels_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = |name: &str| dir.join(name).to_string_lossy().into_owned();
        let poses = reference_and_far_start(&mut s, &path("reference.png"));
        for (fraction, levels) in [(0.01, vec![4, 1]), (0.3, vec![4, 2, 1])] {
            let (start, now, first) = approach(
                &mut s,
                &poses,
                &path("reference.png"),
                &|round| path(&format!("{fraction}_{round}.png")),
                fraction,
            );
            assert_eq!(
                first, levels,
                "{fraction} of the way: the first fit's levels"
            );
            assert!(
                now.0 < 0.01 && now.1 < 0.1f64.to_radians(),
                "{fraction} of the way: {start:?} -> {now:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    });
}
