// The docs page's behaviour. index.hbs and `site build` render the page,
// so this only handles what needs a click or a scroll.
(function () {
    "use strict";

    const html = document.documentElement;

    // Theme: the header's toggle picks mdBook's light or coal theme through
    // its (hidden) theme list, so book.js stores the choice and switches the
    // highlight stylesheet. head.hbs mirrors the theme as `data-theme`.
    const isDark = () => !html.classList.contains("light") && !html.classList.contains("rust");
    const syncTheme = () => { html.dataset.theme = isDark() ? "dark" : "light"; };
    new MutationObserver(syncTheme).observe(html, { attributes: true, attributeFilter: ["class"] });
    syncTheme();
    document.querySelectorAll(".site-header .theme-toggle").forEach(toggle => toggle.addEventListener("click", () => {
        const button = document.getElementById(isDark() ? "mdbook-theme-light" : "mdbook-theme-coal");
        if (button) button.click();
    }));

    // Search shows as a dialog. A click outside it closes it.
    const searchToggle = document.getElementById("mdbook-search-toggle");
    const searchWrapper = document.getElementById("mdbook-search-wrapper");
    document.addEventListener("click", e => {
        if (!searchWrapper || searchWrapper.classList.contains("hidden") || !searchToggle) return;
        if (e.target.closest("#mdbook-search-wrapper, #mdbook-search-toggle")) return;
        searchToggle.click();
    });

    // On a narrow screen, following a link in the open sidebar closes it.
    const toggle = document.getElementById("mdbook-sidebar-toggle-anchor");
    const sidebar = document.getElementById("mdbook-sidebar");
    const wide = matchMedia("(min-width: 1080px)");
    if (sidebar && toggle) {
        sidebar.addEventListener("click", e => {
            if (!wide.matches && e.target.closest("a[href]") && !e.target.closest(".chapter-fold-toggle")) {
                toggle.checked = false;
                toggle.dispatchEvent(new Event("change"));
            }
        });
    }
    // toc.js scrolls the active sidebar entry into view, which can scroll the
    // page as well. A fresh page starts at the top.
    const nav = performance.getEntriesByType("navigation")[0];
    if (!location.hash && (!nav || nav.type === "navigate")) window.scrollTo(0, 0);

    // "On this page" marks the last heading above the top third of the window.
    const links = [...document.querySelectorAll(".irl-toc a[href^='#']")];
    const headings = links.map(a => document.getElementById(decodeURIComponent(a.hash.slice(1))));
    if (!links.length) return;
    let ticking = false;
    function mark() {
        ticking = false;
        const line = innerHeight / 3;
        let current = 0;
        headings.forEach((h, i) => { if (h && h.getBoundingClientRect().top < line) current = i; });
        links.forEach((a, i) => a.classList.toggle("current", i === current));
    }
    addEventListener("scroll", () => { if (!ticking) { ticking = true; requestAnimationFrame(mark); } }, { passive: true });
    mark();
})();
