//! The task system against the real `ba` binary and `ba mcp` over stdio, in both states of its
//! switch (config `tasks`, env BAKU_TASKS): on, the four words and tools work, a blocking wait
//! wakes on another process's write (and, over MCP with a progressToken, reports progress), and a
//! daemon's job end wakes the role that named it; off, none of it exists and nothing is written.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};

/// A runtime dir and config of its own; Drop stops every daemon in it and removes it.
struct Runtime {
    dir: PathBuf,
    tasks: Option<bool>,
}

impl Runtime {
    /// `tasks`: the config file's `tasks`, or no key (the default).
    fn new(tag: &str, tasks: Option<bool>) -> Self {
        let dir =
            ba_test_support::test_root().join(format!("baku-tasks-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let config = match tasks {
            Some(on) => json!({"tasks": on}),
            None => json!({}),
        };
        std::fs::write(dir.join("config.json"), config.to_string()).unwrap();
        Self { dir, tasks }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ba"));
        command
            .args(args)
            .env("BAKU_RUNTIME_DIR", &self.dir)
            .env("BAKU_GPU", "0")
            .env("BAKU_CONFIG", self.dir.join("config.json"))
            .env_remove("BAKU_TASKS")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn tasks_dir(&self) -> PathBuf {
        self.dir.join("tasks")
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        let _ = Command::new(env!("CARGO_BIN_EXE_ba"))
            .args(["daemon", "stop", "--all", "--kill"])
            .env("BAKU_RUNTIME_DIR", &self.dir)
            .output();
        let _ = std::fs::remove_dir_all(&self.dir);
        let _ = self.tasks;
    }
}

fn ok(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn error(output: &Output) -> Value {
    assert!(
        !output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let text = if output.stderr.is_empty() {
        &output.stdout
    } else {
        &output.stderr
    };
    serde_json::from_slice::<Value>(text).unwrap()["error"].clone()
}

/// `ba mcp` over stdio: one JSON-RPC line per message.
struct Mcp {
    child: Child,
    out: BufReader<std::process::ChildStdout>,
}

impl Mcp {
    fn start(runtime: &Runtime) -> Self {
        let mut child = runtime
            .command(&["mcp", "--session", "tasks"])
            .spawn()
            .unwrap();
        let out = BufReader::new(child.stdout.take().unwrap());
        let mut mcp = Self { child, out };
        mcp.send(
            json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "tasks-test", "version": "1"}}}),
        );
        mcp.until(0);
        mcp.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        mcp
    }

    fn send(&mut self, message: Value) {
        let stdin = self.child.stdin.as_mut().unwrap();
        writeln!(stdin, "{message}").unwrap();
        stdin.flush().unwrap();
    }

    fn until(&mut self, id: u64) -> (Value, Vec<Value>) {
        let mut notes = Vec::new();
        loop {
            let mut line = String::new();
            assert!(self.out.read_line(&mut line).unwrap() > 0, "ba mcp closed");
            let message: Value = serde_json::from_str(&line).unwrap();
            if message["id"] == json!(id) {
                return (message, notes);
            }
            notes.push(message);
        }
    }

    fn tools(&mut self) -> Vec<Value> {
        self.send(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}));
        self.until(1).0["result"]["tools"]
            .as_array()
            .unwrap()
            .clone()
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.wait();
    }
}

const TOOLS: [&str; 4] = ["task", "put", "wait", "status"];

#[test]
fn switched_off_nothing_exists_and_nothing_is_written() {
    let on = Runtime::new("listed", None);
    let on_tools = Mcp::start(&on).tools();
    for (tag, how) in [("file", "config"), ("env", "env")] {
        let off = Runtime::new(tag, Some(how == "env"));
        let run = |args: &[&str]| {
            let mut command = off.command(args);
            if how == "env" {
                command.env("BAKU_TASKS", "0");
            }
            command.output().unwrap()
        };
        for args in [
            &["task", "add", "x", "--as", "director"][..],
            &["put", "x", ".", "--as", "a"],
            &["wait", "--as", "a", "--timeout_ms", "0"],
            &["status"],
        ] {
            let error = error(&run(args));
            assert_eq!(
                error["code"], "UNKNOWN_COMMAND",
                "{how}: ba {args:?}: {error}"
            );
        }
        let mut command = off.command(&["mcp", "--session", "tasks"]);
        if how == "env" {
            command.env("BAKU_TASKS", "0");
        }
        let mut child = command.spawn().unwrap();
        let out = BufReader::new(child.stdout.take().unwrap());
        let mut mcp = Mcp { child, out };
        mcp.send(
            json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "tasks-test", "version": "1"}}}),
        );
        mcp.until(0);
        let off_tools = mcp.tools();
        // Off, the list is the one without the task system, byte for byte.
        let without: Vec<Value> = on_tools
            .iter()
            .filter(|t| !TOOLS.contains(&t["name"].as_str().unwrap()))
            .cloned()
            .collect();
        assert_eq!(
            serde_json::to_string(&off_tools).unwrap(),
            serde_json::to_string(&without).unwrap(),
            "{how}"
        );
        mcp.send(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {"name": "status", "arguments": {}}}));
        let (response, _) = mcp.until(2);
        assert!(response["error"].is_object(), "{how}: {response}");
        // A daemon's job end is not recorded either.
        let job = ok(&run(&[
            "script.run",
            "--code",
            "return 1",
            "--background",
            "true",
        ]));
        let job_id = job["job_id"].as_str().unwrap().to_string();
        ok(&run(&["job.wait", "--job_id", &job_id]));
        assert!(
            !off.tasks_dir().exists(),
            "{how}: the task store was written"
        );
    }
    let names: Vec<&str> = on_tools.iter().filter_map(|t| t["name"].as_str()).collect();
    for tool in TOOLS {
        assert!(names.contains(&tool), "on by default: {tool} in {names:?}");
    }
}

#[test]
fn switched_on_the_cli_records_wakes_and_reports() {
    let runtime = Runtime::new("cli", None);
    let origin = runtime.dir.join("origin.txt");
    std::fs::write(
        &origin,
        "blender opening instead of the ink title cards,\n  with the music",
    )
    .unwrap();
    let card = ok(&runtime.run(&[
        "task",
        "add",
        "title cards",
        "--as",
        "director",
        "--to",
        "ink",
        "--origin-file",
        origin.to_str().unwrap(),
    ]));
    assert_eq!(card["id"], "t1", "{card}");
    // The origin is kept byte for byte.
    assert_eq!(
        card["origins"][0]["origin"],
        "blender opening instead of the ink title cards,\n  with the music"
    );
    let woke = ok(&runtime.run(&["wait", "--as", "ink", "--timeout_ms", "0"]));
    assert_eq!(woke["events"][0]["kind"], "add", "{woke}");
    assert_eq!(woke["tasks"][0]["id"], "t1", "{woke}");
    // Blocking: a second process's note on ink's task ends ink's wait.
    let waiter = runtime
        .command(&["wait", "--as", "ink", "--timeout_ms", "120000"])
        .spawn()
        .unwrap();
    ok(&runtime.run(&["task", "note", "t1", "warmer light", "--as", "director"]));
    let woke = ok(&waiter.wait_with_output().unwrap());
    assert_eq!(woke["events"][0]["kind"], "note", "{woke}");
    assert_eq!(woke["events"][0]["text"], "warmer light", "{woke}");
    let frames = runtime.dir.join("frames");
    std::fs::create_dir_all(&frames).unwrap();
    let path = frames.to_str().unwrap();
    ok(&runtime.run(&["put", "lantern", path, "--as", "clay"]));
    ok(&runtime.run(&[
        "put", "s2", path, "--as", "blender", "--from", "lantern", "--task", "t1",
    ]));
    ok(&runtime.run(&["put", "lantern", path, "--as", "clay"]));
    let status = ok(&runtime.run(&["status"]));
    let text = status.to_string();
    assert!(text.contains("t1 [open] ink: title cards"), "{status}");
    assert!(text.contains("s2 v1 STALE"), "{status}");
    assert!(status["gpu"]["slots"].is_array(), "{status}");
    let error = error(&runtime.run(&["task", "add", "x"]));
    assert_eq!(
        error["code"], "VALIDATION_ERROR",
        "a write without --as: {error}"
    );
}

#[test]
fn switched_on_a_daemon_job_end_wakes_the_role_that_named_it() {
    let runtime = Runtime::new("job", None);
    let job = ok(&runtime.run(&[
        "--session",
        "shots",
        "script.run",
        "--code",
        "return 1",
        "--background",
        "true",
    ]));
    let job_id = job["job_id"].as_str().unwrap();
    let named = format!("shots:{job_id}");
    // A bound only so a regression fails instead of hanging the suite; the job ends at once.
    let woke = ok(&runtime.run(&[
        "wait",
        "--as",
        "blender",
        "--job",
        &named,
        "--timeout_ms",
        "120000",
    ]));
    assert_eq!(woke["events"][0]["kind"], "job", "{woke}");
    assert_eq!(woke["events"][0]["job_id"], job_id, "{woke}");
    assert_eq!(woke["events"][0]["state"], "succeeded", "{woke}");
    let other = ok(&runtime.run(&["wait", "--as", "edit", "--timeout_ms", "0"]));
    assert_eq!(
        other["timed_out"], true,
        "a role that named no job: {other}"
    );
}

#[test]
fn switched_on_mcp_tools_record_and_a_wait_reports_progress() {
    let runtime = Runtime::new("mcp", None);
    let mut mcp = Mcp::start(&runtime);
    let call = |mcp: &mut Mcp, id: u64, tool: &str, arguments: Value, meta: Value| {
        mcp.send(json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": tool, "arguments": arguments, "_meta": meta}}));
        let (response, notes) = mcp.until(id);
        assert_eq!(response["result"]["isError"], false, "{response}");
        (response["result"]["structuredContent"].clone(), notes)
    };
    let (card, _) = call(
        &mut mcp,
        2,
        "task",
        json!({"op": "add", "as": "director", "title": "mix"}),
        json!({}),
    );
    assert_eq!(card["id"], "t1", "{card}");
    // A blocking wait, ended by another process assigning the task.
    mcp.send(
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {
        "name": "wait", "arguments": {"as": "sound", "timeout_ms": 120000}, "_meta": {"progressToken": "w"}}}),
    );
    let mut line = String::new();
    mcp.out.read_line(&mut line).unwrap();
    let first: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(
        first["method"], "notifications/progress",
        "it waits, and says so: {first}"
    );
    assert_eq!(first["params"]["progressToken"], "w");
    ok(&runtime.run(&["task", "set", "t1", "--to", "sound", "--as", "director"]));
    let (response, _) = mcp.until(3);
    let woke = &response["result"]["structuredContent"];
    assert_eq!(woke["events"][0]["kind"], "set", "{response}");
    assert_eq!(woke["tasks"][0]["to"], "sound", "{response}");
    let (status, _) = call(&mut mcp, 4, "status", json!({}), json!({}));
    assert!(
        status.to_string().contains("t1 [open] sound: mix"),
        "{status}"
    );
}

fn recipe_scene(tag: &str) -> Runtime {
    let r = Runtime::new(tag, None);
    let scene = r.dir.join("shot.blend");
    let image = r.dir.join("wood.ppm");
    std::fs::write(&image, b"P6\n1 1\n255\nabc").unwrap();
    let code = format!(
        r#"bpy.ops.mesh.primitive_cube_add();
const m=D.materials.new('Surface'); C.object.data.materials.append(m);
m.use_nodes=true;
const node=m.node_tree.nodes.new('ShaderNodeTexImage');
node.image=D.images.load({});
const lens=D.objects.new('Lens',D.cameras.new('Lens'));
C.scene.collection.objects.link(lens);
lens.location.z=5; C.scene.camera=lens;
C.scene.render.engine='CYCLES';
await ba.session.save({{path:{}}});"#,
        json!(image),
        json!(scene)
    );
    ok(&r.run(&["script.run", "--code", &code]));
    ok(&r.run(&["put", "scene", scene.to_str().unwrap(), "--as", "artist"]));
    r
}

fn preview(r: &Runtime, path: &str, record: Option<&str>) -> Output {
    let file = r.dir.join(path);
    let mut args = vec![
        "--session",
        "default",
        "put",
        "preview",
        file.to_str().unwrap(),
        "--as",
        "artist",
        "--from",
        "scene",
        "--recipe",
        "cycles/cpu/64",
    ];
    if let Some(key) = record {
        args.extend(["--record", key]);
    }
    r.run(&args)
}

fn published(tag: &str) -> Runtime {
    let r = recipe_scene(tag);
    let miss = ok(&preview(&r, "first", None));
    assert_eq!(miss["hit"], false);
    ok(&r.run(&[
        "render.frame",
        "--path",
        r.dir.join("first.png").to_str().unwrap(),
        "--width",
        "32",
        "--height",
        "32",
        "--samples",
        "1",
        "--device",
        "CPU",
    ]));
    std::fs::rename(r.dir.join("first.png"), r.dir.join("first")).unwrap();
    ok(&preview(
        &r,
        "first",
        Some(miss["record"].as_str().unwrap()),
    ));
    assert_eq!(ok(&preview(&r, "reused", None))["hit"], true);
    r
}

#[test]
fn recipe_unsaved_material_edit_misses() {
    let r = published("unsaved");
    ok(&r.run(&[
        "script.run",
        "--code",
        "D.materials.get('Surface').diffuse_color=[1,0,0,1];",
    ]));
    assert_eq!(ok(&preview(&r, "next", None))["hit"], false);
    assert!(!r.dir.join("next").exists());
}

#[test]
fn recipe_texture_replacement_misses() {
    let r = published("external");
    std::fs::write(r.dir.join("wood.ppm"), b"P6\n1 1\n255\nxyz").unwrap();
    assert_eq!(ok(&preview(&r, "next", None))["hit"], false);
    assert!(!r.dir.join("next").exists());
}

#[test]
fn recipe_reverted_input_cannot_record() {
    let r = recipe_scene("revert");
    let miss = ok(&preview(&r, "first", None));
    let src = r.dir.join("shot.blend");
    let original = std::fs::read(&src).unwrap();
    std::fs::write(&src, b"other").unwrap();
    std::fs::write(r.dir.join("first"), b"wrong pixels").unwrap();
    std::fs::write(&src, original).unwrap();
    assert!(
        !preview(&r, "first", Some(miss["record"].as_str().unwrap()))
            .status
            .success()
    );
    assert_eq!(ok(&preview(&r, "next", None))["hit"], false);
}

#[test]
fn recipe_rejects_reverted_external_and_live_changes() {
    let r = recipe_scene("fence");
    for live in [false, true] {
        let miss = ok(&preview(&r, "next", None));
        for color in ["xyz", "abc"] {
            if live {
                let red = if color == "abc" { 0.8 } else { 0.2 };
                ok(&r.run(&[
                    "script.run",
                    "--code",
                    &format!("D.materials.get('Surface').diffuse_color=[{red},0.8,0.8,1];"),
                ]));
            } else {
                std::fs::write(r.dir.join("wood.ppm"), format!("P6\n1 1\n255\n{color}")).unwrap();
            }
        }
        std::fs::write(r.dir.join("next"), b"wrong pixels").unwrap();
        let failure = error(&preview(&r, "next", Some(miss["record"].as_str().unwrap())));
        assert!(failure.to_string().contains("changed"), "{failure}");
        std::fs::remove_file(r.dir.join("next")).unwrap();
    }
}

#[test]
fn recipe_tracks_effective_config_and_host_environment() {
    let r = published("context");
    let path = r.dir.join("next");
    let mut command = r.command(&[
        "--session",
        "default",
        "put",
        "preview",
        path.to_str().unwrap(),
        "--from",
        "scene",
        "--recipe",
        "cycles/cpu/64",
        "--as",
        "artist",
    ]);
    assert_eq!(
        ok(&command
            .env("OCIO_ACTIVE_DISPLAYS", "changed")
            .output()
            .unwrap())["hit"],
        false
    );
    ok(&r.run(&["config.set", "--default_timeout_ms", "12345"]));
    assert_eq!(ok(&preview(&r, "next", None))["hit"], false);
}

#[test]
fn recipes_require_an_explicit_live_session_even_with_an_environment_default() {
    let r = Runtime::new("no-bootstrap", None);
    let input = r.dir.join("source.txt");
    std::fs::write(&input, b"source").unwrap();
    ok(&r.run(&["put", "src", input.to_str().unwrap(), "--as", "artist"]));
    let dest = r.dir.join("frame");
    let args = [
        "put",
        "frame",
        dest.to_str().unwrap(),
        "--as",
        "artist",
        "--from",
        "src",
        "--recipe",
        "preview",
    ];
    let implicit = error(
        &r.command(&args)
            .env("BAKU_SESSION", "shot")
            .output()
            .unwrap(),
    );
    assert!(
        implicit["message"].as_str().unwrap().contains("--session"),
        "{implicit}"
    );
    let mut explicit = vec!["--session", "shot"];
    explicit.extend(args);
    assert!(!r.run(&explicit).status.success());
    assert_eq!(ok(&r.run(&["session.list"]))["sessions"], json!([]));
    assert!(!dest.exists());
}

#[test]
fn pooled_recipe_uses_the_named_producer_and_rejects_missing_routing() {
    let r = published("pooled-recipe");
    let mut child = r.command(&["mcp"]).spawn().unwrap();
    let out = BufReader::new(child.stdout.take().unwrap());
    let mut mcp = Mcp { child, out };
    let meta = json!({"io.modelcontextprotocol/protocolVersion":"2026-07-28",
                    "io.modelcontextprotocol/clientCapabilities":{},
                    "io.modelcontextprotocol/clientInfo":{"name":"recipe","version":"1"}});
    mcp.send(json!({"jsonrpc":"2.0","id":1,"method":"server/discover","params":{"_meta":meta}}));
    assert!(mcp.until(1).0.get("result").is_some());
    let mut args = json!({"as":"artist","name":"preview","path":r.dir.join("pooled"),"from":["scene"],"recipe":"cycles/cpu/64"});
    mcp.send(json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"_meta":meta,"name":"put","arguments":args}}));
    assert_eq!(mcp.until(2).0["result"]["isError"], true);
    args["producer"] = json!("default");
    mcp.send(json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"_meta":meta,"name":"put","arguments":args}}));
    let reply = mcp.until(3).0;
    assert_eq!(reply["result"]["structuredContent"]["hit"], true, "{reply}");
    assert_eq!(
        std::fs::read(r.dir.join("pooled")).unwrap(),
        std::fs::read(r.dir.join("first")).unwrap()
    );
}
