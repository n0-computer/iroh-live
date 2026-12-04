import MoqPublish from "@moq/publish/element";

import { relayUrl, takeToken, unreachable } from "./token";

export { MoqPublish };

const publish = document.getElementById("publish") as MoqPublish | null;
if (!publish) throw new Error("missing <moq-publish> element");

const params = new URLSearchParams(window.location.search);
// A browser without a token may publish only under `anon/`.
const name = params.get("name") ?? "anon/hello";
const base = params.get("url") ?? `${window.location.origin}/`;
const relay = relayUrl(base, "", takeToken());
if (relay.withheld) console.warn("not sending the token to a relay on another origin");
// Read at each connection attempt, so set before the URL starts one.
publish.connection.websocket = { ...publish.connection.websocket, enabled: relay.websocket };
const blocked = unreachable(relay);
if (blocked) console.warn(blocked);

if (!blocked) publish.setAttribute("url", relay.url);
publish.setAttribute("name", name);
