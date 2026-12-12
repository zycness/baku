// The differential dump: scene settings, objects, armature bones, pose and actions, in the
// shape the stock Python reference produces (tools/bvh/dump.py's twin).
const scene = C.scene;
const out = {scene: {}, objects: [], armatures: [], actions: []};
out.scene = {
  fps: scene.render.fps,
  fps_base: scene.render.fps_base,
  frame_start: scene.frame_start,
  frame_end: scene.frame_end,
  frame_current: scene.frame_current,
};
const active = C.view_layer.objects.active;
const mat = (m) => m.toArray();
for (const ob of scene.objects) {
  const record = {
    name: ob.name,
    type: ob.type,
    parent: ob.parent ? ob.parent.name : null,
    location: ob.location.toArray(),
    rotation_mode: ob.rotation_mode,
    rotation_euler: ob.rotation_euler.toArray(),
    rotation_quaternion: ob.rotation_quaternion.toArray(),
    delta_location: ob.delta_location.toArray(),
    delta_rotation_euler: ob.delta_rotation_euler.toArray(),
    matrix_world: mat(ob.matrix_world),
    select: ob.select_get(),
    active: active !== null && active !== undefined && active.name === ob.name,
  };
  if (ob.type === "EMPTY") {
    record.empty_display_type = ob.empty_display_type;
    record.empty_display_size = ob.empty_display_size;
  }
  out.objects.push(record);
  if (ob.type === "ARMATURE") {
    const armature = {object: ob.name, bones: [], pose: []};
    for (const bone of ob.data.bones) {
      armature.bones.push({
        name: bone.name,
        parent: bone.parent ? bone.parent.name : null,
        head: bone.head.toArray(),
        tail: bone.tail.toArray(),
        head_local: bone.head_local.toArray(),
        tail_local: bone.tail_local.toArray(),
        use_connect: bone.use_connect,
        matrix_local: mat(bone.matrix_local),
      });
    }
    for (const pose_bone of ob.pose.bones) {
      armature.pose.push({
        name: pose_bone.name,
        rotation_mode: pose_bone.rotation_mode,
        rotation_euler: pose_bone.rotation_euler.toArray(),
        rotation_quaternion: pose_bone.rotation_quaternion.toArray(),
        location: pose_bone.location.toArray(),
      });
    }
    out.armatures.push(armature);
  }
}
for (const action of D.actions) {
  const record = {name: action.name, slots: [], curves: []};
  for (const slot of action.slots) {
    record.slots.push({id_type: slot.target_id_type, name: slot.identifier});
  }
  for (const layer of action.layers) {
    for (const strip of layer.strips) {
      for (const bag of strip.channelbags) {
        for (const curve of bag.fcurves) {
          const keys = [];
          const interpolation = [];
          for (const key of curve.keyframe_points) {
            keys.push([Number(key.co[0]), Number(key.co[1])]);
            interpolation.push(key.interpolation);
          }
          record.curves.push({
            data_path: curve.data_path,
            index: curve.array_index,
            group: curve.group ? curve.group.name : null,
            keys: keys,
            interpolation: interpolation,
          });
        }
      }
    }
  }
  out.actions.push(record);
}
return out;
