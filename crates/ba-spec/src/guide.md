Baku (ba): reference

Model
  One warm Blender 5.3 per session. Every command has the
  same params, results and errors as CLI `ba render.frame --frame 12`, MCP tool render_frame
  (dots become _) and, inside script.run, `await ba.render.frame({frame: 12})`.
  Open a .blend once. Edit the live scene with
  bpy-identical JavaScript in script.run (D = bpy.data, C = bpy.context; no Python), save,
  render, look at the images. Never reopen a source .blend twice.
  A round is one script.run: edit, then `await ba.session.save({path})` and
  `await ba.render.frame({path, preset: 'scene', reference})` in the same program; MCP attaches
  each render (the result's previews), so no separate render_frame call. reference is the image
  to match, if any: judge the round by result.reference (shift_px, edge_distance_px per cell),
  not by eye, and return it from a round helper.
  Reusable helpers live in ESM .js modules under module_paths, applied to the open scene; no
  builder scripts that rebuild a scene. A helper the next programs need again (a projection, image
  loading): pass root and module_paths both as the work directory (fs writes only under
  root), fs.write('h.js', src) once, then import { f } from './h.js' instead of re-sending it; a
  rewritten file is read anew. A module imports what it uses (import bpy from 'bpy';
  import { Vector } from 'mathutils'; import data from './look.json' with { type: 'json' });
  programs also have D, C, bpy and the mathutils names as globals.
  script.run takes the program inline as code; path only for an existing file.
  After an update: save, shut down, then open the saved file with the new build.

Sessions
  Names are shared within a runtime root. Use a unique name like film7-shot04.
  GPU workers park safe scenes on idle; otherwise they shut down (default 10 minutes).
  Save first: temporary checkpoints expire. Close only your own sessions.

The loop
  open   session.open {path} | session.reset {width, height, fps}; references from before
         session.open are stale (RNA_REMOVED)
  read   scene.inspect (cameras with optics and matrix_world when parented, lights, world,
         view_settings; type_filter, name_prefix, limit, include_bounds narrow it);
         scene.object_inspect {name} for one object
  frame  camera.project {objects, occlusion: true}: pixel bboxes, coverage, cropping, what
         occludes and the camera's optics, no render (mirrors are not traced); camera.fit computes a framing.
         Matching a target's camera: camera.fit {points} places it from picked 2D-3D pairs, then
         camera.fit {reference: target, render} sharpens one already close; its rms_px says whether
         the solve converged, not whether the view matches.
         A point: world_to_camera_view(scene, cam, co) from 'bpy_extras.object_utils', as bpy.
         Aim: cam.rotation_euler = Vector(point).sub(cam.location).to_track_quat('-Z', 'Y').to_euler()
  edit   script.run; snapshot.save before a risky edit, snapshot.diff, snapshot.restore {name}
         or {steps: -1}
  save   session.save {path}
  look   render.contact_sheet {path}: labelled grid of the shots, cameras or sampled frames
         (cells.json says which; tile_width / tile_height; gutter = gap px);
         {images: ['target.png', 'round3.png']} tiles plain files side by side, labelled by name
  still  render.frame {path, preset: scene, reference?}, never downscaled; stats.mean_luma,
         stats.clipped_pct and reference's luma_mean are the numeric lighting check
  clip   render.sequence {out_dir, frame_start, frame_end, encode_mp4: "clip.mp4"} (a path)

Trusting edits
  A silent no-op fails at write time: RNA_LINKED (linked socket or data), RNA_DRIVEN, RNA_RANGE
  (clamped), RNA_VALUE (NaN, ±Inf), RNA_READ_ONLY, VALIDATION_ERROR (unknown param or override
  key). An unkeyed write to an animated property holds until the next frame change, as in bpy;
  the result's warnings name each one (keyframe_insert() keeps the value).
  Read on open, or when session.info's file {size, mtime} changed; after a successful edit look
  at images, don't re-read. A read-only run leaves the scene and the .blend untouched: return
  the data, never throw to probe.

Actions, slots, keys
  ob.animation_data_create(); ob.animation_data.action = D.actions.new('a');
  const fc = ob.animation_data.action.fcurve_ensure_for_datablock(ob, 'location', {index: 2});
  fc.keyframe_points.add(n); fc.keyframe_points.foreach_set('co', co); fc.update();
  (co: frame, value per key; update recalculates handles once, at the end)
  fcurve_ensure_for_datablock makes the action's slot and binds it. An action that already has
  slots binds none: set animation_data.action_slot = act.slots[0] (action_suitable_slots lists
  candidates); a slot's name is history, not a binding. 5.x actions have no act.fcurves:
  act.layers.get(0).strips.get(0).channelbag(act.slots.get(0)).fcurves.
  New keys are BEZIER (CONSTANT on booleans); written handles survive update only as FREE.
  Hide over time with hide_render or hide_viewport keys, not scale.
  Keys on C.scene.render.* reach a render only after C.scene.frame_set(N), as in stock:
  render.frame({frame}) alone and render.sequence use the value of the last evaluation.

Append from a library .blend
  D.libraries.load(LIB, {assets_only: true}) lists assets and .catalogs; with no 2nd arg it dumps
  every data-block; empty or flag-only selectors throw. Not bpy.ops.wm.append.
  const got = D.libraries.load(LIB, {collections: ['Hero']});
  C.scene.collection.children.link(got.collections[0]);   // nothing is instantiated for you
  {link: true, override: true} links and returns an editable override already in the scene;
  not_in_scene names what stayed in the file only.
  D.libraries.catalog(asset, 'cast/ada') sets a catalog; D.libraries.catalog(asset) reads it
  (null when unmarked).

Blender 5.3 itself
  sockets by name, never index; 5.x names: Subsurface Weight, Specular IOR Level, Emission
  Color, Emission Strength (default 0). A polymorphic node repeats names: set
  mix.data_type = 'RGBA', then mix.inputs.get('A') / .get('B') / outputs.get('Result').
  matrix_world is stale after location, rotation or scale writes until C.view_layer.update().
  EEVEE glass and water render black unless material.use_raytrace_refraction and
  C.scene.eevee.use_raytracing are both on.
  EEVEE bakes a keyed Value node or keyed unlinked input into the shader: a value that removes a
  node (Math Multiply/Divide by 0, Mix Shader factor 0 or 1, Switch) recompiles the shader.
  Drive per-frame values through an Attribute node (attribute_type 'VIEW_LAYER') reading a
  keyed FLOAT scene custom property (an INT one rounds the curve): create it non-integer, then
  key it: C.scene['pulse'] = 0.5; C.scene['pulse'] = 1; C.scene.keyframe_insert('["pulse"]').
  compositor Image Coordinates and Image Info give constant defaults unless their Image input
  is linked.
  drivers: expression ≤ 255 bytes, simple only; drivers.new is AVERAGE until
  driver.type = 'SCRIPTED'.
  ID props: JS 0.0 === 0 makes an IDP_INT; start a float control non-integer.
  Geometry Nodes inputs: mod.properties.inputs[sock.identifier].value; mod['Socket_2'] is gone.

bpy to JS (same spelling otherwise: coll['name'], coll[0], ob['prop'], bpy.ops.x.y(...))
  coll.get(name)    for keys that clash with collection methods (keys, get, find, new, length),
                    which win; a missing key is null. coll.items() gives [name, item]
  identity          same data, same JS object: ob === D.objects.get(ob.name); compare .name
                    across reloads
  temp_override     2nd arg {active_object | object, selected_objects}; for mode use
                    bpy.ops.object.mode_set
  no overloading    @ is matmul: m.matmul(n | v), q.matmul(r | v); * is mul, per component or
                    by a number: v.mul(u | s), q.mul(r | s); v.add(u), v.sub(u) take Vectors;
                    v.div(s), v.dot(u), v.cross(u); v * 2 throws, 'at ' + v is the repr
  len(v)            v.toArray().length (v.length is the magnitude, as bpy)
  mathutils         Vector([1,2,3]), Matrix(ob.matrix_world), Euler, Quaternion, Color, called
                    without new; matrix_world is a Matrix (m[r][c], .translation, .decompose(),
                    .inverted()); m[r][c] = x and .translation = v write through to ob, as bpy;
                    assign a Matrix or 16 floats; rotation_euler.order = 'ZYX' sets rotation_mode
  f(k=v)            f({k: v})
  several outputs   a JS array: const [hit, loc, norm, idx, ob, mat] = C.scene.ray_cast(...)
  ob.typo = v       refused near a property name; ob['typo'] = v sets an ID property, as bpy
  ob.keys()         custom-property names (Object.keys(ob) is empty); delete ob['k'] or ob.pop('k')
  ob['k'] = 2.0     a new property is INT; an existing FLOAT stays FLOAT; null stores None
  ctrl['k'] = v     tags the owner for drivers
  foreach_get/_set  typed or plain arrays: vertices, UVs, shape keys, Image.pixels, keyframe_points
  bulk.*            typed arrays: mesh_upload, vertex_groups, vertex_group_weights;
                    ba describe bulk.<name>

Errors, jobs, config
  An error is {code, message, fix_hint, retryable, params?, details?}; details.fix is the
  corrected call or the accepted values: apply it. Retry only if retryable. A script error is
  three lines: file:line:col, message, hint.
  background: true on any command but job.* returns a job_id (refused inside script.run);
  job.wait blocks, never sleep or poll. A job holds its session: work in another named one.
  Without a GPU Cycles runs on the CPU and EEVEE/Workbench are refused (session.info says why);
  renders queue for a GPU slot, first come first served, with no deadline (session.ping and
  job.status show gpu_queue). Only cancelling ends a wait or a command: job.cancel, the client
  disconnecting, or session.shutdown; a script.run cancelled that way is rolled back, and
  details.saved lists the files it saved, which keep its edits. ba and MCP wait as long as
  the daemon works on a command; a script's one limit is timeout_ms (ba script --timeout_ms N,
  after the command), default config default_timeout_ms (config.set it for the session); time
  waiting for a GPU is not counted.
  config.set takes each key as a param ({log_level: 'debug'}): this session only; persist: true
  writes the config file, which every running daemon reads.
  Use session.shutdown when done.

CLI
```js
// @input: js <<'END'
await ba.session.open({path: '/path/to/shot.blend'});
D.objects.get('Hero').location = [1, 0, 0];
await ba.session.save({path: '/path/to/shot.blend'});
return await ba.render.frame({path: '/path/to/r1.png', preset: 'scene'});

END
const run = await tools.shell({
  workdir: "linux:/path/to",
  command: "ba --session s1 script - <<'EOF'\n" + inputs.js + "\nEOF",
});
if (run.exitCode !== 0) throw new Error(run.output);
const out = JSON.parse(run.output);
for (const p of out.previews ?? []) {
  await tools.read({path: "linux:" + p});
}
return out;
```
  `script -` reads the program from stdin; out.previews holds the renders, model-sized. The
  heredoc's EOF stands alone on its line. Modules: ba --session s1 script - --module_paths ./helpers.
  Flags are snake_case as in the schema (--module_paths, --tile_width). After a ba update:
  session.save, then ba daemon restart --session <name>, and session.open the file again.
  Exit statuses: {exit_codes}
  ba mcp --no-output-schema drops result schemas from tools/list, halving it; keep them for
  code mode. Key signatures:
{signatures}
  Commands (34):
{commands}
  Config keys: {config_keys}
