import assert from "node:assert/strict";
import test from "node:test";

import worker, { fetchTarget, parseTarget } from "../src/index.js";

const TOKEN = "x".repeat(32);

function proxyRequest(target, authorization = `Bearer ${TOKEN}`) {
  return new Request("https://proxy.example/fetch", {
    method: "POST",
    headers: {
      authorization,
      "content-type": "application/json",
    },
    body: JSON.stringify({ url: target }),
  });
}

test("health is public but fetch requires the bearer token", async (t) => {
  let calls = 0;
  t.mock.method(globalThis, "fetch", async () => {
    calls += 1;
    return new Response("unexpected");
  });
  const env = { PROXY_TOKEN: TOKEN };
  const health = await worker.fetch(
    new Request("https://proxy.example/healthz"),
    env,
  );
  assert.equal(health.status, 200);
  assert.equal(await health.text(), "ok");
  for (const authorization of [undefined, "Bearer wrong"]) {
    const headers = { "content-type": "application/json" };
    if (authorization) headers.authorization = authorization;
    const response = await worker.fetch(
      new Request("https://proxy.example/fetch", {
        method: "POST",
        headers,
        body: JSON.stringify({ url: "https://example.com/map.rbxl" }),
      }),
      env,
    );
    assert.equal(response.status, 401);
  }
  assert.equal(calls, 0);
});

test("target validation rejects schemes, credentials, ports and private hosts", () => {
  for (const value of [
    "file:///etc/passwd",
    "ftp://example.com/map.rbxl",
    "https://user:pass@example.com/map.rbxl",
    "https://example.com:8443/map.rbxl",
    "https://example.com:80/map.rbxl",
    "http://example.com:443/map.rbxl",
    "http://127.0.0.1/map.rbxl",
    "http://10.0.0.1/map.rbxl",
    "http://169.254.169.254/latest/meta-data",
    "http://[::1]/map.rbxl",
    "http://[fc00::1]/map.rbxl",
    "http://[fe80::1]/map.rbxl",
    "http://[::ffff:127.0.0.1]/map.rbxl",
    "http://[::7f00:1]/map.rbxl",
    "http://[2002:c0a8:0101::]/map.rbxl",
    "https://localhost/map.rbxl",
    "https://server.internal/map.rbxl",
  ]) {
    assert.throws(() => parseTarget(value), undefined, value);
  }
  assert.equal(
    parseTarget("https://example.com/map.rbxl?signature=ok").toString(),
    "https://example.com/map.rbxl?signature=ok",
  );
});

test("fetch streams only safe headers and never executes page content", async (t) => {
  const calls = [];
  t.mock.method(globalThis, "fetch", async (input, init) => {
    calls.push({ input: String(input), init });
    return new Response("<roblox version=\"4\"></roblox>", {
      status: 200,
      headers: {
        "content-type": "application/octet-stream",
        "content-length": "999",
        "content-encoding": "gzip",
        "set-cookie": "tracking=yes",
        "cf-ray": "internal",
      },
    });
  });
  const response = await fetchTarget("https://example.com/map.rbxl", 1024);
  assert.equal(response.status, 200);
  assert.equal(response.headers.get("content-type"), "application/octet-stream");
  assert.equal(response.headers.get("content-length"), null);
  assert.equal(response.headers.get("content-encoding"), null);
  assert.equal(response.headers.get("set-cookie"), null);
  assert.equal(response.headers.get("cf-ray"), null);
  assert.match(await response.text(), /<roblox/);
  assert.equal(calls.length, 1);
  assert.equal(calls[0].input, "https://example.com/map.rbxl");
  assert.equal(calls[0].init.redirect, "manual");
  assert.equal(calls[0].init.headers["accept-encoding"], "identity");
});

test("redirects are followed manually and validated at every hop", async (t) => {
  const calls = [];
  t.mock.method(globalThis, "fetch", async (input, init) => {
    calls.push({ input: String(input), init });
    if (calls.length === 1) {
      return new Response(null, {
        status: 302,
        headers: { location: "/download/map.rbxl" },
      });
    }
    return new Response("<roblox version=\"4\"></roblox>", {
      headers: { "content-type": "application/octet-stream" },
    });
  });
  const response = await fetchTarget("https://example.com/start", 1024);
  assert.equal(response.status, 200);
  assert.match(await response.text(), /<roblox/);
  assert.deepEqual(
    calls.map((call) => call.input),
    ["https://example.com/start", "https://example.com/download/map.rbxl"],
  );
  assert.ok(calls.every((call) => call.init.redirect === "manual"));
});

test("redirect loops, private redirects and HTTPS downgrades fail closed", async (t) => {
  let mode = "loop";
  t.mock.method(globalThis, "fetch", async (input) => {
    if (mode === "loop") {
      return new Response(null, { status: 302, headers: { location: String(input) } });
    }
    if (mode === "private") {
      return new Response(null, {
        status: 302,
        headers: { location: "http://127.0.0.1/private" },
      });
    }
    return new Response(null, {
      status: 302,
      headers: { location: "http://example.com/downgrade" },
    });
  });
  let response = await fetchTarget("https://example.com/start", 1024);
  assert.equal(response.status, 502);
  mode = "private";
  response = await fetchTarget("https://example.com/start", 1024);
  assert.equal(response.status, 400);
  mode = "downgrade";
  response = await fetchTarget("https://example.com/start", 1024);
  assert.equal(response.status, 400);
});

test("streamed responses abort when they exceed the configured byte cap", async (t) => {
  t.mock.method(globalThis, "fetch", async () => new Response("12345"));
  const response = await fetchTarget("https://example.com/map.rbxl", 4);
  await assert.rejects(() => response.text(), /too large/);
});

test("default handler rejects invalid and oversized JSON without fetching", async (t) => {
  let calls = 0;
  t.mock.method(globalThis, "fetch", async () => {
    calls += 1;
    return new Response("unexpected");
  });
  const env = { PROXY_TOKEN: TOKEN };
  for (const body of ["not json", JSON.stringify({ url: "file:///etc/passwd" })]) {
    const response = await worker.fetch(
      new Request("https://proxy.example/fetch", {
        method: "POST",
        headers: {
          authorization: `Bearer ${TOKEN}`,
          "content-type": "application/json",
        },
        body,
      }),
      env,
    );
    assert.equal(response.status, 400);
  }
  const oversized = await worker.fetch(
    new Request("https://proxy.example/fetch", {
      method: "POST",
      headers: {
        authorization: `Bearer ${TOKEN}`,
        "content-type": "application/json",
      },
      body: JSON.stringify({ url: `https://example.com/${"a".repeat(17 * 1024)}` }),
    }),
    env,
  );
  assert.equal(oversized.status, 400);
  assert.equal(calls, 0);
});

test("redirects to disallowed schemes, credentials or ports fail closed", async (t) => {
  let location = "";
  t.mock.method(globalThis, "fetch", async () => {
    return new Response(null, { status: 302, headers: { location } });
  });
  for (const target of [
    "file:///etc/passwd",
    "ftp://example.com/map.rbxl",
    "https://user:pass@example.com/map.rbxl",
    "https://example.com:8443/map.rbxl",
  ]) {
    location = target;
    const response = await fetchTarget("https://example.com/start", 1024);
    assert.equal(response.status, 400, target);
    assert.match(await response.text(), /redirect target is not allowed/, target);
  }
});

test("default handler rejects HTTPS downgrade redirects", async (t) => {
  let calls = 0;
  t.mock.method(globalThis, "fetch", async () => {
    calls += 1;
    return new Response(null, {
      status: 302,
      headers: { location: "http://example.com/downgrade" },
    });
  });
  const response = await worker.fetch(
    proxyRequest("https://example.com/start"),
    { PROXY_TOKEN: TOKEN },
  );
  assert.equal(response.status, 400);
  assert.match(await response.text(), /HTTPS downgrade/);
  assert.equal(calls, 1);
});

test("default handler enforces MAX_BYTES from the environment", async (t) => {
  t.mock.method(globalThis, "fetch", async () => new Response("12345"));
  const response = await worker.fetch(
    proxyRequest("https://example.com/map.rbxl"),
    { PROXY_TOKEN: TOKEN, MAX_BYTES: "4" },
  );
  await assert.rejects(() => response.text(), /too large/);
});

test("invalid MAX_BYTES values fall back to the default cap", async (t) => {
  t.mock.method(globalThis, "fetch", async () => new Response("ok"));
  for (const value of [undefined, "abc", "0", "-1"]) {
    const env = { PROXY_TOKEN: TOKEN };
    if (value !== undefined) env.MAX_BYTES = value;
    const response = await worker.fetch(
      proxyRequest("https://example.com/map.rbxl"),
      env,
    );
    assert.equal(response.status, 200, String(value));
    assert.equal(await response.text(), "ok");
  }
});

test("fetch requires a sufficiently long proxy token in the environment", async (t) => {
  let calls = 0;
  t.mock.method(globalThis, "fetch", async () => {
    calls += 1;
    return new Response("unexpected");
  });
  const cases = [
    { env: {}, authorization: `Bearer ${TOKEN}` },
    { env: { PROXY_TOKEN: "too-short" }, authorization: "Bearer too-short" },
  ];
  for (const { env, authorization } of cases) {
    const response = await worker.fetch(
      proxyRequest("https://example.com/map.rbxl", authorization),
      env,
    );
    assert.equal(response.status, 401);
    assert.match(await response.text(), /unauthorized/);
  }
  assert.equal(calls, 0);
});
