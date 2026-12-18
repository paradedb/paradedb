// Inject ParadeDB Organization structured data. Mintlify auto-emits only a
// generic WebSite node (whose creator is Mintlify), so the docs otherwise have
// no ParadeDB identity markup. Reusing the same @id as paradedb.com lets search
// engines and agents treat both sites as one Organization entity.
(function () {
  if (document.querySelector("script[data-paradedb-org]")) return;

  const organization = {
    "@context": "https://schema.org",
    "@type": "Organization",
    "@id": "https://www.paradedb.com/#organization",
    name: "ParadeDB",
    legalName: "ParadeDB, Inc.",
    url: "https://www.paradedb.com",
    logo: {
      "@type": "ImageObject",
      url: "https://www.paradedb.com/brand/paradedb-logo-light.svg",
    },
    description: "You should just use Postgres.",
    email: "hello@paradedb.com",
    contactPoint: [
      {
        "@type": "ContactPoint",
        contactType: "customer support",
        email: "support@paradedb.com",
      },
      {
        "@type": "ContactPoint",
        contactType: "sales",
        email: "sales@paradedb.com",
      },
    ],
    sameAs: [
      "https://github.com/paradedb",
      "https://x.com/paradedb",
      "https://www.linkedin.com/company/paradedb",
    ],
  };

  const script = document.createElement("script");
  script.type = "application/ld+json";
  script.setAttribute("data-paradedb-org", "");
  script.textContent = JSON.stringify(organization);
  document.head.appendChild(script);
})();

// Keep the framework choice consistent across Start and Guides, including
// CodeGroups. Mintlify reads CodeGroup choices into Tabs, but Tabs do not write
// back to CodeGroups.
(function () {
  const storageKey = "paradedb-docs-framework-tab";
  const guidePaths = new Set([
    "/guides/full-text-search",
    "/guides/autocomplete",
    "/guides/faceted-search",
  ]);
  const frameworkPaths = new Set([
    ...guidePaths,
    "/start/configure-your-environment",
    "/start/create-your-first-index",
    "/start/run-queries",
  ]);
  const frameworks = new Set([
    "SQL",
    "Drizzle",
    "Django",
    "SQLAlchemy",
    "Rails",
    "EF Core",
  ]);
  const controlSelector = [
    '[role="tab"]',
    '[role="option"]',
    '[role="menuitem"]',
    '[role="menuitemradio"]',
    "[data-value]",
  ].join(",");

  let applyingStoredTab = false;
  let applyQueued = false;

  function pagePath() {
    return window.location.pathname
      .replace(/\/$/, "")
      .replace(/^\/docs(?=\/)/, "");
  }

  function normalizeLabel(value) {
    return (value || "").replace(/\s+/g, " ").trim();
  }

  function getElementFrameworkLabel(element) {
    if (!(element instanceof HTMLElement)) {
      return null;
    }

    return [
      element.getAttribute("data-value"),
      element.getAttribute("aria-label"),
      element.textContent,
    ]
      .map(normalizeLabel)
      .find((label) => frameworks.has(label));
  }

  function isVisible(element) {
    return Boolean(
      element.offsetWidth ||
      element.offsetHeight ||
      element.getClientRects().length,
    );
  }

  function isFrameworkControl(element) {
    if (!(element instanceof HTMLElement) || !isVisible(element)) {
      return false;
    }

    if (!getElementFrameworkLabel(element)) {
      return false;
    }

    const role = element.getAttribute("role");
    return (
      role === "tab" ||
      role === "option" ||
      role === "menuitem" ||
      role === "menuitemradio" ||
      element.hasAttribute("data-value") ||
      element.closest('[role="tablist"], [role="listbox"], [role="menu"]')
    );
  }

  function isSelected(element) {
    return (
      element.getAttribute("aria-selected") === "true" ||
      element.getAttribute("data-state") === "active"
    );
  }

  function findFrameworkControls(label) {
    return Array.from(document.querySelectorAll(controlSelector)).filter(
      (element) =>
        isFrameworkControl(element) &&
        getElementFrameworkLabel(element) === label,
    );
  }

  function dispatchMouseEvent(element, type, buttons) {
    element.dispatchEvent(
      new MouseEvent(type, {
        bubbles: true,
        cancelable: true,
        view: window,
        button: 0,
        buttons,
      }),
    );
  }

  function dispatchPointerEvent(element, type, buttons) {
    if (!window.PointerEvent) {
      return;
    }

    element.dispatchEvent(
      new PointerEvent(type, {
        bubbles: true,
        cancelable: true,
        view: window,
        button: 0,
        buttons,
        pointerId: 1,
        pointerType: "mouse",
        isPrimary: true,
      }),
    );
  }

  function activateFrameworkControl(element) {
    element.focus({ preventScroll: true });
    dispatchPointerEvent(element, "pointerdown", 1);
    dispatchMouseEvent(element, "mousedown", 1);
    dispatchPointerEvent(element, "pointerup", 0);
    dispatchMouseEvent(element, "mouseup", 0);
    element.click();
  }

  function getStoredFrameworkTab() {
    try {
      return window.localStorage.getItem(storageKey);
    } catch {
      return null;
    }
  }

  function setStoredFrameworkTab(label) {
    try {
      window.localStorage.setItem(storageKey, label);
    } catch {
      // Ignore storage failures so docs navigation still works normally.
    }
  }

  function rememberFrameworkTab(event) {
    if (
      applyingStoredTab ||
      !frameworkPaths.has(pagePath()) ||
      !(event.target instanceof Element)
    ) {
      return;
    }

    const control = event.target.closest(controlSelector);
    if (!isFrameworkControl(control)) {
      return;
    }

    setStoredFrameworkTab(getElementFrameworkLabel(control));
  }

  function rememberFrameworkTabFromKeyboard(event) {
    if (event.key === "Enter" || event.key === " ") {
      rememberFrameworkTab(event);
    }
  }

  function guideTabs() {
    const group = document.querySelector(".mdx-content [role='tablist']");
    return group ? Array.from(group.querySelectorAll("[role='tab']")) : [];
  }

  function linkedTab(tabs) {
    // Mintlify suffixes repeated tab IDs, for example #django-2.
    const id = window.location.hash.slice(1).replace(/-\d+$/, "");
    return tabs.find((tab) => tab.id === id);
  }

  function switchGuideFramework(event) {
    const picker = event.currentTarget;
    const tabs = guideTabs();
    const tab = tabs.find((item) => item.id === picker.value);
    if (!tab) return;

    const top = picker.getBoundingClientRect().top;
    if (linkedTab(tabs)) {
      history.replaceState(history.state, "", "#" + tab.id);
    }
    tab.click();
    // Wait for the new panels to render before compensating for height changes.
    requestAnimationFrame(() => {
      requestAnimationFrame(() => {
        window.scrollBy({
          top: picker.getBoundingClientRect().top - top,
          behavior: "instant",
        });
      });
    });
  }

  // Use the existing tab bar when a section has one. Elsewhere offer
  // the same choices beside the heading, including on narrow screens.
  function syncGuidePickers(tabs) {
    const active = tabs.find(isSelected);
    if (!active) return;

    const sections = document.querySelectorAll(
      "#page-title, .mdx-content > h2, .mdx-content > .tab-container",
    );
    for (const [index, heading] of sections.entries()) {
      if (
        heading.matches(".tab-container") ||
        sections[index + 1]?.matches(".tab-container")
      )
        continue;

      let picker = heading.querySelector(".guide-framework");
      if (!picker) {
        picker = document.createElement("select");
        picker.className = "guide-framework";
        picker.setAttribute(
          "aria-label",
          "Framework for all examples in this guide",
        );
        for (const tab of tabs) {
          picker.add(new Option(getElementFrameworkLabel(tab), tab.id));
        }
        picker.addEventListener("change", switchGuideFramework);
        heading.appendChild(picker);
      }
      picker.value = active.id;
    }
  }

  function applyStoredFrameworkTab() {
    if (applyQueued) {
      return;
    }

    applyQueued = true;
    window.requestAnimationFrame(() => {
      applyQueued = false;

      if (!frameworkPaths.has(pagePath())) {
        return;
      }

      let label = getStoredFrameworkTab();
      const guide = guidePaths.has(pagePath());
      if (guide) {
        const tabs = guideTabs();
        syncGuidePickers(tabs);
        const linked = linkedTab(tabs);
        if (linked && label !== getElementFrameworkLabel(linked)) {
          label = getElementFrameworkLabel(linked);
          setStoredFrameworkTab(label);
        }
      }
      if (!frameworks.has(label)) {
        return;
      }

      const controls = findFrameworkControls(label);
      if (!guide && controls.some(isSelected)) return;
      // Mintlify can select only the first group on a direct link.
      const control = controls.find((element) => !isSelected(element));
      if (!control) {
        return;
      }

      applyingStoredTab = true;
      try {
        activateFrameworkControl(control);
      } finally {
        applyingStoredTab = false;
      }
    });
  }

  document.addEventListener("pointerdown", rememberFrameworkTab, true);
  document.addEventListener("click", rememberFrameworkTab, true);
  document.addEventListener("keydown", rememberFrameworkTabFromKeyboard, true);
  document.addEventListener("DOMContentLoaded", applyStoredFrameworkTab);
  window.addEventListener("load", applyStoredFrameworkTab);
  window.addEventListener("pageshow", applyStoredFrameworkTab);
  window.addEventListener("popstate", applyStoredFrameworkTab);

  const observer = new MutationObserver(applyStoredFrameworkTab);
  observer.observe(document.documentElement, {
    attributeFilter: ["aria-selected"],
    childList: true,
    subtree: true,
  });

  applyStoredFrameworkTab();
})();
