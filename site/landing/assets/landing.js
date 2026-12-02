// The front page's behaviour, ported from the iroh.live Dioxus site: the theme
// toggle, the header menu, the code window's tabs and the network
// illustration. `site build` highlights the code.
(function () {
  "use strict";
  const root = document.documentElement;

  // Theme. The docs keep the choice under mdBook's key, as "light" or "coal".
  function setTheme(mode) {
    root.dataset.theme = mode;
    try { localStorage.setItem("mdbook-theme", mode === "dark" ? "coal" : "light"); } catch (_) {}
  }
  document.querySelectorAll(".theme-toggle").forEach(button => {
    button.addEventListener("click", () => setTheme(root.dataset.theme === "dark" ? "light" : "dark"));
  });
  matchMedia("(prefers-color-scheme: light)").addEventListener("change", e => {
    try { if (localStorage.getItem("mdbook-theme")) return; } catch (_) {}
    root.dataset.theme = e.matches ? "light" : "dark";
  });

  // Closes the mobile menu on a click outside it, on a link, or on Escape.
  const menus = () => document.querySelectorAll(".site-header details[open]");
  document.addEventListener("click", e => {
    if (!(e.target instanceof Element)) return;
    const keep = e.target.closest("a") ? null : e.target.closest(".site-header details");
    menus().forEach(menu => { if (menu !== keep) menu.open = false; });
  }, true);
  document.addEventListener("keydown", e => {
    if (e.key === "Escape") menus().forEach(menu => { menu.open = false; });
  });

  const codeWindow = document.querySelector(".code-window");
  if (codeWindow) {
    const tabs = [...codeWindow.querySelectorAll('[role="tab"]')];
    const panels = [...codeWindow.querySelectorAll('[role="tabpanel"]')];
    const label = codeWindow.querySelector(".code-label");
    const copy = codeWindow.querySelector(".code-copy-button");
    let active = 0;
    function select(index, focus) {
      active = index;
      tabs.forEach((tab, i) => {
        const on = i === index;
        tab.classList.toggle("active", on);
        tab.setAttribute("aria-selected", String(on));
        tab.tabIndex = on ? 0 : -1;
        panels[i].hidden = !on;
      });
      label.textContent = panels[index].dataset.label;
      copy.textContent = "Copy";
      if (focus) tabs[index].focus();
    }
    tabs.forEach((tab, i) => {
      tab.addEventListener("click", () => select(i, false));
      tab.addEventListener("keydown", e => {
        const step = e.key === "ArrowRight" ? 1 : e.key === "ArrowLeft" ? -1 : 0;
        if (step) select((active + step + tabs.length) % tabs.length, true);
      });
    });
    copy.addEventListener("click", async () => {
      try {
        // `site build` writes each line as a row after its line number.
        const rows = panels[active].querySelectorAll(".code-line > span:last-child");
        await navigator.clipboard.writeText([...rows].map(row => row.textContent).join("\n"));
        copy.textContent = "Copied ✓";
      } catch (_) {
        copy.textContent = "Select code to copy";
      }
    });
  }

  // The hero illustration: a phone moves from Wi-Fi to cellular and back, and
  // its route switches between direct and relayed. It starts only when motion
  // is allowed, waits while the tab is hidden, and can be paused.
  const explorer = document.querySelector(".peer-explorer");
  if (explorer) {
    const RELAY = "M220 195 C200 260 215 335 275 335 C350 335 405 320 425 240";
    const CELLULAR_RELAY = "M150 280 C175 310 215 335 275 335 C350 335 405 320 425 240";
    const STEPS = [
      { ms: 4500, network: "wifi", path: "direct", route: RELAY, label: "Direct · encrypted",
        scene: "The laptop and phone each connect directly to the remote tablet. BLE links the nearby devices, and LAN links the tablets." },
      { ms: 4500, network: "cellular", path: "relay", route: CELLULAR_RELAY, label: "Via iroh relay · encrypted",
        scene: "The laptop stays directly connected to the remote tablet. The phone moves from Wi-Fi to cellular and connects to both the laptop and tablet through an iroh relay." },
      { ms: 500, network: "wifi", path: "relay", route: RELAY, label: "Via iroh relay · encrypted",
        scene: "The laptop stays directly connected to the tablet. The phone returns to Wi-Fi, using the iroh relay to reach both peers, still encrypted, until its direct connections are restored." },
    ];
    const scene = explorer.querySelector(".peer-scene");
    const pathLabel = explorer.querySelector(".peer-path-label");
    const button = explorer.querySelector(".peer-explorer-controls button");
    const reduced = matchMedia("(prefers-reduced-motion: reduce)");
    let step = 0;
    let playing = !reduced.matches;

    function render() {
      const s = STEPS[step];
      explorer.dataset.network = s.network;
      explorer.dataset.path = s.path;
      explorer.dataset.playing = String(playing);
      scene.setAttribute("aria-label", s.scene);
      pathLabel.textContent = s.label;
      explorer.querySelectorAll("path[data-relay-route]").forEach(p => p.setAttribute("d", s.route));
      explorer.querySelectorAll("circle[data-relay-route]").forEach(c => { c.style.offsetPath = `path('${s.route}')`; });
      button.setAttribute("aria-pressed", String(!playing));
      button.querySelector("path").setAttribute("d", playing ? "M2 1h3v10H2zM7 1h3v10H7z" : "M3 1l8 5-8 5z");
      button.querySelector("span").textContent = playing ? "Pause" : "Play";
    }
    function tick() {
      setTimeout(() => {
        if (playing && document.visibilityState === "visible" && !reduced.matches) {
          step = (step + 1) % STEPS.length;
          render();
        }
        tick();
      }, STEPS[step].ms);
    }
    button.addEventListener("click", () => { playing = !playing; render(); });
    render();
    tick();
  }
})();
