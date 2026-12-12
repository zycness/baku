//! Content digest of the live scene, for the per-shot contact-sheet tile cache.
//!
//! The scene is saved as an exact copy kept in memory (uncompressed, `ba_file_save_exact_to`)
//! and its bytes are parsed here: blocks are grouped per datablock (an ID block plus the DATA blocks after it) and
//! every datablock is hashed byte for byte with its SDNA, so anything Blender saves is
//! covered (animation, drivers, node values, materials, world, render and colour settings,
//! modifiers, packed files) without listing properties. Pointer members (found through the
//! file's SDNA) are hashed as what they point at, not as saved addresses: a block of the same
//! datablock by its position, another datablock by its name (a linked one with its library's,
//! as it shares its name with its override), anything unsaved as null (which is what reading
//! the file gives). IDProperty groups are hashed with their members in any
//! order (renders re-register add-on properties and reorder them).
//! Fields that only cache evaluation results (Object.base_flag/base_local_view_bits, driver
//! curval, the texture-space "evaluated" bit and auto texture-space bounds) are masked, so an unchanged scene hashes the same
//! on every save.
//!
//! What is left out of the global hash, and why:
//! - UI datablocks (window manager, screens, workspaces): they never reach a render.
//! - Scene.camera, Scene.markers (and the TimelineMarker blocks), Scene.r.cfra/subframe:
//!   renders switch scene.camera through markers and restore the frame; the shot key
//!   carries the camera and frames itself. Scene.r.pic (the output path) never shows in a
//!   render.
//! - Isolated shot cameras: a camera object nothing else points at (no children, constraint,
//!   driver, modifier or node references; not in a collection that is instanced or used by
//!   anything but its parent collections and scenes; its name in no scripted driver
//!   expression), together with camera data and actions used only by such cameras. Each one
//!   gets its own digest, so editing one shot's camera keeps the other shots' tiles.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{DefaultHasher, Hasher};

/// Datablocks whose content never reaches a render (window manager, screens, workspaces).
const UI_CODES: [&[u8; 2]; 3] = [b"WM", b"SR", b"WS"];
/// Structs that only express membership (view-layer bases, collection contents, markers).
const MEMBERSHIP_STRUCTS: [&str; 5] = [
    "Base",
    "CollectionObject",
    "CollectionChild",
    "LayerCollection",
    "TimeMarker",
];
/// Structs whose presence means a render can depend on caches or media outside the .blend
/// or on evaluation history (physics point caches, geometry-node bakes, sequencer strips).
const UNCACHEABLE_STRUCTS: [(&str, &str); 3] = [
    ("PointCache", "physics or particle point caches"),
    ("NodesModifierBake", "geometry-node bakes"),
    ("Strip", "video sequencer strips"),
];
/// Geometry-node types whose output depends on evaluation history or bake files.
const UNCACHEABLE_NODES: [&str; 2] = ["GeometryNodeSimulationOutput", "GeometryNodeBake"];
const ID_FLAG_EMBEDDED_DATA: u16 = 1 << 10;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CameraDigest {
    /// True when the camera's datablocks are hashed into `local` instead of the global hash.
    pub isolated: bool,
    /// Hash of the camera's own datablocks (0 when not isolated).
    pub local: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SceneDigest {
    /// Hash of every render-relevant datablock outside the isolated cameras.
    pub global: u64,
    /// Per requested camera object name.
    pub cameras: BTreeMap<String, CameraDigest>,
    /// Why tiles of this scene must not be cached, if they must not.
    pub uncacheable: Option<String>,
    /// Number of datablocks hashed (global + local).
    pub datablocks: usize,
}

struct Block<'a> {
    code: [u8; 4],
    sdna: usize,
    old: u64,
    nr: usize,
    data: &'a [u8],
}

struct SdnaStruct {
    type_index: usize,
    /// (type index, member name) in declaration order.
    members: Vec<(usize, String)>,
}

struct Sdna {
    types: Vec<String>,
    type_sizes: Vec<usize>,
    structs: Vec<SdnaStruct>,
    struct_by_type: HashMap<String, usize>,
}

fn read_u16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}
fn read_u32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}
fn read_u64(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

fn read_names(b: &[u8], pos: &mut usize, tag: &[u8; 4]) -> Option<Vec<String>> {
    if b.get(*pos..*pos + 4)? != tag {
        return None;
    }
    let count = read_u32(b, *pos + 4)? as usize;
    *pos += 8;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let len = b.get(*pos..)?.iter().position(|c| *c == 0)?;
        out.push(String::from_utf8_lossy(&b[*pos..*pos + len]).into_owned());
        *pos += len + 1;
    }
    *pos = pos.next_multiple_of(4);
    Some(out)
}

impl Sdna {
    fn parse(b: &[u8]) -> Option<Self> {
        if b.get(0..4)? != b"SDNA" {
            return None;
        }
        let mut pos = 4;
        let names = read_names(b, &mut pos, b"NAME")?;
        let types = read_names(b, &mut pos, b"TYPE")?;
        if b.get(pos..pos + 4)? != b"TLEN" {
            return None;
        }
        pos += 4;
        let mut type_sizes = Vec::with_capacity(types.len());
        for i in 0..types.len() {
            type_sizes.push(read_u16(b, pos + 2 * i)? as usize);
        }
        pos = (pos + 2 * types.len()).next_multiple_of(4);
        if b.get(pos..pos + 4)? != b"STRC" {
            return None;
        }
        let count = read_u32(b, pos + 4)? as usize;
        pos += 8;
        let mut structs = Vec::with_capacity(count);
        let mut struct_by_type = HashMap::new();
        for index in 0..count {
            let type_index = read_u16(b, pos)? as usize;
            let member_count = read_u16(b, pos + 2)? as usize;
            pos += 4;
            let mut members = Vec::with_capacity(member_count);
            for _ in 0..member_count {
                let t = read_u16(b, pos)? as usize;
                let n = read_u16(b, pos + 2)? as usize;
                members.push((t, names.get(n)?.clone()));
                pos += 4;
            }
            struct_by_type.insert(types.get(type_index)?.clone(), index);
            structs.push(SdnaStruct {
                type_index,
                members,
            });
        }
        Some(Self {
            types,
            type_sizes,
            structs,
            struct_by_type,
        })
    }

    fn struct_name(&self, sdna: usize) -> &str {
        self.structs
            .get(sdna)
            .and_then(|s| self.types.get(s.type_index))
            .map_or("", String::as_str)
    }

    /// Size of one member: pointers are 8 bytes, arrays multiply.
    fn member_size(&self, type_index: usize, name: &str) -> usize {
        let count: usize = name
            .split('[')
            .skip(1)
            .filter_map(|part| part.split(']').next()?.parse::<usize>().ok())
            .product();
        let unit = if name.starts_with('*') || name.starts_with('(') {
            8
        } else {
            self.type_sizes.get(type_index).copied().unwrap_or(0)
        };
        unit * count.max(1)
    }

    /// Byte offset and size of a (nested) member, e.g. `["r", "cfra"]` in Scene.
    fn member(&self, struct_type: &str, path: &[&str]) -> Option<(usize, usize)> {
        let mut st = &self.structs[*self.struct_by_type.get(struct_type)?];
        let mut base = 0;
        for (depth, want) in path.iter().enumerate() {
            let mut offset = 0;
            let mut found = None;
            for (t, name) in &st.members {
                let bare = name.trim_start_matches('*').split('[').next().unwrap_or("");
                let size = self.member_size(*t, name);
                if bare == *want {
                    found = Some((*t, offset, size, name.starts_with('*')));
                    break;
                }
                offset += size;
            }
            let (t, offset, size, is_ptr) = found?;
            base += offset;
            if depth + 1 == path.len() {
                return Some((base, size));
            }
            if is_ptr {
                return None;
            }
            st = &self.structs[*self.struct_by_type.get(self.types.get(t)?)?];
        }
        None
    }

    fn struct_size(&self, struct_type: &str) -> Option<usize> {
        let index = *self.struct_by_type.get(struct_type)?;
        self.type_sizes.get(self.structs[index].type_index).copied()
    }
}

fn parse_blocks(bytes: &[u8]) -> Result<Vec<Block<'_>>, String> {
    if bytes.len() < 12 || &bytes[..7] != b"BLENDER" {
        return Err("not a .blend file".into());
    }
    // Legacy header "BLENDER-v###" (8-byte pointers, little endian) with SmallBHead8, or the
    // 5.x header "BLENDER17-01v####" with LargeBHead8.
    let (mut pos, large) = match bytes[7] {
        b'-' if bytes[8] == b'v' => (12, false),
        b'1' if bytes.len() >= 17 && &bytes[7..13] == b"17-01v" => (17, true),
        _ => return Err("unsupported .blend header (needs 64-bit little endian)".into()),
    };
    let mut blocks = Vec::new();
    loop {
        let head = if large { 32 } else { 24 };
        if pos + head > bytes.len() {
            return Err("truncated .blend file".into());
        }
        let code: [u8; 4] = bytes[pos..pos + 4].try_into().unwrap();
        let (sdna, old, len, nr) = if large {
            (
                read_u32(bytes, pos + 4).unwrap() as usize,
                read_u64(bytes, pos + 8).unwrap(),
                read_u64(bytes, pos + 16).unwrap() as usize,
                read_u64(bytes, pos + 24).unwrap() as usize,
            )
        } else {
            (
                read_u32(bytes, pos + 16).unwrap() as usize,
                read_u64(bytes, pos + 8).unwrap(),
                read_u32(bytes, pos + 4).unwrap() as usize,
                read_u32(bytes, pos + 20).unwrap() as usize,
            )
        };
        pos += head;
        if &code == b"ENDB" {
            return Ok(blocks);
        }
        let data = bytes
            .get(pos..pos.checked_add(len).ok_or("bad block length")?)
            .ok_or("truncated .blend block")?;
        blocks.push(Block {
            code,
            sdna,
            old,
            nr,
            data,
        });
        pos += len;
    }
}

/// One datablock: its ID block and the DATA blocks written after it.
struct Group {
    /// ID type from the name prefix (OB, CA, ...); block codes differ for some (screens).
    code: [u8; 2],
    name: String,
    embedded: bool,
    /// The Library datablock of a linked ID (its placeholder shares the name of a local or
    /// override ID).
    library: Option<usize>,
    blocks: std::ops::Range<usize>,
}

fn is_id_code(code: &[u8; 4]) -> bool {
    code[2] == 0 && code[3] == 0 && code[0].is_ascii_uppercase()
}

fn c_str(b: &[u8]) -> &[u8] {
    &b[..b.iter().position(|c| *c == 0).unwrap_or(b.len())]
}

/// Pointer members and masked fields of one struct, flattened through nested structs.
#[derive(Default, Clone)]
struct Layout {
    pointers: Vec<usize>,
    /// (offset, length, bits kept)
    masks: Vec<(usize, usize, u8)>,
    /// Texture-space flag offset and the bounds it makes derived when "auto" is on.
    auto_texspace: Option<(usize, Vec<(usize, usize)>)>,
    /// (offset, length) of the C strings: what follows a string's terminator is not part of
    /// it (a shorter value written over a longer one leaves the longer one's tail).
    strings: Vec<(usize, usize)>,
}

impl Sdna {
    /// Pointer members and C strings (`char` arrays: DNA's text type; bytes are uchar or
    /// int8_t), flattened through nested structs.
    fn collect_members(&self, si: usize, base: usize, layout: &mut Layout, depth: u32) {
        let mut off = 0;
        for (t, name) in &self.structs[si].members {
            let size = self.member_size(*t, name);
            if name.starts_with('*') || name.starts_with('(') {
                layout
                    .pointers
                    .extend((0..size / 8).map(|k| base + off + 8 * k));
            } else if name.contains('[') && self.types.get(*t).is_some_and(|n| n == "char") {
                layout.strings.push((base + off, size));
            } else if depth < 32
                && let Some(&child) = self.types.get(*t).and_then(|n| self.struct_by_type.get(n))
                && let Some(&child_size) = self.type_sizes.get(*t)
                && child_size > 0
            {
                for k in 0..size / child_size {
                    self.collect_members(child, base + off + k * child_size, layout, depth + 1);
                }
            }
            off += size;
        }
    }

    fn layout(&self, sdna: usize) -> Layout {
        let mut layout = Layout::default();
        if sdna >= self.structs.len() {
            return layout;
        }
        self.collect_members(sdna, 0, &mut layout, 0);
        let name = self.struct_name(sdna);
        for (st, member, keep) in EVALUATION_FIELDS {
            if st == name
                && let Some((off, len)) = self.member(st, &[member])
            {
                layout.masks.push((off, len, keep));
            }
        }
        // With auto texture space on, evaluation writes the computed bounds back.
        if AUTO_TEXSPACE.contains(&name)
            && let Some((flag, _)) = self.member(name, &["texflag"])
        {
            let bounds = ["loc", "size"]
                .iter()
                .filter_map(|m| self.member(name, &[m]))
                .collect();
            layout.auto_texspace = Some((flag, bounds));
        }
        layout
    }
}

/// Fields that only cache evaluation results or process identity: (struct, member, bits kept).
const EVALUATION_FIELDS: [(&str, &str, u8); 12] = [
    // Linked objects are written as bare ID stubs. Blender assigns these
    // a new session_uid on load; their identity is the ID name and library.
    ("ID", "session_uid", 0),
    ("Object", "base_flag", 0),
    ("Object", "base_local_view_bits", 0),
    // A view-layer Base caches what the depsgraph last saw: every flag but the user's
    // selection (bit 0) and the outliner's hide toggle (bit 8) is evaluation output, and the
    // collection-derived flags, local-view and local-collection bits are runtime state.
    ("Base", "flag", 0x01),
    ("Base", "flag_from_collection", 0),
    ("Base", "local_view_bits", 0),
    ("Base", "local_collections_bits", 0),
    ("LayerCollection", "runtime_flag", 0),
    ("ChannelDriver", "curval", 0),
    ("DriverVar", "curval", 0),
    // ME/CU_TEXSPACE_FLAG_AUTO_EVALUATED; the file SDNA still calls texspace_flag texflag
    // (and texspace_location/size loc/size).
    ("Mesh", "texflag", !2),
    ("Curve", "texflag", !2),
];
/// Structs whose texture space bounds are computed when texflag has the "auto" bit (1).
const AUTO_TEXSPACE: [&str; 3] = ["Mesh", "Curve", "MetaBall"];

/// A datablock as a stable value: its name, and for a linked ID its library's name.
fn id_hash(groups: &[Group], gi: usize) -> u64 {
    let mut h = DefaultHasher::new();
    h.write(groups[gi].name.as_bytes());
    if let Some(lib) = groups[gi].library {
        h.write_u8(0);
        h.write(groups[lib].name.as_bytes());
    }
    h.finish() | (1 << 62)
}

/// IDProperty member offsets.
struct IdpLayout {
    size: usize,
    kind: usize,
    subtype: usize,
    pointer: usize,
    group_first: usize,
    next: usize,
    /// Fields left out of a property's own hash: list links, runtime lookup, UI data,
    /// allocation size.
    ignored: Vec<(usize, usize)>,
}

impl IdpLayout {
    fn new(dna: &Sdna) -> Option<Self> {
        let m = |path: &[&str]| dna.member("IDProperty", path);
        let mut ignored: Vec<(usize, usize)> = [
            &["next"][..],
            &["prev"][..],
            &["data", "pointer"][..],
            &["data", "group"][..],
            &["data", "children_map"][..],
            &["totallen"][..],
            &["ui_data"][..],
        ]
        .iter()
        .filter_map(|p| m(p))
        .collect();
        ignored.sort();
        Some(Self {
            size: dna.struct_size("IDProperty")?,
            kind: m(&["type"])?.0,
            subtype: m(&["subtype"])?.0,
            pointer: m(&["data", "pointer"])?.0,
            group_first: m(&["data", "group", "first"])?.0,
            next: m(&["next"])?.0,
            ignored,
        })
    }
}

const IDP_ARRAY: u8 = 5;
const IDP_GROUP: u8 = 6;
const IDP_ID: u8 = 7;
const IDP_IDPARRAY: u8 = 9;

struct Canon<'a> {
    blocks: &'a [Block<'a>],
    dna: &'a Sdna,
    groups: &'a [Group],
    id_by_old: &'a HashMap<u64, usize>,
    local_by_old: &'a [HashMap<u64, (usize, usize)>],
    layouts: HashMap<usize, Layout>,
    idp: Option<IdpLayout>,
    referrers: Vec<BTreeSet<usize>>,
    scene_zero: Vec<(usize, usize)>,
    /// Whether scene routing (camera, markers, timeline markers, frame) is part of the hash.
    /// The shot cache leaves it out (its key carries the camera and frames); the datablock
    /// digest used to report what a script changed includes it.
    include_scene_routing: bool,
}

impl Canon<'_> {
    /// What a pointer stored in datablock `gi` refers to, as a stable value.
    fn pointer(&mut self, gi: usize, v: u64, record: bool) -> u64 {
        if v == 0 {
            return 0;
        }
        if let Some(&(ordinal, _)) = self.local_by_old[gi].get(&v) {
            return (1 << 63) | ordinal as u64;
        }
        match self.id_by_old.get(&v) {
            Some(&target) => {
                if record {
                    self.referrers[target].insert(gi);
                }
                id_hash(self.groups, target)
            }
            // Points at nothing saved (runtime data): reads back as null.
            None => 0,
        }
    }

    /// The block of datablock `gi` that `v` points at.
    fn local_block(&self, gi: usize, v: u64) -> Option<usize> {
        self.local_by_old[gi]
            .get(&v)
            .filter(|_| v != 0)
            .map(|&(_, bi)| bi)
    }

    fn layout(&mut self, sdna: usize) -> &Layout {
        let dna = self.dna;
        self.layouts.entry(sdna).or_insert_with(|| dna.layout(sdna))
    }

    /// Hash of one IDProperty (element `k` of block `bi`): its own fields, its value data, and
    /// for groups its children in an order-independent way (Blender reorders group members,
    /// e.g. when add-on properties are re-registered, without changing their meaning).
    fn idprop(
        &mut self,
        gi: usize,
        bi: usize,
        k: usize,
        record: bool,
        seen: &mut BTreeSet<usize>,
        depth: u32,
    ) -> u64 {
        let Some(idp) = &self.idp else {
            return 0;
        };
        let (size, kind_off, subtype_off, pointer_off, first_off, next_off) = (
            idp.size,
            idp.kind,
            idp.subtype,
            idp.pointer,
            idp.group_first,
            idp.next,
        );
        let data = self.blocks[bi].data;
        let Some(raw) = data.get(k * size..(k + 1) * size) else {
            return 0;
        };
        seen.insert(bi);
        let mut own = raw.to_vec();
        for (off, len) in &idp.ignored {
            own[*off..off + len].fill(0);
        }
        let mut h = DefaultHasher::new();
        h.write(&own);
        if depth > 64 {
            return h.finish();
        }
        let (kind, subtype) = (raw[kind_off], raw[subtype_off]);
        if kind == IDP_GROUP {
            let mut children = Vec::new();
            let mut child = read_u64(raw, first_off).unwrap_or(0);
            while let Some(cbi) = self.local_block(gi, child) {
                if seen.contains(&cbi) {
                    break;
                }
                children.push(self.idprop(gi, cbi, 0, record, seen, depth + 1));
                child = read_u64(self.blocks[cbi].data, next_off).unwrap_or(0);
            }
            children.sort_unstable();
            children.iter().for_each(|c| h.write_u64(*c));
        }
        let value = read_u64(raw, pointer_off).unwrap_or(0);
        if kind == IDP_ID {
            let p = self.pointer(gi, value, record);
            h.write_u64(p);
        } else if let Some(vbi) = self.local_block(gi, value) {
            seen.insert(vbi);
            let vb = &self.blocks[vbi];
            if kind == IDP_IDPARRAY {
                for j in 0..vb.nr {
                    let e = self.idprop(gi, vbi, j, record, seen, depth + 1);
                    h.write_u64(e);
                }
            } else if kind == IDP_ARRAY && subtype == IDP_ID {
                for w in vb.data.as_chunks::<8>().0 {
                    let p = self.pointer(gi, u64::from_le_bytes(*w), record);
                    h.write_u64(p);
                }
            } else {
                h.write(vb.data);
            }
        }
        // UI data (descriptions, soft limits, defaults) never reaches a render.
        if let Some(ui_off) = self.dna.member("IDProperty", &["ui_data"]).map(|(o, _)| o)
            && let Some(ubi) = self.local_block(gi, read_u64(raw, ui_off).unwrap_or(0))
        {
            seen.insert(ubi);
            let ub = &self.blocks[ubi];
            let pointers = self.layout(ub.sdna).pointers.clone();
            for p in pointers {
                if let Some(t) = read_u64(ub.data, p).and_then(|v| self.local_block(gi, v)) {
                    seen.insert(t);
                }
            }
        }
        h.finish()
    }

    fn hash_group(&mut self, gi: usize, scan: bool) -> u64 {
        let g = &self.groups[gi];
        let mut h = DefaultHasher::new();
        h.write(&g.code);
        h.write(g.name.as_bytes());
        let mut seen: BTreeSet<usize> = BTreeSet::new();
        for bi in g.blocks.clone() {
            if seen.contains(&bi) {
                continue;
            }
            let b = &self.blocks[bi];
            let st = self.dna.struct_name(b.sdna);
            if st == "TimeMarker" && !self.include_scene_routing {
                continue;
            }
            h.write(&b.code);
            h.write(st.as_bytes());
            h.write_usize(b.nr);
            h.write_usize(b.data.len());
            let size = self.dna.struct_size(st).unwrap_or(0);
            let layout = self.layout(b.sdna).clone();
            let (pointers, masks) = (&layout.pointers, &layout.masks);
            let is_struct = size > 0 && b.data.len() == size * b.nr && st != "raw_data";
            if !is_struct || (pointers.is_empty() && masks.is_empty() && layout.strings.is_empty())
            {
                h.write(b.data);
                continue;
            }
            let record = scan && !MEMBERSHIP_STRUCTS.contains(&st);
            let mut data = b.data.to_vec();
            for k in 0..b.nr {
                let base = k * size;
                for p in pointers {
                    if st == "Scene"
                        && self
                            .scene_zero
                            .iter()
                            .any(|(off, len)| (*off..off + len).contains(p))
                    {
                        continue;
                    }
                    let at = base + p;
                    let Some(v) = read_u64(&data, at) else {
                        continue;
                    };
                    let target = self.local_block(gi, v);
                    let canon = match target {
                        Some(t) if self.dna.struct_name(self.blocks[t].sdna) == "IDProperty" => {
                            self.idprop(gi, t, 0, record, &mut seen, 0)
                        }
                        _ => self.pointer(gi, v, record),
                    };
                    data[at..at + 8].copy_from_slice(&canon.to_le_bytes());
                }
                for (off, len, keep) in masks {
                    if let Some(s) = data.get_mut(base + off..base + off + len) {
                        s.iter_mut().for_each(|byte| *byte &= keep);
                    }
                }
                // A string hashes as what it reads: its bytes after the terminator as zeros,
                // which a fresh string has, so a clean scene hashes as before.
                for (off, len) in &layout.strings {
                    if let Some(s) = data.get_mut(base + off..base + off + len)
                        && let Some(end) = s.iter().position(|&c| c == 0)
                    {
                        s[end..].fill(0);
                    }
                }
                if let Some((flag, bounds)) = &layout.auto_texspace
                    && data.get(base + flag).is_some_and(|f| f & 1 != 0)
                {
                    for (off, len) in bounds {
                        if let Some(s) = data.get_mut(base + off..base + off + len) {
                            s.fill(0);
                        }
                    }
                }
                if st == "Scene" {
                    for (off, len) in &self.scene_zero {
                        if let Some(s) = data.get_mut(base + off..base + off + len) {
                            s.fill(0);
                        }
                    }
                }
            }
            h.write(&data);
        }
        h.finish()
    }
}

/// The .blend structures both digests share: its blocks, SDNA and datablock grouping.
struct Parsed<'a> {
    blocks: Vec<Block<'a>>,
    dna: Sdna,
    groups: Vec<Group>,
    /// Datablock each block belongs to; usize::MAX for the SDNA and other loose blocks.
    owner: Vec<usize>,
    /// Saved addresses of datablocks file-wide.
    id_by_old: HashMap<u64, usize>,
    /// Saved addresses of sub-data per datablock (Blender resolves data pointers only among
    /// the blocks of the datablock being read).
    local_by_old: Vec<HashMap<u64, (usize, usize)>>,
}

fn parse_scene(bytes: &[u8]) -> Result<Parsed<'_>, String> {
    let blocks = parse_blocks(bytes)?;
    let dna = blocks
        .iter()
        .find(|b| &b.code == b"DNA1")
        .and_then(|b| Sdna::parse(b.data))
        .ok_or("the .blend has no readable SDNA")?;
    let (name_off, name_len) = dna.member("ID", &["name"]).ok_or("SDNA lacks ID.name")?;
    let (flag_off, _) = dna.member("ID", &["flag"]).ok_or("SDNA lacks ID.flag")?;
    let (lib_off, _) = dna.member("ID", &["lib"]).ok_or("SDNA lacks ID.lib")?;

    // Group blocks per datablock.
    let mut groups: Vec<Group> = Vec::new();
    let mut owner = vec![usize::MAX; blocks.len()];
    for (i, b) in blocks.iter().enumerate() {
        if is_id_code(&b.code) {
            let name = c_str(b.data.get(name_off..name_off + name_len).unwrap_or(&[]));
            groups.push(Group {
                code: [
                    name.first().copied().unwrap_or(b.code[0]),
                    name.get(1).copied().unwrap_or(b.code[1]),
                ],
                name: String::from_utf8_lossy(name).into_owned(),
                embedded: read_u16(b.data, flag_off).unwrap_or(0) & ID_FLAG_EMBEDDED_DATA != 0,
                library: None,
                blocks: i..i + 1,
            });
        } else if &b.code == b"DATA"
            && let Some(g) = groups.last_mut()
        {
            g.blocks.end = i + 1;
        } else {
            continue;
        }
        owner[i] = groups.len() - 1;
    }
    let mut id_by_old: HashMap<u64, usize> = HashMap::new();
    let mut local_by_old: Vec<HashMap<u64, (usize, usize)>> = Vec::with_capacity(groups.len());
    for (gi, g) in groups.iter().enumerate() {
        id_by_old.entry(blocks[g.blocks.start].old).or_insert(gi);
        let mut local = HashMap::new();
        let mut ordinal = 0usize;
        for bi in g.blocks.clone() {
            if dna.struct_name(blocks[bi].sdna) == "TimeMarker" {
                continue;
            }
            local.entry(blocks[bi].old).or_insert((ordinal, bi));
            ordinal += 1;
        }
        local_by_old.push(local);
    }
    for gi in 0..groups.len() {
        groups[gi].library = read_u64(blocks[groups[gi].blocks.start].data, lib_off)
            .filter(|p| *p != 0)
            .and_then(|p| id_by_old.get(&p).copied());
    }
    Ok(Parsed {
        blocks,
        dna,
        groups,
        owner,
        id_by_old,
        local_by_old,
    })
}

fn is_ui(g: &Group) -> bool {
    UI_CODES.iter().any(|c| **c == g.code)
}

/// Digest a saved .blend (see the module docs). `cameras` are the shot camera object names.
pub fn digest_blend(bytes: &[u8], cameras: &[String]) -> Result<SceneDigest, String> {
    let Parsed {
        blocks,
        dna,
        groups,
        owner,
        id_by_old,
        local_by_old,
    } = parse_scene(bytes)?;

    let mut uncacheable = None;
    let node_idname = dna.member("bNode", &["idname"]);
    let node_size = dna.struct_size("bNode");
    for b in &blocks {
        let st = dna.struct_name(b.sdna);
        if let Some((_, why)) = UNCACHEABLE_STRUCTS.iter().find(|(s, _)| *s == st) {
            uncacheable = Some(format!("the scene uses {why}"));
            break;
        }
        if st == "bNode"
            && let (Some((off, len)), Some(size)) = (node_idname, node_size)
            && size > 0
            && let Some(node) = (0..b.nr).find_map(|k| {
                let idname = c_str(b.data.get(k * size + off..k * size + off + len)?);
                UNCACHEABLE_NODES.iter().find(|n| idname == n.as_bytes())
            })
        {
            uncacheable = Some(format!("the scene uses {node} nodes"));
            break;
        }
    }

    // Active camera, markers and the current frame are not part of the scene digest.
    let scene_zero: Vec<(usize, usize)> = [
        &["camera"][..],
        &["markers"][..],
        &["r", "cfra"][..],
        &["r", "subframe"][..],
        // The render output path: where render.sequence writes, never what a render shows.
        &["r", "pic"][..],
    ]
    .iter()
    .filter_map(|path| dna.member("Scene", path))
    .collect();

    // Canonicalise and hash every datablock; record who points at whom (ignoring membership
    // structs and UI datablocks).
    let mut canon = Canon {
        blocks: &blocks,
        dna: &dna,
        groups: &groups,
        id_by_old: &id_by_old,
        local_by_old: &local_by_old,
        layouts: HashMap::new(),
        idp: IdpLayout::new(&dna),
        referrers: vec![BTreeSet::new(); groups.len()],
        scene_zero,
        include_scene_routing: false,
    };
    let mut group_hash = vec![0u64; groups.len()];
    for (gi, g) in groups.iter().enumerate() {
        group_hash[gi] = canon.hash_group(gi, !is_ui(g));
    }
    let referrers = canon.referrers;

    // Collections containing each object and parents of each collection (membership links).
    let mut containers: HashMap<usize, BTreeSet<usize>> = HashMap::new();
    for (bi, b) in blocks.iter().enumerate() {
        let st = dna.struct_name(b.sdna);
        let field = match st {
            "CollectionObject" => "ob",
            "CollectionChild" => "collection",
            _ => continue,
        };
        let (Some((off, _)), Some(size)) = (dna.member(st, &[field]), dna.struct_size(st)) else {
            continue;
        };
        for k in 0..b.nr {
            if let Some(&target) = read_u64(b.data, k * size + off).and_then(|p| id_by_old.get(&p))
                && owner[bi] != usize::MAX
            {
                containers.entry(target).or_default().insert(owner[bi]);
            }
        }
    }
    // A collection is plain when only its parents and scenes use it (not instanced, not a
    // modifier/node/light-linking input), and so are its parents.
    fn plain(
        gi: usize,
        groups: &[Group],
        referrers: &[BTreeSet<usize>],
        containers: &HashMap<usize, BTreeSet<usize>>,
        seen: &mut BTreeSet<usize>,
    ) -> bool {
        if !seen.insert(gi) {
            return true;
        }
        let g = &groups[gi];
        if &g.code == b"SC" || (&g.code == b"GR" && g.embedded) {
            return true;
        }
        if &g.code != b"GR" || !referrers[gi].is_empty() {
            return false;
        }
        containers.get(&gi).is_none_or(|parents| {
            parents
                .iter()
                .all(|p| plain(*p, groups, referrers, containers, seen))
        })
    }

    // Driver expressions, scanned for camera names (a scripted expression can read any object).
    let expressions: Vec<Vec<u8>> = match (
        dna.member("ChannelDriver", &["expression"]),
        dna.struct_size("ChannelDriver"),
    ) {
        (Some((eoff, elen)), Some(size)) if size > 0 => blocks
            .iter()
            .filter(|b| dna.struct_name(b.sdna) == "ChannelDriver")
            .flat_map(|b| {
                (0..b.nr).filter_map(move |k| {
                    let expr = b.data.get(k * size + eoff..k * size + eoff + elen)?;
                    Some(c_str(expr).to_vec())
                })
            })
            .collect(),
        _ => Vec::new(),
    };
    let named_in_expression = |name: &str| {
        expressions
            .iter()
            .any(|e| e.windows(name.len().max(1)).any(|w| w == name.as_bytes()))
    };

    let mut seeds: BTreeMap<String, Option<usize>> = BTreeMap::new();
    for cam in cameras {
        let gi = groups
            .iter()
            .position(|g| &g.code == b"OB" && !g.embedded && g.name.get(2..) == Some(cam));
        let isolated = gi.filter(|gi| {
            referrers[*gi].is_empty()
                && !named_in_expression(cam)
                && containers.get(gi).is_none_or(|cs| {
                    cs.iter()
                        .all(|c| plain(*c, &groups, &referrers, &containers, &mut BTreeSet::new()))
                })
        });
        seeds.insert(cam.clone(), isolated);
    }

    // Camera data and actions used only by isolated cameras (or by each other) are local too.
    let mut local: BTreeSet<usize> = seeds.values().flatten().copied().collect();
    loop {
        let before = local.len();
        for (gi, g) in groups.iter().enumerate() {
            if (&g.code == b"CA" || &g.code == b"AC")
                && !local.contains(&gi)
                && !referrers[gi].is_empty()
                && referrers[gi].is_subset(&local)
            {
                local.insert(gi);
            }
        }
        if local.len() == before {
            break;
        }
    }

    let mut global = DefaultHasher::new();
    let mut datablocks = 0;
    for (gi, g) in groups.iter().enumerate() {
        if is_ui(g) || local.contains(&gi) {
            continue;
        }
        global.write_u64(group_hash[gi]);
        datablocks += 1;
    }

    let mut out = BTreeMap::new();
    for (cam, seed) in seeds {
        let Some(seed) = seed else {
            out.insert(
                cam,
                CameraDigest {
                    isolated: false,
                    local: 0,
                },
            );
            continue;
        };
        // The camera plus the local datablocks reachable from it.
        let mut owned = BTreeSet::from([seed]);
        loop {
            let before = owned.len();
            for gi in &local {
                if !owned.contains(gi) && !referrers[*gi].is_disjoint(&owned) {
                    owned.insert(*gi);
                }
            }
            if owned.len() == before {
                break;
            }
        }
        let mut h = DefaultHasher::new();
        for gi in &owned {
            h.write_u64(group_hash[*gi]);
        }
        datablocks += owned.len();
        out.insert(
            cam,
            CameraDigest {
                isolated: true,
                local: h.finish(),
            },
        );
    }

    Ok(SceneDigest {
        global: global.finish(),
        cameras: out,
        uncacheable,
        datablocks,
    })
}

/// What changed between two [`digest_blend_ids`] maps, grouped by datablock kind.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IdDigestDiff {
    /// Only the kinds that changed, keyed by "objects", "materials", "lights", "cameras",
    /// "scenes", "meshes", "actions", "worlds", "node_trees", "collections", "armatures" or
    /// "other".
    pub categories: BTreeMap<&'static str, IdDigestCategory>,
}

impl IdDigestDiff {
    pub fn category(&self, name: &str) -> Option<&IdDigestCategory> {
        self.categories.get(name)
    }

    pub fn is_empty(&self) -> bool {
        self.categories.values().all(IdDigestCategory::is_empty)
    }
}

/// Added, removed and changed datablock names of one kind.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IdDigestCategory {
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub changed: Vec<String>,
}

impl IdDigestCategory {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && self.changed.is_empty()
    }
}

/// The human-readable kind of a datablock, by its ID code.
fn id_category(code: &str) -> &'static str {
    match code {
        "OB" => "objects",
        "MA" => "materials",
        "LA" => "lights",
        "CA" => "cameras",
        "SC" => "scenes",
        "ME" => "meshes",
        "AC" => "actions",
        "WO" => "worlds",
        "NT" => "node_trees",
        "GR" => "collections",
        "AR" => "armatures",
        _ => "other",
    }
}

/// Content digest of every datablock in a saved .blend, keyed by its ID code and name.
///
/// Unlike [`digest_blend`], this includes everything scene routing touches (timeline markers,
/// `Scene.camera`, `Scene.markers`, the frame range and current frame) and never moves
/// datablocks into the shot cache's isolated-camera digests: a change to a light, camera,
/// modifier, mesh, material or scene setting is visible here. UI datablocks (window manager,
/// screens, workspaces) are still left out: they never reach a render.
pub fn digest_blend_ids(bytes: &[u8]) -> Result<BTreeMap<(String, String), u64>, String> {
    let Parsed {
        blocks,
        dna,
        groups,
        id_by_old,
        local_by_old,
        ..
    } = parse_scene(bytes)?;
    let mut canon = Canon {
        blocks: &blocks,
        dna: &dna,
        groups: &groups,
        id_by_old: &id_by_old,
        local_by_old: &local_by_old,
        layouts: HashMap::new(),
        idp: IdpLayout::new(&dna),
        referrers: vec![BTreeSet::new(); groups.len()],
        scene_zero: Vec::new(),
        include_scene_routing: true,
    };
    let mut out = BTreeMap::new();
    for (gi, group) in groups.iter().enumerate() {
        if is_ui(group) {
            continue;
        }
        let code = String::from_utf8_lossy(&group.code).into_owned();
        let name = group.name.get(2..).unwrap_or(&group.name).to_owned();
        out.insert((code, name), canon.hash_group(gi, true));
    }
    Ok(out)
}

/// What changed between two [`digest_blend_ids`] maps, as added, removed and changed names
/// per datablock kind.
pub fn diff_id_digests(
    before: &BTreeMap<(String, String), u64>,
    after: &BTreeMap<(String, String), u64>,
) -> IdDigestDiff {
    let mut diff = IdDigestDiff::default();
    for (key, hash) in after {
        let category = diff.categories.entry(id_category(&key.0)).or_default();
        match before.get(key) {
            None => category.added.push(key.1.clone()),
            Some(old) if old != hash => category.changed.push(key.1.clone()),
            Some(_) => {}
        }
    }
    for key in before.keys() {
        if !after.contains_key(key) {
            diff.categories
                .entry(id_category(&key.0))
                .or_default()
                .removed
                .push(key.1.clone());
        }
    }
    diff.categories.retain(|_, category| !category.is_empty());
    diff
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn member_sizes_follow_dna_rules() {
        let dna = Sdna {
            types: vec!["char".into(), "int".into(), "float".into(), "Thing".into()],
            type_sizes: vec![1, 4, 4, 24],
            structs: vec![SdnaStruct {
                type_index: 3,
                members: vec![
                    (0, "name[2][3]".into()),
                    (1, "*next".into()),
                    (2, "value".into()),
                    (1, "(*func)()".into()),
                ],
            }],
            struct_by_type: HashMap::from([("Thing".to_string(), 0)]),
        };
        assert_eq!(dna.member("Thing", &["name"]), Some((0, 6)));
        assert_eq!(dna.member("Thing", &["next"]), Some((6, 8)));
        assert_eq!(dna.member("Thing", &["value"]), Some((14, 4)));
        assert_eq!(dna.member("Thing", &["func"]), None);
        assert_eq!(dna.member("Thing", &["missing"]), None);
    }

    #[test]
    fn id_digests_group_changes_by_kind() {
        let map = |rows: &[(&str, &str, u64)]| {
            rows.iter()
                .map(|(code, name, hash)| ((code.to_string(), name.to_string()), *hash))
                .collect::<BTreeMap<_, _>>()
        };
        let before = map(&[
            ("OB", "Box", 1),
            ("OB", "Lamp", 2),
            ("LA", "Key", 3),
            ("SC", "Scene", 4),
        ]);
        let after = map(&[
            ("OB", "Box", 9),
            ("OB", "Crate", 2),
            ("LA", "Key", 3),
            ("SC", "Scene", 5),
            ("CA", "Cam", 1),
        ]);
        let diff = diff_id_digests(&before, &after);
        let objects = diff.category("objects").unwrap();
        assert_eq!(objects.added, vec!["Crate"]);
        assert_eq!(objects.removed, vec!["Lamp"]);
        assert_eq!(objects.changed, vec!["Box"]);
        let scenes = diff.category("scenes").unwrap();
        assert_eq!(scenes.changed, vec!["Scene"]);
        assert_eq!(diff.category("cameras").unwrap().added, vec!["Cam"]);
        assert!(diff.category("lights").is_none());
        assert!(!diff.is_empty());
    }

    #[test]
    fn rejects_files_that_are_not_blend_files() {
        assert!(digest_blend(b"not a blend file at all", &[]).is_err());
        assert!(digest_blend(b"BLENDER_v503xxxxxxxxxxxxxxxxxxxx", &[]).is_err());
    }
}
