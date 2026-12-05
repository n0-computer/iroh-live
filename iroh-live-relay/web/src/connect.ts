import { Connection } from "@moq/net";

import { relayUrl, type RelayUrl } from "./token";

/** An element that opens a relay session, as `<moq-watch>` and `<moq-publish>` do. */
interface RelayElement {
  connection: Connection.Reload;
  get url(): URL | undefined;
  set url(value: string | URL | undefined);
}

/**
 * Points `element` at `path` below `base`, presenting `token` where it may go.
 *
 * Returns a note for the page when the token stays back or the element does
 * not connect, after logging it.
 */
export function connect(
  element: RelayElement,
  base: string,
  path: string,
  token: string | undefined
): string | undefined {
  const relay = relayUrl(base, path, token);
  if (relay.withheld) console.warn("not sending the token to a relay on another origin");
  if (!relay.websocket) console.warn("no WebSocket fallback: it would send the token in clear");
  // Read at each connection attempt, so set before the URL starts one.
  element.connection.websocket = { ...element.connection.websocket, enabled: relay.websocket };
  const blocked = unreachable(relay);
  if (blocked) console.warn(blocked);
  element.url = blocked ? undefined : relay.url;
  if (relay.withheld) return "token not sent: the relay is on another origin";
  return blocked;
}

/**
 * Returns why the page cannot connect with its token, if it cannot.
 *
 * Without the WebSocket fallback a page needs WebTransport, which a plain
 * `http:` page on another machine does not have, since it is not a secure
 * context. `@moq/net` also refuses the WebTransport of some browsers that
 * have one, and this asks it the same question, so such a page says why
 * instead of retrying in silence.
 */
function unreachable(relay: RelayUrl): string | undefined {
  if (relay.websocket || Connection.isWebTransportSupported()) return undefined;
  return "not connecting: this plain HTTP page would send the token in clear, open this page over https";
}
