//! import_anim.bvh: the BVH parser and armature/empty builder, ported from import_bvh.py.
//!
//! The parser keeps stock's quirks (channel indices are global, duplicate joint names get a
//! `.NNN` suffix, a childless node's tip is its own head, zero-length tips move 10% of the scale
//! along Y). The armature path builds edit bones, applies the axis conversion with Blender's own
//! `object.transform_apply`, then bakes pose F-curves straight into a layer/strip/channelbag, as
//! the Python importer does.

use super::{
    EulOrder, Mat4, axis_conversion, check_keys, display_name_from_filepath, enum_value,
    escape_identifier, eul_to_mat3, mat3_invert, mat3_to_euler, mat3_to_mat4, mat4_mul,
    mat4_to_mat3, mat4_to_quaternion, mat4_to_translation, mat4_translation, opt_bool, opt_float,
    opt_int, opt_string,
};
use crate::handlers::asset::scene::{
    Handles,
    rna::{Arg, R},
};
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::Path;

const TARGETS: &[&str] = &["ARMATURE", "OBJECT"];
const IMPORT_ROTATE_MODES: &[&str] = &[
    "QUATERNION",
    "NATIVE",
    "XYZ",
    "XZY",
    "YXZ",
    "YZX",
    "ZXY",
    "ZYX",
];
const AXES: &[&str] = &["X", "Y", "Z", "-X", "-Y", "-Z"];

/// One BVH joint, with the parsed rest pose and motion channels.
struct Node {
    name: String,
    parent: Option<usize>,
    children: Vec<usize>,
    rest_head_world: [f32; 3],
    rest_head_local: [f32; 3],
    rest_tail_world: Option<[f32; 3]>,
    rest_tail_local: Option<[f32; 3]>,
    /// Motion channel indices in the motion line: Xposition, Yposition, Zposition, then
    /// Xrotation, Yrotation, Zrotation; -1 for a channel the file does not declare.
    channels: [i32; 6],
    /// The BVH rotation order: the channel order, as a string like `ZXY`.
    rot_order_str: String,
    /// One tuple per motion frame, plus the rest pose at index 0:
    /// `(lx, ly, lz, rx, ry, rz)` with rotations always in radians in XYZ slots.
    anim_data: Vec<[f64; 6]>,
    has_loc: bool,
    has_rot: bool,
}

/// The result of reading a file: the hierarchy in file order, its frame time and frame count.
struct Bvh {
    nodes: Vec<Node>,
    frame_time: Option<f64>,
    frame_count: Option<i64>,
}

fn lower(token: &str) -> String {
    token.to_ascii_lowercase()
}

/// Python's `float(token)`.
fn parse_float(token: &str) -> Result<f64, String> {
    token
        .trim()
        .parse::<f64>()
        .map_err(|_| format!("invalid number '{token}'"))
}

fn parse_int(token: &str) -> Result<i64, String> {
    token
        .trim()
        .parse::<i64>()
        .map_err(|_| format!("invalid integer '{token}'"))
}

/// One vector component as mathutils stores it: float(token) * float(scale), in f32.
fn scaled(token: &str, scale: f64) -> Result<f32, String> {
    Ok((parse_float(token)? as f32) * (scale as f32))
}

/// The euler order string for a rotation channel triple.
fn order_string(axes: [usize; 3]) -> &'static str {
    match axes {
        [0, 1, 2] => "XYZ",
        [0, 2, 1] => "XZY",
        [1, 0, 2] => "YXZ",
        [1, 2, 0] => "YZX",
        [2, 0, 1] => "ZXY",
        _ => "ZYX",
    }
}

/// Read the HIERARCHY and MOTION sections of a BVH file, as `read_bvh`.
fn read_bvh(path: &Path, global_scale: f64) -> Result<Bvh, String> {
    let bytes =
        std::fs::read(path).map_err(|e| format!("cannot read '{}': {e}", path.display()))?;
    let text = String::from_utf8_lossy(&bytes);
    // Python's universal newlines: \r\n and \r are line endings too.
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut lines: Vec<Vec<String>> = normalized
        .split('\n')
        .map(|line| line.split_whitespace().map(str::to_string).collect())
        .filter(|tokens: &Vec<String>| !tokens.is_empty())
        .collect();
    if lines.is_empty() {
        return Err("This is not a BVH file".into());
    }
    if lower(&lines[0][0]) != "hierarchy" {
        return Err("This is not a BVH file".into());
    }

    let mut by_name: HashMap<String, usize> = HashMap::new();
    let mut nodes: Vec<Node> = Vec::new();
    // The parent stack: Some(node index), or None for an End Site placeholder / the root.
    let mut serial: Vec<Option<usize>> = vec![None];
    let mut frame_count: Option<i64> = None;
    let mut frame_time: Option<f64> = None;
    let mut channel_index: i64 = -1;
    let mut line_idx = 0usize;

    while line_idx + 1 < lines.len() {
        let token = lower(&lines[line_idx][0]);
        if token == "root" || token == "joint" {
            if lines[line_idx].len() > 2 {
                let name = lines[line_idx][1..].join("_");
                lines[line_idx].truncate(1);
                lines[line_idx].push(name);
            }
            let name = lines[line_idx][1].clone();
            let name = if by_name.contains_key(&name) {
                let original = name;
                let mut name_index = 1;
                loop {
                    let candidate = format!("{original}.{name_index:03}");
                    if !by_name.contains_key(&candidate) {
                        break candidate;
                    }
                    name_index += 1;
                }
            } else {
                name
            };

            line_idx += 2; // the OFFSET line
            let offset = lines
                .get(line_idx)
                .ok_or("unexpected end of BVH hierarchy")?;
            if offset.len() < 4 {
                return Err("malformed BVH OFFSET line".into());
            }
            let rest_head_local = [
                scaled(&offset[1], global_scale)?,
                scaled(&offset[2], global_scale)?,
                scaled(&offset[3], global_scale)?,
            ];
            line_idx += 1; // the CHANNELS line

            let mut my_channel = [-1i32; 6];
            let mut my_rot_order = [None; 3];
            let mut rot_count = 0usize;
            let channel_line = lines
                .get(line_idx)
                .ok_or("unexpected end of BVH hierarchy")?;
            if channel_line.len() < 2 || lower(&channel_line[0]) != "channels" {
                return Err("malformed BVH CHANNELS line".into());
            }
            for channel in channel_line.iter().skip(2) {
                channel_index += 1;
                match lower(channel).as_str() {
                    "xposition" => my_channel[0] = channel_index as i32,
                    "yposition" => my_channel[1] = channel_index as i32,
                    "zposition" => my_channel[2] = channel_index as i32,
                    "xrotation" => {
                        my_channel[3] = channel_index as i32;
                        my_rot_order[rot_count] = Some(0);
                        rot_count += 1;
                    }
                    "yrotation" => {
                        my_channel[4] = channel_index as i32;
                        my_rot_order[rot_count] = Some(1);
                        rot_count += 1;
                    }
                    "zrotation" => {
                        my_channel[5] = channel_index as i32;
                        my_rot_order[rot_count] = Some(2);
                        rot_count += 1;
                    }
                    _ => {}
                }
            }

            let parent = serial.last().copied().flatten();
            let rest_head_world = match parent {
                Some(parent) => {
                    let p = &nodes[parent].rest_head_world;
                    [
                        p[0] + rest_head_local[0],
                        p[1] + rest_head_local[1],
                        p[2] + rest_head_local[2],
                    ]
                }
                None => rest_head_local,
            };
            // Stock's lookup maps the non-None channel axes; a rotation-less node is 'XYZ'.
            let axes = [
                my_rot_order[0].unwrap_or(0),
                my_rot_order[1].unwrap_or(1),
                my_rot_order[2].unwrap_or(2),
            ];
            let rot_order_str = if my_channel[3] == -1 && my_channel[4] == -1 && my_channel[5] == -1
            {
                "XYZ".to_string()
            } else {
                order_string(axes).to_string()
            };

            let has_loc = my_channel[0] != -1 || my_channel[1] != -1 || my_channel[2] != -1;
            let has_rot = my_channel[3] != -1 || my_channel[4] != -1 || my_channel[5] != -1;
            let index = nodes.len();
            nodes.push(Node {
                name: name.clone(),
                parent,
                children: Vec::new(),
                rest_head_world,
                rest_head_local,
                rest_tail_world: None,
                rest_tail_local: None,
                channels: my_channel,
                rot_order_str,
                anim_data: vec![[0.0; 6]],
                has_loc,
                has_rot,
            });
            by_name.insert(name, index);
            serial.push(Some(index));
        }

        // An End Site closes the tip of the joint above it.
        if lines[line_idx].len() >= 2
            && lower(&lines[line_idx][0]) == "end"
            && lower(&lines[line_idx][1]) == "site"
        {
            line_idx += 2; // past "{" to OFFSET
            let offset = lines
                .get(line_idx)
                .ok_or("unexpected end of BVH hierarchy")?;
            if offset.len() < 4 {
                return Err("malformed BVH End Site OFFSET line".into());
            }
            let rest_tail = [
                scaled(&offset[1], global_scale)?,
                scaled(&offset[2], global_scale)?,
                scaled(&offset[3], global_scale)?,
            ];
            let joint = serial
                .last()
                .copied()
                .flatten()
                .ok_or("BVH End Site without a joint")?;
            let node = &mut nodes[joint];
            node.rest_tail_world = Some([
                node.rest_head_world[0] + rest_tail[0],
                node.rest_head_world[1] + rest_tail[1],
                node.rest_head_world[2] + rest_tail[2],
            ]);
            node.rest_tail_local = Some([
                node.rest_head_local[0] + rest_tail[0],
                node.rest_head_local[1] + rest_tail[1],
                node.rest_head_local[2] + rest_tail[2],
            ]);
            serial.push(None);
        }

        if lines[line_idx].len() == 1 && lines[line_idx][0] == "}" {
            serial.pop();
        }

        if lines[line_idx].len() == 1 && lower(&lines[line_idx][0]) == "motion" {
            line_idx += 1;
            if let Some(line) = lines.get(line_idx)
                && line.len() == 2
                && lower(&line[0]) == "frames:"
            {
                frame_count = Some(parse_int(&line[1])?);
            }
            line_idx += 1;
            if let Some(line) = lines.get(line_idx)
                && line.len() == 3
                && lower(&line[0]) == "frame"
                && lower(&line[1]) == "time:"
            {
                frame_time = Some(parse_float(&line[2])?);
            }
            line_idx += 1;
            break;
        }

        line_idx += 1;
    }

    // Motion data: one line per frame, each joint's channels in file order.
    while line_idx < lines.len() {
        let line = &lines[line_idx];
        for node in nodes.iter_mut() {
            let mut values = [0.0f64; 6];
            // Python's line[index], where a negative index counts from the end.
            let read = |index: i32| -> Result<f64, String> {
                let token = if index < 0 {
                    line.last()
                } else {
                    line.get(index as usize)
                };
                match token {
                    Some(token) => parse_float(token),
                    None => Err(format!(
                        "motion line {} has no channel {index}",
                        line_idx + 1
                    )),
                }
            };
            if node.channels[0] != -1 {
                values[0] = global_scale * read(node.channels[0])?;
            }
            if node.channels[1] != -1 {
                values[1] = global_scale * read(node.channels[1])?;
            }
            if node.channels[2] != -1 {
                values[2] = global_scale * read(node.channels[2])?;
            }
            if node.channels[3] != -1 || node.channels[4] != -1 || node.channels[5] != -1 {
                values[3] = read(node.channels[3])?.to_radians();
                values[4] = read(node.channels[4])?.to_radians();
                values[5] = read(node.channels[5])?.to_radians();
            }
            node.anim_data.push(values);
        }
        line_idx += 1;
    }

    // Children, in file order.
    for index in 0..nodes.len() {
        if let Some(parent) = nodes[index].parent {
            nodes[parent].children.push(index);
        }
    }

    // Tips: the child's head, the children's average, or the node's own head.
    for index in 0..nodes.len() {
        if nodes[index].rest_tail_world.is_none() {
            let (tail_world, tail_local) = {
                let node = &nodes[index];
                if node.children.is_empty() {
                    (node.rest_head_world, node.rest_head_local)
                } else if node.children.len() == 1 {
                    let child = &nodes[node.children[0]];
                    (
                        child.rest_head_world,
                        [
                            node.rest_head_local[0] + child.rest_head_local[0],
                            node.rest_head_local[1] + child.rest_head_local[1],
                            node.rest_head_local[2] + child.rest_head_local[2],
                        ],
                    )
                } else {
                    let mut world = [0.0f32; 3];
                    let mut local = [0.0f32; 3];
                    for child in &node.children {
                        let child = &nodes[*child];
                        for axis in 0..3 {
                            world[axis] += child.rest_head_world[axis];
                            local[axis] += child.rest_head_local[axis];
                        }
                    }
                    // stock multiplies by the double 1/n cast to float, it does not divide.
                    let scale = (1.0 / node.children.len() as f64) as f32;
                    (
                        [world[0] * scale, world[1] * scale, world[2] * scale],
                        [
                            node.rest_head_local[0] + local[0] * scale,
                            node.rest_head_local[1] + local[1] * scale,
                            node.rest_head_local[2] + local[2] * scale,
                        ],
                    )
                }
            };
            nodes[index].rest_tail_world = Some(tail_world);
            nodes[index].rest_tail_local = Some(tail_local);
        }

        // Make sure a tail is not the head: stock moves it 10% of the scale along Y.
        let local = nodes[index].rest_tail_local.unwrap();
        let head = nodes[index].rest_head_local;
        let delta = [local[0] - head[0], local[1] - head[1], local[2] - head[2]];
        let length = (delta[0] * delta[0] + delta[1] * delta[1] + delta[2] * delta[2]).sqrt();
        if length <= 0.001 * (global_scale as f32) {
            let shift = (global_scale / 10.0) as f32;
            let world = nodes[index].rest_tail_world.unwrap();
            let node = &mut nodes[index];
            node.rest_tail_local = Some([local[0], local[1] + shift, local[2]]);
            node.rest_tail_world = Some([world[0], world[1] + shift, world[2]]);
        }
    }

    Ok(Bvh {
        nodes,
        frame_time,
        frame_count,
    })
}

/// Add an object to the active collection and select it.
fn add_object(name: &str, data: Option<R>) -> Result<R, String> {
    let ob = R::data()?.ptr("objects")?.make(
        "new",
        &[Arg::Str(name), data.map(Arg::Ptr).unwrap_or(Arg::Null)],
    )?;
    R::context()?
        .ptr("collection")?
        .ptr("objects")?
        .exec("link", &[Arg::Ptr(ob)])?;
    ob.exec("select_set", &[Arg::Bool(true)])?;
    Ok(ob)
}

/// `bpy.ops.object.mode_set(mode=...)` through Blender's own operator.
fn set_mode(engine: &BlenderEngine, mode: &str) -> Result<(), String> {
    let out = engine
        .op_call_json(
            "OBJECT_OT_mode_set",
            &format!("{{\"mode\":\"{mode}\"}}"),
            None,
        )
        .map_err(|e| e.message)?;
    let result: Value = serde_json::from_str(&out).map_err(|e| e.to_string())?;
    if result["ok"] != true {
        return Err(format!("cannot switch to {mode} mode: {out}"));
    }
    Ok(())
}

/// Create one F-curve per component with its keyframe coordinates.
fn bake_curves(
    bag: R,
    data_path: &str,
    group: &str,
    times: &[f64],
    values: &[Vec<f32>],
) -> Result<Vec<R>, String> {
    let mut curves = Vec::with_capacity(values.len());
    let curves_collection = bag.ptr("fcurves")?;
    for (axis, axis_values) in values.iter().enumerate() {
        let curve = curves_collection.make(
            "new",
            &[Arg::Str(data_path), Arg::Num(axis as f64), Arg::Str(group)],
        )?;
        let points = curve.ptr("keyframe_points")?;
        points.exec("add", &[Arg::Num(axis_values.len() as f64)])?;
        let mut co = Vec::with_capacity(axis_values.len() * 2);
        for (frame, value) in times.iter().zip(axis_values) {
            co.push(*frame as f32);
            co.push(*value);
        }
        points.put("co", &mut co)?;
        curves.push(curve);
    }
    Ok(curves)
}

fn set_linear(curves: &[R]) -> Result<(), String> {
    for curve in curves {
        let points = curve.ptr("keyframe_points")?;
        let count = points.len()?;
        if count > 0 {
            let mut interpolation = vec![1i32; count];
            points.put_ints("interpolation", &mut interpolation)?;
        }
    }
    Ok(())
}

/// `bvh_node_dict2objects`: one empty per joint with delta-location/rotation keyframes.
fn to_objects(nodes: &[Node], frame_start: i32) -> Result<Vec<R>, String> {
    let scene = R::context()?.ptr("scene")?;
    for ob in scene.ptr("objects")?.items()? {
        ob.exec("select_set", &[Arg::Bool(false)])?;
    }
    // Every empty stock adds, tail helpers included, is a 0.1 cube.
    let add_empty = |name: &str| -> Result<R, String> {
        let ob = add_object(name, None)?;
        ob.write("empty_display_type", Arg::Str("CUBE"))?;
        ob.write("empty_display_size", Arg::Num(0.1))?;
        Ok(ob)
    };
    let mut objects = Vec::with_capacity(nodes.len());
    for node in nodes.iter() {
        let ob = add_empty(&node.name)?;
        let reversed: String = node.rot_order_str.chars().rev().collect();
        ob.write("rotation_mode", Arg::Str(&reversed))?;
        objects.push(ob);
    }
    for (index, node) in nodes.iter().enumerate() {
        for child in &node.children {
            objects[*child].set_ptr("parent", Some(objects[index]))?;
        }
    }
    for (index, node) in nodes.iter().enumerate() {
        objects[index].write("location", Arg::Array(&node.rest_head_local))?;
    }
    for (index, node) in nodes.iter().enumerate() {
        if node.children.is_empty() {
            let tail_world = node.rest_tail_world.unwrap_or(node.rest_head_world);
            let ob = add_empty(&format!("{}_end", node.name))?;
            ob.set_ptr("parent", Some(objects[index]))?;
            ob.write(
                "location",
                Arg::Array(&[
                    tail_world[0] - node.rest_head_world[0],
                    tail_world[1] - node.rest_head_world[1],
                    tail_world[2] - node.rest_head_world[2],
                ]),
            )?;
        }
    }
    let frame_start = frame_start.max(1);
    for (index, node) in nodes.iter().enumerate() {
        let ob = objects[index];
        for (frame_current, anim) in node.anim_data.iter().enumerate() {
            let frame = frame_start as f64 + frame_current as f64;
            if node.has_loc {
                let diff = [
                    anim[0] as f32 - node.rest_head_world[0],
                    anim[1] as f32 - node.rest_head_world[1],
                    anim[2] as f32 - node.rest_head_world[2],
                ];
                ob.write("delta_location", Arg::Array(&diff))?;
                blender_sys::rna::keyframe_insert(ob.0, "delta_location", -1, Some(frame))
                    .map_err(|e| e.message)?;
            }
            if node.has_rot {
                ob.write(
                    "delta_rotation_euler",
                    Arg::Array(&[anim[3] as f32, anim[4] as f32, anim[5] as f32]),
                )?;
                blender_sys::rna::keyframe_insert(ob.0, "delta_rotation_euler", -1, Some(frame))
                    .map_err(|e| e.message)?;
            }
        }
    }
    Ok(objects)
}

/// `anim_utils.action_ensure_channelbag_for_slot`: first layer, first keyframe strip, and the
/// slot's channelbag.
fn ensure_channelbag(action: R, slot: R) -> Result<R, String> {
    let layers = action.ptr("layers")?;
    let layer = if layers.len()? > 0 {
        layers.at(0)?
    } else {
        layers.make("new", &[Arg::Str("Layer")])?
    };
    let strips = layer.ptr("strips")?;
    let strip = if strips.len()? > 0 {
        strips.at(0)?
    } else {
        strips.make("new", &[Arg::Str("KEYFRAME")])?
    };
    strip.make("channelbag", &[Arg::Ptr(slot), Arg::Bool(true)])
}

/// `bvh_node_dict2armature`: edit bones, pose rotation modes, and the baked action.
#[allow(clippy::too_many_arguments)]
fn to_armature(
    engine: &BlenderEngine,
    bvh_name: &str,
    nodes: &[Node],
    frame_time: f64,
    rotate_mode: &str,
    frame_start: i32,
    global_matrix: Mat4,
    use_fps_scale: bool,
) -> Result<R, String> {
    let frame_start = frame_start.max(1);
    let scene = R::context()?.ptr("scene")?;
    for ob in scene.ptr("objects")?.items()? {
        ob.exec("select_set", &[Arg::Bool(false)])?;
    }
    let arm_data = R::data()?
        .ptr("armatures")?
        .make("new", &[Arg::Str(bvh_name)])?;
    let arm_ob = add_object(bvh_name, Some(arm_data))?;
    R::context()?
        .ptr("view_layer")?
        .ptr("objects")?
        .set_ptr("active", Some(arm_ob))?;
    set_mode(engine, "OBJECT")?;
    set_mode(engine, "EDIT")?;

    // Average bone length, for the all-zero-length fallback.
    let mut average_bone_length = 0.0f64;
    let mut nonzero_count = 0usize;
    for node in nodes.iter() {
        let tail = node.rest_tail_local.unwrap_or(node.rest_head_local);
        let delta = [
            node.rest_head_local[0] - tail[0],
            node.rest_head_local[1] - tail[1],
            node.rest_head_local[2] - tail[2],
        ];
        let length = (delta[0] * delta[0] + delta[1] * delta[1] + delta[2] * delta[2]).sqrt();
        if length != 0.0 {
            average_bone_length += length as f64;
            nonzero_count += 1;
        }
    }
    if average_bone_length == 0.0 {
        average_bone_length = 0.1;
    } else {
        average_bone_length /= nonzero_count as f64;
    }

    let setup = (|| -> Result<Vec<String>, String> {
        let edit_bones = arm_data.ptr("edit_bones")?;
        while edit_bones.len()? > 0 {
            let last = edit_bones.at(edit_bones.len()? - 1)?;
            edit_bones.exec("remove", &[Arg::Ptr(last)])?;
        }
        let mut zero_area: Vec<String> = Vec::new();
        let mut bones = Vec::with_capacity(nodes.len());
        let mut names = Vec::with_capacity(nodes.len());
        for node in nodes.iter() {
            let bone = edit_bones.make("new", &[Arg::Str(&node.name)])?;
            let name = bone.string("name")?;
            let head = node.rest_head_world;
            let mut tail = node.rest_tail_world.unwrap_or(node.rest_head_world);
            let delta = [head[0] - tail[0], head[1] - tail[1], head[2] - tail[2]];
            let length = (delta[0] * delta[0] + delta[1] * delta[1] + delta[2] * delta[2]).sqrt();
            if length < 0.001 {
                match node.parent {
                    Some(parent) => {
                        let parent = &nodes[parent];
                        let parent_tail = parent.rest_tail_local.unwrap_or(parent.rest_head_local);
                        let ofs = [
                            parent.rest_head_local[0] - parent_tail[0],
                            parent.rest_head_local[1] - parent_tail[1],
                            parent.rest_head_local[2] - parent_tail[2],
                        ];
                        let ofs_length =
                            (ofs[0] * ofs[0] + ofs[1] * ofs[1] + ofs[2] * ofs[2]).sqrt();
                        if ofs_length != 0.0 {
                            tail = [tail[0] - ofs[0], tail[1] - ofs[1], tail[2] - ofs[2]];
                        } else {
                            tail[1] += average_bone_length as f32;
                        }
                    }
                    None => tail[1] += average_bone_length as f32,
                }
                zero_area.push(name.clone());
            }
            bone.write("head", Arg::Array(&head))?;
            bone.write("tail", Arg::Array(&tail))?;
            bones.push(bone);
            names.push(name);
        }
        for (index, node) in nodes.iter().enumerate() {
            let Some(parent) = node.parent else {
                continue;
            };
            let bone = bones[index];
            bone.set_ptr("parent", Some(bones[parent]))?;
            let parent_tail = nodes[parent]
                .rest_tail_local
                .unwrap_or(nodes[parent].rest_head_local);
            if !node.has_loc
                && !zero_area.contains(&names[parent])
                && parent_tail == node.rest_head_local
            {
                bone.set_bool("use_connect", true)?;
            }
        }
        Ok(names)
    })();
    set_mode(engine, "OBJECT")?;
    let names = setup?;

    let pose_bones = arm_ob.ptr("pose")?.ptr("bones")?;
    if rotate_mode == "NATIVE" {
        for (node, name) in nodes.iter().zip(&names) {
            let pose_bone = pose_bones
                .named(name)?
                .ok_or_else(|| format!("missing pose bone '{name}'"))?;
            pose_bone.write("rotation_mode", Arg::Str(&node.rot_order_str))?;
        }
    } else if rotate_mode != "QUATERNION" {
        for pose_bone in pose_bones.items()? {
            pose_bone.write("rotation_mode", Arg::Str(rotate_mode))?;
        }
    }
    R::context()?.ptr("view_layer")?.invoke("update")?;

    let adt = arm_ob.call("animation_data_create", &[])?;
    let action = R::data()?
        .ptr("actions")?
        .make("new", &[Arg::Str(bvh_name)])?;
    let slot = action
        .ptr("slots")?
        .make("new", &[Arg::Str("OBJECT"), Arg::Str("Slot")])?;
    let bag = ensure_channelbag(action, slot)?;
    adt.set_ptr("action", Some(action))?;
    adt.set_ptr("action_slot", Some(slot))?;

    let frame_count = nodes.first().map(|node| node.anim_data.len()).unwrap_or(0);
    let skip_frame = 1usize;
    let num_frame = if frame_count > skip_frame {
        frame_count - skip_frame
    } else {
        frame_count
    };
    if num_frame == 0 {
        return Ok(arm_ob);
    }

    let render = scene.ptr("render")?;
    let mut time = vec![frame_start as f64; num_frame];
    if use_fps_scale {
        let dt = render.int("fps")? as f64 * frame_time;
        for (frame_i, value) in time.iter_mut().enumerate().skip(1) {
            *value += frame_i as f64 * dt;
        }
    } else {
        for (frame_i, value) in time.iter_mut().enumerate().skip(1) {
            *value += frame_i as f64;
        }
    }

    let bones_data = arm_data.ptr("bones")?;
    let mut curves = Vec::new();
    for (node, name) in nodes.iter().zip(&names) {
        if node.anim_data.len() < num_frame + skip_frame {
            return Err(format!(
                "joint '{}' has fewer motion frames than the first joint",
                node.name
            ));
        }
        let rest_bone = bones_data
            .named(name)?
            .ok_or_else(|| format!("missing bone '{name}'"))?;
        let rest_matrix = mat4_to_mat3(&super::mat4_from_array(&rest_bone.array("matrix_local")?));
        let rest_inv = mat3_invert(&rest_matrix)
            .ok_or_else(|| format!("bone '{name}' has a degenerate rest matrix"))?;
        let rest4 = mat3_to_mat4(&rest_matrix);
        let inv4 = mat3_to_mat4(&rest_inv);

        if node.has_loc {
            let data_path = format!("pose.bones[\"{}\"].location", escape_identifier(name));
            let mut values: Vec<Vec<f32>> = (0..3).map(|_| Vec::with_capacity(num_frame)).collect();
            for frame_i in 0..num_frame {
                let anim = &node.anim_data[frame_i + skip_frame];
                let diff = [
                    anim[0] as f32 - node.rest_head_local[0],
                    anim[1] as f32 - node.rest_head_local[1],
                    anim[2] as f32 - node.rest_head_local[2],
                ];
                let matrix = mat4_mul(&inv4, &mat4_translation(diff));
                let location = mat4_to_translation(&matrix);
                for axis in 0..3 {
                    values[axis].push(location[axis]);
                }
            }
            curves.extend(bake_curves(bag, &data_path, &node.name, &time, &values)?);
        }

        if node.has_rot {
            let quaternion = rotate_mode == "QUATERNION";
            let data_path = if quaternion {
                format!(
                    "pose.bones[\"{}\"].rotation_quaternion",
                    escape_identifier(name)
                )
            } else {
                format!("pose.bones[\"{}\"].rotation_euler", escape_identifier(name))
            };
            let pose_order = if quaternion {
                None
            } else {
                let mode = if rotate_mode == "NATIVE" {
                    node.rot_order_str.clone()
                } else {
                    rotate_mode.to_string()
                };
                Some(
                    EulOrder::parse(&mode)
                        .ok_or_else(|| format!("invalid rotation mode '{mode}'"))?,
                )
            };
            let bvh_order = EulOrder::parse(&node.rot_order_str)
                .ok_or_else(|| format!("invalid BVH rotation order '{}'", node.rot_order_str))?;
            let euler_order = EulOrder::parse(&bvh_order.reversed())
                .ok_or_else(|| "invalid BVH rotation order".to_string())?;
            let components = if quaternion { 4 } else { 3 };
            let mut values: Vec<Vec<f32>> = (0..components)
                .map(|_| Vec::with_capacity(num_frame))
                .collect();
            let mut prev_euler = [0.0f32; 3];
            for frame_i in 0..num_frame {
                let anim = &node.anim_data[frame_i + skip_frame];
                let euler = [anim[3] as f32, anim[4] as f32, anim[5] as f32];
                let rotation = mat3_to_mat4(&eul_to_mat3(euler, euler_order));
                let matrix = mat4_mul(&mat4_mul(&inv4, &rotation), &rest4);
                if quaternion {
                    let q = mat4_to_quaternion(&matrix);
                    for (axis, value) in q.iter().enumerate() {
                        values[axis].push(*value);
                    }
                } else {
                    let euler = mat3_to_euler(
                        &mat4_to_mat3(&matrix),
                        pose_order.unwrap(),
                        Some(prev_euler),
                    );
                    prev_euler = euler;
                    for (axis, value) in euler.iter().enumerate() {
                        values[axis].push(*value);
                    }
                }
            }
            curves.extend(bake_curves(bag, &data_path, &node.name, &time, &values)?);
        }
    }
    set_linear(&curves)?;

    arm_ob.write(
        "matrix_world",
        Arg::Array(&super::mat4_to_array(&global_matrix)),
    )?;
    let apply = engine
        .op_call_json(
            "OBJECT_OT_transform_apply",
            "{\"location\":false,\"rotation\":true,\"scale\":false}",
            None,
        )
        .map_err(|e| e.message)?;
    let result: Value = serde_json::from_str(&apply).map_err(|e| e.to_string())?;
    if result["ok"] != true {
        return Err(format!("cannot apply the BVH orientation: {apply}"));
    }
    Ok(arm_ob)
}

/// Python's `round()` for a float: half to even.
fn round_half_even(value: f64) -> i64 {
    let floor = value.floor();
    let fraction = value - floor;
    // Round half to even, as Python's round() on a float does.
    let round_up = fraction > 0.5 || (fraction == 0.5 && (floor as i64) % 2 != 0);
    let rounded = if round_up { floor + 1.0 } else { floor };
    rounded as i64
}

/// `import_bvh._update_scene_fps`.
fn update_scene_fps(scene: R, frame_time: f64, warnings: &mut Vec<String>) -> Result<(), String> {
    if frame_time == 0.0 {
        warnings.push(
            "Unable to update scene frame rate, as the BVH file contains a zero frame duration in its MOTION section"
                .into(),
        );
        return Ok(());
    }
    let render = scene.ptr("render")?;
    let new_fps = 1.0 / frame_time;
    let fps = round_half_even(new_fps);
    render.write("fps", Arg::Num(fps as f64))?;
    render.write("fps_base", Arg::Num(fps as f64 / new_fps))?;
    Ok(())
}

/// `import_bvh._update_scene_duration`.
fn update_scene_duration(
    scene: R,
    frame_count: Option<i64>,
    frame_time: f64,
    frame_start: i32,
    use_fps_scale: bool,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    let Some(frame_count) = frame_count else {
        warnings.push(
            "Unable to extend the scene duration, as the BVH file does not contain the number of frames in its MOTION section"
                .into(),
        );
        return Ok(());
    };
    if frame_count == 0 {
        return Ok(());
    }
    let last = if use_fps_scale {
        let render = scene.ptr("render")?;
        let scene_fps = render.num("fps")? as f64 / render.num("fps_base")? as f64;
        let scaled = (frame_count as f64 * frame_time * scene_fps).ceil();
        frame_start as i64 + scaled as i64
    } else {
        frame_start as i64 + frame_count
    };
    let last = last - 1;
    if (scene.int("frame_end")? as i64) < last {
        scene.write("frame_end", Arg::Num(last as f64))?;
    }
    Ok(())
}

/// import_anim.bvh: parse a file and build the armature (or empties) plus its action.
pub(crate) fn load(engine: &BlenderEngine, options: &Value) -> Result<Value, String> {
    check_keys(
        options,
        &[
            "filepath",
            "target",
            "global_scale",
            "frame_start",
            "use_fps_scale",
            "update_scene_fps",
            "update_scene_duration",
            "use_cyclic",
            "rotate_mode",
            "axis_forward",
            "axis_up",
        ],
    )?;
    let filepath = opt_string(options, "filepath", "")?;
    if filepath.trim().is_empty() {
        return Err("filepath is required".into());
    }
    let target = enum_value(options, "target", "ARMATURE", TARGETS)?;
    let global_scale = opt_float(options, "global_scale", 1.0)?;
    let global_scale = global_scale.clamp(9.999999747378752e-05, 1_000_000.0);
    let frame_start = opt_int(options, "frame_start", 1)?;
    let mut use_fps_scale = opt_bool(options, "use_fps_scale", false)?;
    let update_fps = opt_bool(options, "update_scene_fps", false)?;
    let update_duration = opt_bool(options, "update_scene_duration", false)?;
    let _use_cyclic = opt_bool(options, "use_cyclic", false)?;
    let rotate_mode = enum_value(options, "rotate_mode", "NATIVE", IMPORT_ROTATE_MODES)?;
    let axis_forward = enum_value(options, "axis_forward", "-Z", AXES)?;
    let axis_up = enum_value(options, "axis_up", "Y", AXES)?;
    let global_matrix = axis_conversion(&axis_forward, &axis_up)?;

    let _handles = Handles::acquire()?;
    let ctx = R::context()?;
    let scene = ctx.ptr("scene")?;
    let frame_orig = scene.int("frame_current")?;

    let path = Path::new(&filepath);
    let Bvh {
        nodes,
        frame_time,
        frame_count,
    } = read_bvh(path, global_scale)?;
    let mut warnings = Vec::new();
    let mut frame_time = frame_time;
    if frame_time.is_none() {
        warnings.push(
            "The BVH file does not contain frame duration in its MOTION section, assuming the BVH and Blender scene have the same frame rate"
                .into(),
        );
        let render = scene.ptr("render")?;
        frame_time = Some(render.num("fps_base")? as f64 / render.num("fps")? as f64);
        use_fps_scale = false;
    }
    let frame_time = frame_time.unwrap_or(0.0);
    if update_fps {
        update_scene_fps(scene, frame_time, &mut warnings)?;
        use_fps_scale = false;
    }
    if update_duration {
        update_scene_duration(
            scene,
            frame_count,
            frame_time,
            frame_start,
            use_fps_scale,
            &mut warnings,
        )?;
    }

    let bvh_name = display_name_from_filepath(&filepath);

    // Remember existing data blocks so a failure part way through unwinds.
    let data = R::data()?;
    let layer = ctx.ptr("view_layer")?.ptr("objects")?;
    let active = layer.opt("active")?;
    let selected = layer
        .items()?
        .into_iter()
        .filter(|ob| ob.call_bool("select_get").unwrap_or(false))
        .collect::<Vec<_>>();
    let mut existing = Vec::new();
    for kind in ["objects", "armatures", "actions"] {
        let collection = data.ptr(kind)?;
        let before = collection
            .items()?
            .into_iter()
            .map(|item| item.0.to_bits())
            .collect::<std::collections::HashSet<_>>();
        existing.push((collection, before));
    }

    let result = (|| -> Result<Value, String> {
        let objects: Vec<String> = if target == "ARMATURE" {
            let arm_ob = to_armature(
                engine,
                &bvh_name,
                &nodes,
                frame_time,
                &rotate_mode,
                frame_start,
                global_matrix,
                use_fps_scale,
            )?;
            vec![arm_ob.string("name")?]
        } else if target == "OBJECT" {
            let objects = to_objects(&nodes, frame_start)?;
            let mut names = Vec::with_capacity(objects.len());
            for ob in objects {
                names.push(ob.string("name")?);
            }
            names
        } else {
            return Err(format!(
                "Invalid target {target:?} (must be 'ARMATURE' or 'OBJECT')"
            ));
        };
        Ok(json!({
            "path": filepath,
            "target": target,
            "objects": objects,
            "joints": nodes.len(),
            "frames": frame_count.unwrap_or(0),
            "frame_time": frame_time,
            "warnings": warnings,
        }))
    })();

    // stock restores the frame with frame_set(frame), which resets the subframe to 0.
    scene.frame_set(frame_orig, 0.0)?;
    if result.is_err() {
        for (collection, before) in existing {
            for item in collection.items()? {
                if !before.contains(&item.0.to_bits()) {
                    collection.exec("remove", &[Arg::Ptr(item), Arg::Bool(true)])?;
                }
            }
        }
        layer.set_ptr("active", active)?;
        for ob in selected {
            ob.exec("select_set", &[Arg::Bool(true)])?;
        }
    }
    engine.depsgraph_update().map_err(|e| e.message)?;
    result
}
