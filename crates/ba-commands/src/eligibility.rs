//! Whether the live scene can be checkpointed and reopened by the parking path.
//!
//! The answer is deliberately conservative: parking is an optimization, so anything whose
//! reopen behaviour is not proven is pinned in its worker instead. The check only reads the
//! scene through the existing RNA shim and never writes, saves, evaluates or runs a script.
//!
//! Safe today: an ordinary scene in Object/Pose mode, including an unsaved one; clean generated
//! images; clean packed files with relative paths; and linked data that is entirely packed and
//! has no overrides.
//!
//! Pinned: dirty image buffers (generated or packed), live Render Result/Viewer images,
//! sequence/movie/UDIM/multiview images, external (unpacked) images, unpacked libraries and any
//! library override, simulations and their caches (cloth, soft body, fluid, dynamic paint,
//! particles, rigid body, ocean, Alembic/geometry-node bakes), sequencer strips, external
//! movie/sound/cache/volume media, non-Object/non-Pose edit modes, and a worker whose script
//! wrote a `bpy.app` member: those members are process globals a reopen cannot restore, and the
//! write is recorded as it happens, never guessed from the script's text.

use blender_sys::rna;
use serde_json::Value as Json;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};

/// Public entry point for the supervisor/daemon park path. Must run on the engine's thread,
/// after any pending depsgraph evaluation has been flushed and with no command in flight.
/// `Err` is the human-readable reason to keep the worker alive.
pub fn check() -> Result<(), String> {
    if app_written() {
        return Err(
            "a script wrote a bpy.app member; that process state would not survive a reopen".into(),
        );
    }
    rna::begin().map_err(|e| format!("cannot inspect the scene before parking: {}", e.message))?;
    let result = inspect();
    let _ = rna::end();
    result
}

/// Set once a script's `bpy.app` write lands: the members it writes (`G.debug`, `G.debug_value`,
/// `G.f`) are process globals, not scene data, so a reopen from a checkpoint would silently lose
/// them. The script host records a write here once `blender_sys::app::set` returns `Ok`, so a
/// refused write, a read, or the script's text never pin anything.
static APP_WRITTEN: AtomicBool = AtomicBool::new(false);

/// Records a `bpy.app` write that Blender accepted, called from the shim's `appset` on the
/// engine's thread.
pub fn note_app_write() {
    APP_WRITTEN.store(true, Ordering::SeqCst);
}

/// Whether a script has written a `bpy.app` member in this worker's life.
fn app_written() -> bool {
    APP_WRITTEN.load(Ordering::SeqCst)
}

fn inspect() -> Result<(), String> {
    let mut rna = Rna::new();
    let data =
        rna::root(0).map_err(|e| format!("cannot read bpy.data before parking: {}", e.message))?;

    rna.check_images(data)?;
    rna.check_libraries(data)?;
    if rna.any_override(data)? {
        return Err(
            "the file carries library overrides; their reopen behaviour is unverified".into(),
        );
    }
    rna.check_objects(data)?;
    rna.check_node_groups(data)?;
    rna.check_scenes(data)?;
    rna.check_media(data)
}

/// RNA handle cache: one property index per struct type, plus the collection properties of a
/// struct for the generic override walk.
#[derive(Default)]
struct Rna {
    types: HashMap<u32, TypeInfo>,
}

struct TypeInfo {
    index: HashMap<String, u32>,
    kinds: Vec<(String, char)>,
}

impl Rna {
    fn new() -> Self {
        Self {
            types: HashMap::new(),
        }
    }

    fn info(&mut self, ty: u32) -> Result<&TypeInfo, String> {
        if let std::collections::hash_map::Entry::Vacant(e) = self.types.entry(ty) {
            let raw = rna::type_json(ty).map_err(|e| {
                format!("cannot describe an RNA type before parking: {}", e.message)
            })?;
            let json: Json = serde_json::from_str(&raw)
                .map_err(|e| format!("invalid RNA type description before parking: {e}"))?;
            let mut index = HashMap::new();
            let mut kinds = Vec::new();
            for (at, prop) in json["props"]
                .as_array()
                .ok_or_else(|| "RNA type description has no properties".to_string())?
                .iter()
                .enumerate()
            {
                let Some(name) = prop[0].as_str() else {
                    continue;
                };
                let kind = prop[1]
                    .as_str()
                    .and_then(|kind| kind.chars().next())
                    .unwrap_or('?');
                index.insert(name.to_string(), at as u32);
                kinds.push((name.to_string(), kind));
            }
            e.insert(TypeInfo { index, kinds });
        }
        Ok(self.types.get(&ty).expect("type inserted"))
    }

    fn has_prop(&mut self, handle: f64, name: &str) -> Result<bool, String> {
        let ty = type_id(handle);
        Ok(self.info(ty)?.index.contains_key(name))
    }

    fn prop(&mut self, handle: f64, name: &str) -> Result<u32, String> {
        let ty = type_id(handle);
        self.info(ty)?
            .index
            .get(name)
            .copied()
            .ok_or_else(|| format!("RNA property '{name}' is unavailable before parking"))
    }

    fn get(&mut self, handle: f64, name: &str) -> Result<rna::Value, String> {
        let prop = self.prop(handle, name)?;
        rna::get(handle, prop).map_err(|e| {
            format!(
                "cannot read RNA property '{name}' before parking: {}",
                e.message
            )
        })
    }

    fn text(&mut self, handle: f64, name: &str) -> Result<String, String> {
        Ok(self.get(handle, name)?.text().into_owned())
    }

    fn optional_text(&mut self, handle: f64, name: &str) -> Result<Option<String>, String> {
        if !self.has_prop(handle, name)? {
            return Ok(None);
        }
        Ok(Some(self.text(handle, name)?))
    }

    fn flag(&mut self, handle: f64, name: &str) -> Result<bool, String> {
        Ok(self.get(handle, name)?.num != 0.0)
    }

    fn optional_flag(&mut self, handle: f64, name: &str) -> Result<Option<bool>, String> {
        if !self.has_prop(handle, name)? {
            return Ok(None);
        }
        Ok(Some(self.flag(handle, name)?))
    }

    fn int(&mut self, handle: f64, name: &str) -> Result<i64, String> {
        Ok(self.get(handle, name)?.num as i64)
    }

    fn optional_int(&mut self, handle: f64, name: &str) -> Result<Option<i64>, String> {
        if !self.has_prop(handle, name)? {
            return Ok(None);
        }
        Ok(Some(self.int(handle, name)?))
    }

    fn items(&mut self, handle: f64, name: &str) -> Result<Vec<f64>, String> {
        let collection = self.get(handle, name)?;
        if collection.tag != rna::HANDLE {
            return Ok(Vec::new());
        }
        rna::coll_items(collection.num, |items| items.to_vec()).map_err(|e| {
            format!(
                "cannot read collection '{name}' before parking: {}",
                e.message
            )
        })
    }

    fn optional_items(&mut self, handle: f64, name: &str) -> Result<Vec<f64>, String> {
        if !self.has_prop(handle, name)? {
            return Ok(Vec::new());
        }
        self.items(handle, name)
    }

    fn optional_pointer(&mut self, handle: f64, name: &str) -> Result<Option<f64>, String> {
        if !self.has_prop(handle, name)? {
            return Ok(None);
        }
        let value = self.get(handle, name)?;
        Ok((value.tag == rna::HANDLE).then_some(value.num))
    }

    /// The size of an ID's first packed file, if it has one. A zero-length packed payload is not
    /// considered a usable immutable source.
    fn packed_size(&mut self, handle: f64, name: &str) -> Result<Option<u64>, String> {
        let Some(packed) = self.optional_pointer(handle, name)? else {
            return Ok(None);
        };
        let size = self.get(packed, "size")?.num;
        Ok(Some(size.max(0.0) as u64))
    }

    /// The first item with users (or no users property), so media that nothing references does
    /// not pin the scene.
    fn first_used(&mut self, items: Vec<f64>) -> Result<Option<f64>, String> {
        for item in items {
            if self.optional_int(item, "users")?.unwrap_or(1) > 0 {
                return Ok(Some(item));
            }
        }
        Ok(None)
    }

    fn collections(&mut self, handle: f64) -> Result<Vec<String>, String> {
        let ty = type_id(handle);
        let mut out = Vec::new();
        for (name, kind) in &self.info(ty)?.kinds {
            if *kind == 'c' {
                out.push(name.clone());
            }
        }
        Ok(out)
    }

    /// Any local override, on any bpy.data ID type. Overrides are reconstructed from their
    /// reference and operations on read, not restored as ordinary saved data.
    fn any_override(&mut self, data: f64) -> Result<bool, String> {
        for collection in self.collections(data)? {
            for item in self.items(data, &collection)? {
                if self.optional_pointer(item, "override_library")?.is_some() {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    fn check_images(&mut self, data: f64) -> Result<(), String> {
        for image in self.items(data, "images")? {
            let name = self.text(image, "name")?;
            let source = self.text(image, "source")?;
            let kind = self.text(image, "type")?;
            let dirty = self.flag(image, "is_dirty")?;
            let has_data = self.optional_flag(image, "has_data")?.unwrap_or(true);
            if dirty {
                return Err(format!(
                    "image '{name}' has unsaved pixels; a reopen would lose them (packed images included)"
                ));
            }
            if source == "VIEWER" || kind == "RENDER_RESULT" || kind == "COMPOSITING" {
                if !has_data {
                    continue;
                }
                return Err(format!(
                    "image '{name}' is a live render/viewer result; a reopen would not restore it"
                ));
            }
            if matches!(source.as_str(), "SEQUENCE" | "MOVIE" | "TILED") {
                return Err(format!(
                    "image '{name}' is a {source} source; its sequence/tiles/state is not verified for parking"
                ));
            }
            if self.optional_flag(image, "is_multiview")?.unwrap_or(false) {
                return Err(format!(
                    "image '{name}' is multiview; its per-view buffers are not verified for parking"
                ));
            }
            if let Some(size) = self.packed_size(image, "packed_file")? {
                if size == 0 {
                    return Err(format!("image '{name}' has an empty packed payload"));
                }
                continue;
            }
            if source == "GENERATED" {
                continue;
            }
            return Err(format!(
                "image '{name}' is an external image; only packed images and generated images are verified for parking"
            ));
        }
        Ok(())
    }

    fn check_libraries(&mut self, data: f64) -> Result<(), String> {
        for library in self.items(data, "libraries")? {
            let name = self.text(library, "name")?;
            match self.packed_size(library, "packed_file")? {
                Some(0) => return Err(format!("library '{name}' has an empty packed payload")),
                Some(_) => continue,
                None => {
                    return Err(format!(
                        "library '{name}' is linked from an external .blend; its dependency bytes are unverified"
                    ));
                }
            }
        }
        Ok(())
    }

    fn check_objects(&mut self, data: f64) -> Result<(), String> {
        for object in self.items(data, "objects")? {
            let name = self.text(object, "name")?;
            if let Some(mode) = self.optional_text(object, "mode")? {
                // Pose changes live in saved object/action data; the other modes keep runtime
                // edit buffers that an exact save does not flush.
                if mode != "OBJECT" && mode != "POSE" {
                    return Err(format!(
                        "object '{name}' is in {mode} mode; its unflushed edit state is not saved"
                    ));
                }
            }
            for modifier in self.optional_items(object, "modifiers")? {
                let kind = self.text(modifier, "type")?;
                if is_simulation_modifier(&kind) {
                    return Err(format!(
                        "object '{name}' has a {kind} modifier; live simulation state is not verified for parking"
                    ));
                }
                if kind == "NODES" && !self.optional_items(modifier, "bakes")?.is_empty() {
                    return Err(format!(
                        "object '{name}' has geometry-node bakes; their cache state is not verified for parking"
                    ));
                }
            }
            if !self.optional_items(object, "particle_systems")?.is_empty() {
                return Err(format!(
                    "object '{name}' has particle systems; their caches are not verified for parking"
                ));
            }
        }
        Ok(())
    }

    fn check_node_groups(&mut self, data: f64) -> Result<(), String> {
        for group in self.optional_items(data, "node_groups")? {
            let users = self.optional_int(group, "users")?.unwrap_or(1);
            if users == 0 {
                continue;
            }
            let name = self.text(group, "name")?;
            for node in self.optional_items(group, "nodes")? {
                let idname = self.text(node, "bl_idname")?;
                if matches!(
                    idname.as_str(),
                    "GeometryNodeSimulationOutput" | "GeometryNodeBake"
                ) {
                    return Err(format!(
                        "node group '{name}' has a {idname} node; live simulation/bake state is not verified for parking"
                    ));
                }
            }
        }
        Ok(())
    }

    fn check_scenes(&mut self, data: f64) -> Result<(), String> {
        for scene in self.items(data, "scenes")? {
            let name = self.text(scene, "name")?;
            if self.optional_pointer(scene, "rigidbody_world")?.is_some() {
                return Err(format!(
                    "scene '{name}' has a rigid-body world; its point cache is not verified for parking"
                ));
            }
            if let Some(editor) = self.optional_pointer(scene, "sequence_editor")?
                && !self.items(editor, "strips")?.is_empty()
            {
                return Err(format!(
                    "scene '{name}' has sequencer strips; their media and runtime state are not verified for parking"
                ));
            }
        }
        Ok(())
    }

    fn check_media(&mut self, data: f64) -> Result<(), String> {
        for font in self.optional_items(data, "fonts")? {
            let path = self.text(font, "filepath")?;
            if !path.is_empty()
                && path != "<builtin>"
                && self.packed_size(font, "packed_file")?.unwrap_or_default() == 0
            {
                return Err(format!(
                    "external font '{path}' has no verified packed source"
                ));
            }
        }
        let clips = self.optional_items(data, "movieclips")?;
        if let Some(clip) = self.first_used(clips)? {
            let name = self.text(clip, "name")?;
            return Err(format!(
                "movie clip '{name}' is external media; its bytes are unverified"
            ));
        }
        for sound in self.optional_items(data, "sounds")? {
            let users = self.optional_int(sound, "users")?.unwrap_or(1);
            if users == 0 {
                continue;
            }
            let name = self.text(sound, "name")?;
            match self.packed_size(sound, "packed_file")? {
                Some(0) => return Err(format!("sound '{name}' has an empty packed payload")),
                Some(_) => continue,
                None => {
                    return Err(format!(
                        "sound '{name}' is external media; its bytes are unverified"
                    ));
                }
            }
        }
        let caches = self.optional_items(data, "cache_files")?;
        if let Some(cache) = self.first_used(caches)? {
            let name = self.text(cache, "name")?;
            return Err(format!(
                "cache file '{name}' is external or runtime cache data; it is not verified for parking"
            ));
        }
        for volume in self.optional_items(data, "volumes")? {
            let users = self.optional_int(volume, "users")?.unwrap_or(1);
            if users == 0 {
                continue;
            }
            let name = self.text(volume, "name")?;
            if let Some(size) = self.packed_size(volume, "packed_file")? {
                if size == 0 {
                    return Err(format!("volume '{name}' has an empty packed payload"));
                }
                continue;
            }
            if self
                .optional_text(volume, "filepath")?
                .is_some_and(|path| !path.is_empty())
            {
                return Err(format!(
                    "volume '{name}' references an external file; its bytes are unverified"
                ));
            }
        }
        Ok(())
    }
}

fn is_simulation_modifier(kind: &str) -> bool {
    matches!(
        kind,
        "CLOTH"
            | "SOFT_BODY"
            | "FLUID"
            | "DYNAMIC_PAINT"
            | "PARTICLE_SYSTEM"
            | "OCEAN"
            | "MESH_CACHE"
            | "MESH_SEQUENCE_CACHE"
    )
}

/// The encoded handle is handle * 65536 + type id; the type id selects the cached property table.
fn type_id(handle: f64) -> u32 {
    (handle as u64 % 65536) as u32
}
