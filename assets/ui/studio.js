(function() {
  "use strict";

  function resolveInitialDark() {
    try {
      var saved = localStorage.getItem("gw_theme") || localStorage.getItem("tg_theme");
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
    var btn = document.getElementById("theme-toggle");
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

  var themeToggle = document.getElementById("theme-toggle");
  if (themeToggle) {
    themeToggle.addEventListener("click", function() {
      var nextDark = !document.body.classList.contains("dark");
      applyTheme(nextDark, true);
      try {
        var val = nextDark ? "dark" : "light";
        localStorage.setItem("gw_theme", val);
        localStorage.setItem("tg_theme", val);
      } catch (_) {
        // Ignore storage write restrictions in private browsing modes.
      }
    });
  }
})();
