# Notes for coding agents

This file is a fast orientation for an AI or human contributor. Read
[ARCHITECTURE.md](ARCHITECTURE.md) before changing the pipeline. Before
changing terrain, unions, lights or the addon, read
[docs/LIMITATIONS.md](docs/LIMITATIONS.md) for what is unverified there and
[CONTRIBUTING.md](CONTRIBUTING.md) for the audits those areas need
(`MAP=<file.rbxl> cargo test -p rbx-map --release map_ -- --ignored` for
terrain, `--test union_audit` for unions). The terrain/union/lights and addon
sections of [README.md](README.md) describe the current behaviour.

## Non-negotiables

- Generated in-game mesh geometry must use Parts with `SpecialMesh`, not
  `MeshPart` instances. Intermediary uploaded models may contain MeshParts
  solely to retrieve asset IDs.
- Never execute or evaluate scripts from an uploaded place; only allow-listed
  classes and properties are decoded.
- Keep `rbx-map` independent of the bot/network code.
- Do not promise in-game behaviour that has not been checked there.
- Do not commit secrets, `.env`, local data, addons or token files.
