(function() {
  "use strict";

  function resolveInitialDark() {
    try {
      var saved = localStorage.getItem("gw_theme");
      if (saved === "dark") return true;
      if (saved === "light") return false;
    } catch (_) {}
    return Boolean(
      window.matchMedia && window.matchMedia("(prefers-color-scheme: dark)").matches
    );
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
      void document.body.offsetHeight;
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
        localStorage.setItem("gw_theme", nextDark ? "dark" : "light");
      } catch (_) {}
    });
  }
})();
