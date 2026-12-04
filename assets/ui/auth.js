(function() {
  "use strict";

  function extractRequestUrl(input) {
    if (typeof input === "string") {
      return input;
    }
    if (typeof URL !== "undefined" && input instanceof URL) {
      return input.href;
    }
    return input?.url || "";
  }

  function isSameOriginNonAuthApi(url) {
    if (!url) return false;
    try {
      var baseUrl = (typeof document !== "undefined" && document.baseURI) || window.location.href;
      var resolved = new URL(url, baseUrl);
      return resolved.origin === window.location.origin
        && !resolved.pathname.startsWith("/api/v1/auth/");
    } catch (_) {
      // Malformed URL cannot match same-origin protected UI API routes.
      return false;
    }
  }

  // Intercept 401 responses from protected UI APIs and redirect to /login.
  if (typeof window.fetch === "function" && !window.__gwAuthFetchWrapped) {
    window.__gwAuthFetchWrapped = true;
    var origFetch = window.fetch.bind(window);
    var pendingAuthCheck = null;
    function confirmUnauthenticatedAndRedirect() {
      if (!pendingAuthCheck) {
        var checkController = typeof AbortController === "function" ? new AbortController() : null;
        var checkOpts = { headers: { "Accept": "application/json" } };
        if (checkController) checkOpts.signal = checkController.signal;
        var checkTimer = setTimeout(function() {
          checkController?.abort();
        }, 5000);
        pendingAuthCheck = origFetch("/api/v1/auth/status", checkOpts)
          .then(function(r) { return r.ok ? r.json() : null; })
          .catch(function() { return null; })
          .then(function(data) {
            clearTimeout(checkTimer);
            pendingAuthCheck = null;
            if (data?.authenticated !== false || data?.auth_enabled === false) {
              return;
            }
            var next = window.location.pathname + window.location.search + window.location.hash;
            window.location.assign("/login?next=" + encodeURIComponent(next || "/dashboard"));
          });
      }
      return pendingAuthCheck;
    }

    window.fetch = function(input, init) {
      return origFetch(input, init).then(function(res) {
        var url = extractRequestUrl(input);
        var uiAuthRequired = typeof res.headers?.get === "function"
          && res.headers.get("X-Gateway-UI-Auth") === "required";
        if (res.status === 401 && uiAuthRequired && isSameOriginNonAuthApi(url)) {
          confirmUnauthenticatedAndRedirect();
        }
        return res;
      });
    };
  }

  function formatLogoutFailureMessage(err, logoutTimedOut) {
    if (logoutTimedOut) {
      return "Sign out timed out and could not be confirmed. Please retry.";
    }
    return err?.message || "Failed to sign out. Please retry.";
  }

  function initSessionControls() {
    var userBadge = document.getElementById("ui-auth-user");
    var logoutBtn = document.getElementById("ui-logout-btn");
    var statusLabel = document.getElementById("ui-auth-status-text");
    var signOutStarted = false;

    if (logoutBtn) {
      var origLabel = logoutBtn.textContent || "Sign out";
      logoutBtn.addEventListener("click", function() {
        signOutStarted = true;
        logoutBtn.disabled = true;
        logoutBtn.textContent = "Signing out...";
        var logoutController = typeof AbortController === "function" ? new AbortController() : null;
        var logoutTimedOut = false;
        var logoutTimer = setTimeout(function() {
          logoutTimedOut = true;
          logoutController?.abort();
        }, 10000);
        var logoutOpts = {
          method: "POST",
          headers: { "Content-Type": "application/json", "Accept": "application/json" },
          body: "{}"
        };
        if (logoutController) logoutOpts.signal = logoutController.signal;

        fetch("/api/v1/auth/logout", logoutOpts)
          .then(function(res) {
            clearTimeout(logoutTimer);
            if (!res?.ok) {
              throw new Error("Sign out failed (HTTP " + (res ? res.status : "error") + ")");
            }
            window.location.assign("/login");
          })
          .catch(function(err) {
            clearTimeout(logoutTimer);
            logoutBtn.disabled = false;
            logoutBtn.textContent = origLabel;
            var msg = formatLogoutFailureMessage(err, logoutTimedOut);
            if (statusLabel) {
              statusLabel.textContent = msg;
            }
            var toast = document.getElementById("toast");
            if (toast) {
              toast.textContent = msg;
              toast.classList.add("toast-err", "is-visible");
              toast.classList.remove("is-hidden", "toast-success");
            } else {
              logoutBtn.title = msg;
            }
          });
      });
    }

    fetch("/api/v1/auth/status", { headers: { "Accept": "application/json" } })
      .then(function(res) { return res.ok ? res.json() : null; })
      .then(function(data) {
        if (!data || signOutStarted) return;
        if (!data.auth_enabled) {
          logoutBtn?.classList.add("u-hidden");
          userBadge?.classList.add("u-hidden");
          if (statusLabel) statusLabel.textContent = "UI auth disabled (GW_UI_AUTH_ENABLED=false)";
          return;
        }
        if (data.username && userBadge) {
          userBadge.textContent = data.username;
          userBadge.classList.remove("u-hidden");
        }
        logoutBtn?.classList.remove("u-hidden");
        if (statusLabel) {
          statusLabel.textContent = data.username
            ? ("Signed in as " + data.username + " · Session cookie active")
            : "UI authentication active";
        }
      })
      .catch(function() {
        // Ignore transient status probe failures.
      });
  }

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", initSessionControls);
  } else {
    initSessionControls();
  }
})();
