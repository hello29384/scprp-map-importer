# Upload fetch proxy

A private Cloudflare Worker that fetches user-supplied `/upload-url` targets so
the bot's VPS IP is not disclosed to arbitrary link hosts, redirects or URL
loggers. The Worker does not execute JavaScript, render pages, follow redirects
automatically or log target URLs.

## Protocol

`POST /fetch`

```json
{ "url": "https://example.com/map.rbxl" }
```

Required header:

```text
Authorization: Bearer <UPLOAD_PROXY_TOKEN>
```

The response is the upstream status and a streamed body. Only `content-type` is
forwarded; cookies, encoding/length headers, Cloudflare headers and tracking
headers are stripped. The Worker validates every redirect hop, allows at most
five redirects, rejects HTTPS-to-HTTP downgrades and caps streamed responses at
`MAX_BYTES` (default 100 MiB). Keep `MAX_BYTES` at or above the bot's
`UPLOAD_MAX_MB`; otherwise the Worker will abort downloads before the bot's own
cap.

`GET /healthz` returns `ok` without authentication.

## Deploy

From the repository root:

```bash
npx wrangler deploy --config worker/wrangler.toml
npx wrangler secret put PROXY_TOKEN --config worker/wrangler.toml
```

Use a random token of at least 32 characters, for example:

```bash
python3 -c 'import secrets; print(secrets.token_urlsafe(32))'
```

Set the same value in the bot's environment:

```dotenv
UPLOAD_PROXY_URL=https://<worker-name>.<your-subdomain>.workers.dev/fetch
UPLOAD_PROXY_TOKEN=<same-random-token>
```

Restart the bot after changing either value. The Rust client fails closed when
the proxy is configured: it never falls back to a direct request from the VPS.

Optional Cloudflare Access can be added in front of the Worker as defense in
depth. If you use Access service tokens, send its two client headers through a
small Rust adaptation; the included Worker protocol currently uses its own
bearer secret.

## Security notes

- Keep the endpoint private. A leaked bearer token allows someone to use your
  Worker as a fetch proxy until you rotate it.
- Cloudflare sees the target URL and the VPS IP calling the Worker. The target
  sees Cloudflare's shared egress IP instead.
- The Worker checks URL literals and hostnames, but Workers cannot resolve and
  inspect the final DNS answer. A public-looking hostname that resolves to a
  private address cannot be filtered here; the bot's direct mode can.
- The bearer token is the only gate unless you add Cloudflare Access, WAF rules
  or a rate-limiting binding. A leaked token allows proxy abuse until rotation;
  add Access or a rate limit for extra protection.
- Some file hosts throttle or block Cloudflare egress IPs. Test Google Drive,
  Dropbox and any other hosts you rely on before switching production.
- The proxy prevents direct IP disclosure; it does not prevent timing
  correlation between a Discord command and an upstream request.
- Do not add request logging, Tail logs or analytics that capture target URLs.

## Tests

```bash
node --test worker/test/index.test.js
```
