# Known limitations

These are engine/sandbox limits, not just missing features.

## SCP:RP addon sandbox

- **Run Once is capped at 10 seconds.** SCP:RP halts one-shot executions
  (`MAX EXECUTION TIME: 10s`, sometimes shown as `Timeout >= 1?: false`). In
  the Server Addons panel use **ADD ADDON** (persistent), not **RUN ONCE**; the
  loader must stay loaded to stream the map pages.
- **Chat commands are not part of the documented API.** The loader registers
  `:addoncommands` buttons (`Map: load/resume`, `Map: status`, ...). The
  `!map...` chat commands only work on hosts that provide the undocumented
  `chatted` event. Whether a real host displays all ten registrations is
  unverified — it may keep only one or overwrite earlier ones; the combined
  load/resume button and its typed actions remain the fallback.
- **No Terrain editing.** `Terrain:FillBlock` and `WriteVoxels` fail. Terrain is
  rebuilt as mesh Parts + invisible collider Parts.
- **No arbitrary MeshParts.** Addons cannot set `MeshPart.MeshId`; mesh-less
  parts become boxes and setting `MeshId` before `f()` fails. We use
  `SpecialMesh` with uploaded `FileMesh` assets, or clone an F3X-made template.
- **No real PBR/custom materials.** MaterialVariants cannot be created;
  normal/roughness/metalness maps are lost. Colour textures and tints are the
  practical approximation.
- **No imported scripts/behaviour.** Doors, seats, buttons and other scripts
  are not reproduced; map geometry is static.
- **Text is startup-only.** SurfaceGui labels set during `!mapload` can show
  “Label”. Generated addons leave sign text out by default (the sign GUIs load
  with hidden labels); baking it in requires opting out of that default when
  the addon is generated (`signs:True` on Discord commands, `signs=1` on the
  node API; legacy `no-signs:True` / `remove_text=1` still win). Baked text is
  set at startup, and a no-text addon cannot recreate the labels later in the
  same session.
- **Addon constraints:** Lua 5.1-style compiler, paste-size limit, no
  `Parent = nil`, no AssetService, limited error output.
- **Unverified until probed in game:** BillboardGuis, particles/beams/trails,
  sounds, POST requests, Sky/Atmosphere and some properties.

## Importer limitations

- Legacy unions whose parts only exist in Roblox's old CSG storage cannot be
  rebuilt.
- Unsupported/newer CSG, mesh and Content encodings are skipped and counted in
  the upload notes.
- Decals on meshes are drawn on a SurfaceGui image by default instead of
  wrapping; this is new and needs in-game validation. `Texture` entries on
  meshes still wrap over the mesh by UVs.
- Painted terrain resolution is capped (1024 px, 0.25 stud/pixel).
- Rebuilt unions/carved geometry are approximations where the original shape
  can't be fetched or carved exactly.
- No sample maps are included; `verify`/audits need your own files.

## Deployment

- Roblox must reach the bot over public HTTPS.
- Newly uploaded Roblox assets may be invisible during moderation.
- Without a Roblox API key (bot environment or desktop stdin), unions stay boxes
  and terrain stays blocks. In the desktop app this is the **local** path only:
  a local conversion keeps unions as boxes
  (`crates/bot/src/union_assets.rs:161-165`) and terrain as blocks
  (`crates/bot/src/terrain_assets.rs:145-151`) unless you opt in to your own
  key. The **node** path does not have this limit, because the node's server
  holds the key and converts there (`crates/bot/src/config.rs:284-286`,
  `crates/bot/src/node_jobs.rs:697-705`); so node conversion can rebuild unions and upload
  terrain meshes without you supplying anything. The trade-off is stated plainly
  in [TRUST.md](../TRUST.md#does-it-upload-my-map): node fidelity comes at the
  cost of uploading the place file to the node.
- Uploaded Roblox assets publicly show their creator even with generic names and
  empty descriptions. Generated glTF metadata is also generic (`asset.version`
  of `2.0`, node/mesh name `Mesh`), but a dedicated automation group can still
  only reduce ownership linkage: bytes/geometry and asset IDs remain linkable.
- Roblox network/upload diagnostics intentionally retain only safe status or
  category information, not raw response bodies, operation error objects, or
  signed/full request URLs.
- The optional `/upload-url` Worker hides bot egress from link loggers but Cloudflare
  still sees the target URL and calling VPS IP, the Worker cannot inspect
  resolved DNS addresses, some hosts may block Cloudflare egress, and timing
  correlation remains possible. Direct mode still exposes the bot IP and is only
  used when no proxy is configured.
- Named tunnels require cloudflared 2025.4.0+ and keep connector tokens only in
  private OS temporary storage. Normal cleanup removes the directory after use;
  hard-crash leftovers are cleaned only when they belong to the current user
  and are older than one hour.
- Desktop **Save .lua** refuses destinations inside any Git worktree. Custom
  data folders can sit inside a worktree only with their private nested
  `.gitignore`, and cannot themselves be Git repository roots.
- Named-tunnel ingress is not yet verified: the current tunnel has no ingress
  configuration or assigned public hostname, and DuckDNS still points to the VPS.
  No live SCP:RP validation has been performed for the desktop workflow.
- The bot does not validate that a map looks correct in game; `/map-info`
  counts and the top-down preview are estimates only.
- **Deleting a map deletes its files from the node**, but not everything about
  it. `DELETE /v1/map/<id>` reaches `Storage::revoke`
  (`crates/bot/src/storage.rs:1238-1261`), which drops the indexes and then
  removes `maps/<id>/` — the uploaded place file, converted pages, meshes,
  palette images, preview and `meta.json`. Two things are kept on purpose: the
  shared, content-keyed Roblox asset caches (`unions/`, `terrain_assets/`) are
  not per-map data and may still be used by other maps, and audit lines keep a
  hashed subject and the endpoint — never the map id or its content — for up to
  7 days. See
  [TRUST.md](../TRUST.md#does-deleting-a-map-remove-it-from-the-node).
- **Sign-text rollout order: desktop first, then node.** The two components
  changed their default at the same time, and the ordering matters. With the
  checkbox unchecked, old desktop builds send *no* text query, and new nodes
  default to **no** text -- so an old desktop talking to a new node silently
  loses sign text. New desktops send `signs=1&remove_text=0`, which old nodes
  (whose default is *with* text, and which ignore the unknown `signs` flag)
  also honour. Upgrade every desktop client before upgrading the node.
  Checked still sends `remove_text=1` and strips text everywhere. API clients
  that relied on the old node's text-by-default behaviour (no query -> text)
  must now opt in explicitly with `signs=1`; otherwise they will get a no-text
  addon from a new node.
