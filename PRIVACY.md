# Privacy and data map

This page describes exactly what the public SCP:RP node stores when you use
the desktop app. There is no database and no analytics — data lives in files
in the node operator's data directory, plus short-lived in-memory state.

## What is stored

| Data | Where | Why | Retention |
|---|---|---|---|
| Converted map data (pages, meshes, preview image, sign text) | `maps/<id>/` on the node | Serves the map to SCP:RP in game | Until you delete the map |
| Map metadata: id, name, coordinates, part counts, warnings, creation time, map token | `maps/<id>/meta.json` | Serves the manifest/batch API and authorises access | Until you delete the map |
| A random per-install ID, hashed | Identity counters on the node | Per-user quotas and abuse limits | Current day + 1 |
| A hashed IP linked to hashed install IDs | `node-identities.json` on the node | Stops users from rotating IDs to bypass quotas | Current day + 1 |
| A 24-hour session token | Only on your PC, in `node_sessions.json` | Authorises your requests | Expires automatically; deleted by you or on refresh |
| Job progress and the last 200 redacted log lines | In memory on the node | Shows live conversion progress | Job expires after 30 minutes |
| Uploaded place file | Temporary file on the node while converting | Input to the converter | Deleted when conversion ends |
| Audit lines: timestamp, hashed subject, endpoint, status, reason | Node journal | Abuse investigation | 7 days |
| Roblox asset cache (unions, terrain) | `unions/`, `terrain_assets/` on the node | Avoids re-uploading the same asset on later imports | Until the operator clears it |

## What is NOT stored

- No email, Discord account, real name, or Roblox username.
- No raw IP address in any log. Caddy runs at `ERROR` log level and the node
  logs only hashes.
- No Roblox API key, tunnel token, session token, or code on the node. The
  Roblox key is read from a private env file and never logged or returned.
- No browser tracking, analytics, device fingerprinting, or telemetry.
- No local filesystem path outside redacted, short-lived job logs.

## Where your place file goes

When you convert through the node, the place file you upload is sent to that
node's operator. It is used for that conversion and the temporary upload is
deleted as soon as the conversion ends (`crates/bot/src/node_jobs.rs:891-892`,
called from `:619`, `:628`, `:645` and `:741`), keeping only the converted map.
That converted map is deleted when you delete it in the app. Local conversion never uploads the place file to anyone — it runs on
your PC — though if you supply a Roblox API key it sends the map's referenced
assets (unions, terrain) to Roblox to upload them.


## Your data, your control

- **Delete a map:** open the **Maps** tab, select it, click **Delete map**. This
  removes the stored map files and its metadata from the node immediately.
- **Stop using the node:** in Settings → Nodes, switch to your own node or
  choose a local tunnel provider. Your install IDs and sessions are stored per
  node, so nothing is reused across nodes.
- **Local files:** settings, install IDs and session tokens live only in the
  app's private data directory on your PC. Deleting that folder removes all
  local state.

## Content warning

A map you upload — including the text on its signs — is stored on the node and
embedded in the addon script you share. Treat the addon script as a credential:
anyone who has it can read your map from the node. Only upload maps you are
allowed to publish, and do not include personal information in them.

## Operator

The node is run by a single community member using a dedicated Roblox alt.
The service is provided as-is, without warranty. See `PUBLIC.md` for limits and
acceptable use, and `PUBLISH-PRIVACY.md` for operator-side publishing hygiene.
