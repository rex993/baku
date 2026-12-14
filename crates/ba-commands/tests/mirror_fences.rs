//! What a warm patch must never carry.
//!
//! A lane applies the journal only if every entry rebuilds the author's scene exactly; any other
//! write has to drop the acknowledged base so the next render stages a fresh exact copy. Each
//! case below takes the base the way a full sync does (`render_flush::prepare`, then the exact
//! copy and its global digest) and then makes one write that cannot be carried, followed by the
//! same write where it can be, so a fence cannot pass for a general refusal.
//!
//! Review 150 blocker 1: in Edit mode `mesh.vertices.foreach_set('co', ...)` writes the
//! data-block copy the renderer would apply, while the author's scene renders the edit BMesh.
//! `Id::local` never checked the mode, so the write became a patch and the lane rendered the
//! wrong geometry with a success. It must fence instead. This test fails on the pre-fix code
//! (the coordinate write reports one change) and holds once `vertices()` refuses Edit mode.
//! CPU only: no render, no GPU; the nested case answers with a stub executor.
#![cfg(feature = "script")]

use ba_commands::render_executor::{self, Outcome, RenderExecutor, Scene, Task};
use ba_commands::{HandlerRegistry, SessionState, blend_digest, render_flush};
use ba_protocol::{BaConfig, CommandError};
use ba_spec::SpecRegistry;
use blender_sys::{BlenderEngine, shared_engine};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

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

    /// The program's result.
    fn script(&mut self, code: &str) -> Value {
        self.ok("script.run", json!({"code": code}))["result"].clone()
    }

    /// The full sync's export: flush the live edits, stage the exact copy at `path`, and return
    /// the global digest the lane checks after loading that copy.
    fn stage(&mut self, path: &Path) -> u64 {
        render_flush::prepare(self.eng).expect("flush the live scene");
        let bytes = self
            .eng
            .file_save_exact_bytes(path)
            .expect("the in-memory exact save");
        std::fs::write(path, &bytes).expect("stage the copy");
        blend_digest::digest_blend(&bytes, &[])
            .expect("digest the staged copy")
            .global
    }

    /// The same, as the base a lane accepted: acknowledge only once the copy exists.
    fn base(&mut self, path: &Path) -> u64 {
        let digest = self.stage(path);
        self.state.mirror.acknowledge();
        digest
    }

    /// How many changes a patch would carry; None means the next render is a full sync.
    fn patch(&mut self) -> Option<usize> {
        self.state.mirror.delta().map(|delta| delta.count())
    }

    fn dir(&self, name: &str) -> PathBuf {
        let dir = self.state.scratch_dir.join(name);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }
}

/// A cube of 26 vertices left in Edit mode: the edit lives in the BMesh, and the data-block holds
/// the cube until something flushes it.
fn edit_a_cube(s: &mut Session<'_>) {
    let editing = s.script(
        "await bpy.ops.mesh.primitive_cube_add({});
         const cube = C.active_object;
         cube.name = 'Prop'; cube.data.name = 'Shape';
         await bpy.ops.object.mode_set({mode: 'EDIT'});
         await bpy.ops.mesh.select_all({action: 'SELECT'});
         await bpy.ops.mesh.subdivide({number_cuts: 1});
         return [cube.mode, cube.data.vertices.length];",
    );
    assert_eq!(
        editing,
        json!(["EDIT", 8]),
        "the data-block still holds the cube; the edit is in the BMesh"
    );
}

/// The review's trigger: an acknowledged exact copy in Edit mode, then a raw coordinate write to
/// the data-block and `mesh.update()`. The author's scene keeps rendering the edit mesh, so the
/// write must fence; the pre-fix code records it as a coordinate patch and renders it.
#[test]
fn edit_mode_coordinates_are_not_a_patch() {
    shared_engine(|eng| {
        let mut s = Session::new(eng, "mirror-fences-edit");
        let dir = s.dir("edit");
        edit_a_cube(&mut s);
        let base = s.base(&dir.join("base.blend"));
        let authored = s.script(
            "const v = D.meshes.get('Shape').vertices;
             return [v.length, v[0].co.toArray()];",
        );
        assert_eq!(authored[0], 26, "prepare flushed the edit: {authored}");

        let moved = s.script(
            "const m = D.meshes.get('Shape');
             const co = new Float32Array(m.vertices.length * 3);
             m.vertices.foreach_get('co', co);
             co[1] = 9;
             m.vertices.foreach_set('co', co);
             m.update();
             return m.vertices.length;",
        );
        assert_eq!(moved, json!(26), "the data-block write itself succeeds");
        assert_eq!(
            s.patch(),
            None,
            "an Edit-mode coordinate write is not the author's geometry: it must fence the lane, not patch it"
        );
        assert!(
            !s.state.mirror.active(),
            "the acknowledged base is dropped, so the next render copies the scene"
        );

        // The full sync that follows flushes the edit mesh over the data-block write, so the copy
        // still holds exactly the geometry the lane acknowledged.
        assert_eq!(
            s.stage(&dir.join("after.blend")),
            base,
            "the copy a full sync stages is the base, unchanged by the raw write"
        );
        assert_eq!(
            s.script(
                "const v = D.meshes.get('Shape').vertices;
                 return [v.length, v[0].co.toArray()];"
            ),
            authored,
            "the author's geometry after the flush is the flushed edit mesh"
        );

        // The same write in Object mode is a patch, so the fence above is Edit mode and not a
        // refusal of the write itself.
        assert_eq!(
            s.script(
                "await bpy.ops.object.mode_set({mode: 'OBJECT'}); return C.active_object.mode;"
            ),
            json!("OBJECT")
        );
        s.base(&dir.join("object.blend"));
        let object_mode = s.script(
            "const m = D.meshes.get('Shape');
             const co = new Float32Array(m.vertices.length * 3);
             m.vertices.foreach_get('co', co);
             co[1] = 9;
             m.vertices.foreach_set('co', co);
             m.update();
             return m.vertices[0].co.y;",
        );
        assert_eq!(object_mode, json!(9));
        assert_eq!(
            s.patch(),
            Some(1),
            "in Object mode the same write is what the lane has to apply"
        );
    });
}

/// A negative test for review 150's should-fix: one write the journal carries (a socket value)
/// and one it does not (a node link) reach the same material in one run. The link cannot ride
/// along in a socket-value patch, so the pair must fence.
#[test]
fn a_node_link_beside_a_socket_value_fences() {
    shared_engine(|eng| {
        let mut s = Session::new(eng, "mirror-fences-link");
        let dir = s.dir("link");
        s.script(
            "const mat = D.materials.new('Ink'); mat.use_nodes = true;
             const dial = mat.node_tree.nodes.new('ShaderNodeValue');
             dial.name = 'Dial';
             return mat.node_tree.nodes.length;",
        );
        s.base(&dir.join("base.blend"));

        let edited = s.script(
            "const tree = D.materials.get('Ink').node_tree;
             const bsdf = tree.nodes.get('Principled BSDF');
             bsdf.inputs.get('Base Color').default_value = [0.25, 0.5, 1, 1];
             tree.links.new(tree.nodes.get('Dial').outputs.get(0), bsdf.inputs.get('Roughness'));
             return [tree.links.length > 1, bsdf.inputs.get('Roughness').links.length];",
        );
        assert_eq!(
            edited,
            json!([true, 1]),
            "the socket value and the link both reached the material: {edited}"
        );
        assert_eq!(
            s.patch(),
            None,
            "a node link is not a socket value: the pair must fence rather than patch the value alone"
        );

        // The socket value alone is a warm patch, so the fence above is the link.
        s.base(&dir.join("value.blend"));
        s.script(
            "D.materials.get('Ink').node_tree.nodes.get('Principled BSDF')
                .inputs.get('Base Color').default_value = [0.5, 0.5, 0.5, 1];
             return 1;",
        );
        assert_eq!(s.patch(), Some(1));
    });
}

/// A hidden write after a transform: `hide_render` is not one of the object's transform channels,
/// so a transform-only patch would leave the lane's copy visible. The write must fence the whole
/// run, transform included.
#[test]
fn a_hidden_write_after_a_transform_fences() {
    shared_engine(|eng| {
        let mut s = Session::new(eng, "mirror-fences-hidden");
        let dir = s.dir("hidden");
        s.script(
            "await bpy.ops.mesh.primitive_cube_add({});
             C.active_object.name = 'Prop';
             return 1;",
        );
        s.base(&dir.join("base.blend"));
        let written = s.script(
            "const prop = D.objects.get('Prop');
             prop.location.x = 1.5;
             prop.hide_render = true;
             return [prop.location.x, prop.hide_render];",
        );
        assert_eq!(
            written,
            json!([1.5, true]),
            "the author's scene has both writes: {written}"
        );
        assert_eq!(
            s.patch(),
            None,
            "a hidden write after a transform must fence: a transform-only patch would leave the copy visible"
        );

        // A transform alone is still a patch once a base is acknowledged again.
        s.base(&dir.join("transform.blend"));
        s.script("D.objects.get('Prop').location.y = 2; return 1;");
        assert_eq!(s.patch(), Some(1));
    });
}

/// A lane the test answers for: it records whether a render carried a patch and accepts
/// everything. No pixels, no GPU.
struct Stub {
    patched: Rc<RefCell<Vec<bool>>>,
}

impl RenderExecutor for Stub {
    fn reserve(&mut self, _config: &BaConfig) -> Result<bool, CommandError> {
        Ok(true)
    }

    fn configure(&mut self, _device: &str) -> Result<(), CommandError> {
        Ok(())
    }

    fn execute(&mut self, task: Task) -> Result<Outcome, CommandError> {
        self.patched
            .borrow_mut()
            .push(matches!(task.scene, Scene::Patch(_)));
        Ok(Outcome::Rendered(json!({"ok": true})))
    }

    fn tick(&mut self) {}

    fn identity(&self) -> Option<serde_json::Value> {
        None
    }
}

/// Clears the stub on drop, even when an assertion fails or the run panics: every test shares one
/// engine thread, and an executor left installed there would answer the next test's renders.
struct Installed;

impl Drop for Installed {
    fn drop(&mut self) {
        render_executor::install(None);
    }
}

/// A nested render in a script acknowledges the scene it staged; a later failure rolls the author
/// back to before the run. The acknowledged base describes a scene the author no longer has, so
/// the rollback must drop it. The nested render itself can consume the verified edit.
#[test]
fn a_nested_render_then_a_rollback_keeps_no_base() {
    shared_engine(|eng| {
        let mut s = Session::new(eng, "mirror-fences-nested");
        let dir = s.dir("nested");
        s.script(
            "const mat = D.materials.new('Ink'); mat.use_nodes = true;
             mat.node_tree.nodes.get('Principled BSDF').inputs.get('Base Color').default_value =
                 [0.5, 0.5, 0.5, 1];
             return 1;",
        );
        s.base(&dir.join("base.blend"));

        let patched = Rc::new(RefCell::new(Vec::new()));
        let failed = {
            render_executor::install(Some(Box::new(Stub {
                patched: patched.clone(),
            })));
            let _lane = Installed;
            s.call(
                "script.run",
                json!({"code": r#"
                    const color = D.materials.get('Ink').node_tree.nodes.get('Principled BSDF')
                        .inputs.get('Base Color');
                    color.default_value = [0.25, 0.25, 0.25, 1];
                    await ba.render.frame({engine: 'BLENDER_EEVEE'});
                    throw new Error('stop after the nested render');
                "#}),
            )
        };
        let error = failed.expect_err("the run throws after the render");
        assert!(
            error.message.contains("stop after the nested render"),
            "{error:?}"
        );
        assert_eq!(
            error.details.unwrap_or_default()["rolled_back"],
            json!(true),
            "the author's scene is the pre-run copy"
        );
        assert_eq!(
            *patched.borrow(),
            vec![true],
            "the nested render must see a verified patch"
        );
        assert_eq!(
            s.script(
                "return D.materials.get('Ink').node_tree.nodes.get('Principled BSDF')
                    .inputs.get('Base Color').default_value.toArray();"
            ),
            json!([0.5, 0.5, 0.5, 1]),
            "the rollback restored the socket value"
        );
        assert!(
            !s.state.mirror.active(),
            "the rolled-back scene is not the one the nested render acknowledged"
        );
        assert_eq!(s.patch(), None);

        // A later edit cannot be a patch either: nothing acknowledges the rolled-back scene.
        s.script(
            "D.materials.get('Ink').node_tree.nodes.get('Principled BSDF')
                .inputs.get('Base Color').default_value = [0.25, 0.25, 0.25, 1];
             return 1;",
        );
        assert_eq!(s.patch(), None);
    });
}

#[test]
fn consecutive_nested_edits_have_distinct_verified_checkpoints_and_one_receipt() {
    shared_engine(|eng| {
        let mut s = Session::new(eng, "mirror-consecutive");
        s.script("bpy.ops.mesh.primitive_cube_add();return 1;");
        let dir = s.dir("consecutive");
        s.base(&dir.join("base.blend"));
        let patched = Rc::new(RefCell::new(Vec::new()));
        render_executor::install(Some(Box::new(Stub {
            patched: patched.clone(),
        })));
        let _guard = Installed;
        let result = s.ok(
            "script.run",
            json!({"code":r#"
            const ob=D.objects.get('Cube');
            ob.location.x=1;
            await ba.render.frame({engine:'BLENDER_EEVEE'});
            ob.location.x=2;
            await ba.render.frame({engine:'BLENDER_EEVEE'});
            ob.hide_render=true;
            await ba.render.frame({engine:'BLENDER_EEVEE'});
            ob.location.z=4;
            return ob.location.x;
        "#}),
        );
        assert_eq!(
            result["changed"]["objects"]["changed_names"],
            json!(["Cube"])
        );
        assert_eq!(*patched.borrow(), vec![true, true, false]);
        assert_eq!(
            s.patch(),
            Some(1),
            "the edit after the last nested render is pending"
        );
    });
}

/// A .blend contains the undeformed mesh, not Blender's live cloth cache.
/// Neither an exact export nor a frame transition may reach a GPU worker.
#[test]
fn unbaked_cloth_blocks_exact_and_incremental_gpu_work_before_admission() {
    shared_engine(|eng| {
        let mut s = Session::new(eng, "live-cloth");
        let calls = Rc::new(RefCell::new(Vec::new()));
        render_executor::install(Some(Box::new(Stub {
            patched: calls.clone(),
        })));
        let _guard = Installed;
        s.script(
            r#"
            bpy.ops.mesh.primitive_plane_add({size:2,location:[0,0,3]});
            C.active_object.name='Cape';
            const cloth=C.active_object.modifiers.new('Drape','CLOTH');
            const cam=D.objects.new('Cam',D.cameras.new('Cam'));
            C.scene.collection.objects.link(cam);C.scene.camera=cam;cam.location=[0,0,8];
            C.scene.frame_set(1); C.scene.frame_set(2);
            return cloth.point_cache.is_baked;
        "#,
        );
        let gpu = json!({"engine":"BLENDER_EEVEE","width":32,"height":32,"samples":1});
        for warm in [false, true] {
            if warm {
                // Simulate a previously accepted generation, as when a
                // previously saved cache has since been invalidated.
                s.state.mirror.acknowledge();
                s.script("C.scene.frame_set(3); return C.scene.frame_current;");
            }
            let err = s
                .call("render.frame", gpu.clone())
                .expect_err("live cloth would render undeformed");
            assert_eq!(err.code, ba_protocol::ErrorCode::InvalidState);
            assert!(
                err.message.contains("CLOTH") && err.message.contains("Cape"),
                "{err:?}"
            );
            assert!(!s.state.mirror.active());
            assert!(calls.borrow().is_empty());
        }
        let nested=s.call("script.run",json!({"code":"C.scene.frame_set(4);return await ba.render.frame({engine:'BLENDER_EEVEE'});"})).unwrap_err();
        assert!(nested.message.contains("CLOTH"), "{nested:?}");
        assert!(calls.borrow().is_empty());
        let local=s.ok("render.frame",json!({"engine":"CYCLES","device":"CPU","samples":1,"width":32,"height":32,"path":s.dir("cpu").join("ok.png")}));
        assert_eq!(local["device"], "CPU");
        assert!(calls.borrow().is_empty());
        s.script("D.objects.get('Cape').modifiers.clear();return true;");
        s.ok("render.frame", gpu);
        assert_eq!(*calls.borrow(), vec![false]);
    });
}

#[test]
fn live_physics_and_simulation_zones_are_not_portable() {
    shared_engine(|eng| {
        let calls = Rc::new(RefCell::new(Vec::new()));
        render_executor::install(Some(Box::new(Stub {
            patched: calls.clone(),
        })));
        let _guard = Installed;
        for (kind, setup) in [
            ("SOFT_BODY", "o.modifiers.new('Soft','SOFT_BODY');"),
            ("PARTICLE_SYSTEM", "bpy.ops.object.particle_system_add();"),
            (
                "DYNAMIC_PAINT",
                "o.modifiers.new('Paint','DYNAMIC_PAINT');bpy.ops.dpaint.type_toggle({type:'CANVAS'});",
            ),
            (
                "rigid body",
                "bpy.ops.rigidbody.world_add();bpy.ops.rigidbody.object_add({});",
            ),
            (
                "GeometryNodeSimulationOutput",
                r#"
                const tree=D.node_groups.new('Simulation','GeometryNodeTree');
                const start=tree.nodes.new('GeometryNodeSimulationInput');
                start.pair_with_output(tree.nodes.new('GeometryNodeSimulationOutput'));
                const mod=o.modifiers.new('Geo','NODES');mod.node_group=tree;
            "#,
            ),
        ] {
            let mut s = Session::new(eng, "live-physics");
            s.script(&format!(
                "bpy.ops.mesh.primitive_cube_add();const o=C.active_object;{setup} return 1;"
            ));
            let err = s
                .call("render.frame", json!({"engine":"BLENDER_EEVEE"}))
                .unwrap_err();
            assert_eq!(err.code, ba_protocol::ErrorCode::InvalidState);
            assert!(err.message.contains(kind), "{kind}: {err:?}");
            assert!(calls.borrow().is_empty());
        }
    });
}
