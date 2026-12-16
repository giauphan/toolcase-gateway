(function() {
  "use strict";

  function resolveInitialDark() {
    try {
      const saved = localStorage.getItem("gw_theme") || localStorage.getItem("tg_theme");
      if (saved === "dark") return true;
      if (saved === "light") return false;
    } catch (_) {
      // Ignore storage access restrictions in private browsing modes.
    }
    return Boolean(window.matchMedia?.("(prefers-color-scheme: dark)")?.matches);
  }

  function applyTheme(isDark, instant) {
    if (instant) {
      document.documentElement.classList.add("theme-switching");
    }
    document.body.classList.toggle("dark", isDark);
    const btn = document.getElementById("theme-toggle");
    if (btn) {
      btn.setAttribute("aria-pressed", isDark ? "true" : "false");
      btn.setAttribute("aria-label", isDark ? "Switch to light theme" : "Switch to dark theme");
      btn.setAttribute("title", isDark ? "Switch to light theme" : "Switch to dark theme");
      btn.textContent = isDark ? "Light" : "Dark";
    }
    if (instant) {
      document.body.getBoundingClientRect();
      document.documentElement.classList.remove("theme-switching");
    }
  }

  applyTheme(resolveInitialDark(), true);

  const themeToggle = document.getElementById("theme-toggle");
  if (themeToggle) {
    themeToggle.addEventListener("click", function() {
      const nextDark = !document.body.classList.contains("dark");
      applyTheme(nextDark, true);
      try {
        const val = nextDark ? "dark" : "light";
        localStorage.setItem("gw_theme", val);
        localStorage.setItem("tg_theme", val);
      } catch (_) {
        // Ignore storage write restrictions in private browsing modes.
      }
    });
  }

  // Delegated password Show/Hide toggle for all Studio, Config, and Account pages
  document.addEventListener("click", function(ev) {
    const pwBtn = ev.target.closest(".pw-toggle-btn");
    if (!pwBtn) return;
    const targetId = pwBtn.dataset.pwTarget;
    const input = targetId ? document.getElementById(targetId) : pwBtn.parentElement?.querySelector("input");
    if (!input) return;
    const reveal = input.type === "password";
    input.type = reveal ? "text" : "password";
    pwBtn.textContent = reveal ? "Hide" : "Show";
    pwBtn.setAttribute("aria-pressed", reveal ? "true" : "false");
  });
})();
