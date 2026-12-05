import { chromium, test, expect, Page } from "@playwright/test";
import { mkdirSync } from "fs";
import { join } from "path";
import { isLoopback } from "../../../iroh-live-relay/web/src/token";
import { writeAuthKey } from "../fixtures/auth";
import { expectVideoContent, startTicketPublisher } from "../fixtures/publisher";
import {
  startPrivateRelay,
  stopRelay,
  waitForRelayOutput,
  PrivateRelayInfo,
} from "../fixtures/relay";

/**
 * The viewer's token on a private relay: read from `#jwt=`, removed from the
 * address bar, and sent only to the page's own origin.
 *
 * The relay verifies JWTs with a key the fixture generates and has no public
 * area, so a session without a token is refused. It runs with
 * `--open-pulls`, since the viewer watches a ticket the relay pulls.
 */

let relay: PrivateRelayInfo;

test.beforeAll(async () => {
  relay = await startPrivateRelay();
});

test.afterAll(async () => {
  await stopRelay(relay);
});

/** One session the page opened, over WebTransport or WebSocket, and whether it has closed. */
interface Session {
  kind: "webtransport" | "websocket";
  url: string;
  closed: boolean;
}

/**
 * Records every WebTransport and WebSocket session the page opens, with the URL it opened.
 *
 * The page's HTTP requests show up in Playwright, but its WebTransport
 * sessions do not, and the session URL is where the viewer puts the token.
 * `@moq/net` races a WebSocket fallback on the same URL when WebTransport is
 * slow or missing, so the record holds those too. The fallback opens a native
 * `WebSocketStream` where the browser has one, as Chromium does, and a
 * `WebSocket` otherwise, so both are wrapped. A relay refuses a session after
 * the handshake, by closing it, so the record notes the close too.
 */
async function recordSessions(page: Page): Promise<() => Promise<Session[]>> {
  await page.addInitScript(() => {
    const sessions: { kind: string; url: string; closed: boolean }[] = [];
    (window as any).__sessions = sessions;
    // Replaces the constructor `name` with one that records each session it
    // opens, and marks it closed once `onClose` sees it close. A page that is
    // not a secure context has no WebTransport, and only some browsers have
    // `WebSocketStream`, so a missing one is left alone.
    const record = (name: string, kind: string, onClose: (session: any, done: () => void) => void) => {
      const Native = (window as any)[name];
      if (!Native) return;
      (window as any)[name] = class extends Native {
        constructor(url: string | URL, options?: unknown) {
          super(url, options);
          const session = { kind, url: String(url), closed: false };
          sessions.push(session);
          onClose(this, () => (session.closed = true));
        }
      };
    };
    const settled = (session: any, done: () => void) => session.closed.then(done, done);
    record("WebTransport", "webtransport", settled);
    record("WebSocket", "websocket", (session, done) => session.addEventListener("close", done));
    record("WebSocketStream", "websocket", settled);
  });
  return () => page.evaluate(() => (window as any).__sessions as Session[]);
}

/**
 * Fails if a `ws://` session to another machine carries `token`.
 *
 * A plain WebSocket sends its URL, and the `?jwt=` in it, in clear.
 */
function expectNoCleartextToken(sessions: Session[], token: string) {
  const cleartext = sessions.filter(
    (session) =>
      session.kind === "websocket" &&
      new URL(session.url).protocol === "ws:" &&
      !isLoopback(new URL(session.url).hostname) &&
      session.url.includes(token)
  );
  expect(cleartext).toEqual([]);
}

/** Fails the test if any HTTP request the page makes carries `token`. */
function forbidTokenInRequests(page: Page, token: string): string[] {
  const leaked: string[] = [];
  page.on("request", (request) => {
    if (request.url().includes(token)) leaked.push(request.url());
  });
  return leaked;
}

/**
 * Opens a page in its own browser, which takes `relay.test` for another machine.
 *
 * `relay.test` resolves to this machine, but the page does not know that: to
 * the browser it is a remote host over plain HTTP, so the viewer must keep
 * the token off `ws://`. With `secure`, the browser treats the relay's origin
 * there as a secure context, as it would an `https:` page, so the page has
 * WebTransport. The browser's flags need a browser of its own.
 */
async function remotePage(
  port: number,
  secure: boolean
): Promise<{ page: Page; url: string; close: () => Promise<void> }> {
  const url = `http://relay.test:${port}`;
  const args = ["--ignore-certificate-errors", "--host-resolver-rules=MAP relay.test 127.0.0.1"];
  if (secure) args.push(`--unsafely-treat-insecure-origin-as-secure=${url}`);
  const browser = await chromium.launch({ args });
  const page = await browser.newPage();
  return { page, url, close: () => browser.close() };
}

test("a #jwt= token watches a private relay and leaves the address bar", async () => {
  // Another machine, so a `ws://` session with the token would be in clear.
  const remote = await remotePage(relay.httpPort, true);
  const page = remote.page;
  page.on("pageerror", (err) => console.log(`BROWSER ERROR: ${err}`));
  const sessions = await recordSessions(page);

  const { publisher, ticket } = await startTicketPublisher("token-test");
  const from = relay.output.text.length;
  try {
    const token = relay.key.sign({ subscribe: ["**"] });
    const leaked = forbidTokenInRequests(page, token);

    await page.goto(`${remote.url}/?name=${encodeURIComponent(ticket)}#jwt=${token}`);

    // The token leaves the address bar at once, and the shareable link the
    // viewer writes keeps the name.
    expect(page.url()).not.toContain("jwt");
    expect(page.url()).not.toContain(token);
    expect(new URL(page.url()).searchParams.get("name")).toBe(ticket);

    await expect.poll(async () => (await sessions()).length, { timeout: 15_000 }).toBeGreaterThan(0);
    for (const session of await sessions()) {
      expect(new URL(session.url).searchParams.get("jwt")).toBe(token);
    }
    expectNoCleartextToken(await sessions(), token);
    // Plain HTTP to another machine: no WebSocket fallback at all.
    expect((await sessions()).every((session) => session.kind === "webtransport")).toBe(true);

    // The token grants reading the ticket's path, and the relay runs with
    // `--open-pulls`, so it pulls the ticket.
    const canvas = page.locator("moq-watch canvas");
    await expect(canvas).toBeVisible({ timeout: 15_000 });
    await expectVideoContent(canvas);

    expect(page.url()).not.toContain("jwt");
    expect(leaked).toEqual([]);
    expect(relay.output.text.slice(from)).not.toContain("refusing a browser session");
    // A WebSocket that lost the race to WebTransport may have closed.
    const webtransport = (await sessions()).filter((session) => session.kind === "webtransport");
    expect(webtransport.every((session) => !session.closed)).toBe(true);
    expectNoCleartextToken(await sessions(), token);
  } finally {
    publisher.kill();
    await remote.close();
  }
});

test("without a token the private relay refuses the viewer", async ({ page }) => {
  const sessions = await recordSessions(page);
  const from = relay.output.text.length;

  await page.goto(`http://localhost:${relay.httpPort}/?name=private-test`);

  await waitForRelayOutput(relay, /refusing a browser session/, from);
  await expect
    .poll(async () => (await sessions()).some((session) => session.closed), { timeout: 15_000 })
    .toBe(true);
  for (const session of await sessions()) {
    expect(new URL(session.url).searchParams.has("jwt")).toBe(false);
  }
});

test("a ?url= on another origin does not receive the token", async ({ page }) => {
  const sessions = await recordSessions(page);
  const token = relay.key.sign({ subscribe: ["**"] });
  const leaked = forbidTokenInRequests(page, token);
  const from = relay.output.text.length;

  // The same relay under another host name is another origin to the page,
  // so the viewer withholds the token, and the relay sees a session without
  // one and refuses it.
  const other = `http://127.0.0.1:${relay.httpPort}/`;
  await page.goto(
    `http://localhost:${relay.httpPort}/?url=${encodeURIComponent(other)}&name=private-test#jwt=${token}`
  );

  expect(page.url()).not.toContain("jwt");
  await expect(page.locator("#now-watching")).toContainText("token not sent");

  await waitForRelayOutput(relay, /refusing a browser session/, from);
  await expect
    .poll(async () => (await sessions()).some((session) => session.closed), { timeout: 15_000 })
    .toBe(true);
  for (const session of await sessions()) {
    expect(new URL(session.url).host).toBe(`127.0.0.1:${relay.httpPort}`);
    expect(new URL(session.url).searchParams.has("jwt")).toBe(false);
    expect(session.url).not.toContain(token);
  }
  expect(leaked).toEqual([]);
});

/** Returns a token signed with a key the relay does not know. */
function foreignToken(): string {
  const dir = join(relay.dataDir, "foreign");
  mkdirSync(dir, { recursive: true });
  return writeAuthKey(dir).sign({ subscribe: ["**"] });
}

/**
 * Tokens the private relay must refuse, each with a session that would
 * otherwise read the path it dials.
 */
const badTokens: { name: string; token: () => string }[] = [
  { name: "a token signed with another key", token: foreignToken },
  // An hour back, well past any clock leeway the verifier allows.
  { name: "an expired token", token: () => relay.key.sign({ subscribe: ["**"] }, -3600) },
  { name: "a malformed token", token: () => "not.a.token" },
  {
    name: "a token for another path",
    token: () => relay.key.sign({ root: "elsewhere", subscribe: ["**"] }),
  },
];

for (const bad of badTokens) {
  test(`the private relay refuses ${bad.name}`, async () => {
    // Another machine, so a `ws://` session with the token would be in clear.
    const remote = await remotePage(relay.httpPort, true);
    try {
      const sessions = await recordSessions(remote.page);
      const token = bad.token();
      const from = relay.output.text.length;

      await remote.page.goto(`${remote.url}/?name=private-test#jwt=${token}`);

      await waitForRelayOutput(relay, /refusing a browser session/, from);
      await expect
        .poll(async () => (await sessions()).some((session) => session.closed), {
          timeout: 15_000,
        })
        .toBe(true);
      expectNoCleartextToken(await sessions(), token);
    } finally {
      await remote.close();
    }
  });
}

test.describe("on a relay with a public area", () => {
  let open: PrivateRelayInfo;

  test.beforeAll(async () => {
    open = await startPrivateRelay(["--auth-public-subscribe", "demo"]);
  });

  test.afterAll(async () => {
    await stopRelay(open);
  });

  test("a bad token is refused, not read as no token", async ({ page }) => {
    const sessions = await recordSessions(page);
    const dir = join(open.dataDir, "foreign");
    mkdirSync(dir, { recursive: true });
    const token = writeAuthKey(dir).sign({ subscribe: ["**"] });
    const from = open.output.text.length;

    // Without a token the session would read `demo/`, the public area.
    await page.goto(`http://localhost:${open.httpPort}/?name=demo/cam#jwt=${token}`);

    await waitForRelayOutput(open, /refusing a browser session/, from);
    await expect
      .poll(async () => (await sessions()).some((session) => session.closed), {
        timeout: 15_000,
      })
      .toBe(true);
  });
});

test("a plain-HTTP page off this machine does not send the token over ws://", async () => {
  // Not a secure context, so the page has no WebTransport, and only a
  // WebSocket could carry the session, in clear.
  const remote = await remotePage(relay.httpPort, false);
  try {
    const page = remote.page;
    const sessions = await recordSessions(page);
    const token = relay.key.sign({ subscribe: ["**"] });
    const leaked = forbidTokenInRequests(page, token);

    await page.goto(`${remote.url}/?name=private-test#jwt=${token}`);

    expect(page.url()).not.toContain("jwt");
    await expect(page.locator("#now-watching")).toContainText("open this page over https");
    // Long enough for the WebSocket fallback, which starts at once without
    // WebTransport, to have opened.
    await page.waitForTimeout(2_000);
    for (const session of await sessions()) {
      expect(session.url).not.toContain(token);
    }
    expectNoCleartextToken(await sessions(), token);
    expect(leaked).toEqual([]);
  } finally {
    await remote.close();
  }
});

test.describe("over the WebSocket fallback", () => {
  // A private relay without a public area serves the fallback beyond
  // loopback only with `--websocket on`, which also takes tokens from other
  // machines there, and warns that they then go in clear.
  let fallback: PrivateRelayInfo;

  test.beforeAll(async () => {
    fallback = await startPrivateRelay(["--websocket", "on"]);
  });

  test.afterAll(async () => {
    await stopRelay(fallback);
  });

  test("a viewer without WebTransport watches with its token on loopback", async ({ page }) => {
    page.on("pageerror", (err) => console.log(`BROWSER ERROR: ${err}`));
    expect(fallback.output.text).toMatch(/warning: --websocket on: .*in clear/);
    // Without WebTransport, as in a browser that lacks it, the viewer
    // connects over the fallback, which on loopback may carry the token.
    await page.addInitScript(() => delete (window as any).WebTransport);
    const sessions = await recordSessions(page);

    const { publisher, ticket } = await startTicketPublisher("token-ws-test");
    const from = fallback.output.text.length;
    try {
      const token = fallback.key.sign({ subscribe: ["**"] });
      await page.goto(
        `http://localhost:${fallback.httpPort}/?name=${encodeURIComponent(ticket)}#jwt=${token}`
      );

      const canvas = page.locator("moq-watch canvas");
      await expect(canvas).toBeVisible({ timeout: 15_000 });
      await expectVideoContent(canvas);

      const opened = await sessions();
      expect(opened.length).toBeGreaterThan(0);
      for (const session of opened) {
        expect(session.kind).toBe("websocket");
        expect(new URL(session.url).hostname).toBe("localhost");
        expect(new URL(session.url).searchParams.get("jwt")).toBe(token);
      }
      expect(fallback.output.text.slice(from)).not.toContain("refusing a browser session");
    } finally {
      publisher.kill();
    }
  });
});
