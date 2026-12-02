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

  // The hero illustration cycles through three steps on one scene: the laptop
  // and phone stream directly, then the laptop fans out through a media relay,
  // then one copy reaches the phone's network and the phone forwards it to the
  // tablet. With reduced motion the scene shows all three at once. It waits
  // while the tab is hidden and can be paused.
  const explorer = document.querySelector(".peer-explorer");
  if (explorer) {
    const STEPS = [
      { ms: 5000, step: "direct", label: "Direct · peer to peer",
        scene: "The laptop and phone stream to each other directly, peer to peer. The media relay, tablet and browser wait aside." },
      { ms: 5000, step: "fanout", label: "Fan-out · media relay",
        scene: "The laptop sends its stream once to a media relay, which fans it out to the phone, a tablet and a browser." },
      { ms: 6000, step: "site", label: "Planned · one copy per network",
        scene: "In a planned change, the phone and tablet share a network. One copy of the laptop's stream reaches the phone, and the phone forwards it to the tablet." },
    ];
    const scene = explorer.querySelector(".peer-scene");
    const pathLabel = explorer.querySelector(".peer-path-label");
    const button = explorer.querySelector(".peer-explorer-controls button");
    const reduced = matchMedia("(prefers-reduced-motion: reduce)");
    let step = 0;
    let playing = !reduced.matches;

    function render() {
      const s = STEPS[step];
      explorer.dataset.step = s.step;
      explorer.dataset.playing = String(playing);
      scene.setAttribute("aria-label", s.scene);
      pathLabel.textContent = s.label;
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
    if (!reduced.matches) {
      button.addEventListener("click", () => { playing = !playing; render(); });
      render();
      tick();
    }
  }
})();
