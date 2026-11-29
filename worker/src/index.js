const MAX_URL_LENGTH = 16 * 1024;
const MAX_REQUEST_BYTES = 16 * 1024;
const MAX_REDIRECTS = 5;
const DEFAULT_MAX_BYTES = 100 * 1024 * 1024;
const encoder = new TextEncoder();

function errorResponse(status, message) {
  return new Response(JSON.stringify({ error: message }), {
    status,
    headers: {
      "content-type": "application/json; charset=utf-8",
      "cache-control": "no-store",
      "x-content-type-options": "nosniff",
    },
  });
}

function isPrivateIpv4(host) {
  const parts = host.split(".").map(Number);
  if (parts.length !== 4 || parts.some((part) => !Number.isInteger(part) || part < 0 || part > 255)) {
    return false;
  }
  const [a, b] = parts;
  return (
    a === 0 ||
    a === 10 ||
    a === 127 ||
    a >= 224 ||
    (a === 100 && b >= 64 && b <= 127) ||
    (a === 169 && b === 254) ||
    (a === 172 && b >= 16 && b <= 31) ||
    (a === 192 && b === 0) ||
    (a === 192 && b === 168) ||
    (a === 198 && (b === 18 || b === 19)) ||
    (a === 198 && b === 51) ||
    (a === 203 && b === 0)
  );
}

function isPrivateIpv6(host) {
  const value = host.toLowerCase();
  if (value === "::" || value === "::1") return true;
  if (value.startsWith("::ffff:")) return true;
  if (value.startsWith("::")) return true;
  const first = value.split(":")[0];
  if (!first) return false;
  const segment = Number.parseInt(first, 16);
  if (!Number.isFinite(segment)) return false;
  return (
    segment === 0x2002 || // 6to4
    (segment === 0x2001 && value.startsWith("2001:0:")) || // Teredo
    (segment & 0xfe00) === 0xfc00 ||
    (segment & 0xffc0) === 0xfe80 ||
    (segment & 0xff00) === 0xff00 ||
    value.startsWith("2001:db8:")
  );
}

function isBlockedHostname(host) {
  const value = host.toLowerCase().replace(/\.$/, "");
  return (
    value === "localhost" ||
    value.endsWith(".localhost") ||
    value.endsWith(".local") ||
    value.endsWith(".internal") ||
    value.endsWith(".home") ||
    value.endsWith(".lan") ||
    isPrivateIpv4(value) ||
    isPrivateIpv6(value.replace(/^\[|\]$/g, ""))
  );
}

export function parseTarget(raw) {
  if (typeof raw !== "string" || raw.length === 0 || raw.length > MAX_URL_LENGTH) {
    throw new Error("invalid target URL");
  }
  const url = new URL(raw);
  if (url.protocol !== "http:" && url.protocol !== "https:") {
    throw new Error("unsupported URL scheme");
  }
  if (url.username || url.password) {
    throw new Error("URL credentials are not allowed");
  }
  const defaultPort = url.protocol === "https:" ? "443" : "80";
  if (url.port && url.port !== defaultPort) {
    throw new Error("unsupported URL port");
  }
  if (!url.hostname || isBlockedHostname(url.hostname)) {
    throw new Error("target host is not public");
  }
  return url;
}

async function digest(value) {
  return new Uint8Array(await crypto.subtle.digest("SHA-256", encoder.encode(value)));
}

async function constantTimeEqual(left, right) {
  const [a, b] = await Promise.all([digest(left), digest(right)]);
  let difference = a.length ^ b.length;
  for (let index = 0; index < a.length; index += 1) {
    difference |= a[index] ^ b[index];
  }
  return difference === 0;
}

async function authorized(request, env) {
  const expected = typeof env.PROXY_TOKEN === "string" ? env.PROXY_TOKEN.trim() : env.PROXY_TOKEN;
  if (typeof expected !== "string" || expected.length < 32) return false;
  const supplied = request.headers.get("authorization");
  if (!supplied) return false;
  return constantTimeEqual(supplied, `Bearer ${expected}`);
}

async function readTextLimited(body, limit) {
  const reader = body.getReader();
  const decoder = new TextDecoder();
  let size = 0;
  let text = "";
  try {
    while (true) {
      const { done, value } = await reader.read();
      if (done) break;
      size += value.byteLength;
      if (size > limit) throw new Error("request body too large");
      text += decoder.decode(value, { stream: true });
    }
    text += decoder.decode();
    return text;
  } finally {
    await reader.cancel().catch(() => {});
  }
}

export function limitBody(body, maximum) {
  if (!body) return null;
  let size = 0;
  return body.pipeThrough(
    new TransformStream({
      transform(chunk, controller) {
        size += chunk.byteLength;
        if (size > maximum) {
          controller.error(new Error("response body too large"));
          return;
        }
        controller.enqueue(chunk);
      },
    }),
  );
}

function safeResponseHeaders(response) {
  const headers = new Headers();
  const contentType = response.headers.get("content-type");
  if (contentType) headers.set("content-type", contentType);
  headers.set("cache-control", "no-store");
  headers.set("x-content-type-options", "nosniff");
  return headers;
}

export async function fetchTarget(rawTarget, maximum) {
  let current = parseTarget(rawTarget);
  for (let hop = 0; hop <= MAX_REDIRECTS; hop += 1) {
    const response = await fetch(current.toString(), {
      redirect: "manual",
      headers: {
        accept: "*/*",
        "accept-encoding": "identity",
        "user-agent": "scprp-upload-fetch/1.0",
      },
    });
    if ([301, 302, 303, 307, 308].includes(response.status)) {
      const location = response.headers.get("location");
      if (!location) return errorResponse(502, "upstream redirect had no location");
      let next;
      try {
        next = parseTarget(new URL(location, current).toString());
      } catch {
        return errorResponse(400, "upstream redirect target is not allowed");
      }
      if (current.protocol === "https:" && next.protocol !== "https:") {
        return errorResponse(400, "HTTPS downgrade redirects are not allowed");
      }
      if (response.body) {
        await response.body.cancel().catch(() => {});
      }
      if (hop === MAX_REDIRECTS) {
        return errorResponse(502, "too many upstream redirects");
      }
      current = next;
      continue;
    }
    return new Response(limitBody(response.body, maximum), {
      status: response.status,
      statusText: response.statusText,
      headers: safeResponseHeaders(response),
    });
  }
  return errorResponse(502, "too many upstream redirects");
}

export default {
  async fetch(request, env) {
    const url = new URL(request.url);
    if (request.method === "GET" && url.pathname === "/healthz") {
      return new Response("ok", {
        headers: { "cache-control": "no-store", "x-content-type-options": "nosniff" },
      });
    }
    if (request.method !== "POST" || url.pathname !== "/fetch") {
      return errorResponse(404, "not found");
    }
    if (!(await authorized(request, env))) {
      return errorResponse(401, "unauthorized");
    }
    if (request.body === null) return errorResponse(400, "missing JSON body");
    let payload;
    try {
      payload = JSON.parse(await readTextLimited(request.body, MAX_REQUEST_BYTES));
    } catch {
      return errorResponse(400, "invalid JSON body");
    }
    let target;
    try {
      target = parseTarget(payload?.url);
    } catch {
      return errorResponse(400, "invalid target URL");
    }
    const configuredMaximum = Number.parseInt(env.MAX_BYTES || "", 10);
    const maximum =
      Number.isSafeInteger(configuredMaximum) && configuredMaximum > 0
        ? configuredMaximum
        : DEFAULT_MAX_BYTES;
    try {
      return await fetchTarget(target.toString(), maximum);
    } catch {
      return errorResponse(502, "upstream fetch failed");
    }
  },
};
