//! Batch 6: the BVH motion capture add-on's operators (io_anim_bvh), whose metadata is the
//! live RNA of stock Blender 5.3.0 with the add-on enabled (it ships in addons_core).
//!
//! Transcribed from `bpy.ops.<category>.<name>.get_rna_type()` on stock Blender 5.3.0: label,
//! description, options, and every declared property (type, subtype, array length, default,
//! range, enum items, hidden and required). Their bodies are not JavaScript: they run in the
//! host (crates/ba-commands, asset::bvh) because they read and write files and Blender data,
//! so `HOST_DISPATCHED` marks the ids and bpy.ops reaches RNA for them.

use crate::{EnumItem, OpSpec, PropDefault, PropKind, PropSpec};

const AXIS_FORWARD_ITEMS: &[EnumItem] = &[
    EnumItem {
        id: "X",
        label: "X Forward",
        description: "",
    },
    EnumItem {
        id: "Y",
        label: "Y Forward",
        description: "",
    },
    EnumItem {
        id: "Z",
        label: "Z Forward",
        description: "",
    },
    EnumItem {
        id: "-X",
        label: "-X Forward",
        description: "",
    },
    EnumItem {
        id: "-Y",
        label: "-Y Forward",
        description: "",
    },
    EnumItem {
        id: "-Z",
        label: "-Z Forward",
        description: "",
    },
];

const AXIS_UP_ITEMS: &[EnumItem] = &[
    EnumItem {
        id: "X",
        label: "X Up",
        description: "",
    },
    EnumItem {
        id: "Y",
        label: "Y Up",
        description: "",
    },
    EnumItem {
        id: "Z",
        label: "Z Up",
        description: "",
    },
    EnumItem {
        id: "-X",
        label: "-X Up",
        description: "",
    },
    EnumItem {
        id: "-Y",
        label: "-Y Up",
        description: "",
    },
    EnumItem {
        id: "-Z",
        label: "-Z Up",
        description: "",
    },
];

const IMPORT_ROTATE_ITEMS: &[EnumItem] = &[
    EnumItem {
        id: "QUATERNION",
        label: "Quaternion",
        description: "Convert rotations to quaternions",
    },
    EnumItem {
        id: "NATIVE",
        label: "Euler (Native)",
        description: "Use the rotation order defined in the BVH file",
    },
    EnumItem {
        id: "XYZ",
        label: "Euler (XYZ)",
        description: "Convert rotations to euler XYZ",
    },
    EnumItem {
        id: "XZY",
        label: "Euler (XZY)",
        description: "Convert rotations to euler XZY",
    },
    EnumItem {
        id: "YXZ",
        label: "Euler (YXZ)",
        description: "Convert rotations to euler YXZ",
    },
    EnumItem {
        id: "YZX",
        label: "Euler (YZX)",
        description: "Convert rotations to euler YZX",
    },
    EnumItem {
        id: "ZXY",
        label: "Euler (ZXY)",
        description: "Convert rotations to euler ZXY",
    },
    EnumItem {
        id: "ZYX",
        label: "Euler (ZYX)",
        description: "Convert rotations to euler ZYX",
    },
];

const EXPORT_ROTATE_ITEMS: &[EnumItem] = &[
    EnumItem {
        id: "NATIVE",
        label: "Euler (Native)",
        description: "Use the rotation order defined in the BVH file",
    },
    EnumItem {
        id: "XYZ",
        label: "Euler (XYZ)",
        description: "Convert rotations to euler XYZ",
    },
    EnumItem {
        id: "XZY",
        label: "Euler (XZY)",
        description: "Convert rotations to euler XZY",
    },
    EnumItem {
        id: "YXZ",
        label: "Euler (YXZ)",
        description: "Convert rotations to euler YXZ",
    },
    EnumItem {
        id: "YZX",
        label: "Euler (YZX)",
        description: "Convert rotations to euler YZX",
    },
    EnumItem {
        id: "ZXY",
        label: "Euler (ZXY)",
        description: "Convert rotations to euler ZXY",
    },
    EnumItem {
        id: "ZYX",
        label: "Euler (ZYX)",
        description: "Convert rotations to euler ZYX",
    },
];

const INT_MIN: f64 = -2147483648.0;
const INT_MAX: f64 = 2147483647.0;
const SCALE_MIN: f64 = 9.999999747378752e-05;
const SCALE_MAX: f64 = 1000000.0;
const SCALE_SOFT_MIN: f64 = 0.0010000000474974513;
const SCALE_SOFT_MAX: f64 = 100.0;

macro_rules! string_prop {
    ($name:literal, $label:literal, $description:literal, $subtype:literal, $default:literal,
     $hidden:literal) => {
        PropSpec {
            name: $name,
            label: $label,
            description: $description,
            kind: PropKind::String,
            subtype: $subtype,
            array_length: 0,
            is_enum_flag: false,
            default: PropDefault::Str($default),
            min: None,
            max: None,
            soft_min: None,
            soft_max: None,
            items: &[],
            is_hidden: $hidden,
            is_required: false,
            options: &[],
        }
    };
}

macro_rules! bool_prop {
    ($name:literal, $label:literal, $description:literal, $default:literal, $hidden:literal) => {
        PropSpec {
            name: $name,
            label: $label,
            description: $description,
            kind: PropKind::Bool,
            subtype: "NONE",
            array_length: 0,
            is_enum_flag: false,
            default: PropDefault::Bool($default),
            min: None,
            max: None,
            soft_min: None,
            soft_max: None,
            items: &[],
            is_hidden: $hidden,
            is_required: false,
            options: &[],
        }
    };
}

macro_rules! int_prop {
    ($name:literal, $label:literal, $description:literal, $default:literal) => {
        PropSpec {
            name: $name,
            label: $label,
            description: $description,
            kind: PropKind::Int,
            subtype: "NONE",
            array_length: 0,
            is_enum_flag: false,
            default: PropDefault::Int($default),
            min: Some(INT_MIN),
            max: Some(INT_MAX),
            soft_min: Some(INT_MIN),
            soft_max: Some(INT_MAX),
            items: &[],
            is_hidden: false,
            is_required: false,
            options: &[],
        }
    };
}

macro_rules! scale_prop {
    () => {
        PropSpec {
            name: "global_scale",
            label: "Scale",
            description: "Scale the BVH by this value",
            kind: PropKind::Float,
            subtype: "NONE",
            array_length: 0,
            is_enum_flag: false,
            default: PropDefault::Float(1.0),
            min: Some(SCALE_MIN),
            max: Some(SCALE_MAX),
            soft_min: Some(SCALE_SOFT_MIN),
            soft_max: Some(SCALE_SOFT_MAX),
            items: &[],
            is_hidden: false,
            is_required: false,
            options: &[],
        }
    };
}

macro_rules! enum_prop {
    ($name:literal, $label:literal, $description:literal, $default:literal, $items:expr) => {
        PropSpec {
            name: $name,
            label: $label,
            description: $description,
            kind: PropKind::Enum,
            subtype: "NONE",
            array_length: 0,
            is_enum_flag: false,
            default: PropDefault::Str($default),
            min: None,
            max: None,
            soft_min: None,
            soft_max: None,
            items: $items,
            is_hidden: false,
            is_required: false,
            options: &[],
        }
    };
}

macro_rules! rotate_prop {
    ($default:literal, $items:expr) => {
        PropSpec {
            name: "rotate_mode",
            label: "Rotation",
            description: "Rotation conversion",
            kind: PropKind::Enum,
            subtype: "NONE",
            array_length: 0,
            is_enum_flag: false,
            default: PropDefault::Str($default),
            min: None,
            max: None,
            soft_min: None,
            soft_max: None,
            items: $items,
            is_hidden: false,
            is_required: false,
            options: &[],
        }
    };
}

/// Every Batch 6 operator, in the order the batch lists them.
pub const SPECS: &[OpSpec] = &[
    OpSpec {
        id: "import_anim.bvh",
        label: "Import BVH",
        description: "Load a BVH motion capture file",
        options: &["REGISTER", "UNDO"],
        props: &[
            string_prop!(
                "filepath",
                "File Path",
                "Filepath used for importing the file",
                "FILE_PATH",
                "",
                true
            ),
            string_prop!("filter_glob", "filter_glob", "", "NONE", "*.bvh", true),
            enum_prop!(
                "target",
                "Target",
                "Import target type",
                "ARMATURE",
                &[
                    EnumItem {
                        id: "ARMATURE",
                        label: "Armature",
                        description: ""
                    },
                    EnumItem {
                        id: "OBJECT",
                        label: "Object",
                        description: ""
                    },
                ]
            ),
            scale_prop!(),
            int_prop!(
                "frame_start",
                "Start Frame",
                "Starting frame for the animation",
                1
            ),
            bool_prop!(
                "use_fps_scale",
                "Scale FPS",
                "Scale the frame-rate from the BVH to the current scenes, otherwise each BVH frame maps directly to a Blender frame",
                false,
                false
            ),
            bool_prop!(
                "update_scene_fps",
                "Update Scene FPS",
                "Set the scene frame-rate to that of the BVH file (note that this nullifies the 'Scale FPS' option, as the scale will be 1:1)",
                false,
                false
            ),
            bool_prop!(
                "update_scene_duration",
                "Update Scene Duration",
                "Extend the scene's duration to the BVH duration (never shortens the scene)",
                false,
                false
            ),
            bool_prop!(
                "use_cyclic",
                "Loop",
                "Loop the animation playback",
                false,
                false
            ),
            rotate_prop!("NATIVE", IMPORT_ROTATE_ITEMS),
            enum_prop!("axis_forward", "Forward", "", "-Z", AXIS_FORWARD_ITEMS),
            enum_prop!("axis_up", "Up", "", "Y", AXIS_UP_ITEMS),
        ],
    },
    OpSpec {
        id: "export_anim.bvh",
        label: "Export BVH",
        description: "Save a BVH motion capture file from an armature",
        options: &[],
        props: &[
            string_prop!(
                "filepath",
                "File Path",
                "Filepath used for exporting the file",
                "FILE_PATH",
                "",
                false
            ),
            bool_prop!(
                "check_existing",
                "Check Existing",
                "Check and warn on overwriting existing files",
                true,
                true
            ),
            string_prop!("filter_glob", "filter_glob", "", "NONE", "*.bvh", true),
            scale_prop!(),
            int_prop!("frame_start", "Start Frame", "Starting frame to export", 0),
            int_prop!("frame_end", "End Frame", "End frame to export", 0),
            rotate_prop!("NATIVE", EXPORT_ROTATE_ITEMS),
            bool_prop!(
                "root_transform_only",
                "Root Translation Only",
                "Only write out translation channels for the root bone",
                false,
                false
            ),
            bool_prop!(
                "sort_children_by_names",
                "Sort Children By Name",
                "Sort the children of each bone alphabetically",
                false,
                false
            ),
        ],
    },
];
