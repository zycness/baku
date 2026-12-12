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
   the command: ba mcp --session main
4. Check it: ba --session setup session.ping,
   then ba --session setup session.shutdown
5. Learn it from the tool: ba guide, ba --help, ba describe <command>.
```
