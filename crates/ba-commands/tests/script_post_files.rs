//! A posted edit writes a fresh copy, its review image and one successful JSONL record.
//! The scene and the copy can both be used for the next edit. Cycles CPU only.
#![cfg(feature = "script")]

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::{BaConfig, CommandError, ErrorCode, GpuMode};
use ba_spec::{SpecRegistry, validate_params};
use base64::Engine as _;
use blender_sys::{BlenderEngine, shared_engine};
use serde_json::{Value, json};
use std::fs;
use std::path::PathBuf;

struct Session<'a> {
    engine: &'a BlenderEngine,
    handlers: HandlerRegistry,
    specs: SpecRegistry,
    state: SessionState,
    config: BaConfig,
    dir: PathBuf,
}

impl<'a> Session<'a> {
    fn new(engine: &'a BlenderEngine) -> Self {
        let state = SessionState::new("teartest-script-post-files");
        let dir = state.scratch_dir.join("work");
        fs::create_dir(&dir).unwrap();
        let mut s = Self {
            engine,
            handlers: HandlerRegistry::new(),
            specs: SpecRegistry::load_all(),
            state,
            config: BaConfig {
                gpu: GpuMode::Off,
                cycles_device: "CPU".into(),
                ..BaConfig::default()
            },
            dir: dir.canonicalize().unwrap(),
        };
        s.ok(
            "session.reset",
            json!({"width":96, "height":64, "samples":1}),
        );
        s
    }

    fn call(&mut self, cmd: &str, params: Value) -> Result<Value, CommandError> {
        self.handlers.dispatch(
            cmd,
            &params,
            self.engine,
            &mut self.state,
            &mut self.config,
            &self.specs,
        )
    }

    fn ok(&mut self, cmd: &str, params: Value) -> Value {
        let out = self
            .call(cmd, params)
            .unwrap_or_else(|e| panic!("{cmd}: {e:?}"));
        if cmd == "script.run" {
            let errors = validate_params(&out, &self.specs.get(cmd).unwrap().result_schema);
            assert!(errors.is_empty(), "{errors:?}: {out}");
        }
        out
    }
}

#[test]
fn edit_save_preview_and_append_then_reopen_the_copy() {
    shared_engine(|engine| {
        let mut s = Session::new(engine);
        let dir = s.dir.clone();
        let source = dir.join("source.blend");
        let log = dir.join("rounds.jsonl");
        s.ok(
            "script.run",
            json!({"code": r#"
            const sc = C.scene;
            sc.render.engine = 'CYCLES';
            sc.cycles.samples = 1;
            sc.render.image_settings.file_format = 'JPEG';
            bpy.ops.mesh.primitive_cube_add();
            const cam = D.objects.new('Cam', D.cameras.new('Cam'));
            sc.collection.objects.link(cam);
            cam.location = [4, -4, 3];
            cam.rotation_euler = [1.1, 0, 0.785];
            sc.camera = cam;
            const key = D.objects.new('Key', D.lights.new('Key', 'SUN'));
            sc.collection.objects.link(key);
            key.data.energy = 1;
        "#}),
        );
        s.ok("session.save", json!({"path":source}));
        let target = s.ok(
            "render.frame",
            json!({"path":dir.join("target.png"), "file_format":"PNG"}),
        );
        let first = s.ok(
            "script.run",
            json!({
                "root":"//", "code":"D.lights['Key'].energy = 3; return 7;",
                "post":{"save":"//take01.blend","preview":{"reference":"//target.png"},
                        "log":{"path":"rounds.jsonl","entry":{"round":1,"rationale":"More\nlight"}}}
            }),
        );
        let blend = dir.join("take01.blend");
        let png = dir.join("take01.png");
        let post = &first["post"];
        assert!(post.get("error").is_none(), "{first}");
        assert_eq!(first["result"], 7);
        assert_eq!(first["summary"]["calls"], 0);
        assert_eq!(
            first["changed"]["datablocks"]["lights"]["changed"], 1,
            "{first}"
        );
        assert_eq!(post["save"]["path"], json!(blend));
        assert_eq!(first["files"], json!([blend, png]));
        assert_eq!(post["save"]["bytes"], fs::metadata(&blend).unwrap().len());
        assert_eq!(post["preview"]["bytes"], fs::metadata(&png).unwrap().len());
        assert_eq!(post["preview"]["samples"], 1, "{first}");
        assert_eq!(post["preview"]["camera"], "Cam");
        assert!(
            post["preview"]["stats"]["mean_luma"].as_f64().unwrap()
                > target["stats"]["mean_luma"].as_f64().unwrap()
        );
        assert!(post["preview"]["stats"]["clipped_pct"].is_number());
        assert!(post["preview"]["render_ms"].is_number());
        let reference = post["preview"]["reference"]
            .as_object()
            .expect("comparison");
        assert!(
            reference.contains_key("guide") && reference.len() == 1,
            "{first}"
        );
        assert!(fs::read(&png).unwrap().starts_with(b"\x89PNG\r\n\x1a\n"));
        assert_eq!(ba_imaging::image_dimensions(&png).unwrap(), (96, 64));
        let preview = first["previews"][0].as_str().expect("model image");
        assert_eq!(
            ba_imaging::image_dimensions(preview.as_ref()).unwrap(),
            (96, 64)
        );
        let mcp = ba_mcp::result::tool_result(s.specs.get("script.run").unwrap(), &first);
        assert_eq!(mcp["content"][1]["type"], "image");
        assert!(first["changed"].get("materials").is_none(), "{first}");
        assert!(first["changed"].get("objects").is_none(), "{first}");
        assert!(post["preview"].get("warnings").is_none(), "{post}");
        assert_eq!(
            post["preview"]["stats"]["mean_luma"]
                .as_f64()
                .map(|v| (v * 1e4).round() / 1e4),
            post["preview"]["stats"]["mean_luma"].as_f64()
        );
        assert_eq!(post["log"]["path"], json!(log));
        let row = fs::read_to_string(&log).unwrap();
        assert_eq!(row.lines().count(), 1);
        assert!(row.ends_with('\n'));
        assert_eq!(
            serde_json::from_str::<Value>(&row).unwrap(),
            json!({"round":1,"rationale":"More\nlight","blend":blend,"png":png})
        );
        assert_eq!(s.engine.file_path(), source.to_str().unwrap());
        assert!(s.state.dirty);

        // A new image with no explicit format must agree with its suffix,
        // even though the saved scene itself uses JPEG.
        let extensionless = s.ok(
            "script.run",
            json!({"code":"return (await ba.render.frame({path:'//trial.jpg'})).preview.path;",
                   "post":{"save":"//take.blend","preview":{"path":"//image"}}}),
        );
        let trial = extensionless["result"].as_str().unwrap();
        let paths = extensionless["previews"].as_array().unwrap();
        assert_eq!(paths.len(), 2);
        assert_eq!(paths[0], trial);
        assert!(std::path::Path::new(trial).is_file());
        assert_ne!(paths[1], trial);
        assert_eq!(extensionless["post"]["preview"]["trials_omitted"], 1);
        let warnings = extensionless["warnings"].as_array().unwrap();
        assert_eq!(
            warnings
                .iter()
                .filter(|w| w.as_str().unwrap().contains(trial))
                .count(),
            1
        );
        let mcp = ba_mcp::result::tool_result(s.specs.get("script.run").unwrap(), &extensionless);
        assert_eq!(
            mcp["structuredContent"]["previews"],
            extensionless["previews"]
        );
        assert_eq!(
            mcp["content"].as_array().unwrap().len(),
            2,
            "text and final view only"
        );
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(mcp["content"][1]["data"].as_str().unwrap())
                .unwrap(),
            fs::read(paths[1].as_str().unwrap()).unwrap()
        );
        assert!(
            extensionless["post"].get("error").is_none(),
            "{extensionless}"
        );
        assert!(
            fs::read(dir.join("image.png"))
                .unwrap()
                .starts_with(b"\x89PNG\r\n\x1a\n")
        );

        s.ok("session.open", json!({"path":blend}));
        let next = s.ok("script.run", json!({
            "code":"const key = D.lights['Key']; const old = key.energy; await ba.render.frame({path:'//trial2.jpg'}); key.energy = 5; return [old,C.scene.render.image_settings.file_format];",
            "root":"//", "detail":true,
            "post":{"save":"//take02.blend","preview":{"path":"//other.png","file_format":"PNG","reference":"//target.png","attach":"full"},
                    "checkpoint":"second","log":{"path":"rounds.jsonl","entry":{"round":2}}}
        }));
        assert_eq!(next["result"], json!([3, "JPEG"]), "{next}");
        assert_eq!(next["previews"].as_array().unwrap().len(), 2);
        let preview = next["previews"][1].as_str().unwrap();
        assert!(ba_imaging::image_dimensions(preview.as_ref()).unwrap().0 >= 3 * 96);
        assert!(
            fs::read_dir(&dir).unwrap().all(|e| !e
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".ba-"))
        );
        assert!(
            next["post"]["preview"]["reference"]["regions"].is_object(),
            "{next}"
        );
        assert_eq!(next["post"]["checkpoint"]["name"], "second");
        let rows = fs::read_to_string(&log).unwrap();
        assert!(rows.starts_with(&row) && rows.ends_with('\n'));
        assert_eq!(
            serde_json::from_str::<Value>(&rows[row.len()..]).unwrap(),
            json!({"round":2,"blend":dir.join("take02.blend"),"png":dir.join("other.png")})
        );
        for (path, energy) in [(source, 1), (blend, 3), (dir.join("take02.blend"), 5)] {
            s.ok("session.open", json!({"path":path}));
            assert_eq!(
                s.ok(
                    "script.run",
                    json!({"code":"return D.lights['Key'].energy;"})
                )["result"],
                energy
            );
        }
    });
}

#[test]
fn an_invalid_destination_or_log_rejects_the_edit_before_it_runs() {
    shared_engine(|engine| {
        let mut s = Session::new(engine);
        let dir = s.dir.clone();
        let copy = dir.join("edit.blend");
        let log = dir.join("rounds.jsonl");
        let existing = dir.join("existing.blend");
        fs::write(&existing, "kept").unwrap();
        fs::write(dir.join("existing.png"), "kept").unwrap();
        let check = |s: &mut Session<'_>, post: Value| {
            let err = s.call("script.run", json!({
                "code":"fs.write('ran','yes'); C.scene.frame_start = 4;", "root":dir, "post":post
            })).unwrap_err();
            assert!(
                matches!(err.code, ErrorCode::ValidationError | ErrorCode::NotFound),
                "{post}: {err:?}"
            );
            assert!(
                !dir.join("ran").exists() && !copy.exists(),
                "{post}: {err:?}"
            );
        };
        for post in [
            json!({"save":existing}),
            json!({"save":dir.join("existing.blend/child.blend")}),
            json!({"save":dir.join("not-a-blend.png")}),
            json!({"save":copy,"preview":{"path":dir.join("frame_####.jpg")}}),
            json!({"save":copy,"preview":{"path":dir.join("frame_#"),"file_format":"OPEN_EXR"}}),
            json!({"save":copy,"preview":{"path":dir.join("existing.png")}}),
            json!({"save":copy,"preview":{"path":copy}}),
            json!({"save":dir.join("sub/../edit.blend"),"log":{"path":"edit.blend","entry":{}}}),
            json!({"save":copy,"preview":{"reference":dir.join("missing.png")}}),
            json!({"save":copy,"preview":{"width":-1}}),
            json!({"save":copy,"checkpoint":"  "}),
            json!({"save":s.state.scratch_dir.join(".render-pixels/take.blend")}),
            // Even without post.checkpoint, snapshot.diff reuses and deletes this name.
            json!({"save":s.state.scratch_dir.join("snapshot-diff.blend")}),
            json!({"save":s.state.scratch_dir.join("file-preimages/take.blend")}),
            json!({"save":copy,"preview":{"path":s.state.scratch_dir.join("file-preimages/take.png")}}),
            json!({"save":s.state.scratch_dir.join("snap-0001.blend")}),
            json!({"preview":{},"log":{"path":"rounds.jsonl","entry":{}}}),
            json!({"save":copy,"log":{"path":"../escape.jsonl","entry":{}}}),
            json!({"save":copy,"log":{"path":"edit.blend","entry":{}}}),
            json!({"save":copy,"preview":{},"log":{"path":"./edit.png","entry":{}}}),
            json!({"save":copy,"log":{"path":"edit.blend/rows.jsonl","entry":{}}}),
            json!({"save":copy,"log":{"path":"rounds.jsonl","entry":{"png":"fake.png"}}}),
            json!({"save":copy,"log":{"path":"rounds.jsonl","entry":[]}}),
            json!({"save":copy,"log":{"path":"rounds.jsonl"}}),
        ] {
            check(&mut s, post);
        }
        s.call(
            "script.run",
            json!({"code":"C.scene.frame_start = 4;",
             "post":{"save":copy,"log":{"path":log,"entry":{}}}}),
        )
        .unwrap_err();
        assert!(!s.state.dirty && !copy.exists() && !log.exists());
        let ledger = json!({"save":copy,"log":{"path":"rounds.jsonl","entry":{"id":1}}});
        for data in ["{\"old\":true}\n{\"cut\":", "{}\nbad\n", "{\"pending\":1}"] {
            fs::write(&log, data).unwrap();
            check(&mut s, ledger.clone());
            assert_eq!(fs::read_to_string(&log).unwrap(), data);
        }
        fs::write(dir.join("edit.png"), "prior frame").unwrap();
        check(&mut s, json!({"save":copy,"preview":{}}));
        assert_eq!(
            fs::read_to_string(dir.join("edit.png")).unwrap(),
            "prior frame"
        );
        assert_eq!(fs::read_to_string(existing).unwrap(), "kept");
        assert_eq!(
            fs::read_to_string(dir.join("existing.png")).unwrap(),
            "kept"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let target = dir.join("real.jsonl");
            fs::write(&target, "{}\n").unwrap();
            symlink(&target, dir.join("link.jsonl")).unwrap();
            fs::hard_link(&target, dir.join("alias.jsonl")).unwrap();
            let outside = s.state.scratch_dir.join("elsewhere");
            fs::create_dir(&outside).unwrap();
            symlink(&outside, dir.join("escape")).unwrap();
            symlink("missing", dir.join("link.blend")).unwrap();
            symlink("missing", dir.join("link.png")).unwrap();
            for name in ["link.jsonl", "alias.jsonl", "escape/new.jsonl"] {
                check(
                    &mut s,
                    json!({"save":copy,"log":{"path":dir.join(name),"entry":{}}}),
                );
            }
            check(&mut s, json!({"save":dir.join("link.blend")}));
            check(
                &mut s,
                json!({"save":copy,"preview":{"path":dir.join("link.png")}}),
            );
            check(&mut s, json!({"save":dir.join("escape/nested.blend")}));
            check(
                &mut s,
                json!({"save":copy,"log":{"path":"escape/child/rows.jsonl","entry":{}}}),
            );
            assert_eq!(fs::read_dir(outside).unwrap().count(), 0);
            assert_eq!(fs::read_to_string(target).unwrap(), "{}\n");
            assert!(!dir.join("missing").exists());
        }
    });
}

#[cfg(unix)]
#[test]
fn posted_outputs_follow_real_parent_directories_but_not_alias_leaves() {
    use std::os::unix::fs::symlink;
    shared_engine(|engine| {
        let mut s = Session::new(engine);
        // Like macOS /tmp -> /private/tmp, including a not-yet-created child.
        let alias = s.state.scratch_dir.join("alias");
        symlink(&s.dir, &alias).unwrap();
        s.ok("session.save", json!({"path":alias.join("scene.blend")}));
        fs::create_dir(s.dir.join("records")).unwrap();
        symlink("records", s.dir.join("inside")).unwrap();
        for i in 1..=2 {
            let save = if i == 1 {
                alias.join("new/one.blend")
            } else {
                "//new/two.blend".into()
            };
            let run = s.ok(
                "script.run",
                json!({
                    "root":alias,"code":"C.scene.frame_start=params.i;","params":{"i":i},
                    "post":{"save":save,"log":{"path":"inside/takes.jsonl","entry":{"id":i}}}
                }),
            );
            assert!(run["post"]["error"].is_null(), "{run}");
            assert!(std::path::Path::new(run["post"]["save"]["path"].as_str().unwrap()).is_file());
        }
        let rows = fs::read_to_string(s.dir.join("records/takes.jsonl")).unwrap();
        assert_eq!(rows.lines().count(), 2);
        for (row, name) in rows.lines().zip(["one", "two"]) {
            let path = serde_json::from_str::<Value>(row).unwrap()["blend"]
                .as_str()
                .unwrap()
                .to_owned();
            assert_eq!(
                fs::canonicalize(path).unwrap(),
                s.dir.join(format!("new/{name}.blend"))
            );
        }
        symlink("records/takes.jsonl", alias.join("leaf")).unwrap();
        let bad = s
            .call(
                "script.run",
                json!({
                    "root":alias,"code":"fs.write('ran','yes');",
                    "post":{"log":{"path":alias.join("leaf"),"entry":{}}}
                }),
            )
            .unwrap_err();
        assert_eq!(bad.code, ErrorCode::ValidationError);
        assert!(!s.dir.join("ran").exists());
        assert_eq!(
            fs::read_to_string(s.dir.join("records/takes.jsonl")).unwrap(),
            rows
        );
    });
}

#[test]
fn snapshot_restore_tracks_program_writes_but_not_published_takes() {
    shared_engine(|engine| {
        let mut s = Session::new(engine);
        let dir = s.dir.clone();
        let note = dir.join("note.txt");
        let log = dir.join("takes.jsonl");
        let take = dir.join("published/take.blend");
        let frame = take.with_extension("png");
        fs::write(&note, "before").unwrap();
        fs::write(&log, "{\"round\":0}\n").unwrap();
        s.ok("snapshot.save", json!({"name":"before"}));
        let run = s.ok(
            "script.run",
            json!({
                "root":dir,
                "code":"fs.write('note.txt','after');
                C.scene.render.engine='CYCLES'; C.scene.cycles.samples=1;
                const cam=D.objects.new('Cam',D.cameras.new('Cam'));
                C.scene.collection.objects.link(cam); C.scene.camera=cam;",
                "post":{"save":take,"preview":{},"log":{"path":"takes.jsonl","entry":{"round":1}}}
            }),
        );
        assert!(run["post"]["error"].is_null(), "{run}");
        assert_eq!(fs::read_to_string(&note).unwrap(), "after");
        assert_eq!(fs::read_to_string(&log).unwrap().lines().count(), 2);
        let outputs = [&take, &frame, &log];
        let published = outputs.map(|path| fs::read(path).unwrap());
        let restored = s.ok("snapshot.restore", json!({"name":"before"}));
        assert_eq!(fs::read_to_string(&note).unwrap(), "before");
        assert_eq!(restored["files"], json!({"restored":[note]}));
        assert!(dir.join("published").is_dir());
        for (path, bytes) in outputs.into_iter().zip(published) {
            assert!(
                fs::read(path).unwrap() == bytes,
                "restore changed {}",
                path.display()
            );
        }
    });
}

#[test]
fn trial_paths_survive_the_files_cap_and_a_spilled_post_receipt() {
    shared_engine(|engine| {
        let mut s = Session::new(engine);
        let dir = s.dir.clone();
        let run = s.ok(
            "script.run",
            json!({
                "code":"
                C.scene.render.engine='CYCLES'; C.scene.cycles.samples=1;
                const cam=D.objects.new('Cam',D.cameras.new('Cam'));
                C.scene.collection.objects.link(cam); C.scene.camera=cam;
                for (let i=0; i<21; i++)
                    await ba.render.frame({path:params.dir+'/t'+i+'.png'});
                return 'x'.repeat(32760);",
                "params":{"dir":dir},
                "post":{"save":dir.join("take.blend"),"preview":{}}
            }),
        );
        assert!(run["post"]["result_file"].is_string());
        let previews = run["previews"].as_array().expect("paths");
        assert_eq!(previews.len(), 22);
        assert_eq!(run["post"]["preview"]["trials_omitted"], 21);
        let warnings = run["warnings"].as_array().unwrap();
        let omitted: Vec<_> = warnings
            .iter()
            .filter_map(Value::as_str)
            .filter(|s| s.contains("not attached"))
            .collect();
        assert_eq!(omitted.len(), 1);
        for (i, path) in previews[..21].iter().enumerate() {
            let path = path.as_str().unwrap();
            assert!(std::path::Path::new(path).is_file());
            assert_eq!(omitted[0].contains(path), i < 5);
        }
        assert!(omitted[0].contains("+16 more"), "{}", omitted[0]);
        assert!(!omitted[0].contains(previews[21].as_str().unwrap()));
        let waited = ba_mcp::result::tool_result(
            s.specs.get("job.wait").unwrap(),
            &json!({"state":"succeeded","result":run}),
        );
        assert_eq!(waited["content"].as_array().unwrap().len(), 2);
        assert_eq!(
            waited["structuredContent"]["result"]["previews"],
            run["previews"]
        );
    });
}

#[test]
fn fresh_takes_keep_one_review_slot_and_leave_trial_previews_alone() {
    shared_engine(|engine| {
        let mut s = Session::new(engine);
        let dir = s.dir.clone();
        s.ok(
            "script.run",
            json!({"code":"
            C.scene.render.engine='CYCLES'; C.scene.cycles.samples=1;
            const cam=D.objects.new('Cam',D.cameras.new('Cam'));
            C.scene.collection.objects.link(cam); C.scene.camera=cam;"}),
        );
        let trial = s.ok("render.frame", json!({"path":dir.join("keep.png")}));
        let keep = std::path::Path::new(trial["preview"]["path"].as_str().unwrap());
        for i in 0..4 {
            let take = dir.join(format!("take{i}.blend"));
            let run = s.ok(
                "script.run",
                json!({
                    "code":"return 1;","post":{"save":take,"preview":{}}
                }),
            );
            assert!(run["post"]["error"].is_null(), "{run}");
            assert!(take.with_extension("png").is_file());
            let latest = run["previews"][0].as_str().unwrap();
            assert!(std::path::Path::new(latest).is_file());
            assert!(keep.is_file());
        }
        let previews = fs::read_dir(&s.state.scratch_dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("preview-"))
            .count();
        assert_eq!(previews, 2, "the standalone trial and the latest take");
        for i in 0..4 {
            assert!(dir.join(format!("take{i}.png")).is_file());
        }
    });
}

#[test]
fn a_copy_that_autopacks_an_external_image_is_a_live_change() {
    shared_engine(|engine| {
        let mut s = Session::new(engine);
        let tex = s.dir.join("texture.png");
        image::RgbImage::from_pixel(4, 4, image::Rgb([8, 9, 10]))
            .save(&tex)
            .unwrap();
        s.ok(
            "script.run",
            json!({
                "code":"const im=D.images.load(params.tex); im.use_fake_user=true;",
                "params":{"tex":tex}
            }),
        );
        // Exact writes preserve the author without running normal save-time packing.
        let source = s.dir.join("unpacked.blend");
        s.engine.file_save_exact(&source).unwrap();
        s.ok("session.open", json!({"path":source}));
        // Enable the save option outside the command under test; no prior dirty bit.
        s.engine.rna_set_bool("data.use_autopack", true).unwrap();
        let packed =
            json!({"code":"return [D.use_autopack,!!D.images.get('texture.png').packed_file];"});
        assert_eq!(
            s.ok("script.run", packed.clone())["result"],
            json!([true, false])
        );
        assert!(!s.state.dirty);
        s.ok(
            "session.save",
            json!({"path":s.dir.join("packed.blend"),"copy":true}),
        );
        assert_eq!(s.ok("script.run", packed)["result"], json!([true, true]));
        assert!(
            s.state.dirty,
            "the open file does not contain the newly packed texture"
        );
    });
}

#[test]
fn a_copy_is_not_a_snapshot_and_the_log_uses_the_literal_fs_root() {
    shared_engine(|engine| {
        let mut s = Session::new(engine);
        let dir = s.dir.clone();
        let blend = dir.join("copy.blend");
        let source = dir.join("source.blend");
        s.ok("script.run", json!({"code":"D.materials.new('Loose');"}));
        s.ok("session.save", json!({"path":source}));
        s.ok(
            "session.save",
            json!({"path":dir.join("direct.blend"),"copy":true}),
        );
        assert!(!s.state.dirty, "a direct copy dirtied a clean session");
        let run = s.ok(
            "script.run",
            json!({"code":"return 1;",
               "post":{"save":blend,"checkpoint":"copy"}}),
        );
        assert!(run["post"].get("error").is_none(), "{run}");
        assert!(!s.state.dirty, "copy:true dirtied a clean session");
        assert_eq!(s.engine.file_path(), source.to_str().unwrap());
        s.ok("session.open", json!({"path":blend}));
        let loose = json!({"code":"return D.materials.get('Loose') !== null;"});
        assert_eq!(s.ok("script.run", loose.clone())["result"], false);
        s.ok("snapshot.restore", json!({"name":"copy"}));
        assert_eq!(s.ok("script.run", loose)["result"], true);

        let log = dir.join("~/notes.jsonl");
        let call = json!({"root":dir, "code":"return 1;", "post":{"log":{"path":"~/notes.jsonl","entry":{"a":1}}}});
        let run = s.ok("script.run", call.clone());
        assert_eq!(run["post"]["log"]["path"], json!(log));
        assert_eq!(fs::read_to_string(&log).unwrap(), "{\"a\":1}\n");
        s.config.script_max_source_bytes = 12;
        assert!(
            s.call("script.run", call)
                .unwrap_err()
                .message
                .contains("script_max_source_bytes")
        );
        assert_eq!(fs::read_to_string(log).unwrap(), "{\"a\":1}\n");
    });
}

#[test]
fn failed_program_rolls_back_but_failed_preview_keeps_the_saved_edit() {
    shared_engine(|engine| {
        let mut s = Session::new(engine);
        let dir = s.dir.clone();
        let blend = dir.join("new.blend");
        let log = dir.join("rounds.jsonl");
        let post = json!({"save":blend,"preview":{"camera":"Missing","engine":"CYCLES"},
                          "checkpoint":"skipped","log":{"path":"rounds.jsonl","entry":{"id":1}}});
        let err = s
            .call(
                "script.run",
                json!({"root":dir, "post":post,
            "code":"C.scene.frame_start = 4; throw new Error('stop');"}),
            )
            .unwrap_err();
        assert_eq!(err.details.unwrap()["rolled_back"], true);
        assert!(!blend.exists() && !log.exists());
        let run = s.ok(
            "script.run",
            json!({"root":dir, "post":post,
            "code":"const old = C.scene.frame_start; C.scene.frame_start = 7; return old;"}),
        );
        assert_eq!(run["result"], 1, "{run}");
        assert_eq!(run["post"]["error"]["failed"], "preview", "{run}");
        assert_eq!(
            run["post"]["error"]["details"]["completed"],
            json!(["save"])
        );
        assert!(
            run["post"]["error"]["fix_hint"]
                .as_str()
                .unwrap()
                .contains("new name")
        );
        assert_eq!(run["post"]["save"]["path"], json!(blend), "{run}");
        assert_eq!(run["files"], json!([blend]));
        assert!(run["post"].get("log").is_none() && s.state.snapshots.is_empty());
        assert!(blend.is_file() && !blend.with_extension("png").exists() && !log.exists());
        assert_eq!(
            s.ok("script.run", json!({"code":"return C.scene.frame_start;"}))["result"],
            7
        );
        s.ok("session.open", json!({"path":blend}));
        assert_eq!(
            s.ok("script.run", json!({"code":"return C.scene.frame_start;"}))["result"],
            7
        );
    });
}

#[test]
fn post_rechecks_destinations_and_only_logs_a_complete_success() {
    shared_engine(|engine| {
        let mut s = Session::new(engine);
        let dir = s.dir.clone();
        let blend = dir.join("race.blend");
        let log = dir.join("rounds.jsonl");
        let entry = json!({"path":"rounds.jsonl","entry":{"id":1}});
        let run = s.ok(
            "script.run",
            json!({"root":dir,"code":"fs.write('race.blend', 'claimed');",
                       "post":{"save":blend,"log":entry}}),
        );
        assert_eq!(run["post"]["error"]["failed"], "save", "{run}");
        assert_eq!(fs::read_to_string(&blend).unwrap(), "claimed");
        assert!(!log.exists());
        let over = s.ok(
            "script.run",
            json!({"root":dir, "code":"return 'x'.repeat(1048569);",
                       "max_result_mb":1, "post":{"log":entry}}),
        );
        assert_eq!(over["post"]["error"]["failed"], "log", "{over}");
        assert!(!log.exists());
        let just_log = s.ok(
            "script.run",
            json!({"root":dir, "code":"return 'x'.repeat(32760);",
                   "post":{"log":{"path":"only.jsonl","entry":{"id":0}}}}),
        );
        assert!(
            just_log["post"].get("result_file").is_none(),
            "nothing to spill"
        );
        assert_eq!(
            fs::read_to_string(dir.join("only.jsonl")).unwrap(),
            "{\"id\":0}\n"
        );
        // The inspection succeeds; the combined inline receipt needs a spill.
        // A failed spill can't leave a success record either.
        let spill = s
            .state
            .scratch_dir
            .join(format!("script-post-{}.json", s.state.command_count + 1));
        fs::create_dir(&spill).unwrap();
        let run = s.ok(
            "script.run",
            json!({"root":dir, "code":"return 'x'.repeat(32760);",
                "post":{"inspect":{"limit":1},"log":entry}}),
        );
        assert_eq!(run["post"]["error"]["code"], "INTERNAL_ERROR");
        assert_eq!(
            run["post"]["error"]["details"]["completed"],
            json!(["inspect"])
        );
        assert!(!log.exists());
        let save = dir.join("saved.blend");
        fs::write(&log, "{\"id\":0}\n").unwrap();
        let run = s.ok(
            "script.run",
            json!({"root":dir, "code":"fs.write('rounds.jsonl','in progress');",
                      "post":{"save":save,"log":entry}}),
        );
        assert_eq!(run["post"]["error"]["failed"], "log", "{run}");
        assert_eq!(run["post"]["save"]["path"], json!(save));
        assert!(save.is_file());
        assert_eq!(fs::read_to_string(log).unwrap(), "in progress");
    });
}
