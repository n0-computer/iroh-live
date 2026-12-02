// The front page's behaviour, ported from the iroh.live Dioxus site: the theme
// toggle, the header menu, the code window and the network illustration.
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

  // Token colouring for the code window. A lexer, not a parser: the text is
  // kept as it is, and only wrapped in spans.
  const KEYWORDS = {
    rust: ["use", "pub", "fn", "async", "await", "let", "mut", "move", "if", "else", "match", "for", "in",
      "return", "struct", "impl", "trait", "enum", "const", "static", "as", "self", "true", "false",
      "where", "dyn", "ref", "loop", "while", "break", "continue", "crate", "super", "mod", "type", "unsafe"],
    shell: [],
  };
  function tokenize(line, language, state) {
    const tokens = [];
    let offset = 0;
    while (offset < line.length) {
      const rest = line.slice(offset);
      const first = rest[0];
      let length, cls = "";
      if (state.block) {
        const end = rest.indexOf("*/");
        if (end >= 0) { state.block = false; length = end + 2; } else { length = rest.length; }
        cls = "syntax-comment";
      } else if ((language === "shell" && first === "#") || (language !== "shell" && rest.startsWith("//"))) {
        length = rest.length; cls = "syntax-comment";
      } else if (language !== "shell" && rest.startsWith("/*")) {
        const end = rest.indexOf("*/", 2);
        if (end >= 0) { length = end + 2; } else { state.block = true; length = rest.length; }
        cls = "syntax-comment";
      } else if (first === '"' || (language === "shell" && first === "'")) {
        let escaped = false;
        length = rest.length;
        for (let i = 1; i < rest.length; i++) {
          if (escaped) escaped = false;
          else if (rest[i] === "\\") escaped = true;
          else if (rest[i] === first) { length = i + 1; break; }
        }
        cls = "syntax-string";
      } else if (language === "rust" && /^'[A-Za-z_]\w*(?!')/.test(rest)) {
        // A lifetime, such as 'static. A char literal ends with a quote.
        length = rest.match(/^'[A-Za-z_]\w*/)[0].length; cls = "syntax-lifetime";
      } else if (/[0-9]/.test(first)) {
        length = rest.match(/^[0-9A-Za-z._]+/)[0].length; cls = "syntax-number";
      } else if (/[A-Za-z_]/.test(first)) {
        const word = rest.match(/^[A-Za-z0-9_]+/)[0];
        length = word.length;
        if ((KEYWORDS[language] || []).includes(word)) cls = "syntax-keyword";
        else if (language === "rust" && rest[length] === "!") { length += 1; cls = "syntax-macro"; }
        else if (/[A-Z]/.test(first)) cls = "syntax-type";
        else if (/^\s*\(/.test(rest.slice(length))) cls = "syntax-function";
      } else {
        length = 1;
      }
      tokens.push([line.slice(offset, offset + length), cls]);
      offset += length;
    }
    return tokens;
  }
  function highlight(pre) {
    const code = pre.querySelector("code");
    const text = code.textContent.replace(/^\n+|\s+$/g, "");
    pre.dataset.source = text;
    const state = { block: false };
    code.textContent = "";
    text.split("\n").forEach((line, index) => {
      const row = document.createElement("span");
      row.className = "code-line";
      const number = document.createElement("span");
      number.className = "line-number";
      number.setAttribute("aria-hidden", "true");
      number.textContent = String(index + 1).padStart(2, "0");
      const body = document.createElement("span");
      for (const [part, cls] of tokenize(line, pre.dataset.language, state)) {
        if (cls) {
          const span = document.createElement("span");
          span.className = cls;
          span.textContent = part;
          body.append(span);
        } else {
          body.append(part);
        }
      }
      row.append(number, body);
      code.append(row);
    });
  }

  const codeWindow = document.querySelector(".code-window");
  if (codeWindow) {
    const tabs = [...codeWindow.querySelectorAll('[role="tab"]')];
    const panels = [...codeWindow.querySelectorAll('[role="tabpanel"]')];
    const label = codeWindow.querySelector(".code-label");
    const copy = codeWindow.querySelector(".code-copy-button");
    panels.forEach(highlight);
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
        await navigator.clipboard.writeText(panels[active].dataset.source);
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
