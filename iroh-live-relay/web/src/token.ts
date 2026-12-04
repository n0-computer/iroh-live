/**
 * The relay token a page was opened with, and the URLs it may travel in.
 *
 * A link carries the token in its fragment, `#jwt=<TOKEN>`, which the browser
 * never sends to a server. `?jwt=` is read too, for older links, but it
 * reaches the server and the logs on the way, so the docs discourage it.
 */

/**
 * Reads the token from the page's address and removes it from the address bar.
 *
 * Removing it keeps the token out of the history, out of a link copied from
 * the address bar, and out of the link the viewer writes when it starts
 * watching.
 */
export function takeToken(): string | undefined {
  const url = new URL(window.location.href);
  const fragment = new URLSearchParams(url.hash.slice(1));
  const token = fragment.get("jwt") || url.searchParams.get("jwt") || undefined;
  if (fragment.has("jwt") || url.searchParams.has("jwt")) {
    fragment.delete("jwt");
    url.searchParams.delete("jwt");
    const rest = fragment.toString();
    url.hash = rest ? `#${rest}` : "";
    history.replaceState(null, "", url.toString());
  }
  return token;
}

/** A relay URL, whether the page withheld its token from it, and whether it may fall back to WebSocket. */
export interface RelayUrl {
  url: string;
  withheld: boolean;
  /**
   * Whether the client may fall back to WebSocket.
   *
   * False when the URL carries the token, is plain `http:` and names another
   * machine: the fallback would use `ws://` and send the token, and then the
   * media, in clear.
   */
  websocket: boolean;
}

/**
 * Returns the relay URL for `path` below `base`, with `token` as `?jwt=` if the relay is this page's origin.
 *
 * A page can be opened with `?url=` naming any relay, so the token goes only
 * to the origin that served the page, which is the relay the token is for.
 * A URL with the token keeps the WebSocket fallback only over `https:`, which
 * maps to `wss://`, or to this machine.
 */
export function relayUrl(base: string, path: string, token: string | undefined): RelayUrl {
  const url = new URL(base + path);
  if (!token) return { url: url.toString(), withheld: false, websocket: true };
  if (url.origin !== window.location.origin) {
    return { url: url.toString(), withheld: true, websocket: true };
  }
  url.searchParams.set("jwt", token);
  const websocket = url.protocol === "https:" || isLoopback(url.hostname);
  return { url: url.toString(), withheld: false, websocket };
}

/** Returns whether `hostname`, as a URL spells it, names this machine. */
function isLoopback(hostname: string): boolean {
  return (
    hostname === "localhost" ||
    hostname.endsWith(".localhost") ||
    hostname === "[::1]" ||
    /^127\.\d+\.\d+\.\d+$/.test(hostname)
  );
}

/**
 * Returns why the page cannot connect with its token, if it cannot.
 *
 * Without the WebSocket fallback a page needs WebTransport, which a plain
 * `http:` page on another machine does not have, since it is not a secure
 * context.
 */
export function unreachable(relay: RelayUrl): string | undefined {
  if (relay.websocket || "WebTransport" in window) return undefined;
  return "not connecting: this plain HTTP page would send the token in clear, open this page over https";
}
