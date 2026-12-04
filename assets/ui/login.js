(function() {
  "use strict";

  function byId(id) {
    return document.getElementById(id);
  }

  function sanitizeNext(raw) {
    if (!raw || typeof raw !== "string") return "/dashboard";
    var trimmed = raw.trim();
    if (!trimmed || /[\u0000-\u001f\u007f]/.test(trimmed)) {
      return "/dashboard";
    }
    if (!trimmed.startsWith("/") || trimmed.startsWith("//") || trimmed.startsWith("/\\") || trimmed.indexOf("\\") !== -1) {
      return "/dashboard";
    }
    var clean = trimmed.split(/[?#]/)[0];
    var parts = clean.split("/");
    for (var i = 0; i < parts.length; i += 1) {
      var seg = parts[i];
      var decoded = seg;
      try { decoded = decodeURIComponent(seg); } catch (_) {}
      if (seg === "." || seg === ".." || decoded === "." || decoded === "..") {
        return "/dashboard";
      }
    }
    if (clean === "/" || clean === "/login" || clean === "/logout") {
      return "/dashboard";
    }
    return trimmed;
  }

  var themeBtn = byId("login-theme-btn");

  function applyTheme(dark) {
    document.documentElement.classList.add("theme-switching");
    document.body.classList.toggle("dark", dark);
    if (themeBtn) {
      themeBtn.textContent = dark ? "Light" : "Dark";
      themeBtn.setAttribute("aria-pressed", dark ? "true" : "false");
      themeBtn.setAttribute("aria-label", dark ? "Switch to light theme" : "Switch to dark theme");
      themeBtn.setAttribute("title", dark ? "Switch to light theme" : "Switch to dark theme");
    }
    void document.body.offsetHeight;
    document.documentElement.classList.remove("theme-switching");
  }

  (function initTheme() {
    var dark = false;
    try {
      var savedTheme = localStorage.getItem("gw_theme") || localStorage.getItem("tg_theme");
      if (savedTheme === "dark") {
        dark = true;
      } else if (savedTheme === "light") {
        dark = false;
      } else if (window.matchMedia && window.matchMedia("(prefers-color-scheme: dark)").matches) {
        dark = true;
      }
    } catch (_) {}
    applyTheme(dark);
  })();

  if (themeBtn) {
    themeBtn.addEventListener("click", function() {
      var dark = !document.body.classList.contains("dark");
      applyTheme(dark);
      try {
        var val = dark ? "dark" : "light";
        localStorage.setItem("gw_theme", val);
        localStorage.setItem("tg_theme", val);
      } catch (_) {}
    });
  }

  var params = new URLSearchParams(window.location.search);
  var nextInput = byId("login-next");
  var rawNext = params.get("next") || (nextInput && nextInput.value) || "";
  var nextPath = sanitizeNext(rawNext);
  if (nextInput) {
    nextInput.value = nextPath;
  }

  var form = byId("login-form");
  var usernameInput = byId("login-username");
  var passwordInput = byId("login-password");
  var confirmGroup = byId("confirm-password-group");
  var confirmInput = byId("login-password-confirm");
  var submitBtn = byId("login-submit-btn");
  var errBox = byId("login-error");
  var okBox = byId("login-success");
  var setupBanner = byId("login-setup-banner");
  var heading = byId("login-heading");
  var subtitle = byId("login-subtitle");
  var modeBadge = byId("login-mode-badge");
  var togglePwBtn = byId("toggle-pw-btn");

  var needsSetup = false;

  function showError(msg) {
    if (!errBox) return;
    errBox.textContent = msg;
    errBox.classList.remove("is-hidden");
    if (okBox) okBox.classList.add("is-hidden");
  }

  function showSuccess(msg) {
    if (!okBox) return;
    okBox.textContent = msg;
    okBox.classList.remove("is-hidden");
    if (errBox) errBox.classList.add("is-hidden");
  }

  function clearMessages() {
    if (errBox) errBox.classList.add("is-hidden");
    if (okBox) okBox.classList.add("is-hidden");
  }

  if (params.get("error") === "invalid") {
    showError("Invalid username or password.");
  }

  if (togglePwBtn && passwordInput) {
    togglePwBtn.addEventListener("click", function() {
      var isPw = passwordInput.type === "password";
      passwordInput.type = isPw ? "text" : "password";
      if (confirmInput) {
        confirmInput.type = isPw ? "text" : "password";
      }
      togglePwBtn.textContent = isPw ? "Hide" : "Show";
      togglePwBtn.setAttribute("aria-label", isPw ? "Hide password" : "Show password");
    });
  }

  function setSetupMode(enabled, defaultUsername) {
    needsSetup = enabled;
    if (setupBanner) setupBanner.classList.toggle("is-hidden", !enabled);
    if (confirmGroup) confirmGroup.classList.toggle("is-hidden", !enabled);
    if (confirmInput) confirmInput.required = enabled;
    if (modeBadge) modeBadge.textContent = enabled ? "Initial Setup" : "UI Authentication";
    if (heading) heading.textContent = enabled ? "Create Admin Account" : "Sign in to Gateway UI";
    if (subtitle) {
      subtitle.textContent = enabled
        ? "Set an administrator username and password to secure all gateway web interfaces."
        : "Enter your administrator credentials to access the dashboard, studios, and module UIs.";
    }
    if (submitBtn) submitBtn.textContent = enabled ? "Create Account & Sign In" : "Sign In";
    if (passwordInput) {
      passwordInput.setAttribute("autocomplete", enabled ? "new-password" : "current-password");
    }
    if (enabled && usernameInput && !usernameInput.value && defaultUsername) {
      usernameInput.value = defaultUsername;
    }
  }

  function refreshAuthStatus(fallbackToSignIn) {
    var controller = typeof AbortController === "function" ? new AbortController() : null;
    var timedOut = false;
    var timerId = setTimeout(function() {
      timedOut = true;
      if (controller) controller.abort();
    }, 8000);

    var fetchOpts = { headers: { "Accept": "application/json" } };
    if (controller) fetchOpts.signal = controller.signal;

    return fetch("/api/v1/auth/status", fetchOpts)
      .then(function(res) { return res.json(); })
      .then(function(data) {
        clearTimeout(timerId);
        if (data && data.authenticated) {
          // Let the server issue the redirect: GET /login with a valid session 302s to its
          // server-side sanitized `next`, so no client-controlled value drives navigation.
          window.location.reload();
          return data;
        }
        if (data && data.needs_setup) {
          setSetupMode(true, data.default_username || "admin");
        } else {
          setSetupMode(false, "");
        }
        return data;
      })
      .catch(function() {
        clearTimeout(timerId);
        if (fallbackToSignIn) {
          setSetupMode(false, "");
          if (timedOut) {
            showError("Status check timed out. You may retry signing in or reload the page.");
          }
        }
        return null;
      });
  }

  var statusPending = true;
  if (submitBtn) {
    submitBtn.disabled = true;
  }

  refreshAuthStatus(true).then(function() {
    statusPending = false;
    if (submitBtn) {
      submitBtn.disabled = false;
    }
  });

  if (form) {
    form.addEventListener("submit", function(ev) {
      ev.preventDefault();
      if (statusPending) {
        return;
      }
      clearMessages();

      var username = usernameInput ? usernameInput.value.trim() : "";
      var password = passwordInput ? passwordInput.value : "";

      if (!username) {
        showError("Username is required.");
        if (usernameInput) usernameInput.focus();
        return;
      }
      if (!password) {
        showError("Password is required.");
        if (passwordInput) passwordInput.focus();
        return;
      }
      if (needsSetup) {
        if (password.length < 8) {
          showError("Password must be at least 8 characters.");
          if (passwordInput) passwordInput.focus();
          return;
        }
        var confirmPw = confirmInput ? confirmInput.value : "";
        if (password !== confirmPw) {
          showError("Passwords do not match.");
          if (confirmInput) confirmInput.focus();
          return;
        }
      }

      if (submitBtn) {
        submitBtn.disabled = true;
        submitBtn.textContent = needsSetup ? "Creating account..." : "Signing in...";
      }

      var wasSetup = needsSetup;
      var endpoint = wasSetup ? "/api/v1/auth/setup" : "/api/v1/auth/login";
      var submitController = typeof AbortController === "function" ? new AbortController() : null;
      var submitTimedOut = false;
      var submitTimer = setTimeout(function() {
        submitTimedOut = true;
        if (submitController) submitController.abort();
      }, 15000);
      var submitOpts = {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          "Accept": "application/json"
        },
        body: JSON.stringify({
          username: username,
          password: password,
          next: nextPath
        })
      };
      if (submitController) submitOpts.signal = submitController.signal;

      fetch(endpoint, submitOpts)
        .then(function(res) {
          return res.text().then(function(text) {
            clearTimeout(submitTimer);
            var json = {};
            try { json = text ? JSON.parse(text) : {}; } catch (_) {}
            return { ok: res.ok, status: res.status, json: json };
          });
        })
        .then(function(result) {
          if (!result.ok) {
            var msg = (result.json.error && result.json.error.message) || result.json.message || ("Authentication failed (HTTP " + result.status + ")");
            showError(msg);
            if (wasSetup && result.status === 503 && result.json && result.json.session_expired === true) {
              setSetupMode(false, "");
              if (submitBtn) {
                submitBtn.disabled = false;
                submitBtn.textContent = "Sign In";
              }
              return;
            }
            if (wasSetup || result.status === 409) {
              statusPending = true;
              refreshAuthStatus(false).then(function() {
                statusPending = false;
                if (submitBtn) {
                  submitBtn.disabled = false;
                  submitBtn.textContent = needsSetup ? "Create Account & Sign In" : "Sign In";
                }
              });
              return;
            }
            if (submitBtn) {
              submitBtn.disabled = false;
              submitBtn.textContent = needsSetup ? "Create Account & Sign In" : "Sign In";
            }
            return;
          }
          showSuccess("Authenticated. Redirecting...");
          // Navigate only to the server-sanitized `next` from the auth response.
          var target = sanitizeNext(result.json && result.json.next);
          window.location.replace(target);
        })
        .catch(function(err) {
          clearTimeout(submitTimer);
          showError(
            submitTimedOut
              ? "Request timed out before the server responded. Please retry."
              : ("Network error: " + err.message)
          );
          if (wasSetup) {
            statusPending = true;
            refreshAuthStatus(false).then(function() {
              statusPending = false;
              if (submitBtn) {
                submitBtn.disabled = false;
                submitBtn.textContent = needsSetup ? "Create Account & Sign In" : "Sign In";
              }
            });
            return;
          }
          if (submitBtn) {
            submitBtn.disabled = false;
            submitBtn.textContent = needsSetup ? "Create Account & Sign In" : "Sign In";
          }
        });
    });
  }
})();
