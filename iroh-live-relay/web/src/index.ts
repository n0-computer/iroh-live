import MoqWatch from "@moq/watch/element";

import { relayUrl, takeToken, unreachable } from "./token";

export { MoqWatch };

const landing = document.getElementById("landing")!;
const player = document.getElementById("player")!;
const form = document.getElementById("connect-form") as HTMLFormElement;
const nameInput = document.getElementById("name-input") as HTMLInputElement;
const nowWatching = document.getElementById("now-watching")!;
const btnBack = document.getElementById("btn-back")!;
const watch = document.getElementById("watch") as MoqWatch;

const params = new URLSearchParams(window.location.search);
const baseUrl = params.get("url") ?? `${window.location.origin}/`;
// Read before anything rewrites the address bar, which this also cleans.
const token = takeToken();

function startWatch(name: string) {
  const trimmed = name.trim();
  if (!trimmed) return;

  // Logs the relay and the name, never the URL with the token.
  console.log("watch", { url: baseUrl, name: trimmed, token: token !== undefined });
  const relay = relayUrl(baseUrl, trimmed, token);
  if (relay.withheld) console.warn("not sending the token to a relay on another origin");
  if (!relay.websocket) console.warn("no WebSocket fallback: it would send the token in clear");
  // Read at each connection attempt, so set before the URL starts one.
  watch.connection.websocket = { ...watch.connection.websocket, enabled: relay.websocket };
  const blocked = unreachable(relay);
  watch.url = blocked ? "" : relay.url;
  watch.name = "";

  nowWatching.textContent = relay.withheld
    ? `${trimmed} (token not sent: the relay is on another origin)`
    : blocked
      ? `${trimmed} (${blocked})`
      : trimmed;
  landing.style.display = "none";
  player.classList.add("active");

  // Update URL bar so the link is shareable. It never holds the token.
  const u = new URL(window.location.href);
  u.searchParams.set("name", trimmed);
  history.replaceState(null, "", u.toString());
}

function goBack() {
  watch.url = "";
  player.classList.remove("active");
  landing.style.display = "";
  nameInput.focus();

  const u = new URL(window.location.href);
  u.searchParams.delete("name");
  history.replaceState(null, "", u.toString());
}

// If ?name= is already in the URL, jump straight to the player.
const initialName = params.get("name");
if (initialName) {
  nameInput.value = initialName;
  startWatch(initialName);
}

form.addEventListener("submit", (e) => {
  e.preventDefault();
  startWatch(nameInput.value);
});

btnBack.addEventListener("click", goBack);
