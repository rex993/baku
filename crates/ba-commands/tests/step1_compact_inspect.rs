//! scene.inspect's default result is the compact structural overview: counts, the collection
//! tree, cameras, lights, markers, shots, actions, armatures, anchors, materials and custom
//! properties, with each collection's object names capped at 24 and names_omitted counting the
//! rest. detail: true is the row form and adds every row back; the legacy compact flag is gone.
//! GPU-free; one shared engine.

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::{BaConfig, CommandError, ErrorCode};
use ba_spec::SpecRegistry;
use blender_sys::{BlenderEngine, shared_engine};
use serde_json::{Value, json};

struct Harness<'a> {
    eng: &'a BlenderEngine,
    handlers: HandlerRegistry,
    specs: SpecRegistry,
    state: SessionState,
    cfg: BaConfig,
}

impl<'a> Harness<'a> {
    fn new(eng: &'a BlenderEngine, state: &str) -> Self {
        let mut harness = Self {
            eng,
            handlers: HandlerRegistry::new(),
            specs: SpecRegistry::load_all(),
            state: SessionState::new(state),
            cfg: BaConfig {
                gpu: ba_protocol::GpuMode::Off,
                cycles_device: "CPU".into(),
                ..BaConfig::default()
            },
        };
        harness.ok("session.reset", json!({}));
        harness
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

    fn err(&mut self, cmd: &str, params: Value) -> CommandError {
        match self.call(cmd, params.clone()) {
            Ok(value) => panic!("{cmd} {params} should have failed, got {value}"),
            Err(error) => error,
        }
    }
}

/// Adds `params.count` cube-mesh objects named E<i> and one material through the bpy binding:
/// scene.inspect reaches them like any other object.
const BUILD: &str = r#"for (let i = 0; i < params.count; i++) {
  const me = D.meshes.new('E' + i + 'Me');
  me.from_pydata([[-1, -1, -1], [1, -1, -1], [1, 1, -1], [-1, 1, -1],
                  [-1, -1, 1], [1, -1, 1], [1, 1, 1], [-1, 1, 1]], [],
                 [[0, 1, 2, 3], [4, 7, 6, 5], [0, 4, 5, 1], [1, 5, 6, 2],
                  [2, 6, 7, 3], [3, 7, 4, 0]]);
  C.scene.collection.objects.link(D.objects.new('E' + i, me));
}
D.materials.new('Matte');
return D.objects.length;"#;

fn json_bytes(value: &Value) -> usize {
    serde_json::to_vec(value).expect("serialize").len()
}

/// The collection node of that name, anywhere in the tree.
fn node<'a>(nodes: &'a Value, name: &str) -> Option<&'a Value> {
    for item in nodes.as_array()? {
        if item["name"] == name {
            return Some(item);
        }
        if let Some(found) = item.get("children").and_then(|kids| node(kids, name)) {
            return Some(found);
        }
    }
    None
}

#[test]
fn the_overview_is_capped_and_smaller_than_detail() {
    shared_engine(|eng| {
        let mut h = Harness::new(eng, "teartest-step1-compact-inspect");
        let built = h.ok(
            "script.run",
            json!({"code": BUILD, "params": {"count": 106}}),
        );
        assert_eq!(built["result"], json!(106), "{built}");

        let overview = h.ok("scene.inspect", json!({}));
        let detail = h.ok("scene.inspect", json!({"detail": true}));

        // The overview groups; it does not list rows.
        assert!(
            overview.get("objects").is_none(),
            "the overview must not list object rows: {overview}"
        );
        assert_eq!(overview["counts"]["MESH"], json!(106), "{overview}");
        assert_eq!(overview["objects_total"], json!(106), "{overview}");

        // Each collection's names stop at 24, and the overview says how many it left out.
        assert_eq!(overview["names_omitted"], json!(82), "{overview}");
        let master =
            node(&overview["collections"], "Scene Collection").expect("the master collection");
        let names = master["names"]["MESH"]
            .as_array()
            .unwrap_or_else(|| panic!("no MESH names in {master}"));
        assert_eq!(names.len(), 24, "the names cap: {master}");
        assert!(
            names
                .iter()
                .all(|name| name.as_str().is_some_and(|n| n.starts_with('E'))),
            "{master}"
        );

        // It is smaller than the row form and says what it left out.
        let overview_bytes = json_bytes(&overview);
        let detail_bytes = json_bytes(&detail);
        assert!(
            overview_bytes < detail_bytes,
            "the overview returned {overview_bytes} bytes, detail {detail_bytes}"
        );
        assert_eq!(
            overview["more"]["command"],
            json!("scene.inspect"),
            "{overview}"
        );
        assert_eq!(
            overview["more"]["params"],
            json!({"detail": true}),
            "{overview}"
        );

        // detail: true lists every row and the full lists.
        assert_eq!(detail["objects"].as_array().unwrap().len(), 106, "{detail}");
        assert!(detail["materials"].is_array(), "{detail}");
        assert!(detail["collections"].is_array(), "{detail}");

        // The legacy compact flag is gone: the parameter schema refuses it.
        let err = h.err("scene.inspect", json!({"compact": true}));
        assert_eq!(err.code, ErrorCode::ValidationError, "{err:?}");
        assert!(err.message.contains("compact"), "{err:?}");
    });
}

#[test]
fn the_overview_more_call_returns_every_row() {
    shared_engine(|eng| {
        let mut h = Harness::new(eng, "teartest-step1-compact-more");
        let built = h.ok(
            "script.run",
            json!({"code": BUILD, "params": {"count": 104}}),
        );
        assert_eq!(built["result"], json!(104), "{built}");

        let overview = h.ok("scene.inspect", json!({}));
        assert!(overview.get("objects").is_none(), "{overview}");
        assert_eq!(overview["names_omitted"], json!(80), "{overview}");

        // Following the call the overview names returns every row and the lists.
        let followed = h.ok("scene.inspect", overview["more"]["params"].clone());
        assert_eq!(
            followed["objects"].as_array().unwrap().len(),
            104,
            "{followed}"
        );
        assert!(followed["materials"].is_array(), "{followed}");
        assert!(followed["collections"].is_array(), "{followed}");

        // A prefix is the other way to narrow rows: only its objects, nothing else.
        let filtered = h.ok("scene.inspect", json!({"name_prefix": "E1"}));
        let rows = filtered["objects"].as_array().expect("rows");
        assert!(!rows.is_empty(), "{filtered}");
        assert!(
            rows.iter().all(|row| row["name"]
                .as_str()
                .is_some_and(|name| name.starts_with("E1"))),
            "{filtered}"
        );
    });
}

#[test]
fn discovery_bounds_nested_lists_and_verbose_rows_without_losing_the_shot() {
    shared_engine(|eng| {
        let mut h = Harness::new(eng, "teartest-scene-discovery");
        h.ok(
            "script.run",
            json!({"code": r#"
const scene = C.scene;
scene.render.engine = "CYCLES";
scene.cycles.samples = 5;
const mesh = D.meshes.new("Tile");
mesh.from_pydata([[0,0,0],[1,0,0],[1,1,0]], [], [[0,1,2]]);
mesh.materials.append(D.materials.new("Glaze"));
const root = D.objects.new("Root", null);
scene.collection.objects.link(root);
for (let i = 0; i < 160; i++) {
  const group = D.collections.new("Group" + i);
  scene.collection.children.link(group);
  const tile = D.objects.new("Tile" + String(i).padStart(3, "0"), mesh);
  group.objects.link(tile);
  tile.parent = root;
  tile.location = [i, 2, 3];
  tile["metadata"] = "x".repeat(i === 0 ? 20000 : 800);
}
for (let i = 0; i < 60; i++) {
  const camera = D.objects.new("Cam" + i, D.cameras.new("Lens" + i));
  scene.collection.objects.link(camera);
  scene.camera = camera;
  const light = D.objects.new("Light" + i, D.lights.new("Data" + i, "POINT"));
  scene.collection.objects.link(light);
  light.location = [4, 5, 6];
  light.data.energy = 123;
}
scene.camera.location = [1, 2, 3];
scene.camera.data.lens = 37;
return scene.camera.name;"#}),
        );

        let overview = h.ok("scene.inspect", json!({}));
        let bounds = json!({"type_filter": "MESH", "include_bounds": true, "limit": 150});
        let layout = h.ok("scene.inspect", bounds);
        let filtered = h.ok("scene.inspect", json!({"name_prefix": "Tile"}));
        let full = h.ok("scene.inspect", overview["more"]["params"].clone());
        eprintln!(
            "scene.inspect bytes overview={} bounds={} filtered={} detail={}",
            json_bytes(&overview),
            json_bytes(&layout),
            json_bytes(&filtered),
            json_bytes(&full)
        );
        let spec = h.specs.get("scene.inspect").unwrap();
        for result in [&overview, &layout, &filtered] {
            let reply = ba_mcp::result::tool_result(spec, result);
            let text = reply["content"][0]["text"].as_str().unwrap();
            assert!(text.len() <= 12 * 1024, "{} bytes", text.len());
            for schema in [&spec.result_schema, &ba_mcp::tools::output_schema(spec)] {
                let errors =
                    ba_spec::validator::validate_params(&reply["structuredContent"], schema);
                assert!(errors.is_empty(), "{errors:?}");
            }
            assert_eq!(result["samples"], 5);
            assert_eq!(result["objects_total"], 281);
            assert_eq!(result["more"]["params"]["detail"], true);
        }
        assert_eq!(overview, h.ok("scene.inspect", json!({})));
        assert_eq!(overview["counts"]["MESH"], 160);
        assert_eq!(overview["camera"], "Cam59");
        let camera = overview["cameras"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["name"] == overview["camera"])
            .unwrap();
        assert_eq!(camera["location"], json!([1.0, 2.0, 3.0]));
        assert_eq!(camera["lens"], 37.0);
        assert_eq!(overview["lights"][0]["location"], json!([4.0, 5.0, 6.0]));
        assert_eq!(overview["lights"][0]["energy"], 123.0);
        assert_eq!(
            overview["materials"][0],
            json!({"name":"Glaze","slots":160})
        );
        for key in ["lights", "cameras", "custom_props"] {
            let shown = overview[key].as_array().map_or(0, Vec::len);
            assert_eq!(
                shown + overview[format!("{key}_omitted")].as_u64().unwrap() as usize,
                full[key].as_array().unwrap().len()
            );
        }
        let children = &overview["collections"][0]["children"];
        // Each omitted group holds one tile. The root also omitted 36 names of each
        // of cameras and lights, counted independently of their detailed sections.
        assert_eq!(
            overview["names_omitted"].as_u64().unwrap(),
            overview["collections_omitted"].as_u64().unwrap() + 72
        );
        assert_eq!(
            children.as_array().unwrap().len()
                + overview["collections_omitted"].as_u64().unwrap() as usize,
            160
        );
        assert_eq!(full["objects"].as_array().unwrap().len(), 281);
        assert_eq!(
            full["collections"][0]["children"].as_array().unwrap().len(),
            160
        );
        assert_eq!(
            full["collections"][0]["names"]["CAMERA"]
                .as_array()
                .unwrap()
                .len(),
            60
        );

        let rows = layout["objects"].as_array().unwrap();
        assert_eq!(
            rows.len() + layout["objects_omitted"].as_u64().unwrap() as usize,
            150
        );
        assert_eq!(rows[0]["name"], "Tile000");
        assert_eq!(rows[0]["world_bbox"]["max"], json!([1.0, 3.0, 3.0]));
        assert_eq!(rows[0]["materials"], json!(["Glaze"]));
        assert_eq!(rows[0]["custom_props_count"], 1);
        assert!(
            layout["more"]["omitted"]
                .as_str()
                .unwrap()
                .contains(&format!("Tile{:03}", rows.len()))
        );
        let recovered = h.ok("scene.inspect", layout["more"]["params"].clone());
        assert_eq!(recovered["objects"].as_array().unwrap().len(), 150);
        assert_eq!(
            recovered["objects"][0]["custom_props"]["metadata"]
                .as_str()
                .unwrap()
                .len(),
            20000
        );
        assert_eq!(recovered["objects"][0]["world_bbox"], rows[0]["world_bbox"]);
        // The recovery hint itself must not reintroduce an unbounded filter list.
        let long_filter = h.ok(
            "scene.inspect",
            json!({
                "type_filter": ["MESH", "X".repeat(15000)], "include_bounds": true, "limit": 1
            }),
        );
        assert!(json_bytes(&long_filter) <= 12 * 1024);
        assert_eq!(long_filter["more"]["params"]["include_bounds"], true);
        assert!(
            long_filter["more"]["omitted"]
                .as_str()
                .unwrap()
                .contains("all objects")
        );
        // A narrow request can afford the properties. Scripts still default to full rows.
        let one = h.ok("scene.inspect", json!({"name_prefix": "Tile001"}));
        assert_eq!(
            one["objects"][0]["custom_props"],
            recovered["objects"][1]["custom_props"]
        );
        let script = h.ok(
            "script.run",
            json!({"code": r#"
const rows = (await ba.scene.inspect({type_filter: "MESH", limit: 150})).objects;
return [rows.length, rows[0].custom_props.metadata.length];"#}),
        );
        assert_eq!(script["result"], json!([150, 20000]));
    });
}
