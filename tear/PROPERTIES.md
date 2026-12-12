# Baku properties under tear

What the tear suite holds Baku to. Every property has an id; a test names the ids it
covers in its doc comment, and a failure's identity (`assert:<name>`) starts with the id
(`assert:M-SNAP-1@objects.Cube.location`, `P-FR-3` in a PBT panic) so a report maps straight
back here.

Two layers (tear's PRINCIPLES.md):

- **P-\***: native properties (`tear-pbt` under `cargo test` in `tear/`) over pure code: parsers,
  codecs, the validator, diff algebra, imaging, config, the job queue, naming. No shadow model of
  a stateful system. Fast: the whole set runs in seconds at 100 cases each
  (`PBT_PROFILE=nightly` for 1000).
- **M-\***: model-based tests (`tear-host`, `tear/run.sh`) that open **real** `ba-daemon`
  processes with in-process Blender per trial and drive them through seeded, shrinkable action
  sequences over the real front doors (socket protocol, `ba` CLI, `ba mcp`). State is a small
  reference model of what was done; Blender itself (through `script.run` reading `bpy.data`)
  is a second, independent oracle next to `scene.inspect` / `snapshot.diff`.

## Platforms

The suite runs on Linux, macOS and Windows. Windows uses native AF_UNIX sockets (the endpoint is a
socket file there too) and `TerminateProcess` where Unix sends signals. What the platform cannot
express is not run, never silently weakened: M-LIFE-7 (removing the socket file under a live
daemon) and M-LIFE-6's whole-runtime-folder removal are Unix-only, because Windows keeps a bound
AF_UNIX socket file open; the GPU-device observation (`ba-test-support::gpu_devices_open`) reports
an error on Windows instead of an empty list, so GPU-leak properties run on Linux and macOS.

## P: native properties

### P-FR framing (`ba-protocol::framing`, messages)
- **P-FR-1** `read_frame(encode_frame(v)) == Some(v)` for any JSON value under the limit
  (nested, unicode, escapes, numbers that round-trip).
- **P-FR-2** N concatenated frames read back as the N values in order, then `None` (clean EOF).
- **P-FR-3** A stream cut inside a frame is an error (`UnexpectedEof`), never `Some(_)`, never a
  panic; a cut exactly between frames is a clean `None`.
- **P-FR-4** A length prefix above the limit is rejected before the body is read or allocated;
  a body of exactly the limit is accepted, limit+1 rejected, on read and on write.
- **P-FR-5** Garbage bodies (non-UTF-8, non-JSON, wrong shape for `T`) give `InvalidData`,
  never a panic.
- **P-FR-6** `Request`, `Response` (ok and err), `ProgressEvent`, `ErrorBody` serde round-trip;
  every `ErrorCode` string form round-trips and has a non-empty `fix_hint`.

### P-SHM mesh codec (`ba-protocol::shm`)
- **P-SHM-1** Every mesh that passes `validate()` round-trips write→read bit-exactly, and the file
  is exactly `encoded_len()` bytes.
- **P-SHM-2** `validate()` accepts exactly what the reference rules accept (verts a multiple of 3,
  face sizes ≥ 3 summing to the index count, indices in range); the writer refuses the rest.
- **P-SHM-3** Any truncation, extension or byte flip of an encoded file reads back as an error or
  as a mesh that itself passes `validate()`; never a panic, never an allocation driven by an
  unchecked header count.

### P-SPEC validator and registry (`ba-spec`)
- **P-SPEC-1** Every registered command's documented examples validate against its own schema.
- **P-SPEC-2** Params generated from each registered command's schema are accepted.
- **P-SPEC-3** One mutation of valid params (drop a required key, wrong JSON type, value outside an
  enum, number outside min/max, string outside length/pattern, array outside item bounds, unknown
  key where `additionalProperties: false`) is rejected, with an error naming the mutated path.
- **P-SPEC-4** `validate_params` never panics on arbitrary JSON against any registered schema.
- **P-SPEC-5** Registry: names unique and dot-namespaced; `get`/`find_command` agree with `all`;
  MCP names unique, valid and mapping back; `by_category` partitions `all`; `search(name)` finds
  the command.

### P-CLI argument parsing (`ba-cli`)
- **P-CLI-1** Global flags give the same parse at any position in argv.
- **P-CLI-2** The same params as `--json`, `--params`, `@file`, stdin and typed `--flag value`
  pairs produce the same request params. Mixing them merges: the whole-object source is the base,
  typed flags override it per key, other keys are kept (never the source beating a flag, never a
  dropped key).
- **P-CLI-3** Typed flag coercion agrees with a reference coercer derived from each command's
  schema (integers, numbers, booleans, enums, arrays, objects).
- **P-CLI-4** Bad input (unknown flag, missing value, bad JSON, wrong type, out of range) is a
  structured error with code, exit status and a fix hint saying what was wrong and how to fix it
  (the flag, the expected type/enum/range); parsing never panics on arbitrary argv.

### P-DIFF snapshot diff algebra (`ba-commands::diff`)
- **P-DIFF-1** `diff(a, a)` reports nothing added, removed or modified.
- **P-DIFF-2** `diff(a, b)` is the inverse of `diff(b, a)`: added↔removed, before↔after.
- **P-DIFF-3** A change to any single field kind (transform, type, parent, modifiers, constraints,
  custom props, drivers, fcurves/keys, materials, scene fields) is reported at exactly that object
  and field and nowhere else.
- **P-DIFF-4** The diff does not depend on object or key order; `summary` counts agree with the
  lists.

### P-IMG imaging (`ba-imaging`)
- **P-IMG-1** Contact sheet: `auto_cols` and sheet dimensions follow the documented formula, every
  tile lands in its cell (solid tiles probed by pixel), labels stay inside their tile, the pixel
  guard rejects oversized sheets with an error.
- **P-IMG-2** `model_image_size`: longest side `min(MODEL_IMAGE_MAX_EDGE, longest)`, sides ≥ 1,
  aspect kept to one pixel, never upscaled.
- **P-IMG-3** Stats: values in their documented ranges, exact for solid images, `is_blank` agrees
  with its documented rule.

### P-CFG config (`ba-protocol::config`)
- **P-CFG-1** `save_to` then `load_file` round-trips every config.
- **P-CFG-2** Env override > file > default for every key in `ENV_OVERRIDES`; an invalid env value
  is an error naming the variable; deprecated `BA_*` aliases lose to `BAKU_*`.

### P-JOB job queue (`ba-daemon::JobQueue`)
- **P-JOB-1** `take_next` order is submission order (FIFO) for any
  interleaving of submits and takes.
- **P-JOB-2** Cancel: a queued job becomes terminal `cancelled` and is never taken; a running job
  gets its cancel flag; cancelling a terminal job succeeds and leaves it untouched
  (`cancelled: false`, as the job.cancel spec says); an unknown id is a structured `NOT_FOUND`.
- **P-JOB-3** States move only along queued→running→{done, failed, cancelled} and
  queued→cancelled; terminal states are sticky; `pending()`/`running()` agree with the records.
- **P-JOB-4** Retention keeps at most the cap of finished jobs, oldest finished dropped first,
  never an active job.

### P-SUP supervisor naming (`ba-supervisor`)
- **P-SUP-1** `validate_session_id` accepts exactly the reference grammar.
- **P-SUP-2** `socket_path_for` is deterministic, distinct for distinct (root, session), uses
  `<root>/s/<hash>.sock` when `<root>/sockets/<id>.sock` is too long, and is at most
  `MAX_SOCKET_PATH_BYTES` whenever that short name fits.
- **P-SUP-3** Record, log and lock paths stay inside the runtime root and differ per session; pool
  worker session ids are distinct valid ids.

### P-MCP MCP surface (`ba-mcp`)
- **P-MCP-1** Tools ↔ commands is a bijection (dots → underscores) plus the server-answered
  `ba_describe`, every name valid.
- **P-MCP-2** The stdio transport never panics on arbitrary lines and answers malformed input with the
  right JSON-RPC error code; a stateless direct request without its metadata is refused before
  dispatch.
- **P-MCP-3** Stateless (`2026-07-28`) metadata is checked per request before any tool runs:
  `server/discover` and every direct request after era selection need `_meta` with a
  protocolVersion string and a clientCapabilities object (missing/malformed → `-32602`,
  unsupported → `-32022`; a bare `ping` before `initialize` remains a legal legacy probe); modern
  successes carry `resultType:"complete"` (discover/list also `ttlMs:0`/`cacheScope:"private"`);
  a valid legacy `initialize` still negotiates without metadata, keeps metadata-free calls, and
  a malformed modern request never changes the era.

## M: model-based tests of the real system

Every M test opens fresh daemons per trial in the trial's own runtime directory and, after
**every** step, checks:

- **M-ALL-1** The daemon still answers `session.ping`: no command, valid or not, kills it.
- **M-ALL-2** Every error is structured: a known `ErrorCode`, a non-empty message and fix hint;
  invalid params give `VALIDATION_ERROR` naming the path; nothing is `INTERNAL_ERROR`.
- **M-ALL-3** At trial end nothing leaks: no session's life lock is held (no daemon runs) and
  no life lock file, socket, record, supervisor lock or scratch file of the trial survives close.

| Test id | GPU | Properties |
|---|---|---|
| `snapshots` | no | **M-SNAP-1** restoring any snapshot gives exactly the saved state (model, bpy probe, and `snapshot.diff` against it empty). **M-SNAP-2** `snapshot.diff` live-vs-snapshot equals the model's diff. **M-SNAP-3** undo (`steps`) walks parents exactly as the model's history. **M-SNAP-4** (not covered: the snapshot branch commands and `snapshot.list` were removed with the command cut). **M-SNAP-5** session.save → session.open round-trips the state as Blender's save does: data-blocks nothing uses are not written. |
| `authoring` | no | **M-AUTH-1** after every op, `scene.inspect` agrees with the model (objects, types, transforms, parents, collections, visibility, materials, modifiers, constraints, custom props, drivers, keyframes). **M-AUTH-2** an independent `bpy.data` probe through `script.run` agrees with the model. **M-AUTH-3** a program the model knows Blender refuses fails with the documented code and leaves the scene unchanged (rolled back). Ops, as `script.run` programs (bpy): object create/transform/look-at/apply-transform/rename/parent/hide/custom props/collection/delete/duplicate/join, mesh from_pydata, materials and slots, material node trees, modifier add/set/remove/apply, constraint add/set/remove, rig controls/drivers, keyframes/F-modifiers; session reset/save/open. |
| `render` | no (Cycles CPU, tiny) | **M-REN-1** a warm render after any op sequence equals a cold render of the same saved state in a fresh daemon (the stale-render class). **M-REN-2** `render.frame` with a preview preset leaves render settings unchanged. **M-REN-3** contact-sheet tiles equal the frames rendered alone and the layout matches. **M-REN-4** stats are in range and `is_blank` holds exactly for empty frames. GPU-free that means Cycles CPU only: M-REN-1, M-REN-2 through render.frame's per-call overrides, M-REN-4 and M-REN-5 (stock Cycles CPU); the preview presets and contact sheets have no Cycles mode and a GPU-free daemon refuses Workbench/EEVEE, so M-REN-2 (preview, contact sheet) and M-REN-3 run in `render_gpu`. **M-REN-6** a GPU-free daemon refuses every GPU-only request (Workbench/EEVEE previews, frames and contact sheets, `session.ping {"init_gpu": true}`, render.frame `device: "GPU"`) with `INVALID_STATE` and the opt-in hint, leaves the scene and its render settings unchanged, and never has a GPU device open. |
| `render_gpu` | yes | M-REN-1..4 with workbench / eevee_fast / eevee_full, render.frame and render.sequence; EEVEE renders from different processes (M-REN-1, M-REN-5) are compared within `PixelTolerance::CROSS_PROCESS` (stock EEVEE isn't reproducible across processes), everything else exactly. **M-REN-5** our render equals stock Blender's (`~/opt/blender/blender -b`, the same 5.3.0) render of the same saved .blend with the same engine, samples and resolution, within a small stated tolerance, over generated scenes that vary material features: backface culling (inverted-hull outlines), blend/alpha modes, transparency, displacement, SSS, emission, and generated node trees. |
| `jobs` | no | **M-JOB-1** observed job states only move along valid transitions and end terminal; jobs start in submission order (FIFO); every new id is `job-<incarnation>-<sequence>` (one incarnation per daemon, increasing sequence, never a reused bare sequence); `@drain`: a synchronous scene command runs after every job queued before it (a sync read sees a queued job's write); `@control`: control-plane commands (`session.ping`, `job.*`, `config.get`, `session.shutdown`) answer while a job runs, never behind it. **M-JOB-2** cancelling queued/running jobs ends them `cancelled` and later jobs still run. **M-JOB-3** progress is monotone and complete for done jobs. **M-JOB-4** concurrent clients (concurrent steps) never corrupt state: the scene equals some serial order of their ops and every reply matches its request id. |
| `lifecycle` | no | **M-LIFE-1** after SIGKILL, the supervisor's restart restores the last snapshot. **M-LIFE-2** idle shutdown fires once no work is left (an idle connection and `ba daemon status` polling do not hold it, a job or an in-flight request does) and removes the socket. **M-LIFE-3** `session.shutdown` / `ba daemon stop --session` remove the session's snapshots, socket and record. **M-LIFE-4** auto-start after a stop gives a fresh working session. **M-LIFE-5** after every step a daemon of the session runs exactly when the model says it is up, and running means its life lock is held. **M-LIFE-6** nothing is replaced or deleted under a held lock (the known daemon still holds it, its last snapshot is there); a daemon whose lock file was removed exits deleting nothing and the next command recovers; after its runtime folder (snapshots included) was removed, the next command starts fresh. **M-LIFE-7** a socket file removed under a live daemon is bound again by that daemon. Plants: `life5-forget-live`, `life6-clean-held`. |
| `frontdoors` | no | **M-FD-1** the same command through the socket, the `ba` CLI and `ba mcp` gives the same result (modulo timing) or the same error code. **M-FD-2** CLI exit status and MCP `isError` agree with the error code. **M-FD-3** CLI and MCP leave the session in the same state the socket path would. |
| `pooled` | no | **M-POOL-1** a modern pooled stdio server replays a keyed reset after a lost reply or a new MCP process without rerunning the reset or starting a second worker for it; a keyed reset still in flight on one process when a second process replays its key answers that reset's session and leaves the worker PIDs alone; a named reset reuses its one worker; an anonymous unkeyed reset is a new pending document (no worker); the same key with different arguments is `INVALID_STATE` and changes nothing; every reply wait has a deadline, so a silent server fails its step instead of stalling the trial; Finish leaves no session, life lock, socket or record. |
| `script` | no | **M-SCR-1** RNA handle validity across creation, removal and address reuse (`session_uid`). **M-SCR-2** `fs.*`/`import`/Python-operator confinement. **M-SCR-3** `atomic: true` rollback restores exact pre-run scene and `filepath`/`dirty` across `ba.*` (asset.load), RNA, ID properties, `bpy.ops.*` and `session.open`. **M-SCR-4** retired: `ba.step` was removed (3253140). **M-SCR-5** Collection member vs item name precedence, non-integer keys, read-only prototype members and `D`/`C` shadowing. **M-SCR-6** Compact results match `detail: true` on every kept field, drop only unset/default fields unless `more` says so, and `more` follow-ups return the exact detail call (scene.inspect). |

## Not covered (and why)

Filled in as the suite lands; see the list at the end of this file.

- Each `render.sequence` frame is compared with a cold `render.frame` in B (M-REN-1). EEVEE runs through `render.frame` (scene settings, i.e. eevee_full fidelity) and `render.frame` preview presets / contact sheets (all three preview modes).