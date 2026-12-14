//! A save between an edit and the next GPU render.
//!
//! v0.6.0's bench (A4:63–64): one light's energy, `ba.session.save({copy: true})`, then a direct
//! `render.frame`. A copy save changes nothing a render reads, yet every save dropped the warm
//! renderer's acknowledged base, so every checkpoint frame paid a full exact sync. The journal
//! must survive such a save, top-level or in a script, and the patch the renderer then applies
//! must rebuild the author's scene exactly. A save that can change what a render reads (another
//! file location, autopack, live Edit Mode buffers) and a run that throws after saving still
//! fence. A render's elapsed_ms covers the whole call, the editor's sync included.
//!
//! CPU only: a recording stub answers for the renderer, keeps each exact copy it is sent and
//! each patch, and the test replays them onto a fresh copy to compare with the author.
#![cfg(feature = "script")]

use ba_commands::mirror::Delta;
use ba_commands::render_executor::{self, Outcome, RenderExecutor, Scene, Task};
use ba_commands::{HandlerRegistry, SessionState, blend_digest};
use ba_protocol::{BaConfig, CommandError};
use ba_spec::SpecRegistry;
use blender_sys::{BlenderEngine, shared_engine};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

struct Session<'a> {
    eng: &'a BlenderEngine,
    handlers: HandlerRegistry,
    specs: SpecRegistry,
    state: SessionState,
    cfg: BaConfig,
}

impl<'a> Session<'a> {
    fn new(eng: &'a BlenderEngine, name: &str) -> Self {
        let mut session = Self {
            eng,
            handlers: HandlerRegistry::new(),
            specs: SpecRegistry::load_all(),
            state: SessionState::new(name),
            cfg: BaConfig::default(),
        };
        session.ok("session.reset", json!({}));
        session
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
            .unwrap_or_else(|error| panic!("{cmd} {params} failed: {error:?}"))
    }

    fn script(&mut self, code: &str, params: Value) -> Value {
        self.ok("script.run", json!({"code": code, "params": params}))
    }

    fn render(&mut self) -> Value {
        self.ok("render.frame", json!({"engine": "BLENDER_EEVEE"}))
    }

    /// No write in the program: the posted copy itself must fence the live replica.
    fn check_post_fence(&mut self, dir: &Path, log: &RefCell<Log>) {
        assert!(self.state.mirror.active());
        let take = dir.join("posted.blend");
        let receipt = self.ok(
            "script.run",
            json!({"code":"return 1;", "post":{"save":take}}),
        );
        assert_eq!(receipt["post"]["save"]["path"], json!(take), "{receipt}");
        assert!(take.is_file());
        assert!(!self.state.mirror.active(), "{receipt}");
        self.render();
        assert_eq!(log.borrow().kinds().last(), Some(&"exact"));
    }

    fn dir(&self, name: &str) -> PathBuf {
        let dir = self.state.scratch_dir.join(name);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    /// The author's scene as the canonical per-datablock digest a replica must match.
    fn author(&self, at: &Path) -> std::collections::BTreeMap<(String, String), u64> {
        blend_digest::digest_blend_ids(&self.eng.file_save_exact_bytes(at).expect("exact save"))
            .expect("digest the author")
    }
}

/// What the stub renderer was sent.
enum Seen {
    Exact { revision: u64, copy: PathBuf },
    Patch(Delta),
}

#[derive(Default)]
struct Log {
    seen: Vec<Seen>,
    /// When the editor reserved the lane, and when the worker answered: the editor's sync and
    /// the worker's render both lie between them.
    reserved: Option<Instant>,
    answered: Option<Instant>,
}

impl Log {
    fn kinds(&self) -> Vec<&'static str> {
        self.seen
            .iter()
            .map(|seen| match seen {
                Seen::Exact { .. } => "exact",
                Seen::Patch(_) => "patch",
            })
            .collect()
    }
}

/// A renderer that keeps every exact copy and patch, renders nothing, and takes a little time
/// so its own render clock is never zero.
struct Recorder {
    log: Rc<RefCell<Log>>,
    keep: PathBuf,
}

impl RenderExecutor for Recorder {
    fn reserve(&mut self, _config: &BaConfig) -> Result<bool, CommandError> {
        self.log.borrow_mut().reserved = Some(Instant::now());
        Ok(true)
    }

    fn configure(&mut self, _device: &str) -> Result<(), CommandError> {
        Ok(())
    }

    fn execute(&mut self, task: Task) -> Result<Outcome, CommandError> {
        let started = Instant::now();
        let mut log = self.log.borrow_mut();
        let seen = match task.scene {
            Scene::Exact { revision, .. } => {
                let copy = self.keep.join(format!("base-{}.blend", log.seen.len()));
                std::fs::copy(task.scratch.join(".render.blend"), &copy)
                    .expect("keep the staged exact copy");
                Seen::Exact { revision, copy }
            }
            Scene::Patch(delta) => Seen::Patch(delta),
        };
        log.seen.push(seen);
        std::thread::sleep(Duration::from_millis(2));
        let render_ms = started.elapsed().as_secs_f64() * 1000.0;
        log.answered = Some(Instant::now());
        // A worker reports its own clock only: elapsed_ms here is what it saw of the call.
        Ok(Outcome::Rendered(
            json!({"ok": true, "elapsed_ms": 0.0, "render_ms": render_ms}),
        ))
    }

    fn tick(&mut self) {}

    fn identity(&self) -> Option<serde_json::Value> {
        None
    }
}

/// Clears the stub even when an assertion fails: every test shares one engine thread.
struct Installed;

impl Drop for Installed {
    fn drop(&mut self) {
        render_executor::install(None);
    }
}

fn install(s: &Session<'_>, name: &str) -> (Rc<RefCell<Log>>, Installed) {
    let log = Rc::new(RefCell::new(Log::default()));
    render_executor::install(Some(Box::new(Recorder {
        log: log.clone(),
        keep: s.dir(name),
    })));
    (log, Installed)
}

/// Replay what the renderer holds now: its last exact copy, then every later patch, and compare
/// with the author's scene. This replaces the engine's scene, so it ends a test.
fn assert_replica_is_author(s: &mut Session<'_>, log: &Rc<RefCell<Log>>) {
    let at = s.dir("verify").join("author.blend");
    let author = s.author(&at);
    let mut log = log.borrow_mut();
    let last = log
        .seen
        .iter()
        .rposition(|seen| matches!(seen, Seen::Exact { .. }))
        .expect("the renderer was sent an exact copy");
    let mut seen = log.seen.drain(last..);
    let Some(Seen::Exact { revision, copy }) = seen.next() else {
        unreachable!()
    };
    s.eng
        .file_open_copy(&copy)
        .expect("open the replica's base");
    let mut revision = Some(revision);
    for (n, seen) in seen.enumerate() {
        let Seen::Patch(mut delta) = seen else {
            unreachable!()
        };
        assert!(delta.apply(s.eng, revision), "patch {n} applies");
        revision = Some(delta.revision);
    }
    let replica = s.author(&at);
    let diff = blend_digest::diff_id_digests(&author, &replica);
    assert!(
        diff.is_empty(),
        "the replica differs from the author: {diff:?}"
    );
}

const LAMP: &str = "const lamp = D.objects.new('Lamp', D.lights.new('Lamp', 'AREA'));
    C.scene.collection.objects.link(lamp); lamp.data.energy = 100; return 1;";

/// The bench's trace, top-level: one light, a copy save, a direct frame.
#[test]
fn a_copy_save_keeps_the_warm_base_for_a_direct_render() {
    shared_engine(|eng| {
        let mut s = Session::new(eng, "save-mirror-direct");
        let dir = s.dir("direct");
        s.script(LAMP, json!({}));
        let (log, _lane) = install(&s, "direct-lane");
        s.render();

        s.script("D.lights.get('Lamp').energy = 240; return 1;", json!({}));
        s.ok(
            "session.save",
            json!({"path": dir.join("r7.blend"), "copy": true}),
        );
        assert!(s.state.mirror.active(), "a copy save keeps the base");
        s.render();
        assert_eq!(
            log.borrow().kinds(),
            ["exact", "patch"],
            "the frame after a copy save is a patch, not a full sync"
        );
        assert_replica_is_author(&mut s, &log);
    });
}

/// A4:63–64 exactly: the edit and the copy save in one script, then a direct frame.
#[test]
fn a_copy_save_inside_a_script_keeps_the_warm_base() {
    shared_engine(|eng| {
        let mut s = Session::new(eng, "save-mirror-script");
        let dir = s.dir("script");
        s.script(LAMP, json!({}));
        let (log, _lane) = install(&s, "script-lane");
        s.render();

        let saved = s.script(
            "D.lights.get('Lamp').energy = 240;
             await ba.session.save({path: params.path, copy: true});
             return 1;",
            json!({"path": dir.join("r7.blend")}),
        );
        assert_eq!(saved["result"], json!(1));
        assert!(s.state.mirror.active(), "the script exits on a live base");
        s.render();
        assert_eq!(log.borrow().kinds(), ["exact", "patch"]);
        assert_replica_is_author(&mut s, &log);
    });
}

/// A render inside the saving script, then the next script's render: no fence carries over.
#[test]
fn a_nested_render_after_a_copy_save_and_the_next_script_both_patch() {
    shared_engine(|eng| {
        let mut s = Session::new(eng, "save-mirror-nested");
        let dir = s.dir("nested");
        s.script(LAMP, json!({}));
        let (log, _lane) = install(&s, "nested-lane");
        s.render();

        s.script(
            "D.lights.get('Lamp').energy = 240;
             await ba.session.save({path: params.path, copy: true});
             await ba.render.frame({engine: 'BLENDER_EEVEE'});
             return 1;",
            json!({"path": dir.join("r7.blend")}),
        );
        s.script(
            "D.lights.get('Lamp').energy = 120;
             await ba.render.frame({engine: 'BLENDER_EEVEE'});
             return 1;",
            json!({}),
        );
        assert_eq!(log.borrow().kinds(), ["exact", "patch", "patch"]);
        assert_replica_is_author(&mut s, &log);
    });
}

#[test]
fn a_reference_alias_is_refused_before_reserving_the_renderer() {
    shared_engine(|eng| {
        let mut s = Session::new(eng, "save-mirror-ref");
        let dir = s.dir("reference");
        let target = dir.join("ref.png");
        image::RgbImage::new(16, 16).save(&target).unwrap();
        let (log, _lane) = install(&s, "ref-lane");
        for params in [
            json!({
                "engine":"BLENDER_EEVEE","file_format":"PNG",
                "path":dir.join("ref"),"reference":target
            }),
            json!({"engine":"BLENDER_EEVEE","file_format":"JPEG","path":dir.join("f_####.jpg")}),
            json!({"engine":"BLENDER_EEVEE","file_format":"OPEN_EXR","path":dir.join("f_#.exr")}),
        ] {
            let result = s.call("render.frame", params);
            assert!(log.borrow().reserved.is_none(), "must not wake a renderer");
            assert_eq!(
                result.unwrap_err().code,
                ba_protocol::ErrorCode::ValidationError
            );
        }
    });
}

/// A posted copy is published under a different name from its staging file.
/// Neither that publication nor appending the log changes the scene base.
#[test]
fn publishing_a_take_preserves_the_verified_light_patch() {
    shared_engine(|eng| {
        let mut s = Session::new(eng, "save-mirror-post");
        let dir = s.dir("takes");
        s.script(LAMP, json!({}));
        let (log, _lane) = install(&s, "post-lane");
        s.render();
        for energy in [240, 120] {
            let take = dir.join(format!("{energy}.blend"));
            let receipt = s.ok(
                "script.run",
                json!({
                    "root":dir, "code":"D.lights.get('Lamp').energy=params.energy;",
                    "params":{"energy":energy},
                    "post":{"save":take, "log":{"path":"takes.jsonl","entry":{"energy":energy}}}
                }),
            );
            assert!(receipt["post"]["error"].is_null(), "{receipt}");
            assert!(take.is_file());
            s.render();
        }
        assert_eq!(log.borrow().kinds(), ["exact", "patch", "patch"]);
        assert_replica_is_author(&mut s, &log);
    });
}

/// What still fences, each after a control that patches so the fence is the save's own:
/// a non-copy save to another folder (relative paths now resolve against it), a throw after a
/// copy save (the rollback restores a scene no base describes) and autopack (the save packs
/// external files into the scene). A non-copy save over the same file keeps the base.
#[test]
fn saves_that_can_change_render_inputs_still_force_an_exact_sync() {
    shared_engine(|eng| {
        let mut s = Session::new(eng, "save-mirror-fences");
        let a = s.dir("fences-a");
        let b = s.dir("fences-b");
        s.script(LAMP, json!({}));
        // Installed first: a renderer stamps the texture when the script loads it.
        let (log, _lane) = install(&s, "fences-lane");
        s.ok("session.save", json!({"path": a.join("shot.blend")}));
        let tex = a.join("tex.png");
        image::RgbaImage::from_pixel(4, 4, image::Rgba([200, 100, 50, 255]))
            .save(&tex)
            .expect("write the texture");
        s.script(
            "const img = D.images.load(params.tex); img.filepath = '//tex.png'; img.reload();
             img.use_fake_user = true;
             return img.filepath;",
            json!({"tex": tex}),
        );
        s.render();
        let energy = |s: &mut Session<'_>, w: u32| {
            s.script(
                "D.lights.get('Lamp').energy = params.w; return 1;",
                json!({"w": w}),
            );
        };

        // Control: a copy save keeps the base.
        energy(&mut s, 240);
        s.ok(
            "session.save",
            json!({"path": b.join("copy.blend"), "copy": true}),
        );
        s.render();
        // A save over the file the session already has keeps it too.
        energy(&mut s, 220);
        s.ok("session.save", json!({"path": a.join("shot.blend")}));
        s.render();
        // A save to another folder moves what '//tex.png' resolves against.
        energy(&mut s, 200);
        s.ok("session.save", json!({"path": b.join("shot.blend")}));
        assert!(!s.state.mirror.active(), "a moved file fences");
        s.render();
        assert_eq!(log.borrow().kinds(), ["exact", "patch", "patch", "exact"]);

        // A run that throws after a copy save is rolled back: no base describes that scene.
        let failed = s.call(
            "script.run",
            json!({"code": "D.lights.get('Lamp').energy = 60;
                     await ba.session.save({path: params.path, copy: true});
                     throw new Error('after the save');",
                   "params": {"path": b.join("thrown.blend")}}),
        );
        let error = failed.expect_err("the run throws");
        assert_eq!(
            error.details.unwrap_or_default()["rolled_back"],
            json!(true)
        );
        assert!(!s.state.mirror.active(), "a rolled-back run fences");
        s.render();

        // Autopack: the save itself packs the texture into the scene.
        s.script("D.use_autopack = true; return 1;", json!({}));
        s.render();
        energy(&mut s, 180);
        s.ok(
            "session.save",
            json!({"path": b.join("packed.blend"), "copy": true}),
        );
        assert!(!s.state.mirror.active(), "an autopacking save fences");
        let packed = s.script("return !!D.images.get('tex.png').packed_file;", json!({}));
        assert_eq!(packed["result"], json!(true), "the save packed the texture");
        s.render();
        assert_eq!(
            log.borrow().kinds(),
            [
                "exact", "patch", "patch", "exact", "exact", "exact", "exact"
            ]
        );
        s.check_post_fence(&b, &log);
        assert_replica_is_author(&mut s, &log);
    });
}

/// Every save flushes Edit Mode buffers into the mesh (ED_editors_flush_edits). With an object
/// in Edit Mode a save may change what a render reads, so it fences, and the exact copy that
/// follows holds the flushed edit, never the stale mesh.
#[test]
fn a_copy_save_in_edit_mode_fences_and_the_copy_holds_the_edit() {
    shared_engine(|eng| {
        let mut s = Session::new(eng, "save-mirror-edit");
        let dir = s.dir("edit");
        s.script(LAMP, json!({}));
        let (log, _lane) = install(&s, "edit-lane");
        s.render();
        // Control in Object mode.
        s.script("D.lights.get('Lamp').energy = 240; return 1;", json!({}));
        s.ok(
            "session.save",
            json!({"path": dir.join("object.blend"), "copy": true}),
        );
        s.render();

        let editing = s.script(
            "await bpy.ops.mesh.primitive_cube_add({});
             const cube = C.active_object; cube.name = 'Prop'; cube.data.name = 'Shape';
             await bpy.ops.object.mode_set({mode: 'EDIT'});
             await bpy.ops.mesh.select_all({action: 'SELECT'});
             await bpy.ops.mesh.subdivide({number_cuts: 1});
             return [cube.mode, cube.data.vertices.length];",
            json!({}),
        );
        assert_eq!(
            editing["result"],
            json!(["EDIT", 8]),
            "the edit is in the BMesh"
        );
        s.render();
        s.script("D.lights.get('Lamp').energy = 120; return 1;", json!({}));
        s.ok(
            "session.save",
            json!({"path": dir.join("edit.blend"), "copy": true}),
        );
        assert!(
            !s.state.mirror.active(),
            "a save with live Edit Mode buffers fences"
        );
        s.render();
        assert_eq!(log.borrow().kinds(), ["exact", "patch", "exact", "exact"]);
        s.check_post_fence(&dir, &log);

        let last = match log.borrow().seen.last() {
            Some(Seen::Exact { copy, .. }) => copy.clone(),
            _ => unreachable!(),
        };
        assert_replica_is_author(&mut s, &log);
        s.eng.file_open_copy(&last).expect("open the last copy");
        let verts = s.script("return D.meshes.get('Shape').vertices.length;", json!({}));
        assert_eq!(
            verts["result"],
            json!(26),
            "the copy holds the subdivided mesh"
        );
    });
}

/// elapsed_ms is the whole call: it encloses the editor's sync and the worker's render, which
/// lie between the lane's reservation and the worker's answer. The stub's own elapsed_ms is 0.
#[test]
fn render_elapsed_ms_encloses_the_editors_sync_and_the_workers_render() {
    shared_engine(|eng| {
        let mut s = Session::new(eng, "save-mirror-elapsed");
        s.script(LAMP, json!({}));
        let (log, _lane) = install(&s, "elapsed-lane");
        let check = |result: &Value, log: &Rc<RefCell<Log>>, what: &str| {
            let log = log.borrow();
            let span = log
                .answered
                .expect("the worker answered")
                .duration_since(log.reserved.expect("the lane was reserved"))
                .as_secs_f64()
                * 1000.0;
            let elapsed = result["elapsed_ms"].as_f64().expect("elapsed_ms");
            let render = result["render_ms"].as_f64().expect("render_ms");
            // elapsed_ms is rounded to 0.01 ms.
            assert!(
                elapsed + 0.01 >= span && elapsed + 0.01 >= render && span >= render,
                "{what}: elapsed_ms {elapsed} must enclose reserve→answer {span} ms and render_ms {render}"
            );
        };
        let exact = s.render();
        check(&exact, &log, "exact sync");
        s.script("D.lights.get('Lamp').energy = 240; return 1;", json!({}));
        let patch = s.render();
        check(&patch, &log, "patch");
        let nested = s.script(
            "D.lights.get('Lamp').energy = 120;
             return await ba.render.frame({engine: 'BLENDER_EEVEE'});",
            json!({}),
        );
        check(&nested["result"], &log, "in a script");
        assert_eq!(log.borrow().kinds(), ["exact", "patch", "patch"]);
    });
}

/// A library override: every save creates, restores and cleans up override operations
/// (lib_override.cc), which can change overridden values. With any linked library a copy save
/// fences. Controls: before the library a copy save patches; with it, an edit without a save
/// still patches, so the fence is the save's.
#[test]
fn a_copy_save_with_a_library_override_fences() {
    shared_engine(|eng| {
        let mut s = Session::new(eng, "save-mirror-override");
        let dir = s.dir("override");
        let lib = dir.join("lib.blend");
        s.script(
            "const col = D.collections.new('Hero'); C.scene.collection.children.link(col);
             col.objects.link(D.objects.new('HeroOb', D.meshes.new('HeroMesh')));
             await ba.session.save({path: params.lib});
             await ba.session.reset({});
             return 1;",
            json!({"lib": lib}),
        );
        s.script(LAMP, json!({}));
        let (log, _lane) = install(&s, "override-lane");
        s.render();
        let energy = |s: &mut Session<'_>, w: u32| {
            s.script(
                "D.lights.get('Lamp').energy = params.w; return 1;",
                json!({"w": w}),
            );
        };
        energy(&mut s, 240);
        s.ok(
            "session.save",
            json!({"path": dir.join("before.blend"), "copy": true}),
        );
        s.render();

        let linked = s.script(
            "D.libraries.load(params.lib, {collections: ['Hero'], link: true, override: true});
             return [D.libraries.length, D.objects.filter(o => !!o.override_library).length];",
            json!({"lib": lib}),
        );
        assert_eq!(linked["result"], json!([1, 1]), "one library, one override");
        s.render();
        energy(&mut s, 200);
        s.render();
        energy(&mut s, 160);
        s.ok(
            "session.save",
            json!({"path": dir.join("after.blend"), "copy": true}),
        );
        assert!(
            !s.state.mirror.active(),
            "a save with a library override fences"
        );
        s.render();
        assert_eq!(
            log.borrow().kinds(),
            ["exact", "patch", "exact", "patch", "exact"]
        );
        assert_replica_is_author(&mut s, &log);
    });
}

/// An armature whose bones changed: every save runs BKE_pose_ensure on every armature
/// (lib_override.cc:5092-5097), rebuilding a pose flagged POSE_RECALC, a flag RNA cannot read.
/// With any armature a copy save fences. Controls as above.
#[test]
fn a_copy_save_with_an_armature_fences() {
    shared_engine(|eng| {
        let mut s = Session::new(eng, "save-mirror-armature");
        let dir = s.dir("armature");
        s.script(LAMP, json!({}));
        let (log, _lane) = install(&s, "armature-lane");
        s.render();
        let energy = |s: &mut Session<'_>, w: u32| {
            s.script(
                "D.lights.get('Lamp').energy = params.w; return 1;",
                json!({"w": w}),
            );
        };
        energy(&mut s, 240);
        s.ok(
            "session.save",
            json!({"path": dir.join("before.blend"), "copy": true}),
        );
        s.render();

        let rig = s.script(
            "await bpy.ops.object.armature_add({});
             const rig = C.active_object; rig.name = 'Rig';
             await bpy.ops.object.mode_set({mode: 'EDIT'});
             const bone = rig.data.edit_bones.new('Tail'); bone.head = [0, 0, 1]; bone.tail = [0, 0, 2];
             await bpy.ops.object.mode_set({mode: 'OBJECT'});
             return [rig.type, rig.mode, rig.data.bones.length];",
            json!({}),
        );
        assert_eq!(rig["result"], json!(["ARMATURE", "OBJECT", 2]));
        s.render();
        energy(&mut s, 200);
        s.render();
        energy(&mut s, 160);
        s.ok(
            "session.save",
            json!({"path": dir.join("after.blend"), "copy": true}),
        );
        assert!(!s.state.mirror.active(), "a save with an armature fences");
        s.render();
        assert_eq!(
            log.borrow().kinds(),
            ["exact", "patch", "exact", "patch", "exact"]
        );
        s.check_post_fence(&dir, &log);
        assert_replica_is_author(&mut s, &log);
    });
}

/// A view layer out of sync: every write resyncs it (writefile.cc:1818), the save's included.
/// The exact copy that stages a base is such a write, and every edit that can unsync a layer
/// (collection links, exclusion, new objects) is outside the patchable fields and fences on its
/// own, so while a base is live the save's resync has nothing to do. Each such edit fences
/// without a save; a copy save over the base that follows patches and the replica matches.
#[test]
fn edits_that_unsync_the_view_layer_fence_before_any_save() {
    shared_engine(|eng| {
        let mut s = Session::new(eng, "save-mirror-resync");
        let dir = s.dir("resync");
        s.script(LAMP, json!({}));
        let (log, _lane) = install(&s, "resync-lane");
        s.render();
        for edit in [
            "const col = D.collections.new('Props'); C.scene.collection.children.link(col);
             col.objects.link(D.objects.new('Prop', D.meshes.new('PropMesh')));",
            "C.view_layer.layer_collection.children.get('Props').exclude = true;",
            "C.view_layer.layer_collection.children.get('Props').exclude = false;",
            "C.scene.collection.objects.link(D.objects.get('Prop'));",
        ] {
            s.script(&format!("{edit} return 1;"), json!({}));
            assert!(
                !s.state.mirror.active(),
                "unsyncs the view layer, fences: {edit}"
            );
            s.render();
        }
        s.script(
            "D.lights.get('Lamp').energy = 210;
             await ba.session.save({path: params.path, copy: true});
             return 1;",
            json!({"path": dir.join("copy.blend")}),
        );
        assert!(s.state.mirror.active(), "a copy save keeps the base");
        s.render();
        assert_eq!(
            log.borrow().kinds(),
            ["exact", "exact", "exact", "exact", "exact", "patch"]
        );
        let bases = s.script(
            "return C.view_layer.objects.filter(o => o.name === 'Prop').length;",
            json!({}),
        );
        assert_eq!(bases["result"], json!(1), "the new object has one base");
        assert_replica_is_author(&mut s, &log);
    });
}
