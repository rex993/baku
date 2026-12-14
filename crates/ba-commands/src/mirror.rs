//! A replica accepts only checked replacements on a known base. Every
//! other write invalidates it. No user program or operator is replayed.
use blender_sys::{BlenderEngine, rna};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Read, Write},
};

const TRANSFORMS: &[&str] = &["location", "rotation_euler", "rotation_quaternion", "scale"];
const RAW_FLOAT: i32 = 5;
// Large or multiple arrays beyond this payload budget use the exact copy.
const MAX_COORDS: usize = 256 * 1024;

#[derive(Debug, Clone, PartialOrd, Ord, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Id {
    kind: String,
    name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Change {
    id: Id,
    // Each field retains its FIRST precondition across a burst of edits.
    fields: BTreeMap<String, (u64, Value)>,
    array: Option<Array>,
}

/// Do not expand mesh buffers into JSON numbers. The local transport
/// writes one bounded raw payload after its metadata frame.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Array {
    channel: Channel,
    before: u64,
    len: usize,
    #[serde(skip)]
    bytes: Vec<u8>,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
enum Channel {
    Position,
    UV { layer: String, legacy: bool },
}
impl Channel {
    fn attr(&self) -> &'static str {
        match self {
            Self::Position => "co",
            Self::UV { legacy: true, .. } => "uv",
            Self::UV { .. } => "vector",
        }
    }
    fn handle(&self, mesh: f64) -> Option<(f64, u32)> {
        if rna::get(mesh, prop(mesh, "is_editmode")?).ok()?.num != 0. {
            return None;
        }
        let (items, width) = match self {
            Self::Position => (get(mesh, "vertices")?, 3),
            Self::UV { layer, legacy } => {
                let uv = rna::coll_get(get(mesh, "uv_layers")?, 0, Some(layer)).ok()??;
                (get(uv, if *legacy { "data" } else { "uv" })?, 2)
            }
        };
        let n = u32::try_from(rna::coll_len(items).ok()?)
            .ok()?
            .checked_mul(width)?;
        (n as usize <= MAX_COORDS).then_some((items, n))
    }
}

/// One integral frame transition may precede or follow local, unanimated
/// transforms. Never reorder writes across a frame boundary.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Frame {
    first: bool,
    before: i32,
    after: i32,
    camera: Option<String>,
    evaluated: BTreeMap<String, Value>,
}

#[derive(Default)]
pub struct Mirror {
    revision: u64,
    acknowledged: Option<u64>,
    pending: BTreeMap<Id, Change>,
    frame: Option<Frame>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Delta {
    base: u64,
    pub revision: u64,
    changes: Vec<Change>,
    frame: Option<Frame>,
}

/// A nested script already owns the main-thread RNA handle table.
pub(crate) fn with_scope<T>(
    f: impl FnOnce() -> Result<T, ba_protocol::CommandError>,
) -> Result<T, ba_protocol::CommandError> {
    if crate::handlers::script::rna_active() {
        return f();
    }
    rna::begin().map_err(crate::handlers::session::map_shim_err)?;
    let value = f();
    rna::end();
    value
}
// Type IDs live for the lifetime of the RNA registry, unlike handles
// which are scoped to one run. Never cache a handle, only its descriptor.
pub(crate) fn descriptor(h: f64) -> Option<std::rc::Rc<Value>> {
    thread_local! {
        static TYPES: std::cell::RefCell<BTreeMap<u32, std::rc::Rc<Value>>> = const { std::cell::RefCell::new(BTreeMap::new()) };
    }
    let key = (h as u64 % 65536) as u32;
    TYPES.with_borrow_mut(|cache| {
        if let std::collections::btree_map::Entry::Vacant(slot) = cache.entry(key) {
            slot.insert(std::rc::Rc::new(
                serde_json::from_str(&rna::type_json(key).ok()?).ok()?,
            ));
        }
        cache.get(&key).cloned()
    })
}
pub(crate) fn index(ty: &Value, list: &str, name: &str) -> Option<u32> {
    ty[list]
        .as_array()?
        .iter()
        .position(|p| p[0] == name)
        .map(|i| i as u32)
}
pub(crate) fn prop(h: f64, name: &str) -> Option<u32> {
    index(descriptor(h)?.as_ref(), "props", name)
}
fn get(h: f64, name: &str) -> Option<f64> {
    let v = rna::get(h, prop(h, name)?).ok()?;
    (v.tag == rna::HANDLE).then_some(v.num)
}
fn collection(kind: &str) -> Option<f64> {
    get(rna::root(0).ok()?, kind)
}

impl Id {
    fn path(&self, field: &str) -> String {
        let name = self.name.replace('\\', "\\\\").replace('"', "\\\"");
        format!("{}[\"{name}\"].{field}", self.kind)
    }
    fn value(&self, eng: &BlenderEngine, field: &str) -> Option<Value> {
        serde_json::from_str(&eng.rna_get_json(&self.path(field)).ok()?).ok()
    }
    fn local(h: f64, kind: &str) -> Option<Self> {
        let ty = descriptor(h)?;
        let property = |p| index(&ty, "props", p);
        for field in [
            "library",
            "override_library",
            "animation_data",
            "parent",
            "shape_keys",
        ] {
            if let Some(i) = property(field)
                && rna::get(h, i).ok()?.tag == rna::HANDLE
            {
                return None;
            }
        }
        let name = rna::get(h, property("name")?).ok()?.text().into_owned();
        // Only the local ID that the same name lookup will resolve.
        if name.is_empty() || rna::coll_get(collection(kind)?, 0, Some(&name)).ok()?? != h {
            return None;
        }
        if rna::coll_len(collection("libraries")?).ok()? > 0 {
            // Local and linked IDs may have the same visible name.
            let siblings = rna::coll_items(collection(kind)?, |items| items.to_vec()).ok()?;
            for other in siblings {
                if other != h && rna::get(other, prop(other, "name")?).ok()?.text() == name {
                    return None;
                }
            }
        }
        Some(Self {
            kind: kind.into(),
            name,
        })
    }
    fn mesh(&self) -> Option<f64> {
        rna::coll_get(collection("meshes")?, 0, Some(&self.name)).ok()?
    }
    fn read(&self, channel: &Channel, buf: &mut Vec<u8>) -> Option<()> {
        let (items, n) = channel.handle(self.mesh()?)?;
        buf.resize(n as usize * 4, 0);
        rna::foreach(items, channel.attr(), false, buf, RAW_FLOAT, n).ok()
    }
}
fn digest(v: &Value) -> u64 {
    ba_supervisor::durable::fnv(v.to_string().as_bytes())
}

impl Mirror {
    pub fn invalidate(&mut self) {
        self.revision += 1;
        self.acknowledged = None;
        self.pending.clear();
        self.frame = None;
    }
    pub fn active(&self) -> bool {
        self.acknowledged.is_some()
    }
    pub fn revision(&self) -> u64 {
        self.revision
    }
    pub fn acknowledge(&mut self) {
        self.acknowledged = Some(self.revision);
        self.pending.clear();
        self.frame = None;
    }
    pub fn delta(&mut self) -> Option<Delta> {
        let base = self.acknowledged?;
        let bytes: usize = self
            .pending
            .values()
            .filter_map(|change| Some(change.array.as_ref()?.len))
            .sum();
        if bytes > MAX_COORDS * 4 {
            return None;
        }
        Some(Delta {
            base,
            revision: self.revision,
            changes: std::mem::take(&mut self.pending).into_values().collect(),
            frame: self.frame.take(),
        })
    }
    fn change(&mut self, id: &Id) -> &mut Change {
        self.pending.entry(id.clone()).or_insert_with(|| Change {
            id: id.clone(),
            fields: BTreeMap::new(),
            array: None,
        })
    }
    fn record(&mut self, eng: &BlenderEngine, id: &Id, field: &str) -> Option<()> {
        let change = self.change(id);
        if !change.fields.contains_key(field) {
            let v = id.value(eng, field)?;
            change.fields.insert(field.into(), (digest(&v), v));
        }
        Some(())
    }
    fn transform(&mut self, eng: &BlenderEngine, id: &Id) -> Option<()> {
        for name in TRANSFORMS.iter().copied().chain(["rotation_mode"]) {
            self.record(eng, id, name)?;
        }
        Some(())
    }
    /// Record camera.fit's world matrix as Blender's resulting local
    /// channels. Constrained, parented or animated cameras use a new base.
    pub(crate) fn camera(
        &mut self,
        eng: &BlenderEngine,
        name: &str,
        lens: Option<&str>,
    ) -> Option<BTreeSet<Id>> {
        if !self.active() || self.frame.is_some() {
            return None;
        }
        let h = rna::coll_get(collection("objects")?, 0, Some(name)).ok()??;
        let obj = Id::local(h, "objects")?;
        if rna::coll_len(get(h, "constraints")?).ok()? != 0
            || obj.value(eng, "rotation_mode")? == "AXIS_ANGLE"
        {
            return None;
        }
        self.transform(eng, &obj)?;
        self.record(eng, &obj, "matrix_world")?;
        let mut ids = BTreeSet::from([obj]);
        if let Some(field) = lens {
            let data = Id::local(get(h, "data")?, "cameras")?;
            self.record(eng, &data, field)?;
            ids.insert(data);
        }
        Some(ids)
    }
    #[cfg(feature = "script")]
    pub(crate) fn track(&mut self, eng: &BlenderEngine, h: f64, prop: u32) -> Option<Id> {
        let ty = descriptor(h)?;
        let field = ty["props"].get(prop as usize)?[0].as_str()?;
        if let Some(frame) = &self.frame
            && !(frame.first && ty["name"] == "Object" && TRANSFORMS.contains(&field))
        {
            return None;
        }
        let (id, path) = match ty["name"].as_str()? {
            "Object" if TRANSFORMS.contains(&field) => {
                let id = Id::local(h, "objects")?;
                self.transform(eng, &id)?;
                return Some(id);
            }
            "Camera" if matches!(field, "lens" | "ortho_scale" | "shift_x" | "shift_y") => {
                (Id::local(h, "cameras")?, field.to_owned())
            }
            "Material" if field == "diffuse_color" => {
                (Id::local(h, "materials")?, field.to_owned())
            }
            "World" if field == "color" => (Id::local(h, "worlds")?, field.to_owned()),
            "PointLight" | "SunLight" | "AreaLight" | "SpotLight"
                if matches!(field, "color" | "energy") =>
            {
                (Id::local(h, "lights")?, field.to_owned())
            }
            "BevelModifier" | "SolidifyModifier" | "SubsurfModifier" | "DisplaceModifier"
                if matches!(
                    field,
                    "width" | "thickness" | "levels" | "render_levels" | "strength" | "segments"
                ) =>
            {
                let id = Id::local(rna::id_data(h).ok()?.num, "objects")?;
                let path = rna::path_from_id(h, Some(field)).ok()?;
                if !path.starts_with("modifiers[") {
                    return None;
                }
                (id, path)
            }
            "NodeSocketColor" | "NodeSocketFloat" | "NodeSocketFloatFactor"
                if field == "default_value" =>
            {
                // Embedded trees share a display name. Resolve by identity,
                // never by node-tree name or by the active material.
                let tree = rna::id_data(h).ok()?.num;
                if get(tree, "animation_data").is_some() {
                    return None;
                }
                let owners =
                    rna::coll_items(collection("materials")?, |items| items.to_vec()).ok()?;
                let mat = owners
                    .into_iter()
                    .find(|&m| get(m, "node_tree") == Some(tree))?;
                let path = rna::path_from_id(h, Some(field)).ok()?;
                if !path.starts_with("nodes[") || !path.contains("].inputs[") {
                    return None;
                }
                (Id::local(mat, "materials")?, format!("node_tree.{path}"))
            }
            _ => return None,
        };
        self.record(eng, &id, &path)?;
        Some(id)
    }
    fn track_array(&mut self, mesh: f64, channel: Channel) -> Option<Id> {
        if self.frame.is_some() {
            return None;
        }
        // A live edit or sculpt buffer can supersede edits on the Mesh
        // datablock. Fence these even if the collection itself is writable.
        let context = rna::root(1).ok()?;
        if rna::get(context, prop(context, "mode")?).ok()?.text() != "OBJECT" {
            return None;
        }
        let id = Id::local(mesh, "meshes")?;
        let change = self.change(&id);
        if let Some(a) = &change.array {
            if a.channel != channel {
                return None;
            }
        } else {
            let mut bytes = Vec::new();
            id.read(&channel, &mut bytes)?;
            change.array = Some(Array {
                before: ba_supervisor::durable::fnv(&bytes),
                channel,
                len: bytes.len(),
                bytes,
            });
        }
        Some(id)
    }
    #[cfg(feature = "script")]
    pub(crate) fn vertices(&mut self, h: f64, attr: &str, raw: i32) -> Option<Id> {
        if raw != RAW_FLOAT {
            return None;
        }
        // Legacy UV collections have no owner on the collection itself.
        // Use an item's owner and prove the path resolves back to this handle.
        let owner = rna::id_data(h).ok()?;
        let mesh = if owner.tag == rna::HANDLE {
            owner.num
        } else {
            rna::id_data(rna::coll_get(h, 0, None).ok()??).ok()?.num
        };
        let channel = match attr {
            "co" => Channel::Position,
            "uv" | "vector" => {
                let path = rna::path_from_id(h, None).ok()?;
                let (name, field) = path.strip_prefix("uv_layers[")?.rsplit_once("].")?;
                if !matches!((field, attr), ("data", "uv") | ("uv", "vector")) {
                    return None;
                }
                Channel::UV {
                    layer: serde_json::from_str(name).ok()?,
                    legacy: attr == "uv",
                }
            }
            _ => return None,
        };
        if channel.handle(mesh)?.0 != h {
            return None;
        }
        self.track_array(mesh, channel)
    }
    pub(crate) fn deform(&mut self, object: &str) -> Option<Id> {
        if !self.active() {
            return None;
        }
        let h = rna::coll_get(collection("objects")?, 0, Some(object)).ok()??;
        Id::local(h, "objects")?;
        if rna::get(h, prop(h, "mode")?).ok()?.text() != "OBJECT" {
            return None;
        }
        self.track_array(get(h, "data")?, Channel::Position)
    }
    #[cfg(feature = "script")]
    pub(crate) fn frame_set(&mut self, h: f64, func: u32, eng: &BlenderEngine) -> bool {
        if self.frame.is_some()
            || self.pending.values().any(|change| {
                change.id.kind != "objects"
                    || change
                        .fields
                        .keys()
                        .any(|k| k != "rotation_mode" && !TRANSFORMS.contains(&k.as_str()))
            })
        {
            return false;
        }
        let Some(ty) = descriptor(h) else {
            return false;
        };
        if ty["name"] != "Scene"
            || ty["funcs"][func as usize][0] != "frame_set"
            || rna::root(1).ok().and_then(|root| get(root, "scene")) != Some(h)
        {
            return false;
        }
        let Some(before) = frame_number(eng) else {
            return false;
        };
        self.frame = Some(Frame {
            first: self.pending.is_empty(),
            before,
            after: before,
            camera: None,
            evaluated: BTreeMap::new(),
        });
        true
    }
    #[cfg(feature = "script")]
    pub(crate) fn updating_mesh(&self, h: f64, func: u32) -> bool {
        let Some(ty) = descriptor(h) else {
            return false;
        };
        ty["name"] == "Mesh"
            && ty["funcs"][func as usize][0] == "update"
            && Id::local(h, "meshes").is_some_and(|id| self.pending.contains_key(&id))
    }
    #[cfg(feature = "script")]
    pub(crate) fn commit(
        &mut self,
        eng: &BlenderEngine,
        written: &BTreeSet<Id>,
        diff: &crate::blend_digest::IdDigestDiff,
    ) {
        if !self.active() {
            return;
        }
        if let Some(frame) = self.frame.as_mut() {
            let Some(after) = frame_number(eng) else {
                return self.invalidate();
            };
            frame.after = after;
            frame.camera = eng.rna_get_json("scene.camera.name").ok();
            // Only animation evaluated by this single frame_set may
            // account for changes outside the scene itself.
            for (kind, ids) in &diff.categories {
                if !ids.added.is_empty()
                    || !ids.removed.is_empty()
                    || !matches!(*kind, "scenes" | "objects")
                {
                    return self.invalidate();
                }
                if *kind == "objects" {
                    for name in &ids.changed {
                        // A post-frame RNA write can leave the matrix pending
                        // evaluation; its local channels are checked separately.
                        if frame.first
                            && written
                                .iter()
                                .any(|id| id.kind == "objects" && id.name == *name)
                        {
                            continue;
                        }
                        let path =
                            format!("{}.matrix_world", crate::handlers::scene::rna_key(name));
                        let Some(matrix) = crate::handlers::scene::rna_opt(eng, &path) else {
                            return self.invalidate();
                        };
                        frame.evaluated.insert(path, matrix);
                    }
                }
            }
            self.finish(eng, written);
            return;
        }
        // Reuse script.run's canonical diff to catch *any* ID not covered
        // by the journal, including a mutation on another kind with the same name.
        if diff.categories.iter().any(|(kind, ids)| {
            !ids.added.is_empty()
                || !ids.removed.is_empty()
                || ids.changed.iter().any(|name| {
                    !written.contains(&Id {
                        kind: (*kind).into(),
                        name: name.clone(),
                    })
                })
        }) {
            return self.invalidate();
        }
        self.finish(eng, written)
    }
    pub(crate) fn finish(&mut self, eng: &BlenderEngine, written: &BTreeSet<Id>) {
        for id in written {
            let Some(change) = self.pending.get_mut(id) else {
                return self.invalidate();
            };
            for (field, (_, v)) in &mut change.fields {
                let Some(after) = id.value(eng, field) else {
                    return self.invalidate();
                };
                *v = after;
            }
            if let Some(a) = &mut change.array
                && (id.read(&a.channel, &mut a.bytes).is_none() || a.bytes.len() != a.len)
            {
                return self.invalidate();
            }
        }
        self.revision += 1;
    }
}

impl Change {
    fn matches(&self, eng: &BlenderEngine, before: bool, check: &mut Vec<u8>) -> bool {
        self.fields.iter().all(|(field, (old, new))| {
            self.id.value(eng, field).is_some_and(|v| {
                if before {
                    digest(&v) == *old
                } else {
                    v == *new
                }
            })
        }) && self.array.as_ref().is_none_or(|a| {
            self.id.read(&a.channel, check).is_some()
                && if before {
                    ba_supervisor::durable::fnv(check) == a.before
                } else {
                    *check == a.bytes
                }
        })
    }
    fn write(&mut self, eng: &BlenderEngine) -> Option<()> {
        for (field, (_, value)) in &self.fields {
            if field == "rotation_mode" {
                continue;
            }
            let path = self.id.path(field);
            if self.id.value(eng, field).as_ref() != Some(value) {
                eng.rna_set_any_json(&path, &value.to_string()).ok()?;
            }
        }
        if let Some(a) = &mut self.array {
            let mesh = self.id.mesh()?;
            let (items, n) = a.channel.handle(mesh)?;
            if n as usize * 4 != a.bytes.len() {
                return None;
            }
            rna::foreach(items, a.channel.attr(), true, &mut a.bytes, RAW_FLOAT, n).ok()?;
            rna::call(
                mesh,
                index(descriptor(mesh)?.as_ref(), "funcs", "update")?,
                &[],
            )
            .ok()?;
        }
        Some(())
    }
}
fn frame_number(eng: &BlenderEngine) -> Option<i32> {
    use crate::handlers::scene::rna_opt;
    if rna_opt(eng, "scene.frame_subframe")?.as_f64()? != 0. {
        return None;
    }
    i32::try_from(rna_opt(eng, "scene.frame_current")?.as_i64()?).ok()
}
impl Frame {
    fn apply(&self, eng: &BlenderEngine) -> bool {
        frame_number(eng) == Some(self.before)
            && eng.scene_set_frame(self.after).is_ok()
            && frame_number(eng) == Some(self.after)
            && eng.rna_get_json("scene.camera.name").ok() == self.camera
            && self
                .evaluated
                .iter()
                .all(|(k, v)| crate::handlers::scene::rna_opt(eng, k).as_ref() == Some(v))
    }
}
impl Delta {
    pub fn write_buffers(&self, w: &mut impl Write) -> io::Result<()> {
        for a in self.changes.iter().filter_map(|c| c.array.as_ref()) {
            w.write_all(&a.bytes)?
        }
        Ok(())
    }
    pub fn read_buffers(&mut self, r: &mut impl Read) -> io::Result<()> {
        let mut left = MAX_COORDS * 4;
        for a in self.changes.iter_mut().filter_map(|c| c.array.as_mut()) {
            left = left.checked_sub(a.len).ok_or(io::ErrorKind::InvalidData)?;
            a.bytes.resize(a.len, 0);
            r.read_exact(&mut a.bytes)?;
        }
        Ok(())
    }
    pub fn apply(&mut self, eng: &BlenderEngine, revision: Option<u64>) -> bool {
        if revision != Some(self.base) || self.revision < self.base {
            return false;
        }
        if let Some(frame) = &self.frame
            && frame.first
            && !frame.apply(eng)
        {
            return false;
        }
        let mesh = self.changes.iter().any(|c| c.array.is_some());
        if mesh && rna::begin().is_err() {
            return false;
        }
        let mut scratch = Vec::new();
        let ok = self
            .changes
            .iter()
            .all(|c| c.matches(eng, true, &mut scratch))
            && self.changes.iter_mut().all(|c| c.write(eng).is_some())
            && match &self.frame {
                Some(frame) if !frame.first => frame.apply(eng),
                _ => self.changes.is_empty() || eng.depsgraph_update().is_ok(),
            }
            && self
                .changes
                .iter()
                .all(|c| c.matches(eng, false, &mut scratch));
        if mesh {
            rna::end();
        }
        ok
    }
    pub fn count(&self) -> usize {
        self.changes.len() + usize::from(self.frame.is_some())
    }
}

/// Whether a `session.save` leaves the acknowledged base the scene a render reads.
///
/// A save runs Blender's `wm_file_write` steps before writing (shim `ba_file_save`, ba_shim.cc
/// 1938-1949; wm_files.cc:2241-2298; lines are Blender 5.3 02f0899d), and each can change the
/// live scene:
/// - `pre_save_assets`: asset metadata only (`AssetMetaData` id-properties: action.cc:727-734,
///   object.cc:1252-1261, brush.cc:543-584, node.cc:2462-2493). Not a render input.
/// - `BKE_lib_override_library_main_operations_create` (wm_files.cc:2241): `BKE_pose_ensure` on
///   every armature object (lib_override.cc:5092-5097) rebuilds a pose flagged `POSE_RECALC`
///   (armature.cc:3064), a flag RNA does not expose, so any armature fences; then it creates,
///   restores (lib_override.cc:5184-5187) and cleans up (:5196) the operations of library
///   overrides, whose reference is always a linked ID (DNA_ID.h:342), so any library fences.
///   Its view-layer resync (lib_override.cc:5101) is the one below.
/// - autopack (wm_files.cc:2295) packs external files into the scene: fences.
/// - `ED_editors_flush_edits` (wm_files.cc:2298) writes Edit Mode and sculpt buffers into the
///   object data: any object outside Object and Pose mode fences.
/// - `BKE_main_view_layers_synced_ensure` (writefile.cc:1818) runs in every write, including
///   the exact copy that stages a base. Every edit that can unsync a view layer is outside the
///   patchable fields (`Mirror::track`) and fences, so while a base is live it has nothing to do.
/// - path remapping (writefile.cc:2036-2112): restored for a copy (:2130-2132), a no-op for a
///   save over the session's own file. Any other save moves the base relative paths resolve
///   against (a first save makes every path relative), so it fences.
///
/// Keep the base only when none of these can change what a render reads.
pub fn save_keeps_base(eng: &BlenderEngine, params: &Value) -> bool {
    let copy = params.get("copy").and_then(Value::as_bool) == Some(true);
    let path = params.get("path").and_then(Value::as_str).unwrap_or("");
    if !copy && !same_file(&eng.file_path(), path) {
        return false;
    }
    !may_autopack(eng) && with_scope(|| Ok(save_side_effects())).ok().flatten() == Some(false)
}

/// A normal save can pack files into the live scene, including on a Save Copy.
pub(crate) fn may_autopack(eng: &BlenderEngine) -> bool {
    eng.rna_get_json("data.use_autopack")
        .ok()
        .and_then(|raw| serde_json::from_str::<bool>(&raw).ok())
        != Some(false)
}

/// The same saved file: a non-empty name in the same existing directory.
fn same_file(old: &str, new: &str) -> bool {
    let (old, new) = (std::path::Path::new(old), std::path::Path::new(new));
    let dir = |p: &std::path::Path| p.parent().and_then(|d| std::fs::canonicalize(d).ok());
    old.file_name().is_some() && old.file_name() == new.file_name() && {
        let at = dir(old);
        at.is_some() && at == dir(new)
    }
}

/// Whether a save may change the live scene (see [`save_keeps_base`]): a linked library (the
/// only way to a library override), an armature object (its pose may be rebuilt) or an object
/// outside Object and Pose mode (its buffers are flushed). None when the data cannot be read.
fn save_side_effects() -> Option<bool> {
    if rna::coll_len(collection("libraries")?).ok()? > 0 {
        return Some(true);
    }
    let objects = rna::coll_items(collection("objects")?, |items| items.to_vec()).ok()?;
    for object in objects {
        // A value's text lives in a shared buffer: test each before the next read.
        let mode = rna::get(object, prop(object, "mode")?).ok()?;
        if !matches!(mode.text().as_ref(), "OBJECT" | "POSE") {
            return Some(true);
        }
        let kind = rna::get(object, prop(object, "type")?).ok()?;
        if kind.text() == "ARMATURE" {
            return Some(true);
        }
    }
    Some(false)
}
/// A constant-size guard over settings temporarily owned by render
/// handlers. In particular the shot digest intentionally omits the active
/// frame, subframe and camera. Do not save/digest a .blend on the hot path.
#[derive(PartialEq, Debug)]
pub struct RenderState(Vec<Option<String>>);
impl RenderState {
    pub fn capture(eng: &BlenderEngine) -> Self {
        const FIELDS: &[&str] = &[
            "scene.frame_current",
            "scene.frame_subframe",
            "scene.camera.name",
            "scene.frame_start",
            "scene.frame_end",
            "scene.frame_step",
            "scene.render.engine",
            "scene.render.resolution_x",
            "scene.render.resolution_y",
            "scene.render.resolution_percentage",
            "scene.render.film_transparent",
            "scene.render.filepath",
            "scene.render.use_file_extension",
            "scene.render.use_simplify",
            "scene.render.simplify_subdivision_render",
            "scene.render.use_persistent_data",
            "scene.render.image_settings.file_format",
            "scene.render.image_settings.color_mode",
            "scene.view_settings.view_transform",
            "scene.eevee.taa_render_samples",
            "scene.cycles.samples",
            "scene.cycles.device",
        ];
        Self(
            FIELDS
                .iter()
                .map(|path| eng.rna_get_json(path).ok())
                .collect(),
        )
    }
}
