//! The files Baku writes roll back with the scene: a failed atomic script.run puts every file its
//! image.save and fs.write overwrote back byte for byte and removes every file they created, and
//! the images showing them show the restored pixels; snapshot.restore puts them back as they were
//! at the snapshot, leaving (and reporting) a file changed outside Baku since Baku wrote it. A
//! previous state an atomic run cannot keep refuses the write before the file is touched; a run
//! that writes no file keeps nothing and makes no store.
//!
//! No GPU: the bake runs Cycles on the CPU.
#![cfg(feature = "script")]

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::{BaConfig, CommandError};
use ba_spec::SpecRegistry;
use blender_sys::{BlenderEngine, shared_engine};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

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
            cfg: BaConfig {
                gpu: ba_protocol::GpuMode::Off,
                cycles_device: "CPU".into(),
                ..BaConfig::default()
            },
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

    fn run(&mut self, code: &str, params: Value) -> Value {
        self.ok("script.run", json!({"code": code, "params": params}))["result"].clone()
    }

    fn fail(&mut self, code: &str, params: Value, root: Option<&Path>) -> CommandError {
        let mut call = json!({"code": code, "params": params});
        if let Some(root) = root {
            call["root"] = json!(root);
        }
        self.call("script.run", call).expect_err("the run fails")
    }

    fn store(&self) -> PathBuf {
        self.state.scratch_dir.join("file-preimages")
    }
}

fn dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("ba-file-rollback-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::canonicalize(&d).unwrap()
}

/// An image of one colour, `name`, 4x4, saved at `path` and loaded back as image `as_name`.
const MAKE: &str = "const make = (name, rgba) => { const img = D.images.new(name, 4, 4); \
    const px = []; for (let i = 0; i < 16; i++) px.push(...rgba); img.pixels = px; return img; };";

/// The first pixel of image `name`, rounded to 8 bits.
fn first_pixel(s: &mut Session<'_>, name: &str) -> Value {
    s.run(
        "return Array.from(D.images.get(params.name).pixels).slice(0, 4).map(v => Math.round(v * 255));",
        json!({"name": name}),
    )
}

/// A red PNG at `path`, saved without a restore point, and loaded into the scene as "Tex".
fn red_texture(s: &mut Session<'_>, path: &Path) -> Vec<u8> {
    s.run(
        &format!("{MAKE} make('Red', [1, 0, 0, 1]); await ba.image.save({{image: 'Red', path: params.path}}); D.images.load(params.path).name = 'Tex';"),
        json!({"path": path}),
    );
    std::fs::read(path).unwrap()
}

#[test]
fn a_failed_atomic_run_puts_an_overwritten_texture_back_and_the_image_shows_it() {
    shared_engine(|eng| {
        let mut s = Session::new(eng, "test-file-rollback-overwrite");
        let d = dir("overwrite");
        let tex = d.join("tex.png");
        let before = red_texture(&mut s, &tex);
        // image.save writes as Image.save_render does, through the scene's view transform.
        let red = first_pixel(&mut s, "Tex");
        let err = s.fail(
            &format!("{MAKE} make('Blue', [0, 0, 1, 1]); await ba.image.save({{image: 'Blue', path: params.path}}); const t = D.images.get('Tex'); t.reload(); if (t.pixels[2] <= t.pixels[0]) throw Error('not overwritten'); throw Error('boom');"),
            json!({"path": tex}),
            None,
        );
        assert!(err.message.contains("boom"), "{err:?}");
        assert_eq!(
            std::fs::read(&tex).unwrap(),
            before,
            "the texture's bytes are back"
        );
        let details = err.details.clone().unwrap_or_default();
        assert_eq!(details["files"]["restored"], json!([tex]), "{details}");
        assert_eq!(first_pixel(&mut s, "Tex"), red);
        assert!(!s.store().exists(), "nothing is kept once the run is over");
    });
}

#[test]
fn a_failed_atomic_run_removes_the_files_it_created() {
    shared_engine(|eng| {
        let mut s = Session::new(eng, "test-file-rollback-create");
        let d = dir("create");
        s.run(&format!("{MAKE} make('Green', [0, 1, 0, 1]);"), json!({}));
        let (note, png) = (d.join("notes/run.txt"), d.join("out/new.png"));
        let err = s.fail(
            "fs.write('notes/run.txt', 'hello'); await ba.image.save({image: 'Green', path: params.png}); throw Error('boom');",
            json!({"png": png}),
            Some(&d),
        );
        assert!(err.message.contains("boom"), "{err:?}");
        assert!(!note.exists() && !png.exists());
        assert!(
            !d.join("notes").exists() && !d.join("out").exists(),
            "the directories they made go too"
        );
        let details = err.details.clone().unwrap_or_default();
        assert_eq!(
            details["files"]["removed"].as_array().map(Vec::len),
            Some(2),
            "{details}"
        );
        // atomic: false keeps them.
        s.call(
            "script.run",
            json!({"code": "fs.write('kept.txt', 'kept'); throw Error('boom');", "atomic": false, "root": d}),
        )
        .unwrap_err();
        assert_eq!(std::fs::read_to_string(d.join("kept.txt")).unwrap(), "kept");
    });
}

/// A bake reaches disk through image.save (Blender 5.3 bakes into image buffers only).
#[test]
fn a_baked_image_saved_over_a_texture_is_undone_by_a_failed_atomic_run() {
    shared_engine(|eng| {
        let mut s = Session::new(eng, "test-file-rollback-bake");
        let d = dir("bake");
        let tex = d.join("bake.png");
        let before = red_texture(&mut s, &tex);
        let err = s.fail(
            "C.scene.render.engine = 'CYCLES'; C.scene.cycles.samples = 1; C.scene.cycles.device = 'CPU';\
             bpy.ops.mesh.primitive_plane_add({}); const ob = C.active_object;\
             const mat = D.materials.new('M'); mat.use_nodes = true; ob.data.materials.append(mat);\
             const bk = D.images.new('Bk', 8, 8); const n = mat.node_tree.nodes.new('ShaderNodeTexImage'); n.image = bk; mat.node_tree.nodes.active = n;\
             const emit = mat.node_tree.nodes.get('Principled BSDF'); emit.inputs.get('Emission Color').default_value = [0, 1, 0, 1]; emit.inputs.get('Emission Strength').default_value = 1;\
             bpy.ops.object.bake({type: 'EMIT'});\
             await ba.image.save({image: 'Bk', path: params.path}); throw Error('boom');",
            json!({"path": tex}),
            None,
        );
        assert!(err.message.contains("boom"), "{err:?}");
        assert_eq!(std::fs::read(&tex).unwrap(), before);
    });
}

#[test]
fn snapshot_restore_puts_a_texture_back_and_reloads_the_image() {
    shared_engine(|eng| {
        let mut s = Session::new(eng, "test-file-rollback-snapshot");
        let d = dir("snapshot");
        let tex = d.join("tex.png");
        let before = red_texture(&mut s, &tex);
        let red = first_pixel(&mut s, "Tex");
        s.run(&format!("{MAKE} make('Blue', [0, 0, 1, 1]);"), json!({}));
        s.ok("snapshot.save", json!({"name": "before"}));
        s.ok("image.save", json!({"image": "Blue", "path": tex}));
        assert_ne!(std::fs::read(&tex).unwrap(), before);
        s.run("D.images.get('Tex').reload();", json!({}));
        assert_ne!(first_pixel(&mut s, "Tex"), red);
        let out = s.ok("snapshot.restore", json!({"name": "before"}));
        assert_eq!(out["files"]["restored"], json!([tex]), "{out}");
        assert_eq!(std::fs::read(&tex).unwrap(), before);
        assert_eq!(first_pixel(&mut s, "Tex"), red);
        // Still there to restore again after more writes.
        s.ok("image.save", json!({"image": "Blue", "path": tex}));
        s.ok("snapshot.restore", json!({"name": "before"}));
        assert_eq!(std::fs::read(&tex).unwrap(), before);
    });
}

#[test]
fn snapshot_restore_leaves_a_file_changed_outside_baku_and_says_so() {
    shared_engine(|eng| {
        let mut s = Session::new(eng, "test-file-rollback-outside");
        let d = dir("outside");
        let tex = d.join("tex.png");
        red_texture(&mut s, &tex);
        s.run(&format!("{MAKE} make('Blue', [0, 0, 1, 1]);"), json!({}));
        s.ok("snapshot.save", json!({"name": "before"}));
        s.ok("image.save", json!({"image": "Blue", "path": tex}));
        std::fs::write(&tex, b"changed by another program").unwrap();
        let out = s.ok("snapshot.restore", json!({"name": "before"}));
        assert_eq!(out["files"]["changed_outside"], json!([tex]), "{out}");
        assert_eq!(std::fs::read(&tex).unwrap(), b"changed by another program");
    });
}

#[test]
fn a_state_the_run_cannot_keep_refuses_the_write_before_touching_the_file() {
    shared_engine(|eng| {
        let mut s = Session::new(eng, "test-file-rollback-cap");
        let d = dir("cap");
        let tex = d.join("tex.png");
        let before = red_texture(&mut s, &tex);
        s.run(&format!("{MAKE} make('Blue', [0, 0, 1, 1]);"), json!({}));
        s.ok(
            "config.set",
            json!({"file_rollback_max_bytes": 1, "persist": false}),
        );
        let err = s.fail(
            "await ba.image.save({image: 'Blue', path: params.path}); return 'saved';",
            json!({"path": tex}),
            None,
        );
        assert!(err.message.contains("file_rollback_max_bytes"), "{err:?}");
        assert_eq!(
            std::fs::read(&tex).unwrap(),
            before,
            "the file was not touched"
        );
        std::fs::write(d.join("old.txt"), "old").unwrap();
        let err = s.fail("fs.write('old.txt', 'new'); return 1;", json!({}), Some(&d));
        assert!(err.message.contains("file_rollback_max_bytes"), "{err:?}");
        assert_eq!(std::fs::read_to_string(d.join("old.txt")).unwrap(), "old");
        // A file that does not exist yet needs no bytes kept: it is written.
        s.run(
            "await ba.image.save({image: 'Blue', path: params.path});",
            json!({"path": d.join("fresh.png")}),
        );
        assert!(d.join("fresh.png").is_file());
    });
}

/// The fast path: an atomic run that writes no file, with or without a snapshot, keeps nothing
/// and makes no store.
#[test]
fn a_run_that_writes_no_file_keeps_nothing() {
    shared_engine(|eng| {
        let mut s = Session::new(eng, "test-file-rollback-fast");
        s.fail(
            "C.scene.frame_current = 3; throw Error('boom');",
            json!({}),
            None,
        );
        s.run("C.scene.frame_current = 4;", json!({}));
        assert!(!s.store().exists());
        s.ok("snapshot.save", json!({"name": "s"}));
        s.fail(
            "C.scene.frame_current = 5; throw Error('boom');",
            json!({}),
            None,
        );
        let out = s.ok("snapshot.restore", json!({"name": "s"}));
        assert!(!s.store().exists());
        assert!(out.get("files").is_none(), "{out}");
    });
}

/// One file, two spellings: image.save through a symlinked folder or a `..`, fs.write through the
/// root. Both are one journal entry, so the original comes back and nothing is "changed outside".
#[test]
fn every_spelling_of_one_file_rolls_back_as_one() {
    shared_engine(|eng| {
        let mut s = Session::new(eng, "test-file-rollback-spellings");
        let d = dir("spellings");
        std::fs::create_dir_all(d.join("real")).unwrap();
        let tex = d.join("real/tex.png");
        let before = red_texture(&mut s, &tex);
        s.run(&format!("{MAKE} make('Blue', [0, 0, 1, 1]);"), json!({}));
        // A symlinked folder is a second spelling where links can be made.
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut spellings = vec![d.join("real/../real/tex.png")];
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(d.join("real"), d.join("link")).unwrap();
            spellings.push(d.join("link/tex.png"));
        }
        for other in spellings {
            let err = s.fail(
                "await ba.image.save({image: 'Blue', path: params.path}); fs.write('real/tex.png', 'text over it'); throw Error('boom');",
                json!({"path": other}),
                Some(&d),
            );
            assert!(err.message.contains("boom"), "{err:?}");
            assert_eq!(std::fs::read(&tex).unwrap(), before, "{other:?}");
            let files = &err.details.clone().unwrap_or_default()["files"];
            assert!(files.get("changed_outside").is_none(), "{files}");
            assert_eq!(files["restored"], json!([tex]), "{files}");
        }
    });
}

/// A write through a symbolic link writes its target: after a failed run the link is still a
/// link and its target holds the original; through a dangling link, the file it made goes and the
/// link stays as it was.
#[cfg(unix)]
#[test]
fn writes_through_symbolic_links_roll_back_their_targets() {
    shared_engine(|eng| {
        let mut s = Session::new(eng, "test-file-rollback-links");
        let d = dir("links");
        let tex = d.join("tex.png");
        let before = red_texture(&mut s, &tex);
        s.run(&format!("{MAKE} make('Blue', [0, 0, 1, 1]);"), json!({}));
        let (alias, dangling, target) = (
            d.join("alias.png"),
            d.join("dangling.png"),
            d.join("made.png"),
        );
        std::os::unix::fs::symlink(&tex, &alias).unwrap();
        std::os::unix::fs::symlink(&target, &dangling).unwrap();
        let is_link = |p: &Path| {
            std::fs::symlink_metadata(p)
                .unwrap()
                .file_type()
                .is_symlink()
        };
        // A successful write keeps the link a link.
        s.ok(
            "script.run",
            json!({"code": "fs.write('alias.png', 'text');", "root": d}),
        );
        assert!(is_link(&alias));
        std::fs::write(&tex, &before).unwrap();
        for code in [
            "await ba.image.save({image: 'Blue', path: params.alias}); throw Error('boom');",
            "fs.write('alias.png', 'text'); throw Error('boom');",
            "await ba.image.save({image: 'Blue', path: params.dangling}); throw Error('boom');",
            "fs.write('dangling.png', 'text'); throw Error('boom');",
        ] {
            let err = s.fail(
                code,
                json!({"alias": alias, "dangling": dangling}),
                Some(&d),
            );
            assert!(err.message.contains("boom"), "{code}: {err:?}");
            assert!(is_link(&alias) && is_link(&dangling), "{code}");
            assert_eq!(std::fs::read_link(&dangling).unwrap(), target, "{code}");
            assert_eq!(std::fs::read(&tex).unwrap(), before, "{code}");
            assert!(
                !target.exists(),
                "{code}: the file the dangling link pointed at was made and stays"
            );
            let files = &err.details.clone().unwrap_or_default()["files"];
            assert!(files.get("changed_outside").is_none(), "{code}: {files}");
        }
    });
}

#[test]
fn a_failed_run_removes_every_folder_its_writes_made() {
    shared_engine(|eng| {
        let mut s = Session::new(eng, "test-file-rollback-folders");
        let d = dir("folders");
        let err = s.fail(
            "fs.write('new/deeper/a.txt', 'a'); fs.write('new/b.txt', 'b'); fs.write('new/deeper/c.txt', 'c'); throw Error('boom');",
            json!({}),
            Some(&d),
        );
        assert!(err.message.contains("boom"), "{err:?}");
        assert!(!d.join("new").exists());
    });
}

/// snapshot.restore is a scene undo: files Baku made since the snapshot stay (a deliverable such as
/// a saved bake atlas) and are listed; overwritten ones go back.
#[test]
fn snapshot_restore_keeps_new_files_and_lists_them() {
    shared_engine(|eng| {
        let mut s = Session::new(eng, "test-file-rollback-kept");
        let d = dir("kept");
        s.run(&format!("{MAKE} make('Blue', [0, 0, 1, 1]);"), json!({}));
        s.ok("snapshot.save", json!({"name": "before"}));
        let atlas = d.join("atlas.png");
        s.ok("image.save", json!({"image": "Blue", "path": atlas}));
        let out = s.ok("snapshot.restore", json!({"name": "before"}));
        assert!(atlas.is_file());
        assert_eq!(out["files"]["kept_new"], json!([atlas]), "{out}");
    });
}

/// Files go back only once the snapshot opened: a snapshot that cannot be opened changes nothing.
#[test]
fn snapshot_restore_that_cannot_open_changes_no_file() {
    shared_engine(|eng| {
        let mut s = Session::new(eng, "test-file-rollback-open-fails");
        let d = dir("open-fails");
        let tex = d.join("tex.png");
        red_texture(&mut s, &tex);
        s.run(&format!("{MAKE} make('Blue', [0, 0, 1, 1]);"), json!({}));
        s.ok("snapshot.save", json!({"name": "before"}));
        s.ok("image.save", json!({"image": "Blue", "path": tex}));
        let written = std::fs::read(&tex).unwrap();
        std::fs::write(
            s.state.snapshots["before"].path.clone(),
            b"not a blend file",
        )
        .unwrap();
        s.call("snapshot.restore", json!({"name": "before"}))
            .expect_err("the snapshot cannot be opened");
        assert_eq!(std::fs::read(&tex).unwrap(), written);
    });
}

/// Inside an atomic run, snapshot.restore keeps what it overwrites like any write, and refuses
/// before touching anything when it cannot.
#[test]
fn snapshot_restore_in_an_atomic_run_refuses_what_it_cannot_keep() {
    shared_engine(|eng| {
        let mut s = Session::new(eng, "test-file-rollback-restore-in-run");
        let d = dir("restore-in-run");
        let tex = d.join("tex.png");
        red_texture(&mut s, &tex);
        s.run(&format!("{MAKE} make('Blue', [0, 0, 1, 1]);"), json!({}));
        s.ok("snapshot.save", json!({"name": "before"}));
        s.ok("image.save", json!({"image": "Blue", "path": tex}));
        let written = std::fs::read(&tex).unwrap();
        s.ok(
            "config.set",
            json!({"file_rollback_max_bytes": 1, "persist": false}),
        );
        let err = s.fail(
            "await ba.snapshot.restore({name: 'before'}); return 1;",
            json!({}),
            None,
        );
        assert!(err.message.contains("file_rollback_max_bytes"), "{err:?}");
        assert_eq!(std::fs::read(&tex).unwrap(), written);
    });
}

/// A renderer stub: answers every render, renders nothing.
struct Stub;

impl ba_commands::render_executor::RenderExecutor for Stub {
    fn reserve(&mut self, _config: &BaConfig) -> Result<bool, CommandError> {
        Ok(true)
    }
    fn configure(&mut self, _device: &str) -> Result<(), CommandError> {
        Ok(())
    }
    fn execute(
        &mut self,
        _task: ba_commands::render_executor::Task,
    ) -> Result<ba_commands::render_executor::Outcome, CommandError> {
        Ok(ba_commands::render_executor::Outcome::Rendered(
            json!({"ok": true, "elapsed_ms": 0.0, "render_ms": 0.0}),
        ))
    }
    fn tick(&mut self) {}
    fn identity(&self) -> Option<Value> {
        None
    }
}

/// Clears the stub even when an assertion fails: every test shares one engine thread.
struct Installed;

impl Drop for Installed {
    fn drop(&mut self) {
        ba_commands::render_executor::install(None);
    }
}

/// After a rollback put a texture back, the next isolated render takes the restored file as the
/// input it reads instead of refusing it as changed.
#[test]
fn the_next_render_after_a_rollback_reads_the_restored_texture() {
    shared_engine(|eng| {
        let mut s = Session::new(eng, "test-file-rollback-render");
        let d = dir("render");
        let tex = d.join("tex.png");
        ba_commands::render_executor::install(Some(Box::new(Stub)));
        let _installed = Installed;
        let before = red_texture(&mut s, &tex);
        s.run(&format!("{MAKE} make('Blue', [0, 0, 1, 1]);"), json!({}));
        s.ok("render.frame", json!({"engine": "BLENDER_EEVEE"}));
        s.fail(
            "await ba.image.save({image: 'Blue', path: params.path}); throw Error('boom');",
            json!({"path": tex}),
            None,
        );
        assert_eq!(std::fs::read(&tex).unwrap(), before);
        s.ok("render.frame", json!({"engine": "BLENDER_EEVEE"}));
    });
}

/// A texture with a second name (a hard link). Blender writes an image file in place, so
/// image.save through one name changes both; a failed run and a snapshot restore put the original
/// back into the same file, so both names hold it and still share it. fs.write keeps the link too.
#[cfg(unix)]
#[test]
fn hard_linked_textures_come_back_under_every_name() {
    use std::os::unix::fs::MetadataExt;
    shared_engine(|eng| {
        let mut s = Session::new(eng, "test-file-rollback-hard-links");
        let d = dir("hard-links");
        let (tex, other) = (d.join("tex.png"), d.join("other.png"));
        let before = red_texture(&mut s, &tex);
        std::fs::hard_link(&tex, &other).unwrap();
        let inode = std::fs::metadata(&tex).unwrap().ino();
        s.run(&format!("{MAKE} make('Blue', [0, 0, 1, 1]);"), json!({}));
        let both = |label: &str| {
            for name in [&tex, &other] {
                assert_eq!(std::fs::read(name).unwrap(), before, "{label}: {name:?}");
                assert_eq!(
                    std::fs::metadata(name).unwrap().ino(),
                    inode,
                    "{label}: {name:?}"
                );
            }
        };
        for code in [
            "await ba.image.save({image: 'Blue', path: params.path}); throw Error('boom');",
            "await ba.image.save({image: 'Blue', path: params.path}); fs.write('other.png', 'text'); throw Error('boom');",
        ] {
            let err = s.fail(code, json!({"path": tex}), Some(&d));
            assert!(err.message.contains("boom"), "{code}: {err:?}");
            both(code);
            let files = &err.details.clone().unwrap_or_default()["files"];
            assert_eq!(files["restored"], json!([tex]), "{code}: {files}");
            assert!(files.get("changed_outside").is_none(), "{code}: {files}");
        }
        // fs.write writes a hard-linked file in place: both names see the text.
        s.ok(
            "script.run",
            json!({"code": "fs.write('other.png', 'text');", "root": d}),
        );
        assert_eq!(std::fs::read(&tex).unwrap(), b"text");
        assert_eq!(std::fs::metadata(&other).unwrap().ino(), inode);
        std::fs::write(&tex, &before).unwrap();
        // snapshot.restore puts the original back into the same file.
        s.ok("snapshot.save", json!({"name": "before"}));
        s.ok("image.save", json!({"image": "Blue", "path": other}));
        assert_ne!(std::fs::read(&tex).unwrap(), before);
        let out = s.ok("snapshot.restore", json!({"name": "before"}));
        both("snapshot.restore");
        assert_eq!(out["files"]["restored"], json!([other]), "{out}");
    });
}

/// An in-place restore that fails after truncating the file (a full disk or an I/O error part way,
/// injected) keeps the original: its staged sibling holds every byte and is reported, nothing is
/// forgotten when the run ends, and the next restore puts the original back under every name.
#[cfg(unix)]
#[test]
fn a_failed_in_place_restore_keeps_the_original_and_a_retry_restores_it() {
    use std::os::unix::fs::MetadataExt;
    shared_engine(|eng| {
        let mut s = Session::new(eng, "test-file-rollback-in-place-fails");
        let d = dir("in-place-fails");
        let (tex, other) = (d.join("tex.png"), d.join("other.png"));
        let before = red_texture(&mut s, &tex);
        std::fs::hard_link(&tex, &other).unwrap();
        let inode = std::fs::metadata(&tex).unwrap().ino();
        s.run(&format!("{MAKE} make('Blue', [0, 0, 1, 1]);"), json!({}));
        ba_commands::file_rollback::fail_next_in_place_copy();
        let err = s.fail(
            "await ba.image.save({image: 'Blue', path: params.path}); throw Error('boom');",
            json!({"path": tex}),
            None,
        );
        assert!(err.message.contains("boom"), "{err:?}");
        let files = err.details.clone().unwrap_or_default()["files"].clone();
        let row = &files["not_restored"][0];
        assert_eq!(row["path"], json!(tex), "{files}");
        let kept = PathBuf::from(row["kept"].as_str().expect("the kept copy's path"));
        assert_eq!(
            std::fs::read(&kept).unwrap(),
            before,
            "the kept copy holds every byte"
        );
        assert_ne!(std::fs::read(&tex).unwrap(), before);
        // The next restore (a failed run that wrote nothing) tries it again.
        let err = s.fail(
            "C.scene.frame_current = 2; throw Error('again');",
            json!({}),
            None,
        );
        let files = &err.details.clone().unwrap_or_default()["files"];
        assert_eq!(files["restored"], json!([tex]), "{files}");
        for name in [&tex, &other] {
            assert_eq!(std::fs::read(name).unwrap(), before, "{name:?}");
            assert_eq!(std::fs::metadata(name).unwrap().ino(), inode, "{name:?}");
        }
        assert!(
            !kept.exists(),
            "the staged copy goes once the restore succeeded"
        );
    });
}

/// An in-place restore stages the bytes beside the file before it touches it: when that cannot be
/// done (the folder takes no new file, as a full disk would refuse it), the file is left as it is,
/// its kept copy is reported, and a later restore puts the original back.
#[cfg(unix)]
#[test]
fn a_restore_that_cannot_stage_leaves_the_file_untouched() {
    use std::os::unix::fs::PermissionsExt;
    shared_engine(|eng| {
        let mut s = Session::new(eng, "test-file-rollback-stage-fails");
        let d = dir("stage-fails");
        std::fs::create_dir_all(d.join("locked")).unwrap();
        let (tex, other) = (d.join("locked/tex.png"), d.join("other.png"));
        let before = red_texture(&mut s, &tex);
        std::fs::hard_link(&tex, &other).unwrap();
        s.run(&format!("{MAKE} make('Blue', [0, 0, 1, 1]);"), json!({}));
        let set_mode = |mode| {
            std::fs::set_permissions(d.join("locked"), std::fs::Permissions::from_mode(mode))
                .unwrap()
        };
        set_mode(0o555);
        let err = s.fail(
            "await ba.image.save({image: 'Blue', path: params.path}); throw Error('boom');",
            json!({"path": tex}),
            None,
        );
        assert!(err.message.contains("boom"), "{err:?}");
        let written = std::fs::read(&other).unwrap();
        assert_ne!(written, before);
        assert_eq!(
            std::fs::read(&tex).unwrap(),
            written,
            "the file was not touched"
        );
        let files = err.details.clone().unwrap_or_default()["files"].clone();
        let kept = PathBuf::from(files["not_restored"][0]["kept"].as_str().expect("kept"));
        assert_eq!(std::fs::read(&kept).unwrap(), before);
        set_mode(0o755);
        let err = s.fail(
            "C.scene.frame_current = 2; throw Error('again');",
            json!({}),
            None,
        );
        let files = &err.details.clone().unwrap_or_default()["files"];
        assert_eq!(files["restored"], json!([tex]), "{files}");
        assert_eq!(std::fs::read(&tex).unwrap(), before);
        assert_eq!(std::fs::read(&other).unwrap(), before);
    });
}

/// A texture with a second name, snapshots s1 (the original) and s2 (after a first write), then a
/// second write, and a restore of s2 whose in-place copy fails (injected).
#[cfg(unix)]
fn after_a_failed_restore_of_s2(s: &mut Session<'_>, d: &Path) -> (PathBuf, PathBuf, Vec<u8>) {
    let (tex, other) = (d.join("tex.png"), d.join("other.png"));
    let before = red_texture(s, &tex);
    std::fs::hard_link(&tex, &other).unwrap();
    s.run(
        &format!("{MAKE} make('Green', [0, 1, 0, 1]); make('Blue', [0, 0, 1, 1]);"),
        json!({}),
    );
    s.ok("snapshot.save", json!({"name": "s1"}));
    s.ok("image.save", json!({"image": "Green", "path": tex}));
    s.ok("snapshot.save", json!({"name": "s2"}));
    s.ok("image.save", json!({"image": "Blue", "path": tex}));
    ba_commands::file_rollback::fail_next_in_place_copy();
    let out = s.ok("snapshot.restore", json!({"name": "s2"}));
    assert_eq!(out["files"]["not_restored"][0]["path"], json!(tex), "{out}");
    (tex, other, before)
}

/// The retry of a failed restore never stands in for the restore asked for: restoring s1 after a
/// failed restore of s2 puts back s1's file (the original), not s2's.
#[cfg(unix)]
#[test]
fn a_restore_after_a_failed_one_puts_back_the_requested_snapshots_file() {
    shared_engine(|eng| {
        let mut s = Session::new(eng, "test-file-rollback-retry-s1");
        let d = dir("retry-s1");
        let (tex, other, before) = after_a_failed_restore_of_s2(&mut s, &d);
        let out = s.ok("snapshot.restore", json!({"name": "s1"}));
        assert_eq!(out["files"]["restored"], json!([tex]), "{out}");
        assert_eq!(std::fs::read(&tex).unwrap(), before);
        assert_eq!(std::fs::read(&other).unwrap(), before);
    });
}

/// The same with a failed atomic run as the next restore: its rollback puts the file back as the
/// run found it, not as the earlier failed restore was to leave it; s1 still restores the original.
#[cfg(unix)]
#[test]
fn a_failed_run_after_a_failed_restore_puts_back_the_file_it_found() {
    shared_engine(|eng| {
        let mut s = Session::new(eng, "test-file-rollback-retry-run");
        let d = dir("retry-run");
        let (tex, other, before) = after_a_failed_restore_of_s2(&mut s, &d);
        let found = std::fs::read(&tex).unwrap();
        let err = s.fail(
            "await ba.image.save({image: 'Green', path: params.path}); throw Error('boom');",
            json!({"path": tex}),
            None,
        );
        assert!(err.message.contains("boom"), "{err:?}");
        assert_eq!(std::fs::read(&tex).unwrap(), found, "as the run found it");
        let out = s.ok("snapshot.restore", json!({"name": "s1"}));
        assert_eq!(out["files"]["restored"], json!([tex]), "{out}");
        assert_eq!(std::fs::read(&tex).unwrap(), before);
        assert_eq!(std::fs::read(&other).unwrap(), before);
    });
}

/// A successful restore retires the path's failed one: after a failed restore of s2 and a
/// successful restore of s1, a failed atomic run that never touched the texture restores nothing.
#[cfg(unix)]
#[test]
fn a_successful_restore_retires_an_earlier_failed_one() {
    shared_engine(|eng| {
        let mut s = Session::new(eng, "test-file-rollback-retired");
        let d = dir("retired");
        let (tex, other, before) = after_a_failed_restore_of_s2(&mut s, &d);
        s.ok("snapshot.restore", json!({"name": "s1"}));
        assert_eq!(std::fs::read(&tex).unwrap(), before);
        let err = s.fail(
            "C.scene.frame_current = 3; throw Error('boom');",
            json!({}),
            None,
        );
        let details = err.details.clone().unwrap_or_default();
        assert!(details.get("files").is_none(), "{details}");
        assert_eq!(std::fs::read(&tex).unwrap(), before);
        assert_eq!(std::fs::read(&other).unwrap(), before);
    });
}

/// The same when the successful restore is of the point the failed one was for.
#[cfg(unix)]
#[test]
fn a_successful_retry_of_the_same_point_retires_the_failed_restore() {
    shared_engine(|eng| {
        let mut s = Session::new(eng, "test-file-rollback-retired-same");
        let d = dir("retired-same");
        let (tex, _other, _before) = after_a_failed_restore_of_s2(&mut s, &d);
        let out = s.ok("snapshot.restore", json!({"name": "s2"}));
        assert_eq!(out["files"]["restored"], json!([tex]), "{out}");
        let restored = std::fs::read(&tex).unwrap();
        let err = s.fail(
            "C.scene.frame_current = 3; throw Error('boom');",
            json!({}),
            None,
        );
        let details = err.details.clone().unwrap_or_default();
        assert!(details.get("files").is_none(), "{details}");
        assert_eq!(std::fs::read(&tex).unwrap(), restored);
    });
}

/// A texture with a second name in a folder `locked`, snapshot s1, a write over it, and a restore
/// of s1 whose in-place copy fails part way (injected): its sibling holds the original.
#[cfg(unix)]
fn after_a_failed_in_place_restore(
    s: &mut Session<'_>,
    d: &Path,
) -> (PathBuf, PathBuf, Vec<u8>, PathBuf) {
    std::fs::create_dir_all(d.join("locked")).unwrap();
    let (tex, other) = (d.join("locked/tex.png"), d.join("other.png"));
    let before = red_texture(s, &tex);
    std::fs::hard_link(&tex, &other).unwrap();
    s.run(&format!("{MAKE} make('Blue', [0, 0, 1, 1]);"), json!({}));
    s.ok("snapshot.save", json!({"name": "s1"}));
    s.ok("image.save", json!({"image": "Blue", "path": tex}));
    ba_commands::file_rollback::fail_next_in_place_copy();
    let out = s.ok("snapshot.restore", json!({"name": "s1"}));
    let sibling = PathBuf::from(out["files"]["not_restored"][0]["kept"].as_str().unwrap());
    assert_eq!(std::fs::read(&sibling).unwrap(), before);
    (tex, other, before, sibling)
}

/// A staged sibling goes only when its file holds its bytes: after a second failed restore (it
/// cannot stage) retired the first, the session's end leaves the first one's sibling, the only full
/// copy of the original; the second failure lists it among its copies.
#[cfg(unix)]
#[test]
fn the_session_end_keeps_the_only_full_copy_of_a_partial_file() {
    use std::os::unix::fs::PermissionsExt;
    shared_engine(|eng| {
        let mut s = Session::new(eng, "test-file-rollback-end-keeps");
        let d = dir("end-keeps");
        let (tex, _other, before, sibling) = after_a_failed_in_place_restore(&mut s, &d);
        let set_mode = |mode| {
            std::fs::set_permissions(d.join("locked"), std::fs::Permissions::from_mode(mode))
                .unwrap()
        };
        set_mode(0o555);
        let out = s.ok("snapshot.restore", json!({"name": "s1"}));
        let row = out["files"]["not_restored"][0].clone();
        // Writable again before the session ends, so nothing but the rule keeps the sibling.
        set_mode(0o755);
        drop(s);
        assert_eq!(
            std::fs::read(&sibling).ok().as_deref(),
            Some(before.as_slice()),
            "a full copy of the original is still beside {tex:?}"
        );
        let copies: Vec<&str> = row["copies"]
            .as_array()
            .map(|c| c.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        assert!(copies.contains(&sibling.to_str().unwrap()), "{row}");
    });
}

/// A park drops the session in the middle of a failed restore: the journal it carries still knows
/// the restore and its sibling, and after the unpark a restore puts the original back under both
/// names; the sibling then goes (the file holds its bytes).
#[cfg(unix)]
#[test]
fn a_park_in_the_middle_of_a_failed_restore_still_restores() {
    shared_engine(|eng| {
        let name = "test-file-rollback-park-stuck";
        let mut s = Session::new(eng, name);
        let d = dir("park-stuck");
        let (tex, other, before, sibling) = after_a_failed_in_place_restore(&mut s, &d);
        let checkpoint = d.join("checkpoint");
        let manifest = s
            .state
            .save_snapshots(&checkpoint)
            .expect("park the snapshots");
        drop(s);
        assert!(sibling.exists(), "the park leaves the sibling");
        let mut s = Session::new(eng, name);
        s.state
            .load_snapshots(&checkpoint, &manifest)
            .expect("unpark the snapshots");
        let out = s.ok("snapshot.restore", json!({"name": "s1"}));
        assert_eq!(out["files"]["restored"], json!([tex]), "{out}");
        assert_eq!(std::fs::read(&tex).unwrap(), before);
        assert_eq!(std::fs::read(&other).unwrap(), before);
        assert!(!sibling.exists(), "the file holds its bytes now");
    });
}
