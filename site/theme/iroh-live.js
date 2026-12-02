// Turns mdBook's stock page into the site's docs layout, without a template
// override: the front page's header, a breadcrumb, an "On this page" column,
// labelled code blocks, previous and next links, and a page footer. The CSS
// in iroh-live.css hides mdBook's menu bar and arrows, which this replaces.
(function () {
    "use strict";

    // The docs are served from `<site>/docs/`, the front page from `<site>/`.
    const docs = path_to_root;
    const home = path_to_root + "../";
    const html = document.documentElement;
    const ICON = (d, size) =>
        '<svg width="' + (size || 20) + '" height="' + (size || 20) + '" viewBox="0 0 24 24" fill="none" stroke="currentColor" ' +
        'stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="' + d + '"/></svg>';
    const GITHUB = "https://github.com/n0-computer/iroh-live";

    // The header. Keep it in step with landing/index.html and api-index.html.
    const header = document.createElement("header");
    header.className = "site-header";
    header.innerHTML =
        '<div class="nav-inner">' +
        '<a class="wordmark live-wordmark" href="' + home + '" aria-label="iroh.live home">' +
        '<img src="' + home + 'assets/favicon.svg" alt="" width="30" height="30"><span>iroh<em>.live</em></span></a>' +
        '<button class="search-trigger" type="button" aria-label="Search the docs">' +
        ICON("M21 21l-5-5M18 10a8 8 0 1 1-16 0 8 8 0 0 1 16 0Z", 18) +
        '<span>Search docs…</span><kbd>/</kbd></button>' +
        '<nav class="desktop-nav" aria-label="Main navigation">' +
        '<a href="' + home + '#how-it-works">How it works</a>' +
        '<a href="' + home + '#use-cases">Use cases</a>' +
        '<a href="' + docs + 'introduction.html" aria-current="page">Docs</a>' +
        '<a href="' + home + 'api/index.html">API docs</a>' +
        '</nav>' +
        '<div class="nav-actions">' +
        '<a class="icon-button github-link" href="' + GITHUB + '" aria-label="iroh-live on GitHub">' +
        ICON("M9 19c-4 1-4-2-6-2m12 5v-4c0-1 .1-1.5-.5-2 3-.3 6-1.5 6-6a5 5 0 0 0-1.3-3.5 4.5 4.5 0 0 0-.1-3.5s-1.1-.4-3.6 1.3a12 12 0 0 0-6.5 0C6.5 2.6 5.4 3 5.4 3a4.5 4.5 0 0 0-.1 3.5A5 5 0 0 0 4 10c0 4.5 3 5.7 6 6-.6.5-.6 1.5-.6 2v4") + '</a>' +
        '<button class="icon-button theme-toggle" type="button" title="Switch color theme" aria-label="Switch color theme">' +
        '<span class="theme-dark">' + ICON("M12 3v1m0 16v1M3 12h1m16 0h1M5.6 5.6l.7.7m11.4 11.4.7.7M5.6 18.4l.7-.7M17.7 6.3l.7-.7M16 12a4 4 0 1 1-8 0 4 4 0 0 1 8 0Z") + '</span>' +
        '<span class="theme-light">' + ICON("M20.5 14A8.6 8.6 0 0 1 10 3.5 8.6 8.6 0 1 0 20.5 14Z") + '</span></button>' +
        '<a class="button nav-cta" href="' + docs + 'getting-started/cli-quickstart.html">Get started</a>' +
        '<label class="icon-button docs-menu" for="mdbook-sidebar-toggle-anchor" aria-label="Toggle the docs navigation">' +
        ICON("M4 7h16M4 12h16M4 17h16") + '</label>' +
        '</div></div>';
    document.body.insertBefore(header, document.body.firstChild);

    // Theme: the header's toggle picks mdBook's light or coal theme, so
    // mdBook stores the choice and switches its highlight stylesheet.
    const isDark = () => !html.classList.contains("light") && !html.classList.contains("rust");
    const syncTheme = () => { html.dataset.theme = isDark() ? "dark" : "light"; };
    new MutationObserver(syncTheme).observe(html, { attributes: true, attributeFilter: ["class"] });
    syncTheme();
    header.querySelector(".theme-toggle").addEventListener("click", () => {
        const button = document.getElementById(isDark() ? "mdbook-theme-light" : "mdbook-theme-coal");
        if (button) button.click();
    });

    // Search: the header's field opens mdBook's search, which the CSS shows
    // as a dialog. A click outside the dialog closes it.
    const searchToggle = document.getElementById("mdbook-search-toggle");
    const searchWrapper = document.getElementById("mdbook-search-wrapper");
    const searchbar = document.getElementById("mdbook-searchbar");
    if (searchbar) searchbar.placeholder = "Search the docs…";
    header.querySelector(".search-trigger").addEventListener("click", () => {
        if (searchToggle) searchToggle.click();
    });
    document.addEventListener("click", e => {
        if (!searchWrapper || searchWrapper.classList.contains("hidden") || !searchToggle) return;
        if (e.target.closest("#mdbook-search-wrapper, .search-trigger, #mdbook-search-toggle")) return;
        searchToggle.click();
    });
    if (!searchToggle) header.querySelector(".search-trigger").hidden = true;

    // mdBook's own words for itself.
    document.querySelectorAll("#mdbook-help-popup p").forEach(p => {
        p.innerHTML = p.innerHTML.replace("in the book", "in the docs");
    });

    // On a wide screen the sidebar is always shown; mdBook may have stored
    // "hidden" from its toggle, which the site no longer shows there.
    const toggle = document.getElementById("mdbook-sidebar-toggle-anchor");
    const sidebar = document.getElementById("mdbook-sidebar");
    const wide = matchMedia("(min-width: 1080px)");
    function showSidebar() {
        if (!wide.matches || !toggle || !sidebar) return;
        toggle.checked = true;
        html.classList.add("sidebar-visible");
        sidebar.removeAttribute("aria-hidden");
        sidebar.querySelectorAll("a").forEach(a => { a.tabIndex = 0; });
    }
    showSidebar();
    wide.addEventListener("change", showSidebar);
    // toc.js scrolls the active sidebar entry into view, which can scroll the
    // page under the sticky header as well; a fresh page starts at the top.
    const nav = performance.getEntriesByType("navigation")[0];
    if (!location.hash && (!nav || nav.type === "navigate")) window.scrollTo(0, 0);
    // On a narrow screen, following a link in the open sidebar closes it.
    if (sidebar && toggle) {
        sidebar.addEventListener("click", e => {
            if (!wide.matches && e.target.closest("a[href]") && !e.target.closest(".chapter-fold-toggle")) {
                toggle.checked = false;
            }
        });
    }

    const main = document.querySelector("#mdbook-content main");
    if (!main) return;
    const active = sidebar && sidebar.querySelector("a.active");

    // The section ("Guides", "Reference") is the part title above the page
    // in the sidebar.
    function sectionOf(link) {
        let item = link && link.closest("ol.chapter > li");
        while (item) {
            if (item.classList.contains("part-title")) return item.textContent.trim();
            item = item.previousElementSibling;
        }
        return null;
    }
    const section = sectionOf(active);
    const h1 = main.querySelector("h1");
    if (h1) {
        const crumbs = document.createElement("nav");
        crumbs.className = "irl-breadcrumb";
        crumbs.setAttribute("aria-label", "Breadcrumb");
        crumbs.innerHTML = '<a href="' + docs + 'introduction.html">Docs</a>';
        const parent = active && active.closest("ol.section") && active.closest("ol.section").closest("li.chapter-item");
        const parentLink = parent && parent.querySelector(":scope > .chapter-link-wrapper > a");
        for (const part of [section, parentLink]) {
            if (!part) continue;
            crumbs.append(Object.assign(document.createElement("span"), { textContent: "/" }));
            if (typeof part === "string") {
                crumbs.append(Object.assign(document.createElement("span"), { textContent: part }));
            } else {
                crumbs.append(Object.assign(document.createElement("a"), { href: part.href, textContent: part.textContent.trim() }));
            }
        }
        main.insertBefore(crumbs, main.firstChild);
        if (section) {
            const eyebrow = document.createElement("p");
            eyebrow.className = "irl-eyebrow";
            eyebrow.textContent = section;
            main.insertBefore(eyebrow, h1);
        }
        // The paragraph under the title reads as the page's description.
        const lead = h1.nextElementSibling;
        if (lead && lead.tagName === "P") lead.classList.add("irl-lead");
    }

    // Code blocks get a label bar with the language, as in the docs design.
    const LABELS = { sh: "terminal", bash: "terminal", shell: "terminal", console: "terminal", text: "text" };
    main.querySelectorAll("pre > code").forEach(code => {
        const lang = [...code.classList].find(c => c.startsWith("language-"));
        const name = lang ? lang.slice("language-".length) : "text";
        code.parentElement.dataset.lang = LABELS[name] || name;
    });

    // "On this page": the column on the right, made from the heading list
    // that mdBook's toc.js puts in the sidebar, so its scroll tracking still
    // marks the current heading.
    const aside = document.createElement("aside");
    aside.className = "irl-toc";
    aside.setAttribute("aria-label", "On this page");
    main.after(aside);
    document.addEventListener("DOMContentLoaded", () => {
        const list = document.querySelector("#mdbook-sidebar .on-this-page");
        if (!list) return;
        aside.innerHTML = '<div class="irl-toc-heading">' + ICON("M4 6h16M4 12h16M4 18h16", 13) + "On this page</div>";
        aside.append(list);
    });

    // Previous and next, with the titles from the sidebar.
    const titleOf = href => {
        const link = sidebar && [...sidebar.querySelectorAll("a[href]")].find(a => a.href === href);
        return link ? link.textContent.trim() : "";
    };
    const prev = document.querySelector('.nav-wrapper a[rel="prev"]');
    const next = document.querySelector('.nav-wrapper a[rel~="next"]');
    const pagination = document.createElement("nav");
    pagination.className = "irl-pagination";
    pagination.setAttribute("aria-label", "Previous and next page");
    pagination.innerHTML =
        (prev ? '<a href="' + prev.href + '"><span>← Previous</span><strong></strong></a>' : "<div></div>") +
        (next ? '<a class="irl-next" href="' + next.href + '"><span>Next →</span><strong></strong></a>' : "");
    if (prev) pagination.querySelector("a strong").textContent = titleOf(prev.href);
    if (next) pagination.querySelector(".irl-next strong").textContent = titleOf(next.href);
    main.append(pagination);

    const edit = document.querySelector('a[rel="edit"]');
    const footer = document.createElement("footer");
    footer.className = "irl-page-footer";
    footer.innerHTML =
        "<span>iroh-live documentation</span><div>" +
        (edit ? '<a href="' + edit.href + '">Edit this page</a>' : "") +
        '<a href="' + home + 'api/index.html">API docs</a>' +
        '<a href="' + GITHUB + '">GitHub</a></div>';
    main.append(footer);
})();
