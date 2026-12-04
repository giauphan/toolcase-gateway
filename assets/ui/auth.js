(function() {
  "use strict";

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
          if (checkController) checkController.abort();
        }, 5000);
        pendingAuthCheck = origFetch("/api/v1/auth/status", checkOpts)
          .then(function(r) { return r.ok ? r.json() : null; })
          .catch(function() { return null; })
          .then(function(data) {
            clearTimeout(checkTimer);
            pendingAuthCheck = null;
            if (!data || data.authenticated !== false || data.auth_enabled === false) {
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
        var url = typeof input === "string"
          ? input
          : (typeof URL !== "undefined" && input instanceof URL)
            ? input.href
            : (input && input.url) || "";
        var uiAuthRequired = res.headers && typeof res.headers.get === "function"
          && res.headers.get("X-Gateway-UI-Auth") === "required";
        var sameOrigin = false;
        try {
          var baseUrl = (typeof document !== "undefined" && document.baseURI) || window.location.href;
          var resolved = url ? new URL(url, baseUrl) : null;
          sameOrigin = Boolean(
            resolved
            && resolved.origin === window.location.origin
            && resolved.pathname.indexOf("/api/v1/auth/") !== 0
          );
        } catch (_) {}
        if (res.status === 401 && uiAuthRequired && sameOrigin) {
          confirmUnauthenticatedAndRedirect();
        }
        return res;
      });
    };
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
          if (logoutController) logoutController.abort();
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
            if (!res || !res.ok) {
              throw new Error("Sign out failed (HTTP " + (res ? res.status : "error") + ")");
            }
            window.location.assign("/login");
          })
          .catch(function(err) {
            clearTimeout(logoutTimer);
            logoutBtn.disabled = false;
            logoutBtn.textContent = origLabel;
            var msg = logoutTimedOut
              ? "Sign out timed out and could not be confirmed. Please retry."
              : ((err && err.message) ? err.message : "Failed to sign out. Please retry.");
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
          if (logoutBtn) logoutBtn.classList.add("u-hidden");
          if (userBadge) userBadge.classList.add("u-hidden");
          if (statusLabel) statusLabel.textContent = "UI auth disabled (GW_UI_AUTH_ENABLED=false)";
          return;
        }
        if (data.username && userBadge) {
          userBadge.textContent = data.username;
          userBadge.classList.remove("u-hidden");
        }
        if (logoutBtn) {
          logoutBtn.classList.remove("u-hidden");
        }
        if (statusLabel) {
          statusLabel.textContent = data.username
            ? ("Signed in as " + data.username + " · Session cookie active")
            : "UI authentication active";
        }
      })
      .catch(function() {
        // Ignore transient status probe failures
      });
  }

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", initSessionControls);
  } else {
    initSessionControls();
  }
})();
