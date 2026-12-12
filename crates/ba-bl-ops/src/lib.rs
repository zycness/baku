//! Native Rust + Psychoscript implementations of Blender 5.3 headless-useful
//! scripts/startup/bl_operators/ operators and of the pose_library add-on (scripts/addons_core/
//! pose_library/), as the "bl_ops" builtin module.
//!
//! The metadata table reproduces the live RNA of each stock operator: its idname, label,
//! description, options and every declared property (name, type, subtype, default, range,
//! enum items). js_module_source() concatenates the modular JavaScript implementation with this
//! table as JSON, so the runtime defaults, schemas and operator bodies cannot drift apart.
//!
//! A few operators have their metadata here but their body in the host (see HOST_DISPATCHED,
//! the io_anim_bvh add-on's import/export): schema.search and schema.describe see their full
//! schemas, and bpy.ops reaches RNA for them instead of the JavaScript runtime.
//!
//! Zero C++: everything here is Rust metadata and JavaScript run by script.run.

mod specs_b3;

pub const BLENDER_VERSION: &str = "5.3.0";

mod specs_b5;
mod specs_bvh;

mod specs_poselib;
mod specs_svg;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PropKind {
    Bool,
    Int,
    Float,
    String,
    Enum,
    /// An RNA collection of structs (e.g. wm.batch_rename.actions or ImportHelper's `files`).
    Collection,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PropDefault {
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(&'static str),
    Flags(&'static [&'static str]),
    Ints(&'static [i64]),
    Floats(&'static [f64]),
    Bools(&'static [bool]),
    Strs(&'static [&'static str]),
}

#[derive(Debug, Clone, Copy)]
pub struct EnumItem {
    pub id: &'static str,
    pub label: &'static str,
    pub description: &'static str,
}

#[derive(Debug, Clone, Copy)]
pub struct PropSpec {
    pub name: &'static str,
    pub label: &'static str,
    pub description: &'static str,
    pub kind: PropKind,
    pub subtype: &'static str,
    /// RNA array length: 0 for a scalar, 2..4 for a vector property.
    pub array_length: u8,
    pub is_enum_flag: bool,
    pub default: PropDefault,
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub soft_min: Option<f64>,
    pub soft_max: Option<f64>,
    pub items: &'static [EnumItem],
    pub is_hidden: bool,
    pub is_required: bool,
    pub options: &'static [&'static str],
}

#[derive(Debug, Clone, Copy)]
pub struct OpSpec {
    pub id: &'static str,
    pub label: &'static str,
    pub description: &'static str,
    pub options: &'static [&'static str],
    pub props: &'static [PropSpec],
}

impl OpSpec {
    /// The property called name, when the operator declares one.
    pub fn prop(&self, name: &str) -> Option<&'static PropSpec> {
        self.props.iter().find(|p| p.name == name)
    }
}

mod specs_b2;
mod specs_b4;
mod specs_uv_layout;

/// Batch 1's native operators, in Blender registration order. Later batches live in their
/// own specs_<batch>.rs and all_specs() (below) is the whole table.
pub static SPECS: &[OpSpec] = &[
    OpSpec {
        id: "mesh.primitive_torus_add",
        label: "Add Torus",
        description: "Construct a torus mesh",
        options: &["PRESET", "REGISTER", "UNDO"],
        props: &[
            PropSpec {
                name: "align",
                label: "Align",
                description: "",
                kind: PropKind::Enum,
                subtype: "NONE",
                array_length: 0,
                is_enum_flag: false,
                default: PropDefault::Str("WORLD"),
                min: None,
                max: None,
                soft_min: None,
                soft_max: None,
                items: &[
                    EnumItem {
                        id: "WORLD",
                        label: "World",
                        description: "Align the new object to the world",
                    },
                    EnumItem {
                        id: "VIEW",
                        label: "View",
                        description: "Align the new object to the view",
                    },
                    EnumItem {
                        id: "CURSOR",
                        label: "3D Cursor",
                        description: "Use the 3D cursor orientation for the new object",
                    },
                ],
                is_hidden: false,
                is_required: false,
                options: &[],
            },
            PropSpec {
                name: "location",
                label: "Location",
                description: "",
                kind: PropKind::Float,
                subtype: "TRANSLATION",
                array_length: 3,
                is_enum_flag: false,
                default: PropDefault::Floats(&[0.0, 0.0, 0.0]),
                min: Some(-3.4028234663852886e+38),
                max: Some(3.4028234663852886e+38),
                soft_min: Some(-3.4028234663852886e+38),
                soft_max: Some(3.4028234663852886e+38),
                items: &[],
                is_hidden: false,
                is_required: false,
                options: &[],
            },
            PropSpec {
                name: "rotation",
                label: "Rotation",
                description: "",
                kind: PropKind::Float,
                subtype: "EULER",
                array_length: 3,
                is_enum_flag: false,
                default: PropDefault::Floats(&[0.0, 0.0, 0.0]),
                min: Some(-3.4028234663852886e+38),
                max: Some(3.4028234663852886e+38),
                soft_min: Some(-3.4028234663852886e+38),
                soft_max: Some(3.4028234663852886e+38),
                items: &[],
                is_hidden: false,
                is_required: false,
                options: &[],
            },
            PropSpec {
                name: "major_segments",
                label: "Major Segments",
                description: "Number of segments for the main ring of the torus",
                kind: PropKind::Int,
                subtype: "NONE",
                array_length: 0,
                is_enum_flag: false,
                default: PropDefault::Int(48),
                min: Some(3.0),
                max: Some(256.0),
                soft_min: Some(3.0),
                soft_max: Some(256.0),
                items: &[],
                is_hidden: false,
                is_required: false,
                options: &[],
            },
            PropSpec {
                name: "minor_segments",
                label: "Minor Segments",
                description: "Number of segments for the minor ring of the torus",
                kind: PropKind::Int,
                subtype: "NONE",
                array_length: 0,
                is_enum_flag: false,
                default: PropDefault::Int(12),
                min: Some(3.0),
                max: Some(256.0),
                soft_min: Some(3.0),
                soft_max: Some(256.0),
                items: &[],
                is_hidden: false,
                is_required: false,
                options: &[],
            },
            PropSpec {
                name: "mode",
                label: "Dimensions Mode",
                description: "",
                kind: PropKind::Enum,
                subtype: "NONE",
                array_length: 0,
                is_enum_flag: false,
                default: PropDefault::Str("MAJOR_MINOR"),
                min: None,
                max: None,
                soft_min: None,
                soft_max: None,
                items: &[
                    EnumItem {
                        id: "MAJOR_MINOR",
                        label: "Major/Minor",
                        description: "Use the major/minor radii for torus dimensions",
                    },
                    EnumItem {
                        id: "EXT_INT",
                        label: "Exterior/Interior",
                        description: "Use the exterior/interior radii for torus dimensions",
                    },
                ],
                is_hidden: false,
                is_required: false,
                options: &[],
            },
            PropSpec {
                name: "major_radius",
                label: "Major Radius",
                description: "Radius from the origin to the center of the cross sections",
                kind: PropKind::Float,
                subtype: "DISTANCE",
                array_length: 0,
                is_enum_flag: false,
                default: PropDefault::Float(1.0),
                min: Some(0.0),
                max: Some(10000.0),
                soft_min: Some(0.0),
                soft_max: Some(100.0),
                items: &[],
                is_hidden: false,
                is_required: false,
                options: &[],
            },
            PropSpec {
                name: "minor_radius",
                label: "Minor Radius",
                description: "Radius of the torus's cross section",
                kind: PropKind::Float,
                subtype: "DISTANCE",
                array_length: 0,
                is_enum_flag: false,
                default: PropDefault::Float(0.25),
                min: Some(0.0),
                max: Some(10000.0),
                soft_min: Some(0.0),
                soft_max: Some(100.0),
                items: &[],
                is_hidden: false,
                is_required: false,
                options: &[],
            },
            PropSpec {
                name: "abso_major_rad",
                label: "Exterior Radius",
                description: "Total Exterior Radius of the torus",
                kind: PropKind::Float,
                subtype: "DISTANCE",
                array_length: 0,
                is_enum_flag: false,
                default: PropDefault::Float(1.25),
                min: Some(0.0),
                max: Some(10000.0),
                soft_min: Some(0.0),
                soft_max: Some(100.0),
                items: &[],
                is_hidden: false,
                is_required: false,
                options: &[],
            },
            PropSpec {
                name: "abso_minor_rad",
                label: "Interior Radius",
                description: "Total Interior Radius of the torus",
                kind: PropKind::Float,
                subtype: "DISTANCE",
                array_length: 0,
                is_enum_flag: false,
                default: PropDefault::Float(0.75),
                min: Some(0.0),
                max: Some(10000.0),
                soft_min: Some(0.0),
                soft_max: Some(100.0),
                items: &[],
                is_hidden: false,
                is_required: false,
                options: &[],
            },
            PropSpec {
                name: "generate_uvs",
                label: "Generate UVs",
                description: "Generate a default UV map",
                kind: PropKind::Bool,
                subtype: "NONE",
                array_length: 0,
                is_enum_flag: false,
                default: PropDefault::Bool(true),
                min: None,
                max: None,
                soft_min: None,
                soft_max: None,
                items: &[],
                is_hidden: false,
                is_required: false,
                options: &[],
            },
        ],
    },
    OpSpec {
        id: "mesh.select_next_item",
        label: "Select Next Element",
        description: "Select the next element (using selection order)",
        options: &["REGISTER", "UNDO"],
        props: &[],
    },
    OpSpec {
        id: "mesh.select_prev_item",
        label: "Select Previous Element",
        description: "Select the previous element (using selection order)",
        options: &["REGISTER", "UNDO"],
        props: &[],
    },
    OpSpec {
        id: "object.align",
        label: "Align Objects",
        description: "Align objects",
        options: &["REGISTER", "UNDO"],
        props: &[
            PropSpec {
                name: "bb_quality",
                label: "High Quality",
                description: "Enables high quality but slow calculation of the bounding box for perfect results on complex shape meshes with rotation/scale",
                kind: PropKind::Bool,
                subtype: "NONE",
                array_length: 0,
                is_enum_flag: false,
                default: PropDefault::Bool(true),
                min: None,
                max: None,
                soft_min: None,
                soft_max: None,
                items: &[],
                is_hidden: false,
                is_required: false,
                options: &[],
            },
            PropSpec {
                name: "align_mode",
                label: "Align Mode",
                description: "Side of object to use for alignment",
                kind: PropKind::Enum,
                subtype: "NONE",
                array_length: 0,
                is_enum_flag: false,
                default: PropDefault::Str("OPT_2"),
                min: None,
                max: None,
                soft_min: None,
                soft_max: None,
                items: &[
                    EnumItem {
                        id: "OPT_1",
                        label: "Negative Sides",
                        description: "",
                    },
                    EnumItem {
                        id: "OPT_2",
                        label: "Centers",
                        description: "",
                    },
                    EnumItem {
                        id: "OPT_3",
                        label: "Positive Sides",
                        description: "",
                    },
                ],
                is_hidden: false,
                is_required: false,
                options: &[],
            },
            PropSpec {
                name: "relative_to",
                label: "Relative To",
                description: "Reference location to align to",
                kind: PropKind::Enum,
                subtype: "NONE",
                array_length: 0,
                is_enum_flag: false,
                default: PropDefault::Str("OPT_4"),
                min: None,
                max: None,
                soft_min: None,
                soft_max: None,
                items: &[
                    EnumItem {
                        id: "OPT_1",
                        label: "Scene Origin",
                        description: "Use the scene origin as the position for the selected objects to align to",
                    },
                    EnumItem {
                        id: "OPT_2",
                        label: "3D Cursor",
                        description: "Use the 3D cursor as the position for the selected objects to align to",
                    },
                    EnumItem {
                        id: "OPT_3",
                        label: "Selection",
                        description: "Use the selected objects as the position for the selected objects to align to",
                    },
                    EnumItem {
                        id: "OPT_4",
                        label: "Active",
                        description: "Use the active object as the position for the selected objects to align to",
                    },
                ],
                is_hidden: false,
                is_required: false,
                options: &[],
            },
            PropSpec {
                name: "align_axis",
                label: "Align",
                description: "Align to axis",
                kind: PropKind::Enum,
                subtype: "NONE",
                array_length: 0,
                is_enum_flag: true,
                default: PropDefault::Flags(&[]),
                min: None,
                max: None,
                soft_min: None,
                soft_max: None,
                items: &[
                    EnumItem {
                        id: "X",
                        label: "X",
                        description: "",
                    },
                    EnumItem {
                        id: "Y",
                        label: "Y",
                        description: "",
                    },
                    EnumItem {
                        id: "Z",
                        label: "Z",
                        description: "",
                    },
                ],
                is_hidden: false,
                is_required: false,
                options: &[],
            },
        ],
    },
    OpSpec {
        id: "object.anim_transforms_to_deltas",
        label: "Animated Transforms to Deltas",
        description: "Convert object animation for normal transforms to delta transforms",
        options: &["REGISTER", "UNDO"],
        props: &[],
    },
    OpSpec {
        id: "object.assign_property_defaults",
        label: "Assign Custom Property Values as Default",
        description: "Assign the current values of custom properties as their defaults, for use as part of the rest pose state in NLA track mixing",
        options: &["REGISTER", "UNDO"],
        props: &[
            PropSpec {
                name: "process_data",
                label: "Process data properties",
                description: "",
                kind: PropKind::Bool,
                subtype: "NONE",
                array_length: 0,
                is_enum_flag: false,
                default: PropDefault::Bool(true),
                min: None,
                max: None,
                soft_min: None,
                soft_max: None,
                items: &[],
                is_hidden: false,
                is_required: false,
                options: &[],
            },
            PropSpec {
                name: "process_bones",
                label: "Process bone properties",
                description: "",
                kind: PropKind::Bool,
                subtype: "NONE",
                array_length: 0,
                is_enum_flag: false,
                default: PropDefault::Bool(true),
                min: None,
                max: None,
                soft_min: None,
                soft_max: None,
                items: &[],
                is_hidden: false,
                is_required: false,
                options: &[],
            },
        ],
    },
    OpSpec {
        id: "object.hide_render_clear_all",
        label: "Clear All Restrict Render",
        description: "Reveal all render objects by setting the hide render flag",
        options: &["REGISTER", "UNDO"],
        props: &[],
    },
    OpSpec {
        id: "object.instance_offset_from_cursor",
        label: "Set Offset from Cursor",
        description: "Set offset used for collection instances based on cursor position",
        options: &["INTERNAL", "UNDO"],
        props: &[],
    },
    OpSpec {
        id: "object.instance_offset_from_object",
        label: "Set Offset from Object",
        description: "Set offset used for collection instances based on the active object position",
        options: &["INTERNAL", "UNDO"],
        props: &[],
    },
    OpSpec {
        id: "object.instance_offset_to_cursor",
        label: "Set Cursor to Offset",
        description: "Set cursor position to the offset used for collection instances",
        options: &["INTERNAL", "UNDO"],
        props: &[],
    },
    OpSpec {
        id: "object.isolate_type_render",
        label: "Restrict Render Unselected",
        description: "Hide unselected render objects of same type as active by setting the hide render flag",
        options: &["REGISTER", "UNDO"],
        props: &[],
    },
    OpSpec {
        id: "object.join_uvs",
        label: "Transfer UV Maps",
        description: "Transfer UV Maps from active to selected objects (needs matching geometry)",
        options: &["REGISTER", "UNDO"],
        props: &[],
    },
    OpSpec {
        id: "object.make_dupli_face",
        label: "Make Instance Face",
        description: "Convert objects into instanced faces",
        options: &["REGISTER", "UNDO"],
        props: &[],
    },
    OpSpec {
        id: "object.randomize_transform",
        label: "Randomize Transform",
        description: "Randomize objects location, rotation, and scale",
        options: &["REGISTER", "UNDO"],
        props: &[
            PropSpec {
                name: "random_seed",
                label: "Random Seed",
                description: "Seed value for the random generator",
                kind: PropKind::Int,
                subtype: "NONE",
                array_length: 0,
                is_enum_flag: false,
                default: PropDefault::Int(0),
                min: Some(0.0),
                max: Some(10000.0),
                soft_min: Some(0.0),
                soft_max: Some(10000.0),
                items: &[],
                is_hidden: false,
                is_required: false,
                options: &[],
            },
            PropSpec {
                name: "use_delta",
                label: "Transform Delta",
                description: "Randomize delta transform values instead of regular transform",
                kind: PropKind::Bool,
                subtype: "NONE",
                array_length: 0,
                is_enum_flag: false,
                default: PropDefault::Bool(false),
                min: None,
                max: None,
                soft_min: None,
                soft_max: None,
                items: &[],
                is_hidden: false,
                is_required: false,
                options: &[],
            },
            PropSpec {
                name: "use_loc",
                label: "Randomize Location",
                description: "Randomize the location values",
                kind: PropKind::Bool,
                subtype: "NONE",
                array_length: 0,
                is_enum_flag: false,
                default: PropDefault::Bool(true),
                min: None,
                max: None,
                soft_min: None,
                soft_max: None,
                items: &[],
                is_hidden: false,
                is_required: false,
                options: &[],
            },
            PropSpec {
                name: "loc",
                label: "Location",
                description: "Maximum distance the objects can spread over each axis",
                kind: PropKind::Float,
                subtype: "TRANSLATION",
                array_length: 3,
                is_enum_flag: false,
                default: PropDefault::Floats(&[0.0, 0.0, 0.0]),
                min: Some(-100.0),
                max: Some(100.0),
                soft_min: Some(-100.0),
                soft_max: Some(100.0),
                items: &[],
                is_hidden: false,
                is_required: false,
                options: &[],
            },
            PropSpec {
                name: "use_rot",
                label: "Randomize Rotation",
                description: "Randomize the rotation values",
                kind: PropKind::Bool,
                subtype: "NONE",
                array_length: 0,
                is_enum_flag: false,
                default: PropDefault::Bool(true),
                min: None,
                max: None,
                soft_min: None,
                soft_max: None,
                items: &[],
                is_hidden: false,
                is_required: false,
                options: &[],
            },
            PropSpec {
                name: "rot",
                label: "Rotation",
                description: "Maximum rotation over each axis",
                kind: PropKind::Float,
                subtype: "EULER",
                array_length: 3,
                is_enum_flag: false,
                default: PropDefault::Floats(&[0.0, 0.0, 0.0]),
                min: Some(-3.141592025756836),
                max: Some(3.141592025756836),
                soft_min: Some(-3.141592025756836),
                soft_max: Some(3.141592025756836),
                items: &[],
                is_hidden: false,
                is_required: false,
                options: &[],
            },
            PropSpec {
                name: "use_scale",
                label: "Randomize Scale",
                description: "Randomize the scale values",
                kind: PropKind::Bool,
                subtype: "NONE",
                array_length: 0,
                is_enum_flag: false,
                default: PropDefault::Bool(true),
                min: None,
                max: None,
                soft_min: None,
                soft_max: None,
                items: &[],
                is_hidden: false,
                is_required: false,
                options: &[],
            },
            PropSpec {
                name: "scale_even",
                label: "Scale Even",
                description: "Use the same scale value for all axis",
                kind: PropKind::Bool,
                subtype: "NONE",
                array_length: 0,
                is_enum_flag: false,
                default: PropDefault::Bool(false),
                min: None,
                max: None,
                soft_min: None,
                soft_max: None,
                items: &[],
                is_hidden: false,
                is_required: false,
                options: &[],
            },
            PropSpec {
                name: "scale",
                label: "Scale",
                description: "Maximum scale randomization over each axis",
                kind: PropKind::Float,
                subtype: "NONE",
                array_length: 3,
                is_enum_flag: false,
                default: PropDefault::Floats(&[1.0, 1.0, 1.0]),
                min: Some(-100.0),
                max: Some(100.0),
                soft_min: Some(-100.0),
                soft_max: Some(100.0),
                items: &[],
                is_hidden: false,
                is_required: false,
                options: &[],
            },
        ],
    },
    OpSpec {
        id: "object.select_camera",
        label: "Select Camera",
        description: "Select the active camera",
        options: &["REGISTER", "UNDO"],
        props: &[PropSpec {
            name: "extend",
            label: "Extend",
            description: "Extend the selection",
            kind: PropKind::Bool,
            subtype: "NONE",
            array_length: 0,
            is_enum_flag: false,
            default: PropDefault::Bool(false),
            min: None,
            max: None,
            soft_min: None,
            soft_max: None,
            items: &[],
            is_hidden: false,
            is_required: false,
            options: &[],
        }],
    },
    OpSpec {
        id: "object.select_hierarchy",
        label: "Select Hierarchy",
        description: "Select object relative to the active object's position in the hierarchy",
        options: &["REGISTER", "UNDO"],
        props: &[
            PropSpec {
                name: "direction",
                label: "Direction",
                description: "Direction to select in the hierarchy",
                kind: PropKind::Enum,
                subtype: "NONE",
                array_length: 0,
                is_enum_flag: false,
                default: PropDefault::Str("PARENT"),
                min: None,
                max: None,
                soft_min: None,
                soft_max: None,
                items: &[
                    EnumItem {
                        id: "PARENT",
                        label: "Parent",
                        description: "",
                    },
                    EnumItem {
                        id: "CHILD",
                        label: "Child",
                        description: "",
                    },
                ],
                is_hidden: false,
                is_required: false,
                options: &[],
            },
            PropSpec {
                name: "extend",
                label: "Extend",
                description: "Extend the existing selection",
                kind: PropKind::Bool,
                subtype: "NONE",
                array_length: 0,
                is_enum_flag: false,
                default: PropDefault::Bool(false),
                min: None,
                max: None,
                soft_min: None,
                soft_max: None,
                items: &[],
                is_hidden: false,
                is_required: false,
                options: &[],
            },
        ],
    },
    OpSpec {
        id: "object.select_pattern",
        label: "Select Pattern",
        description: "Select objects matching a naming pattern",
        options: &["REGISTER", "UNDO"],
        props: &[
            PropSpec {
                name: "pattern",
                label: "Pattern",
                description: "Name filter using '*', '?' and '[abc]' unix style wildcards",
                kind: PropKind::String,
                subtype: "NONE",
                array_length: 0,
                is_enum_flag: false,
                default: PropDefault::Str("*"),
                min: None,
                max: None,
                soft_min: None,
                soft_max: None,
                items: &[],
                is_hidden: false,
                is_required: false,
                options: &[],
            },
            PropSpec {
                name: "case_sensitive",
                label: "Case Sensitive",
                description: "Do a case sensitive compare",
                kind: PropKind::Bool,
                subtype: "NONE",
                array_length: 0,
                is_enum_flag: false,
                default: PropDefault::Bool(false),
                min: None,
                max: None,
                soft_min: None,
                soft_max: None,
                items: &[],
                is_hidden: false,
                is_required: false,
                options: &[],
            },
            PropSpec {
                name: "extend",
                label: "Extend",
                description: "Extend the existing selection",
                kind: PropKind::Bool,
                subtype: "NONE",
                array_length: 0,
                is_enum_flag: false,
                default: PropDefault::Bool(true),
                min: None,
                max: None,
                soft_min: None,
                soft_max: None,
                items: &[],
                is_hidden: false,
                is_required: false,
                options: &[],
            },
        ],
    },
    OpSpec {
        id: "object.shape_key_transfer",
        label: "Transfer Shape Key",
        description: "Copy the active shape key of another selected object to this one",
        options: &["REGISTER", "UNDO"],
        props: &[
            PropSpec {
                name: "mode",
                label: "Transformation Mode",
                description: "Relative shape positions to the new shape method",
                kind: PropKind::Enum,
                subtype: "NONE",
                array_length: 0,
                is_enum_flag: false,
                default: PropDefault::Str("OFFSET"),
                min: None,
                max: None,
                soft_min: None,
                soft_max: None,
                items: &[
                    EnumItem {
                        id: "OFFSET",
                        label: "Offset",
                        description: "Apply the relative positional offset",
                    },
                    EnumItem {
                        id: "RELATIVE_FACE",
                        label: "Relative Face",
                        description: "Calculate relative position (using faces)",
                    },
                    EnumItem {
                        id: "RELATIVE_EDGE",
                        label: "Relative Edge",
                        description: "Calculate relative position (using edges)",
                    },
                ],
                is_hidden: false,
                is_required: false,
                options: &[],
            },
            PropSpec {
                name: "use_clamp",
                label: "Clamp Offset",
                description: "Clamp the transformation to the distance each vertex moves in the original shape",
                kind: PropKind::Bool,
                subtype: "NONE",
                array_length: 0,
                is_enum_flag: false,
                default: PropDefault::Bool(false),
                min: None,
                max: None,
                soft_min: None,
                soft_max: None,
                items: &[],
                is_hidden: false,
                is_required: false,
                options: &[],
            },
        ],
    },
    OpSpec {
        id: "object.subdivision_set",
        label: "Subdivision Set",
        description: "Sets a Subdivision Surface level (1 to 5)",
        options: &["REGISTER", "UNDO"],
        props: &[
            PropSpec {
                name: "level",
                label: "Level",
                description: "",
                kind: PropKind::Int,
                subtype: "NONE",
                array_length: 0,
                is_enum_flag: false,
                default: PropDefault::Int(1),
                min: Some(-100.0),
                max: Some(100.0),
                soft_min: Some(-6.0),
                soft_max: Some(6.0),
                items: &[],
                is_hidden: false,
                is_required: false,
                options: &[],
            },
            PropSpec {
                name: "relative",
                label: "Relative",
                description: "Apply the subdivision surface level as an offset relative to the current level",
                kind: PropKind::Bool,
                subtype: "NONE",
                array_length: 0,
                is_enum_flag: false,
                default: PropDefault::Bool(false),
                min: None,
                max: None,
                soft_min: None,
                soft_max: None,
                items: &[],
                is_hidden: false,
                is_required: false,
                options: &[],
            },
            PropSpec {
                name: "ensure_modifier",
                label: "Ensure Modifier",
                description: "Create the corresponding modifier if it does not exist",
                kind: PropKind::Bool,
                subtype: "NONE",
                array_length: 0,
                is_enum_flag: false,
                default: PropDefault::Bool(true),
                min: None,
                max: None,
                soft_min: None,
                soft_max: None,
                items: &[],
                is_hidden: true,
                is_required: false,
                options: &[],
            },
        ],
    },
    OpSpec {
        id: "object.transforms_to_deltas",
        label: "Transforms to Deltas",
        description: "Convert normal object transforms to delta transforms, any existing delta transforms will be included as well",
        options: &["REGISTER", "UNDO"],
        props: &[
            PropSpec {
                name: "mode",
                label: "Mode",
                description: "Which transforms to transfer",
                kind: PropKind::Enum,
                subtype: "NONE",
                array_length: 0,
                is_enum_flag: false,
                default: PropDefault::Str("ALL"),
                min: None,
                max: None,
                soft_min: None,
                soft_max: None,
                items: &[
                    EnumItem {
                        id: "ALL",
                        label: "All Transforms",
                        description: "Transfer location, rotation, and scale transforms",
                    },
                    EnumItem {
                        id: "LOC",
                        label: "Location",
                        description: "Transfer location transforms only",
                    },
                    EnumItem {
                        id: "ROT",
                        label: "Rotation",
                        description: "Transfer rotation transforms only",
                    },
                    EnumItem {
                        id: "SCALE",
                        label: "Scale",
                        description: "Transfer scale transforms only",
                    },
                ],
                is_hidden: false,
                is_required: false,
                options: &[],
            },
            PropSpec {
                name: "reset_values",
                label: "Reset Values",
                description: "Clear transform values after transferring to deltas",
                kind: PropKind::Bool,
                subtype: "NONE",
                array_length: 0,
                is_enum_flag: false,
                default: PropDefault::Bool(true),
                min: None,
                max: None,
                soft_min: None,
                soft_max: None,
                items: &[],
                is_hidden: false,
                is_required: false,
                options: &[],
            },
        ],
    },
    OpSpec {
        id: "render.swap_dimensions",
        label: "Swap Dimensions",
        description: "Flip X and Y resolutions",
        options: &["INTERNAL"],
        props: &[],
    },
    OpSpec {
        id: "wm.blend_strings_utf8_validate",
        label: "Validate .blend strings",
        description: "Check and fix all strings in current .blend file to be valid UTF-8 Unicode (needed for some old, 2.4x area files)",
        options: &["REGISTER"],
        props: &[],
    },
    OpSpec {
        id: "world.convert_volume_to_mesh",
        label: "Convert Volume",
        description: "Convert the volume of a world to a mesh. The world's volume used to be rendered by EEVEE Legacy. Conversion is needed for it to render properly",
        options: &["REGISTER", "UNDO"],
        props: &[],
    },
];

/// Every batch's operator table, in registration order. A new batch appends its own file's
/// `SPECS` here, so batches never share an edit in the table itself.
pub static BATCHES: &[&[OpSpec]] = &[
    SPECS,
    specs_b2::SPECS,
    specs_b3::SPECS,
    specs_b4::SPECS,
    specs_b5::SPECS,
    specs_uv_layout::SPECS,
    specs_poselib::SPECS,
    specs_svg::SPECS,
    specs_bvh::SPECS,
];

/// Operators whose metadata is native but whose body the host runs: they read and write files and
/// Blender data through ba-commands (asset::bvh), so bpy.ops must reach RNA for them rather than
/// the bl_ops runtime. They are part of the table so schema.search and schema.describe see their
/// full schemas, and `is_native_bl_op` answers false for them.
pub static HOST_DISPATCHED: &[&str] = &["import_anim.bvh", "export_anim.bvh"];

/// Whether the identifier, canonical lowercase category.name, is host-dispatched (metadata here,
/// body in ba-commands).
pub fn is_host_dispatched(id: &str) -> bool {
    HOST_DISPATCHED.contains(&id)
}

/// Whether the identifier, canonical lowercase category.name, is implemented natively by the
/// bl_ops runtime (JavaScript bodies beside this table).
pub fn is_native_bl_op(id: &str) -> bool {
    all_specs().iter().any(|spec| spec.id == id) && !is_host_dispatched(id)
}

/// Every native operator, in Blender registration order.
pub fn all_specs() -> &'static [OpSpec] {
    static ALL: std::sync::OnceLock<Vec<OpSpec>> = std::sync::OnceLock::new();
    ALL.get_or_init(|| {
        BATCHES
            .iter()
            .flat_map(|batch| batch.iter().copied())
            .collect()
    })
    .as_slice()
}

/// The native operator called id.
pub fn find_spec(id: &str) -> Option<&'static OpSpec> {
    all_specs().iter().find(|spec| spec.id == id)
}

/// The JavaScript parts of the "bl_ops" builtin module, concatenated in this order. Every batch
/// after the first adds its operators in its own file, so parallel work never touches one file;
/// addon_poselib.js is the add-on module (scripts/addons_core/pose_library) rather than a batch
/// of startup operators.
pub const JS_PARTS: [&str; 7] = [
    include_str!("js/runtime.js"),
    include_str!("js/b1_core_object_mesh.js"),
    include_str!("js/b2_uv_paint_img_gn.js"),
    include_str!("js/b3_fx_physics_constraints.js"),
    include_str!("js/b4_anim_rig_transform.js"),
    include_str!("js/b5_seq_freestyle_props.js"),
    include_str!("js/addon_poselib.js"),
];

/// The source of the "bl_ops" builtin module: the runtime and batch files, then the operator
/// table as JSON and the datafiles roots the environment names. A single module scope, so a batch
/// file registers through the runtime's register without imports.
pub fn js_module_source() -> String {
    let mut out = String::new();
    for part in JS_PARTS {
        out.push_str(part);
        if !part.ends_with('\n') {
            out.push('\n');
        }
    }
    out.push_str("__bl_install_specs(");
    out.push_str(&specs_json());
    out.push_str(");\n");
    let roots = installed_datafiles();
    out.push_str("__bl_install_datafiles([");
    for (i, root) in roots.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        push_json_string(&mut out, root);
    }
    out.push_str("]);\n");
    out
}

/// Where an install keeps Blender's datafiles, as the environment names them: operators that load
/// shipped assets (object.quick_fur's hair node groups) read them before the program-relative
/// places, because a run whose program is not an install (a test binary in a target tree, a
/// daemon started through another program) still has its distribution's datafiles.
///
/// `BAKU_LIB_DIR` is a distribution's lib directory (`<lib>/<major.minor>/datafiles`), the same
/// layout its `5.3/` directory has and the default install `~/opt/baku/lib` beside it;
/// `BLENDER_SYSTEM_DATAFILES` is the datafiles directory itself and `BLENDER_SYSTEM_RESOURCES` its
/// parent, as Blender reads them.
fn installed_datafiles() -> Vec<String> {
    let version = &BLENDER_VERSION[..BLENDER_VERSION.rfind('.').unwrap_or(BLENDER_VERSION.len())];
    let mut roots = Vec::new();
    let lib = std::env::var_os("BAKU_LIB_DIR")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .map(|home| {
                    std::path::PathBuf::from(home)
                        .join("opt")
                        .join("baku")
                        .join("lib")
                })
        });
    if let Some(lib) = lib {
        roots.push(lib.join(version).join("datafiles"));
    }
    if let Some(dir) = std::env::var_os("BLENDER_SYSTEM_DATAFILES") {
        roots.push(std::path::PathBuf::from(dir));
    }
    if let Some(dir) = std::env::var_os("BLENDER_SYSTEM_RESOURCES") {
        roots.push(std::path::PathBuf::from(dir).join("datafiles"));
    }
    roots
        .into_iter()
        .map(|root| root.to_string_lossy().into_owned())
        .collect()
}

/// The operator table as the JSON the JavaScript runtime installs: defaults, ranges and enum
/// items included, so bpy.ops applies exactly stock's defaults.
pub fn specs_json() -> String {
    let mut out = String::from("[");
    for (index, spec) in all_specs().iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        out.push_str("{\"id\":");
        push_json_string(&mut out, spec.id);
        out.push_str(",\"label\":");
        push_json_string(&mut out, spec.label);
        out.push_str(",\"description\":");
        push_json_string(&mut out, spec.description);
        out.push_str(",\"options\":[");
        for (i, option) in spec.options.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            push_json_string(&mut out, option);
        }
        out.push_str("],\"props\":[");
        for (i, prop) in spec.props.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str("{\"name\":");
            push_json_string(&mut out, prop.name);
            out.push_str(",\"label\":");
            push_json_string(&mut out, prop.label);
            out.push_str(",\"description\":");
            push_json_string(&mut out, prop.description);
            out.push_str(",\"kind\":");
            push_json_string(
                &mut out,
                match prop.kind {
                    PropKind::Bool => "bool",
                    PropKind::Int => "int",
                    PropKind::Float => "float",
                    PropKind::String => "string",
                    PropKind::Enum => "enum",
                    PropKind::Collection => "collection",
                },
            );
            out.push_str(&format!(
                ",\"array_length\":{},\"is_enum_flag\":{},\"is_hidden\":{},\"is_required\":{}",
                prop.array_length, prop.is_enum_flag, prop.is_hidden, prop.is_required
            ));
            out.push_str(",\"default\":");
            push_json_default(&mut out, &prop.default);
            for (key, value) in [
                ("min", prop.min),
                ("max", prop.max),
                ("soft_min", prop.soft_min),
                ("soft_max", prop.soft_max),
            ] {
                out.push_str(&format!(",\"{key}\":"));
                match value {
                    Some(number) => out.push_str(&format!("{number}")),
                    None => out.push_str("null"),
                }
            }
            out.push_str(",\"options\":[");
            for (i, option) in prop.options.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                push_json_string(&mut out, option);
            }
            out.push_str("],\"items\":[");
            for (i, item) in prop.items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str("{\"id\":");
                push_json_string(&mut out, item.id);
                out.push_str(",\"label\":");
                push_json_string(&mut out, item.label);
                out.push_str(",\"description\":");
                push_json_string(&mut out, item.description);
                out.push('}');
            }
            out.push_str("]}");
        }
        out.push_str("]}");
    }
    out.push(']');
    out
}

fn push_json_default(out: &mut String, default: &PropDefault) {
    match default {
        PropDefault::Bool(value) => out.push_str(if *value { "true" } else { "false" }),
        PropDefault::Int(value) => out.push_str(&format!("{value}")),
        PropDefault::Float(value) => out.push_str(&format!("{value}")),
        PropDefault::Str(value) => push_json_string(out, value),
        PropDefault::Flags(values) => push_json_strings(out, values),
        PropDefault::Ints(values) => {
            out.push('[');
            for (i, value) in values.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&format!("{value}"));
            }
            out.push(']');
        }
        PropDefault::Floats(values) => {
            out.push('[');
            for (i, value) in values.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&format!("{value}"));
            }
            out.push(']');
        }
        PropDefault::Bools(values) => {
            out.push('[');
            for (i, value) in values.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(if *value { "true" } else { "false" });
            }
            out.push(']');
        }
        PropDefault::Strs(values) => push_json_strings(out, values),
    }
}

fn push_json_strings(out: &mut String, values: &[&str]) {
    out.push('[');
    for (i, value) in values.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        push_json_string(out, value);
    }
    out.push(']');
}

fn push_json_string(out: &mut String, value: &str) {
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if (ch as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", ch as u32)),
            ch => out.push(ch),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_spec_is_canonical_and_unique() {
        let mut seen = std::collections::BTreeSet::new();
        for spec in all_specs() {
            assert!(seen.insert(spec.id), "duplicate spec {}", spec.id);
            assert_eq!(spec.id, spec.id.to_ascii_lowercase(), "{}", spec.id);
            let (category, name) = spec.id.split_once('.').expect("category.name");
            assert!(!category.is_empty() && !name.is_empty(), "{}", spec.id);
            assert!(
                spec.id.bytes().all(|b| b.is_ascii_lowercase()
                    || b.is_ascii_digit()
                    || b == b'_'
                    || b == b'.')
            );
            assert!(!spec.label.is_empty(), "{} has no label", spec.id);
            for prop in spec.props {
                assert!(!prop.name.is_empty(), "{} has an unnamed property", spec.id);
                /* The name is the RNA identifier verbatim, which stock spells PREF_BOX_DIV. */
                assert!(
                    prop.name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_'),
                    "{}: property name {} is not an RNA identifier",
                    spec.id,
                    prop.name
                );
                if prop.kind == PropKind::Enum {
                    assert!(
                        !prop.items.is_empty(),
                        "{}.{} has no enum items",
                        spec.id,
                        prop.name
                    );
                }
                if prop.array_length > 0 {
                    match (&prop.default, prop.kind) {
                        (PropDefault::Floats(values), PropKind::Float) => {
                            assert_eq!(values.len(), prop.array_length as usize)
                        }
                        (PropDefault::Ints(values), PropKind::Int) => {
                            assert_eq!(values.len(), prop.array_length as usize)
                        }
                        (PropDefault::Bools(values), PropKind::Bool) => {
                            assert_eq!(values.len(), prop.array_length as usize)
                        }
                        (default, _) => panic!(
                            "{}.{} default {default:?} is not a vector",
                            spec.id, prop.name
                        ),
                    }
                }
                if prop.kind == PropKind::Enum && !prop.is_enum_flag {
                    let PropDefault::Str(default) = &prop.default else {
                        panic!("{}.{} enum default is not a string", spec.id, prop.name);
                    };
                    assert!(
                        prop.items.iter().any(|item| item.id == *default),
                        "{}.{} default {default} is not an item",
                        spec.id,
                        prop.name
                    );
                }
            }
        }
    }

    #[test]
    fn the_table_round_trips_through_the_json_the_runtime_installs() {
        let json = specs_json();
        assert!(json.starts_with('[') && json.ends_with(']'));
        assert_eq!(json.matches("\"props\":[").count(), all_specs().len());
        for spec in all_specs() {
            assert!(
                json.contains(&format!("\"id\":\"{}\"", spec.id)),
                "{}",
                spec.id
            );
        }
        assert_eq!(
            find_spec("object.align").map(|s| s.label),
            Some("Align Objects")
        );
        assert!(is_native_bl_op("mesh.primitive_torus_add"));
        assert!(!is_native_bl_op("mesh.primitive_cube_add"));
        assert!(!is_native_bl_op("OBJECT_OT_Align"));
    }

    #[test]
    fn the_module_source_installs_the_table_last() {
        let source = js_module_source();
        assert!(source.contains("function __bl_register"));
        assert!(source.contains("__bl_install_specs("));
        assert!(source.trim_end().ends_with(");"));
    }
}
