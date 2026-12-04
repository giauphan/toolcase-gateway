(function() {
  "use strict";

  function byId(id) {
    return document.getElementById(id);
  }

  function hasInvalidNextPrefix(trimmed) {
    return !trimmed.startsWith("/")
      || trimmed.startsWith("//")
      || trimmed.startsWith("/\\")
      || trimmed.includes("\\");
  }

  function isDotTraversalSegment(seg) {
    var decoded = seg;
    try {
      decoded = decodeURIComponent(seg);
    } catch (_) {
      // Malformed percent escape stays literal for traversal comparison.
    }
    return seg === "." || seg === ".." || decoded === "." || decoded === "..";
  }

  function sanitizeNext(raw) {
    if (!raw || typeof raw !== "string") return "/dashboard";
    var trimmed = raw.trim();
    if (!trimmed || /[\u0000-\u001f\u007f]/.test(trimmed) || hasInvalidNextPrefix(trimmed)) {
      return "/dashboard";
    }
    var clean = trimmed.split(/[?#]/)[0];
    for (var seg of clean.split("/")) {
      if (isDotTraversalSegment(seg)) {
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
    document.body.getBoundingClientRect();
    document.documentElement.classList.remove("theme-switching");
  }

  function resolveInitialDark() {
    try {
      var savedTheme = localStorage.getItem("gw_theme") || localStorage.getItem("tg_theme");
      if (savedTheme === "dark") return true;
      if (savedTheme === "light") return false;
    } catch (_) {
      // Ignore storage access restrictions in private browsing modes.
    }
    return Boolean(window.matchMedia?.("(prefers-color-scheme: dark)")?.matches);
  }

  applyTheme(resolveInitialDark());

  if (themeBtn) {
    themeBtn.addEventListener("click", function() {
      var dark = !document.body.classList.contains("dark");
      applyTheme(dark);
      try {
        var val = dark ? "dark" : "light";
        localStorage.setItem("gw_theme", val);
        localStorage.setItem("tg_theme", val);
      } catch (_) {
        // Ignore storage write restrictions in private browsing modes.
      }
    });
  }

  var params = new URLSearchParams(window.location.search);
  var nextInput = byId("login-next");
  var rawNext = params.get("next") || nextInput?.value || "";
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

  function idleSubmitLabel() {
    return needsSetup ? "Create Account & Sign In" : "Sign In";
  }

  function restoreSubmitButton() {
    if (!submitBtn) return;
    submitBtn.disabled = false;
    submitBtn.textContent = idleSubmitLabel();
  }

  if (params.get("error") === "invalid") {
    showError("Invalid username or password.");
  }

  if (togglePwBtn && passwordInput) {
    togglePwBtn.addEventListener("click", function() {
      var isPw = passwordInput.type === "password";
      var nextType = isPw ? "text" : "password";
      passwordInput.type = nextType;
      if (confirmInput) {
        confirmInput.type = nextType;
      }
      togglePwBtn.textContent = isPw ? "Hide" : "Show";
      togglePwBtn.setAttribute("aria-label", isPw ? "Hide password" : "Show password");
    });
  }

  function setTextIfPresent(el, text) {
    if (el) el.textContent = text;
  }

  function setSetupMode(enabled, defaultUsername) {
    needsSetup = enabled;
    setupBanner?.classList.toggle("is-hidden", !enabled);
    confirmGroup?.classList.toggle("is-hidden", !enabled);
    if (confirmInput) confirmInput.required = enabled;
    setTextIfPresent(modeBadge, enabled ? "Initial Setup" : "UI Authentication");
    setTextIfPresent(heading, enabled ? "Create Admin Account" : "Sign in to Gateway UI");
    setTextIfPresent(
      subtitle,
      enabled
        ? "Set an administrator username and password to secure all gateway web interfaces."
        : "Enter your administrator credentials to access the dashboard, studios, and module UIs."
    );
    setTextIfPresent(submitBtn, idleSubmitLabel());
    passwordInput?.setAttribute("autocomplete", enabled ? "new-password" : "current-password");
    if (enabled && usernameInput && !usernameInput.value && defaultUsername) {
      usernameInput.value = defaultUsername;
    }
  }

  function refreshAuthStatus(fallbackToSignIn) {
    var controller = typeof AbortController === "function" ? new AbortController() : null;
    var timedOut = false;
    var timerId = setTimeout(function() {
      timedOut = true;
      controller?.abort();
    }, 8000);

    var fetchOpts = { headers: { "Accept": "application/json" } };
    if (controller) fetchOpts.signal = controller.signal;

    return fetch("/api/v1/auth/status", fetchOpts)
      .then(function(res) { return res.json(); })
      .then(function(data) {
        clearTimeout(timerId);
        if (data?.authenticated) {
          // Let the server issue the redirect: GET /login with a valid session 302s to its
          // server-side sanitized `next`, so no client-controlled value drives navigation.
          window.location.reload();
          return data;
        }
        if (data?.needs_setup) {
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

  function finishPendingRefresh() {
    statusPending = false;
    restoreSubmitButton();
  }

  refreshAuthStatus(true)
    .then(function() {
      statusPending = false;
      if (submitBtn) {
        submitBtn.disabled = false;
      }
    })
    .catch(function() {
      // Fallback already handled inside refreshAuthStatus.
      statusPending = false;
      if (submitBtn) {
        submitBtn.disabled = false;
      }
    });

  function validateCredentialsForm(username, password) {
    if (!username) {
      showError("Username is required.");
      usernameInput?.focus();
      return false;
    }
    if (!password) {
      showError("Password is required.");
      passwordInput?.focus();
      return false;
    }
    if (!needsSetup) {
      return true;
    }
    if (password.length < 8) {
      showError("Password must be at least 8 characters.");
      passwordInput?.focus();
      return false;
    }
    var confirmPw = confirmInput ? confirmInput.value : "";
    if (password !== confirmPw) {
      showError("Passwords do not match.");
      confirmInput?.focus();
      return false;
    }
    return true;
  }

  function parseAuthJsonResponse(res, submitTimer) {
    return res.text().then(function(text) {
      clearTimeout(submitTimer);
      var json = {};
      if (text) {
        try {
          json = JSON.parse(text);
        } catch (_) {
          // Non-JSON error body falls back to HTTP status message.
        }
      }
      return { ok: res.ok, status: res.status, json: json };
    });
  }

  function handleFailedAuthResult(result, wasSetup) {
    var msg = result.json?.error?.message
      || result.json?.message
      || ("Authentication failed (HTTP " + result.status + ")");
    showError(msg);
    if (wasSetup && result.status === 503 && result.json?.session_expired === true) {
      setSetupMode(false, "");
      restoreSubmitButton();
      return null;
    }
    if (wasSetup || result.status === 409) {
      statusPending = true;
      return refreshAuthStatus(false).then(finishPendingRefresh);
    }
    restoreSubmitButton();
    return null;
  }

  function submitCredentials(ev) {
    ev.preventDefault();
    if (statusPending) {
      return;
    }
    clearMessages();

    var username = usernameInput ? usernameInput.value.trim() : "";
    var password = passwordInput ? passwordInput.value : "";
    if (!validateCredentialsForm(username, password)) {
      return;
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
      submitController?.abort();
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
        return parseAuthJsonResponse(res, submitTimer);
      })
      .then(function(result) {
        if (!result.ok) {
          return handleFailedAuthResult(result, wasSetup);
        }
        showSuccess("Authenticated. Redirecting...");
        // Navigate only to the server-sanitized `next` from the auth response.
        var target = sanitizeNext(result.json?.next);
        window.location.replace(target);
        return null;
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
          return refreshAuthStatus(false).then(finishPendingRefresh);
        }
        restoreSubmitButton();
        return null;
      })
      .catch(function() {
        // Defensive terminal handler if status recovery rejects unexpectedly.
        finishPendingRefresh();
      });
  }

  if (form) {
    form.addEventListener("submit", submitCredentials);
  }
})();
