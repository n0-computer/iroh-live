// Runs with `npm test`, which is `node --test`: Node strips the types itself.
import assert from "node:assert/strict";
import { test } from "node:test";

import { isLoopback, relayUrl } from "./token.ts";

/** Makes `relayUrl` see a page served from `origin`. */
function servedFrom(origin: string) {
  (globalThis as { window?: unknown }).window = { location: { origin } };
}

/** Returns the host name of `url`, as the page reads it from a URL. */
function hostname(url: string): string {
  return new URL(url).hostname;
}

test("isLoopback takes this machine's names and addresses", () => {
  for (const url of [
    "http://localhost:4443/",
    "http://relay.localhost/",
    "http://[::1]:4443/",
    "http://127.0.0.1/",
    "http://127.1.2.3/",
    "http://[::ffff:127.0.0.1]/",
  ]) {
    assert.ok(isLoopback(hostname(url)), url);
  }
});

test("isLoopback refuses other machines", () => {
  for (const url of [
    "http://192.168.1.10:4443/",
    "http://relay.example/",
    "http://localhost.example/",
    "http://[::2]/",
    "http://[::ffff:192.168.1.10]/",
    "http://128.0.0.1/",
  ]) {
    assert.ok(!isLoopback(hostname(url)), url);
  }
});

test("relayUrl sends no token where there is none", () => {
  servedFrom("http://192.168.1.10:4443");
  const relay = relayUrl("http://192.168.1.10:4443/", "demo", undefined);
  assert.deepEqual(relay, { url: "http://192.168.1.10:4443/demo", withheld: false, websocket: true });
});

test("relayUrl withholds the token from another origin", () => {
  servedFrom("http://localhost:4443");
  const relay = relayUrl("http://127.0.0.1:4443/", "demo", "TOKEN");
  assert.equal(relay.withheld, true);
  assert.ok(!relay.url.includes("TOKEN"));
  assert.equal(relay.websocket, true);
});

test("relayUrl keeps the WebSocket fallback with a token only where it is not in clear", () => {
  const cases: [string, boolean][] = [
    ["https://relay.example", true],
    ["http://localhost:4443", true],
    ["http://[::1]:4443", true],
    ["http://127.0.0.1:4443", true],
    ["http://192.168.1.10:4443", false],
    ["http://relay.example", false],
  ];
  for (const [origin, websocket] of cases) {
    servedFrom(origin);
    const relay = relayUrl(`${origin}/`, "demo", "TOKEN");
    assert.equal(relay.withheld, false, origin);
    assert.equal(new URL(relay.url).searchParams.get("jwt"), "TOKEN", origin);
    assert.equal(relay.websocket, websocket, origin);
  }
});

test("relayUrl compares origins without the user info a ?url= may carry", () => {
  servedFrom("http://192.168.1.10:4443");
  const relay = relayUrl("http://user:secret@192.168.1.10:4443/", "demo", "TOKEN");
  // The same server, so it gets the token, and still no fallback in clear.
  assert.equal(relay.withheld, false);
  assert.equal(relay.websocket, false);
});
