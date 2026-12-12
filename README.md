<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/logo/baku-dark.svg">
    <img alt="Baku" src="assets/logo/baku-light.svg" width="440">
  </picture>
</p>

Agents write [Psychoscript](https://github.com/anomalyco/psychoscript). Blender does the rest.

No add-on, no arbitrary Python: agents get a confined language, exact rollback and snapshots in a headless Blender that stays warm.

Runs on Linux x86_64 and macOS on Apple silicon. For Windows x64, see the [source build](tools/windows.md).

## Install

```sh
curl -fsSL https://anoma.ly/release/baku/cli/stable/install | sh
```

## Set up your agent

Paste this to your agent:

```text
Set up Baku, a headless Blender for agents
(https://github.com/anomalyco/baku):
1. Install it:
   curl -fsSL https://anoma.ly/release/baku/cli/stable/install | sh
2. Add the skill: copy ~/.local/share/baku/current/skills/baku into your
   skills folder.
3. Connect it: use the ba CLI, or add the MCP server "baku" with
   the command: ba mcp --session film7-shot04
   Replace film7-shot04 with a unique name. Without --session or
   BAKU_SESSION, legacy clients share "default".
   For OpenCode, use this global mcp.servers.baku entry to share one
   process across folders, with independent Blender sessions:
   {"type":"local","command":["ba","mcp"],"cwd":"~","pool":true}
   Stateless MCP has no default session: create one with
   session_open({session:"film7-shot04",path}) or session_reset({}).
   A supplied name creates or replaces its scene. Omit it for a new id.
   An anonymous foreground reset expires after 10 minutes unused.
   Pass the id to Blender tools. Reconnect with session_list({}), never
   by reopening. Use absolute paths. Set a unique request_key on the
   original open/reset and reuse it on retries within 24 hours.
   For direct tools, --no-output-schema reduces catalog size; keep
   output schemas for code mode. schema_search and schema_describe
   take an optional session
   (any live one answers). ba session.list is the same local view from
   the CLI, for this runtime root. Save before a session ends, and
   close only your own with session_shutdown({session}).
4. Check it: ba --session setup session.ping,
   then ba --session setup session.shutdown
5. Learn it from the tool: ba guide, ba --help, ba describe <command>.
```

## Keeping scenes warm

One Blender process owns each resident scene. By default up to three GPU
workers can stay resident, independently of the render-slot limit. When a
slot is needed, Baku checkpoints a safe idle scene and exits that worker.
Use the same session id to continue. `ba session.list` shows parked scenes;
listing, closing and reading completed jobs do not wake them. Retained job
previews follow the checkpoint. If a manifest is corrupt, `session.list`
reports its name and reason under `quarantined` and leaves its files intact.

A scene parked on a GPU worker can resume with `--no-gpu` or a GPU-free
configuration. The waking reply flags this in `_recovery.warning`. Rendering
then uses the CPU where supported. A scene parked on a CPU worker stays
GPU-free, even if a later client auto-selects a GPU.

Host config file settings: `max_gpu_sessions` (3), `max_parked_bytes`
(4294967296), `parked_ttl_secs` (86400). Checkpoints live under
`<runtime>/sessions/logical/<id>/`. Waking a scene releases its checkpoint
space. Parking is temporary: on a new park, expired checkpoints (including
unsaved edits) are collected first. Before expiry, only replaceable copies
are evicted for space, oldest first. A quota refusal explains how to free
storage. An expired name reports why it was evicted. Explicitly open or
reset that name to start a new document. Save work to a `.blend` before leaving it idle.

A running job always keeps its worker. If all slots are busy, new workers
wait up to 120 seconds. Non-portable state (for example unsaved image
pixels or process-global settings) prevents an early eviction. At the idle
deadline a GPU worker parks an eligible scene, logs `parked on idle timeout`
and exits to release VRAM. The scene stays listed as `parked`. A worker
that cannot park shuts down and loses unsaved edits.
`idle_shutdown_secs: 0` disables this timer. GPU-free workers normally use
idle shutdown; `ba-daemon --residency` opts them into the same worker cap.
