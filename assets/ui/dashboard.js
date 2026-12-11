(function() {
  "use strict";

  function byId(id) {
    return document.getElementById(id);
  }

  function escapeHtml(str) {
    if (!str) return "";
    return String(str)
      .replaceAll("&", "&amp;")
      .replaceAll("<", "&lt;")
      .replaceAll(">", "&gt;")
      .replaceAll('"', "&quot;")
      .replaceAll("'", "&#39;");
  }

  function parseJsonSafely(text) {
    if (!text) return {};
    try {
      return JSON.parse(text);
    } catch (_) {
      return {};
    }
  }

  function postJson(url, payload) {
    return fetch(url, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(payload)
    }).then(function(res) {
      return res.text().then(function(text) {
        return { ok: res.ok, status: res.status, json: parseJsonSafely(text) };
      });
    });
  }

  function setMessageVisible(element, visible) {
    if (element) {
      element.classList.toggle("is-visible", visible);
      element.classList.toggle("is-hidden", !visible);
    }
  }

  let toastTimer = 0;
  function showToast(message, isError, durationMs) {
    const el = byId("toast");
    if (!el) return;
    el.textContent = message;
    el.classList.toggle("toast-err", Boolean(isError));
    el.classList.toggle("toast-success", !isError && isError !== undefined);
    setMessageVisible(el, true);
    clearTimeout(toastTimer);
    const duration = durationMs || (isError ? 4500 : 3800);
    toastTimer = setTimeout(function() {
      setMessageVisible(el, false);
      el.classList.remove("toast-err", "toast-success");
    }, duration);
  }

  function sendBrowserNotification(title, body) {
    if (typeof window !== "undefined" && "Notification" in window) {
      if (Notification.permission === "granted") {
        try {
          new Notification(title, { body: body, icon: "/favicon.ico" });
        } catch (e) {
          // Ignore notification display failures
        }
      } else if (Notification.permission === "default") {
        void Notification.requestPermission().catch(function() {
          // Ignore notification permission request rejection
        });
      }
    }
  }

  // DOM Elements
  const omniTarget = byId("omni-target");
  const omniDesc = byId("omni-desc");
  const jevStatus = byId("jev-status");
  const jevDesc = byId("jev-desc");
  const openrouterStatus = byId("openrouter-status");
  const openrouterDesc = byId("openrouter-desc");
  const museStatus = byId("muse-status");
  const museDesc = byId("muse-desc");

  // Gateway Config Form
  const cfgForm = byId("config-form");
  const cfgHost = byId("cfg-host");
  const cfgPort = byId("cfg-port");
  const cfgDefaultModel = byId("cfg-default-model");
  const cfgTimeout = byId("cfg-timeout");
  const cfgFallbacks = byId("cfg-fallbacks");
  const saveCfgBtn = byId("save-cfg-btn");
  const cfgOkMsg = byId("cfg-ok-msg");
  const cfgErrMsg = byId("cfg-err-msg");

  // Muse Config Form
  const museForm = byId("muse-form");
  const cfgMuseBase = byId("cfg-muse-base");
  const cfgMuseWs = byId("cfg-muse-ws");
  const cfgMuseVmid = byId("cfg-muse-vmid");
  const cfgMuseToken = byId("cfg-muse-token");
  const cfgMuseNotary = byId("cfg-muse-notary");
  const cfgMuseCookie = byId("cfg-muse-cookie");
  const hintToken = byId("hint-token");
  const hintNotary = byId("hint-notary");
  const hintCookie = byId("hint-cookie");
  const cfgMuseVideoPrompt = byId("cfg-muse-video-prompt");
  const cfgMuseApprovalMode = byId("cfg-muse-approval-mode");
  const cfgMuseApprovalDestinations = byId("cfg-muse-approval-destinations");
  const cfgMuseApprovalTypes = byId("cfg-muse-approval-types");
  const cfgMuseApprovalTimeout = byId("cfg-muse-approval-timeout");
  const cfgMuseAutoCleanup = byId("cfg-muse-auto-cleanup");
  const cfgMuseThreadRetention = byId("cfg-muse-thread-retention");
  const cfgMuseCleanupInterval = byId("cfg-muse-cleanup-interval");
  const cfgMuseMaxConcurrent = byId("cfg-muse-max-concurrent");
  const cfgMuseCooldown = byId("cfg-muse-cooldown");
  const cfgMuseSessionTtl = byId("cfg-muse-session-ttl");
  const cfgMuseQueueWorkers = byId("cfg-muse-queue-workers");
  const cfgMuseMaxQueue = byId("cfg-muse-max-queue");
  const cfgMusePoolWait = byId("cfg-muse-pool-wait");
  const cfgMuseRotationStrategy = byId("cfg-muse-rotation-strategy");
  const cfgMuseRoundRobin = byId("cfg-muse-round-robin");
  const cfgMuseProxy = byId("cfg-muse-proxy");
  const runMuseCleanupBtn = byId("run-muse-cleanup-btn");
  const museCleanupMsg = byId("muse-cleanup-msg");
  const saveMuseBtn = byId("save-muse-btn");
  const museOkMsg = byId("muse-ok-msg");
  const museErrMsg = byId("muse-err-msg");
  const museHarFile = byId("muse-har-file");
  const museHarAccountLabel = byId("muse-har-account-label");
  const museHarOkMsg = byId("muse-har-ok-msg");
  const museHarErrMsg = byId("muse-har-err-msg");
  const musePoolCountBadge = byId("muse-pool-count-badge");
  const musePoolTbody = byId("muse-pool-tbody");
  const musePoolAddForm = byId("muse-pool-add-form");
  const musePoolLabelInput = byId("muse-pool-label-input");
  const musePoolCookiesInput = byId("muse-pool-cookies-input");
  const musePoolAddBtn = byId("muse-pool-add-btn");
  const musePoolResetAllBtn = byId("muse-pool-reset-all-btn");
  const musePoolOkMsg = byId("muse-pool-ok-msg");
  const musePoolErrMsg = byId("muse-pool-err-msg");

  // Accounts Form & Table
  const tableBody = byId("accounts-tbody");
  const countBadge = byId("accounts-count-badge");
  const addForm = byId("accounts-form");
  const keysInput = byId("jev-keys-input");
  const labelInput = byId("jev-label-input");
  const providerSelect = byId("provider-select");
  const submitBtn = byId("add-accounts-btn");
  const okMsg = byId("accounts-ok-msg");
  const errMsg = byId("accounts-err-msg");

  // Jev Config Form
  const jevConfigForm = byId("jev-config-form");
  const cfgJevBase = byId("cfg-jev-base");
  const cfgJevOrBase = byId("cfg-jev-or-base");
  const cfgJevOrModel = byId("cfg-jev-or-model");
  const cfgJevOrFallbackModels = byId("cfg-jev-or-fallbacks");
  const cfgJevOrEnabled = byId("cfg-jev-or-enabled");
  const cfgJevCooldown = byId("cfg-jev-cooldown");
  const saveJevBtn = byId("save-jev-btn");
  const jevOkMsg = byId("jev-ok-msg");
  const jevErrMsg = byId("jev-err-msg");

  // Modules Section
  const modulesTbody = byId("modules-tbody");
  const modulesCardsWrap = byId("modules-cards-wrap");
  const modulesTableWrap = byId("modules-table-wrap");
  const modulesSearch = byId("modules-search");
  const modulesStatusFilter = byId("modules-status-filter");
  const modulesKindFilter = byId("modules-kind-filter");
  const modulesFeedback = byId("modules-feedback");
  const moduleActionDialog = byId("module-action-dialog");
  const moduleActionDescription = byId("module-action-description");
  const moduleActionConfirm = byId("module-action-confirm");
  const moduleDetailDialog = byId("module-detail-dialog");
  const moduleDetailContent = byId("module-detail-content");
  const modulesCountBadge = byId("modules-count-badge");
  const listModeBtn = byId("listMode");
  const cardModeBtn = byId("cardMode");

  const upgradeQueuePill = byId("upgrade-queue-pill");
  const upgradeQueuePillText = byId("upgrade-queue-pill-text");
  const upgradeQueueDialog = byId("upgrade-queue-dialog");
  const upgradeQueueList = byId("upgrade-queue-list");
  const upgradeQueueEmpty = byId("upgrade-queue-empty");
  const upgradeQueueClearBtn = byId("upgrade-queue-clear");
  const modulesQueueStatus = byId("modules-queue-status");
  const modulesQueueStatusMsg = byId("modules-queue-status-msg");
  const modulesQueueViewBtn = byId("modules-queue-view-btn");

  let allModules = [];
  let renderedModules = [];
  let allCatalogItems = [];
  let pendingModuleAction = null;
  const moduleRequestsInFlight = new Set();

  // Catalog Section
  const catalogGrid = byId("catalog-grid");
  const customInstallDetails = byId("custom-install-details");
  const customInstallBtn = byId("customInstall");
  const installForm = byId("install-module-form");
  const modSource = byId("mod-source");
  const modZipFile = byId("mod-zip-file");
  const modId = byId("mod-id");
  const modName = byId("mod-name");
  const modNamespace = byId("mod-namespace");
  const modEntrypoint = byId("mod-entrypoint");
  const modCaps = byId("mod-caps");
  const installBtn = byId("install-module-btn");
  const validateModuleBtn = byId("validate-module-btn");
  const modValCard = byId("mod-val-card");
  const modValBadge = byId("mod-val-badge");
  const modValDetails = byId("mod-val-details");
  const modOkMsg = byId("mod-ok-msg");
  const modErrMsg = byId("mod-err-msg");

  // Navigation and Views
  const views = {
    overview: byId("view-overview"),
    modules: byId("view-modules"),
    catalog: byId("view-catalog"),
    providers: byId("view-providers"),
    accounts: byId("view-accounts"),
    mcp: byId("view-mcp"),
    studios: byId("view-studios"),
    settings: byId("view-settings"),
  };

  const breadcrumbMap = {
    overview: "Gateway / Overview",
    modules: "Gateway / Apps / Installed Modules",
    catalog: "Gateway / Apps / Module Catalog",
    providers: "Gateway / Providers",
    accounts: "Gateway / Accounts",
    mcp: "Gateway / MCP",
    studios: "Gateway / Studios",
    settings: "Gateway / Settings",
  };

  const ROUTE_ALIASES = {
    overview: "overview",
    modules: "modules",
    "modules-section": "modules",
    catalog: "catalog",
    "module-catalog": "catalog",
    providers: "providers",
    "provider-settings": "providers",
    "muse-settings": "providers",
    accounts: "accounts",
    "accounts-settings": "accounts",
    mcp: "mcp",
    "mcp-section": "mcp",
    studios: "studios",
    "studios-section": "studios",
    settings: "settings",
    "settings-section": "settings"
  };

  function normalizeRoute(hash) {
    const raw = (hash || "").replace(/^#/, "").trim().toLowerCase();
    return ROUTE_ALIASES[raw] || "overview";
  }

  function navigateTo(viewKey, tabKey) {
    const key = normalizeRoute(viewKey);
    Object.keys(views).forEach(function(k) {
      if (views[k]) {
        const isTarget = k === key;
        views[k].classList.toggle("visible", isTarget);
      }
    });

    if (key === "providers" && tabKey) {
      switchProviderTab(tabKey);
    }

    const currentTab = (key === "providers")
      ? (tabKey || (function() {
          const activeTabEl = document.querySelector("#provider-tabline .tab.active");
          return activeTabEl ? activeTabEl.dataset.provider : "omni";
        })())
      : null;

    const navItems = document.querySelectorAll(".navitem, .ui-nav-link");
    navItems.forEach(function(item) {
      let active = false;
      if (item.dataset.go === key) {
        if (key === "providers" && item.dataset.tab) {
          active = item.dataset.tab === currentTab;
        } else if (key === "providers" && !item.dataset.tab) {
          active = true;
        } else {
          active = true;
        }
      }
      item.classList.toggle("active", active);
      if (active) item.setAttribute("aria-current", "page");
      else item.removeAttribute("aria-current");
    });

    const breadcrumb = byId("dashboard-breadcrumb");
    if (breadcrumb) {
      const label = breadcrumbMap[key] || "Gateway / Overview";
      const parts = label.split(" / ");
      const last = parts.pop();
      breadcrumb.innerHTML = escapeHtml(parts.join(" / ")) + " / <span class=\"breadactive\">" + escapeHtml(last) + "</span>";
    }

    const sidebar = byId("sidebar");
    const backdrop = byId("sidebar-backdrop");
    const menubtn = byId("menubtn");
    if (sidebar) sidebar.classList.remove("open");
    if (backdrop) backdrop.classList.remove("open");
    if (menubtn) menubtn.setAttribute("aria-expanded", "false");

    window.scrollTo(0, 0);
  }

  function switchProviderTab(providerId) {
    const tabs = document.querySelectorAll(".tabline .tab");
    tabs.forEach(function(tab) {
      const active = tab.dataset.provider === providerId;
      tab.classList.toggle("active", active);
      tab.setAttribute("aria-selected", active ? "true" : "false");
    });

    document.querySelectorAll(".provider-panel").forEach(function(panel) {
      const isCurrent = panel.id === ("panel-" + providerId);
      panel.classList.toggle("is-hidden", !isCurrent);
    });

    const currentViewIsProviders = views.providers?.classList.contains("visible");
    if (currentViewIsProviders) {
      document.querySelectorAll("#sidebar-pinned-modules .navitem").forEach(function(item) {
        const active = item.dataset.tab === providerId;
        item.classList.toggle("active", active);
        if (active) item.setAttribute("aria-current", "page");
        else item.removeAttribute("aria-current");
      });
    }
  }

  // Module view mode toggling (List vs Cards)
  function setModuleViewMode(mode) {
    if (listModeBtn) {
      listModeBtn.classList.toggle("selected", mode === "list");
      listModeBtn.setAttribute("aria-pressed", mode === "list" ? "true" : "false");
    }
    if (cardModeBtn) {
      cardModeBtn.classList.toggle("selected", mode === "card");
      cardModeBtn.setAttribute("aria-pressed", mode === "card" ? "true" : "false");
    }
    if (modulesTableWrap) modulesTableWrap.hidden = mode !== "list";
    if (modulesCardsWrap) modulesCardsWrap.hidden = mode !== "card";
    filterModules();
  }

  function initToolbarAndNavigation() {
    if (listModeBtn) listModeBtn.onclick = function() { setModuleViewMode("list"); };
    if (cardModeBtn) cardModeBtn.onclick = function() { setModuleViewMode("card"); };

    // Provider tabs wiring
    document.querySelectorAll(".tabline .tab").forEach(function(btn) {
      btn.addEventListener("click", function() {
        if (btn.dataset.provider) {
          switchProviderTab(btn.dataset.provider);
        }
      });
    });

    // Theme toggle (synced across all gateway UI pages via gw_theme + legacy tg_theme)
    const themebtn = byId("themebtn");
    function applyDashboardTheme(isDark) {
      document.documentElement.classList.add("theme-switching");
      document.body.classList.toggle("dark", isDark);
      if (themebtn) {
        themebtn.textContent = isDark ? "Light" : "Dark";
        themebtn.setAttribute("aria-pressed", isDark ? "true" : "false");
        themebtn.setAttribute("aria-label", isDark ? "Switch to light theme" : "Switch to dark theme");
        themebtn.setAttribute("title", isDark ? "Switch to light theme" : "Switch to dark theme");
      }
      document.body.getBoundingClientRect();
      document.documentElement.classList.remove("theme-switching");
    }

    if (themebtn) {
      themebtn.onclick = function() {
        const nextDark = !document.body.classList.contains("dark");
        applyDashboardTheme(nextDark);
        try {
          const val = nextDark ? "dark" : "light";
          localStorage.setItem("gw_theme", val);
          localStorage.setItem("tg_theme", val);
        } catch (_) {
          // Ignore storage write restrictions in private browsing modes.
        }
      };
    }

    // Restore saved theme (falling back to system preference when unset)
    function resolveInitialDashboardTheme() {
      try {
        const saved = localStorage.getItem("gw_theme") || localStorage.getItem("tg_theme");
        if (saved === "dark") return true;
        if (saved === "light") return false;
      } catch (_) {
        // Ignore storage read restrictions in private browsing modes.
      }
      return Boolean(window.matchMedia?.("(prefers-color-scheme: dark)")?.matches);
    }
    applyDashboardTheme(resolveInitialDashboardTheme());

    // Mobile drawer button & backdrop
    const menubtn = byId("menubtn");
    const sidebarBackdrop = byId("sidebar-backdrop");
    function setSidebarOpen(isOpen) {
      const sidebar = byId("sidebar");
      if (sidebar) sidebar.classList.toggle("open", isOpen);
      if (sidebarBackdrop) sidebarBackdrop.classList.toggle("open", isOpen);
      if (menubtn) menubtn.setAttribute("aria-expanded", isOpen ? "true" : "false");
    }
    if (menubtn) {
      menubtn.onclick = function() {
        const sidebar = byId("sidebar");
        setSidebarOpen(Boolean(sidebar && !sidebar.classList.contains("open")));
      };
    }
    if (sidebarBackdrop) {
      sidebarBackdrop.addEventListener("click", function() {
        setSidebarOpen(false);
      });
    }

    // Apps button
    const appsbtn = byId("appsbtn");
    if (appsbtn) {
      appsbtn.onclick = function() {
        window.location.hash = "catalog";
        navigateTo("catalog");
      };
    }

    // Custom module button in catalog
    if (customInstallBtn && customInstallDetails) {
      customInstallBtn.onclick = function() {
        customInstallDetails.open = true;
        customInstallDetails.scrollIntoView({ behavior: "smooth" });
      };
    }

    // Top Search with ⌘ K shortcut
    const topsearch = byId("topsearch");
    if (topsearch) {
      topsearch.addEventListener("keydown", function(e) {
        if (e.key === "Enter") {
          const val = topsearch.value.trim();
          if (modulesSearch) modulesSearch.value = val;
          window.location.hash = "modules";
          navigateTo("modules");
          filterModules();
        }
      });
    }
  }

  document.addEventListener("keydown", function(e) {
    if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "k") {
      e.preventDefault();
      if (topsearch) topsearch.focus();
    }
    if (e.key === "Escape") {
      const sidebar = byId("sidebar");
      const backdrop = byId("sidebar-backdrop");
      const menubtn = byId("menubtn");
      if (sidebar) sidebar.classList.remove("open");
      if (backdrop) backdrop.classList.remove("open");
      if (menubtn) menubtn.setAttribute("aria-expanded", "false");
    }
  });

  // Global link handling for data-go navigation
  document.addEventListener("click", function(e) {
    const goEl = e.target.closest("[data-go]");
    if (goEl) {
      const target = goEl.dataset.go;
      const tab = goEl.dataset.tab;
      window.location.hash = target;
      navigateTo(target, tab);
      return;
    }

    const toggleBtn = e.target.closest(".module-toggle");
    if (toggleBtn) {
      requestModuleStateChange(toggleBtn.dataset.moduleId, toggleBtn.dataset.enable === "true");
      return;
    }

    const remBtn = e.target.closest(".module-remove");
    if (remBtn) {
      requestModuleRemoval(remBtn.dataset.moduleId);
      return;
    }

    const upgBtn = e.target.closest(".module-upgrade");
    if (upgBtn) {
      requestModuleUpgrade(upgBtn.dataset.moduleId);
      return;
    }

    const updateAllBtn = e.target.closest("#modules-update-all-btn");
    if (updateAllBtn) {
      requestUpdateAllModules();
      return;
    }

    const testBtn = e.target.closest(".module-test");
    if (testBtn) {
      testModule(testBtn.dataset.moduleId, testBtn);
      return;
    }

    const detailBtn = e.target.closest(".module-detail");
    if (detailBtn) {
      showModuleDetail(detailBtn.dataset.moduleId);
      return;
    }

    const tabBtn = e.target.closest(".tabline .tab");
    if (tabBtn?.dataset?.provider) {
      switchProviderTab(tabBtn.dataset.provider);
      return;
    }

    const moveBtn = e.target.closest(".module-move");
    if (moveBtn?.dataset?.moduleId && moveBtn?.dataset?.direction) {
      window.updateModulePosition(moveBtn.dataset.moduleId, { direction: moveBtn.dataset.direction });
    }
  });

  document.addEventListener("change", function(e) {
    const posSelect = e.target.closest(".module-pos-select");
    if (posSelect?.dataset?.moduleId) {
      window.updateModulePosition(posSelect.dataset.moduleId, { menu_position: posSelect.value });
      return;
    }

    const harInput = e.target.closest(".dynamic-har-file");
    if (harInput?.files?.[0] && harInput?.dataset?.harEndpoint) {
      const file = harInput.files[0];
      const modId = harInput.dataset.moduleId || "module";
      file.text().then(function(rawText) {
        return fetch(harInput.dataset.harEndpoint, {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: rawText
        });
      })
      .then(function(r) { return r.json().then(function(j) { return { ok: r.ok, json: j }; }); })
      .then(function(res) {
        if (!res.ok) {
          showToast(res.json.error?.message || res.json.message || "HAR import failed", true);
        } else {
          showToast(res.json.message || ("Imported HAR for " + modId), false);
          loadOverview();
        }
      })
      .catch(function(err) {
        showToast("HAR import failed: " + err.message, true);
      })
      .finally(function() {
        harInput.value = "";
      });
    }
  });

  // Module filter inputs
  [modulesSearch, modulesStatusFilter, modulesKindFilter].forEach(function(control) {
    if (control) {
      control.addEventListener("input", filterModules);
      control.addEventListener("change", filterModules);
    }
  });

  const upgradeQueue = {
    items: [],
    activeItem: null,

    isBusy: function(id) {
      return this.items.some(function(item) {
        return item.id === id && (item.status === "queued" || item.status === "upgrading");
      });
    },

    getItem: function(id) {
      for (let i = this.items.length - 1; i >= 0; i--) {
        if (this.items[i].id === id) return this.items[i];
      }
      return null;
    },

    enqueue: function(id, source, branch, opts) {
      const cleanId = (id || "").trim();
      if (!cleanId) return;

      if (this.isBusy(cleanId)) {
        showToast("Module '" + cleanId + "' is already in the upgrade queue.", false);
        return;
      }

      sendBrowserNotification("Upgrade Queued", "Module '" + cleanId + "' added to upgrade queue.");

      const item = {
        id: cleanId,
        source: (source || "").trim(),
        branch: (branch || "").trim(),
        status: "queued",
        queuedAt: Date.now(),
        startedAt: null,
        completedAt: null,
        version: null,
        error: null,
        catalogButton: opts?.catalogButton || null,
      };

      this.items.push(item);
      moduleRequestsInFlight.add(cleanId);

      showToast("Module '" + cleanId + "' added to upgrade queue.", false);
      if (views.modules?.classList.contains("visible")) {
        showModulesFeedback("Module '" + cleanId + "' queued for upgrade. You can navigate away freely.", false);
      }

      this.renderQueueUI();
      renderModules(renderedModules, true);
      renderCatalog(allCatalogItems);

      this.processNext();
    },

    processNext: function() {
      if (this.activeItem) return;

      const nextItem = this.items.find(function(i) { return i.status === "queued"; });
      if (!nextItem) {
        this.renderQueueUI();
        return;
      }

      this.activeItem = nextItem;
      nextItem.status = "upgrading";
      nextItem.startedAt = Date.now();

      this.renderQueueUI();
      renderModules(renderedModules, true);
      renderCatalog(allCatalogItems);

      const payload = { id: nextItem.id };
      if (nextItem.source) payload.source = nextItem.source;
      if (nextItem.branch) payload.branch = nextItem.branch;

      postJson("/api/v1/dashboard/modules/upgrade", payload)
        .then((result) => {
          moduleRequestsInFlight.delete(nextItem.id);
          nextItem.completedAt = Date.now();
          if (result.ok) {
            nextItem.status = "completed";
            nextItem.version = result.json.version || result.json.module?.version || "latest";
            this.handleSuccess(nextItem);
          } else if (result.status === 409 && (result.json.message || "").includes("currently being upgraded")) {
            moduleRequestsInFlight.add(nextItem.id);
            nextItem.status = "upgrading";
            nextItem.startedAt = nextItem.startedAt || Date.now();
            nextItem.error = null;
            showToast("Module '" + nextItem.id + "' is currently being upgraded on server. Waiting for completion...", false, 4000);
            this.startPolling();
          } else {
            nextItem.status = "failed";
            nextItem.error = result.json.message || ("HTTP " + result.status);
            this.handleFailure(nextItem);
          }
        })
        .catch((err) => {
          moduleRequestsInFlight.delete(nextItem.id);
          nextItem.completedAt = Date.now();
          nextItem.status = "failed";
          nextItem.error = err.message || "Network error";
          this.handleFailure(nextItem);
        })
        .finally(() => {
          this.activeItem = null;
          this.renderQueueUI();
          renderModules(renderedModules, true);
          renderCatalog(allCatalogItems);
          this.processNext();
        });
    },

    handleSuccess: function(item) {
      const msg = "Module '" + item.id + "' upgraded successfully to version " + item.version + ".";
      showToast(msg, false, 5000);
      sendBrowserNotification("Module Upgraded Successfully", msg);

      if (views.modules?.classList.contains("visible")) {
        showModulesFeedback(msg, false);
      }

      if (item.catalogButton) {
        item.catalogButton.disabled = false;
        item.catalogButton.textContent = "Upgrade";
      }

      loadOverview();
    },

    handleFailure: function(item) {
      const msg = "Failed to upgrade module '" + item.id + "': " + item.error;
      showToast(msg, true, 6000);
      sendBrowserNotification("Module Upgrade Failed", msg);

      if (views.modules?.classList.contains("visible")) {
        showModulesFeedback(msg, true);
      }

      if (item.catalogButton) {
        item.catalogButton.disabled = false;
        item.catalogButton.textContent = "Upgrade";
      }
    },

    clearCompleted: function() {
      this.items = this.items.filter(function(i) {
        return i.status === "queued" || i.status === "upgrading";
      });
      this.renderQueueUI();
    },

    renderQueueUI: function() {
      const active = this.items.filter(function(i) { return i.status === "upgrading"; });
      const queued = this.items.filter(function(i) { return i.status === "queued"; });
      const completed = this.items.filter(function(i) { return i.status === "completed"; });
      const failed = this.items.filter(function(i) { return i.status === "failed"; });

      renderQueuePill(active, queued, completed, failed);
      renderQueueBanner(active, queued);
      renderQueueList(this.items);
    },

    pollTimer: null,

    startPolling: function() {
      if (this.pollTimer) return;
      this.pollTimer = setInterval(() => {
        this.syncWithServer();
      }, 2000);
    },

    stopPolling: function() {
      if (this.pollTimer) {
        clearInterval(this.pollTimer);
        this.pollTimer = null;
      }
    },

    syncWithServer: function() {
      fetch("/api/v1/dashboard/modules/upgrade/status")
        .then(function(r) { return r.json(); })
        .then((data) => {
          if (!data?.ok) return;
          const serverInFlight = Array.isArray(data.in_flight) ? data.in_flight : [];
          let changed = false;

          serverInFlight.forEach((id) => {
            const existing = this.getItem(id);
            if (!existing || (existing.status !== "upgrading" && existing.status !== "queued")) {
              if (existing) {
                existing.status = "upgrading";
                existing.startedAt = existing.startedAt || Date.now();
              } else {
                this.items.push({
                  id: id,
                  source: "",
                  branch: "",
                  status: "upgrading",
                  queuedAt: Date.now(),
                  startedAt: Date.now(),
                  completedAt: null,
                  version: null,
                  error: null,
                });
              }
              moduleRequestsInFlight.add(id);
              changed = true;
            }
          });

          let hasFinished = false;
          this.items.forEach((item) => {
            if (item.status === "upgrading" && !serverInFlight.includes(item.id) && this.activeItem?.id !== item.id) {
              const currentMod = allModules.find(function(m) { return m.id === item.id; });
              if (currentMod?.version) {
                item.version = currentMod.version;
              }
              item.status = "completed";
              item.completedAt = Date.now();
              moduleRequestsInFlight.delete(item.id);
              changed = true;
              hasFinished = true;
            }
          });

          if (changed) {
            this.renderQueueUI();
            renderModules(renderedModules, true);
            renderCatalog(allCatalogItems);
          }

          if (hasFinished) {
            loadOverview();
          }

          if (serverInFlight.length > 0) {
            this.startPolling();
          } else {
            this.stopPolling();
          }
        })
        .catch(function() {});
    }
  };

  function renderQueuePill(active, queued, completed, failed) {
    if (!upgradeQueuePill || !upgradeQueuePillText) return;
    const totalActive = active.length + queued.length;
    if (totalActive > 0) {
      upgradeQueuePill.classList.remove("u-hidden", "has-completed", "has-failed");
      upgradeQueuePill.classList.add("has-active");
      const activeId = active[0]?.id || queued[0]?.id;
      const queuedText = queued.length > 0 ? (" (+" + queued.length + " queued)") : "";
      upgradeQueuePillText.textContent = "Upgrading " + activeId + queuedText;
      return;
    }
    if (failed.length > 0) {
      upgradeQueuePill.classList.remove("u-hidden", "has-active", "has-completed");
      upgradeQueuePill.classList.add("has-failed");
      upgradeQueuePillText.textContent = failed.length + " upgrade" + (failed.length > 1 ? "s" : "") + " failed";
      return;
    }
    if (completed.length > 0) {
      upgradeQueuePill.classList.remove("u-hidden", "has-active", "has-failed");
      upgradeQueuePill.classList.add("has-completed");
      upgradeQueuePillText.textContent = completed.length + " upgrade" + (completed.length > 1 ? "s" : "") + " done";
      return;
    }
    upgradeQueuePill.classList.add("u-hidden");
    upgradeQueuePill.classList.remove("has-active", "has-completed", "has-failed");
  }

  function renderQueueBanner(active, queued) {
    if (!modulesQueueStatus || !modulesQueueStatusMsg) return;
    if (active.length + queued.length > 0) {
      modulesQueueStatus.classList.remove("u-hidden");
      const activeName = active[0] ? ("Upgrading '" + active[0].id + "'...") : "Module upgrades queued";
      const countInfo = queued.length > 0 ? (" — " + queued.length + " more in queue") : "";
      modulesQueueStatusMsg.textContent = activeName + countInfo;
    } else {
      modulesQueueStatus.classList.add("u-hidden");
    }
  }

  function getQueueItemStatusMeta(item) {
    switch (item.status) {
      case "upgrading":
        return {
          pill: "<span class=\"pill accent\"><span class=\"queue-icon-spin\">⟳</span> Upgrading...</span>",
          meta: "Started " + new Date(item.startedAt || item.queuedAt).toLocaleTimeString()
        };
      case "queued":
        return {
          pill: "<span class=\"pill warning\">Queued</span>",
          meta: "Queued " + new Date(item.queuedAt).toLocaleTimeString()
        };
      case "completed":
        return {
          pill: "<span class=\"pill good\">✓ v" + escapeHtml(item.version || "latest") + "</span>",
          meta: "Completed " + new Date(item.completedAt).toLocaleTimeString()
        };
      case "failed":
        return {
          pill: "<span class=\"pill danger\" title=\"" + escapeHtml(item.error || "Error") + "\">✕ Failed</span>",
          meta: escapeHtml(item.error || "Unknown error")
        };
      default:
        return { pill: "", meta: "" };
    }
  }

  function renderQueueItemHtml(item) {
    const details = getQueueItemStatusMeta(item);
    return "<div class=\"queue-item\">" +
      "<div class=\"queue-item-left\">" +
        "<span class=\"queue-item-id\">" + escapeHtml(item.id) + "</span>" +
        "<span class=\"queue-item-meta\">" + details.meta + "</span>" +
      "</div>" +
      "<div class=\"queue-item-badge\">" + details.pill + "</div>" +
    "</div>";
  }

  function renderQueueList(items) {
    if (!upgradeQueueList || !upgradeQueueEmpty) return;
    if (items.length === 0) {
      upgradeQueueEmpty.classList.remove("u-hidden");
      upgradeQueueList.classList.add("u-hidden");
      upgradeQueueList.innerHTML = "";
      return;
    }
    upgradeQueueEmpty.classList.add("u-hidden");
    upgradeQueueList.classList.remove("u-hidden");
    upgradeQueueList.innerHTML = items.slice().reverse().map(renderQueueItemHtml).join("");
  }

  window.upgradeQueue = upgradeQueue;

  function initUpgradeQueueDialog() {
    if (upgradeQueuePill && upgradeQueueDialog) {
      upgradeQueuePill.addEventListener("click", function() {
        upgradeQueue.renderQueueUI();
        upgradeQueueDialog.showModal();
      });
    }
    if (modulesQueueViewBtn && upgradeQueueDialog) {
      modulesQueueViewBtn.addEventListener("click", function() {
        upgradeQueue.renderQueueUI();
        upgradeQueueDialog.showModal();
      });
    }
    if (upgradeQueueClearBtn) {
      upgradeQueueClearBtn.addEventListener("click", function() {
        upgradeQueue.clearCompleted();
      });
    }
  }

  function initModuleActionDialog() {
    if (!moduleActionDialog) return;
    ["module-action-source", "module-action-branch"].forEach(function(fieldId) {
      byId(fieldId)?.addEventListener("keydown", function(ev) {
        if (ev.key === "Enter") {
          ev.preventDefault();
          moduleActionConfirm?.click();
        }
      });
    });
    moduleActionDialog.addEventListener("close", function() {
      const action = pendingModuleAction;
      pendingModuleAction = null;
      const upgradeInputs = byId("module-action-upgrade-inputs");
      if (upgradeInputs) upgradeInputs.classList.add("u-hidden");
      if (moduleActionDialog.returnValue !== "confirm" || !action) return;
      if (action.kind === "remove") {
        window.removeModule(action.id);
      } else if (action.kind === "upgrade") {
        const sourceVal = byId("module-action-source")?.value;
        const branchVal = byId("module-action-branch")?.value;
        window.upgradeModule(action.id, sourceVal, branchVal);
      } else {
        window.toggleModule(action.id, action.enable);
      }
    });
  }

  function showModulesFeedback(message, isError) {
    if (!modulesFeedback) return;
    modulesFeedback.textContent = message;
    modulesFeedback.dataset.state = isError ? "error" : "success";
    showToast(message, isError);
  }

  function filterModules() {
    const query = modulesSearch ? modulesSearch.value.trim().toLowerCase() : "";
    const status = modulesStatusFilter ? modulesStatusFilter.value : "all";
    const kind = modulesKindFilter ? modulesKindFilter.value : "all";
    const filtered = allModules.filter(function(module) {
      const searchable = [module.id, module.name, module.namespace]
        .concat(module.capabilities || [])
        .join(" ")
        .toLowerCase();
      return (!query || searchable.includes(query))
        && (status === "all" || module.status === status)
        && (kind === "all" || module.kind === kind);
    });
    renderModules(filtered, true);
  }

  function requestModuleStateChange(id, enable) {
    if (!id || !moduleActionDialog) return;
    pendingModuleAction = { id: id, enable: enable, kind: 'state' };
    const upgradeInputs = byId("module-action-upgrade-inputs");
    if (upgradeInputs) upgradeInputs.classList.add("u-hidden");
    moduleActionDescription.textContent = enable
      ? 'Enable this module? Its registered routes will accept requests again.'
      : 'Disable this module? Its registered routes will fail closed with HTTP 503 until it is re-enabled.';
    moduleActionConfirm.textContent = enable ? 'Enable module' : 'Disable module';
    moduleActionDialog.returnValue = '';
    moduleActionDialog.showModal();
  }

  function requestModuleRemoval(id) {
    if (!id || !moduleActionDialog) return;
    pendingModuleAction = { id: id, kind: 'remove' };
    const upgradeInputs = byId("module-action-upgrade-inputs");
    if (upgradeInputs) upgradeInputs.classList.add("u-hidden");
    moduleActionDescription.textContent = 'Remove this personal module? This removes its installed files and cannot be undone.';
    moduleActionConfirm.textContent = 'Remove module';
    moduleActionDialog.returnValue = '';
    moduleActionDialog.showModal();
  }

  function requestModuleUpgrade(id) {
    if (!id || !moduleActionDialog) return;
    pendingModuleAction = { id: id, kind: 'upgrade' };
    const module = renderedModules.find(function(candidate) { return candidate.id === id; });
    const knownSource = module?.source || "";
    moduleActionDescription.textContent = knownSource
      ? "Upgrade module '" + id + "' to its latest version from source '" + knownSource + "'? Existing configuration and credentials will be preserved."
      : "Upgrade module '" + id + "' to its latest version? Existing configuration and credentials will be preserved.";
    moduleActionConfirm.textContent = 'Upgrade module';

    const upgradeInputs = byId("module-action-upgrade-inputs");
    const sourceField = byId("module-action-source");
    const branchField = byId("module-action-branch");
    if (upgradeInputs) {
      upgradeInputs.classList.remove("u-hidden");
      if (sourceField) sourceField.value = knownSource;
      if (branchField) branchField.value = "";
    }

    moduleActionDialog.returnValue = '';
    moduleActionDialog.showModal();
  }

  function requestUpdateAllModules() {
    const personalMods = allModules.filter(function(m) { return m.kind !== "builtin"; });
    if (!personalMods.length) {
      showToast("No personal modules are installed.", false);
      return;
    }

    const eligible = personalMods.filter(function(m) {
      const qItem = upgradeQueue.getItem(m.id);
      if (qItem && (qItem.status === "queued" || qItem.status === "upgrading")) {
        return false;
      }
      const catItem = allCatalogItems.find(function(c) { return c.id === m.id; });
      return Boolean(m.source || (catItem && catItem.source));
    });

    if (!eligible.length) {
      const busyCount = personalMods.filter(function(m) {
        const qItem = upgradeQueue.getItem(m.id);
        return qItem && (qItem.status === "queued" || qItem.status === "upgrading");
      }).length;
      if (busyCount > 0) {
        showToast("All eligible modules are already queued or being upgraded.", false);
      } else {
        showToast("No installed personal modules have an upgrade source configured.", false);
      }
      return;
    }

    const moduleNames = eligible.map(function(m) { return m.name || m.id; }).join(", ");
    const confirmMsg = "Upgrade " + eligible.length + " module" + (eligible.length > 1 ? "s" : "") +
      " (" + moduleNames + ") to their latest versions? Existing configuration and credentials will be preserved.";

    if (!window.confirm(confirmMsg)) return;

    let queuedCount = 0;
    eligible.forEach(function(m) {
      const catItem = allCatalogItems.find(function(c) { return c.id === m.id; });
      const source = m.source || (catItem ? catItem.source : null);
      upgradeQueue.enqueue(m.id, source, null);
      queuedCount++;
    });

    showToast(queuedCount + " module" + (queuedCount > 1 ? "s" : "") + " added to upgrade queue.", false);
    if (views.modules?.classList.contains("visible")) {
      showModulesFeedback(queuedCount + " module" + (queuedCount > 1 ? "s" : "") + " queued for upgrade. You can track progress in the queue.", false);
    }
  }

  window.updateAllModules = requestUpdateAllModules;

  function showModuleDetail(id) {
    const module = renderedModules.find(function(candidate) { return candidate.id === id; });
    if (!module || !moduleDetailDialog || !moduleDetailContent) return;

    const capabilities = module.capabilities?.length
      ? module.capabilities.map(function(c) {
          return "<span class=\"cap\">" + escapeHtml(c) + "</span>";
        }).join(" ")
      : "<span class=\"hint\">None declared</span>";

    const providers = module.providers?.length
      ? module.providers.map(function(p) {
          const subRoute = p.prefix || (module.namespace.replace(/\/$/, "") + (p.subpath || ""));
          return "<li><strong>" + escapeHtml(p.id) + "</strong> (" + escapeHtml(p.name || p.kind || "provider") + ") · " +
            "<code>" + escapeHtml(subRoute) + "</code> · " +
            "<span class=\"pill " + (p.status === "enabled" ? "good" : "gray") + "\">" + escapeHtml(p.status) + "</span></li>";
        }).join("")
      : "<li>No nested sub-providers</li>";

    const tabTarget = module.settings_tab || (module.id === "omniroute" ? "omni" : module.id);
    const cfgUrl = module.config_url || ("/modules/" + module.id + "/config");
    const docUrl = module.doc_url || ("/modules/" + module.id + "/doc");
    const dashUrl = (module.kind !== "builtin" && module.namespace && module.namespace.startsWith("/custom/"))
      ? (module.namespace.replace(/\/+$/, "") + "/ui")
      : null;

    moduleDetailContent.innerHTML =
      "<div class=\"formgroup\">" +
        "<div><strong>Module ID:</strong> " + escapeHtml(module.id) + "</div>" +
        "<div><strong>Display Name:</strong> " + escapeHtml(module.name) + "</div>" +
        "<div><strong>Kind:</strong> <span class=\"pill gray\">" + escapeHtml(module.kind) + "</span></div>" +
        (module.version ? ("<div><strong>Version:</strong> <span class=\"pill gray\">" + escapeHtml(module.version) + "</span></div>") : "") +
        (module.source ? ("<div><strong>Source:</strong> <code>" + escapeHtml(module.source) + "</code></div>") : "") +
        "<div><strong>Route Namespace:</strong> <code>" + escapeHtml(module.namespace) + "</code></div>" +
        "<div><strong>Documentation Path / URL:</strong> <a href=\"" + escapeHtml(docUrl) + "\" target=\"_blank\" rel=\"noopener noreferrer\"><code>" + escapeHtml(docUrl) + "</code> ↗</a></div>" +
        (module.doc_content ? ("<div style=\"margin-top:6px;\"><strong>Document Block:</strong><pre style=\"max-height:120px;overflow-y:auto;background:#0d1017;padding:8px 12px;border-radius:6px;border:1px solid #232a3b;font-size:0.8rem;white-space:pre-wrap;margin-top:4px;color:#cbd5e1;\">" + escapeHtml(module.doc_content) + "</pre></div>") : "") +
        "<div><strong>Status:</strong> <span class=\"pill " + (module.status === "enabled" ? "good" : "gray") + "\">" + escapeHtml(module.status) + "</span></div>" +
        "<div><strong>Capabilities:</strong><br>" + capabilities + "</div>" +
        "<div><strong>Nested Providers:</strong><ul>" + providers + "</ul></div>" +
        "<div class=\"btns\" style=\"margin-top:12px;\">" +
          "<button class=\"btn module-test\" data-module-id=\"" + escapeHtml(module.id) + "\">Test Module</button> " +
          (module.kind !== "builtin" ? ("<button class=\"btn module-upgrade\" data-module-id=\"" + escapeHtml(module.id) + "\">Upgrade Module</button> ") : "") +
          "<a class=\"btn primary btn-primary\" data-go=\"providers\" data-tab=\"" + escapeHtml(tabTarget) + "\" href=\"#provider-settings\">Configure in Provider Settings</a> " +
          "<a class=\"btn\" href=\"" + escapeHtml(docUrl) + "\" target=\"_blank\" rel=\"noopener noreferrer\">View Docs ↗</a> " +
          (dashUrl ? ("<a class=\"btn primary btn-primary\" href=\"" + escapeHtml(dashUrl) + "\" target=\"_blank\" rel=\"noopener noreferrer\">Open Dashboard ↗</a> ") : "") +
          "<a class=\"btn\" href=\"" + escapeHtml(cfgUrl) + "\">Open Standalone UI Config ↗</a>" +
        "</div>" +
      "</div>";

    moduleDetailDialog.showModal();
  }

  function renderMenuPositionOptions(currentPos) {
    const positions = [
      { id: "providers", label: "Menu: Providers" },
      { id: "sidebar", label: "Menu: Sidebar" },
      { id: "studios", label: "Menu: Studios" },
      { id: "hidden", label: "Menu: Hidden" }
    ];
    return positions.map(function(p) {
      return "<option value=\"" + p.id + "\"" + (currentPos === p.id ? " selected" : "") + ">" + p.label + "</option>";
    }).join("");
  }

  function getUpgradeButtonState(qItem, busyAttr) {
    if (qItem?.status === "upgrading") {
      return {
        label: "Upgrading...",
        busy: " disabled aria-busy=\"true\"",
        title: "Module upgrade in progress"
      };
    }
    if (qItem?.status === "queued") {
      return {
        label: "Queued",
        busy: " disabled",
        title: "Module queued for upgrade"
      };
    }
    return {
      label: "Upgrade",
      busy: busyAttr,
      title: "Upgrade module to latest version"
    };
  }

  function renderPersonalModuleActions(moduleId, busyAttr) {
    const qItem = upgradeQueue.getItem(moduleId);
    const upg = getUpgradeButtonState(qItem, busyAttr);
    return " <button class=\"btn module-upgrade\" data-module-id=\"" + escapeHtml(moduleId) + "\"" + upg.busy + " title=\"" + escapeHtml(upg.title) + "\">" + escapeHtml(upg.label) + "</button>" +
      " <button class=\"btn module-remove\" data-module-id=\"" + escapeHtml(moduleId) + "\"" + busyAttr + ">Remove</button>";
  }

  function formatQueueStatusPill(qItem) {
    if (qItem?.status === "upgrading") {
      return " <span class=\"pill accent\"><span class=\"queue-icon-spin\">⟳</span> Upgrading...</span>";
    }
    if (qItem?.status === "queued") {
      return " <span class=\"pill warning\">Queued</span>";
    }
    return "";
  }

  function renderModuleActions(m, isBuiltin, isEnabled, isBusy) {
    const busyAttr = isBusy ? " disabled" : "";
    const toggleAction = isEnabled ? "false" : "true";
    const toggleLabel = isEnabled ? "Disable" : "Enable";
    const toggleBtn = "<button class=\"btn module-toggle\" data-module-id=\"" + escapeHtml(m.id) + "\" data-enable=\"" + toggleAction + "\"" + busyAttr + ">" + toggleLabel + "</button>";
    const tabTarget = m.settings_tab || (m.id === "omniroute" ? "omni" : m.id);
    const cfgUrl = m.config_url || ("/modules/" + m.id + "/config");
    const docUrl = m.doc_url || ("/modules/" + m.id + "/doc");
    const curPos = m.menu_position || "providers";
    const posOptions = renderMenuPositionOptions(curPos);
    const posSelect = " <select class=\"field module-pos-select\" data-module-id=\"" + escapeHtml(m.id) + "\" aria-label=\"Menu position for " + escapeHtml(m.name) + "\"" + busyAttr + ">" +
      posOptions +
    "</select>";
    const orderBtns = " <button class=\"btn module-move\" data-module-id=\"" + escapeHtml(m.id) + "\" data-direction=\"up\" title=\"Move up in menu\"" + busyAttr + ">↑</button>" +
      " <button class=\"btn module-move\" data-module-id=\"" + escapeHtml(m.id) + "\" data-direction=\"down\" title=\"Move down in menu\"" + busyAttr + ">↓</button>";
    const dashUrl = (!isBuiltin && m.namespace && m.namespace.startsWith("/custom/"))
      ? (m.namespace.replace(/\/+$/, "") + "/ui")
      : null;
    const configBtns = " <a class=\"btn\" data-go=\"providers\" data-tab=\"" + escapeHtml(tabTarget) + "\" href=\"#provider-settings\">Settings</a>" +
      (dashUrl ? (" <a class=\"btn primary btn-primary\" href=\"" + escapeHtml(dashUrl) + "\" target=\"_blank\" rel=\"noopener noreferrer\" title=\"Open module dashboard (" + escapeHtml(dashUrl) + ")\">Dashboard ↗</a>") : "") +
      " <a class=\"btn\" href=\"" + escapeHtml(cfgUrl) + "\">UI Config ↗</a>";
    const docBtn = " <a class=\"btn module-doc-btn\" href=\"" + escapeHtml(docUrl) + "\" target=\"_blank\" rel=\"noopener noreferrer\" title=\"View documentation for " + escapeHtml(m.name) + "\">Docs ↗</a>";
    const testBtn = " <button class=\"btn module-test\" data-module-id=\"" + escapeHtml(m.id) + "\"" + busyAttr + " title=\"Test module execution and health\">Test</button>";
    const personalBtns = !isBuiltin ? renderPersonalModuleActions(m.id, busyAttr) : "";
    return toggleBtn + testBtn + configBtns + docBtn + posSelect + orderBtns + personalBtns;
  }

  function renderModules(modules, isFiltered) {
    renderedModules = modules;
    if (modulesCountBadge && !isFiltered) {
      const activeCount = modules.filter(function(m) { return m.status === "enabled"; }).length;
      modulesCountBadge.textContent = activeCount + " active";
    }

    if (!modules.length) {
      const emptyMsg = isFiltered ? "No modules match the current filters." : "No modules registered.";
      if (modulesTbody) {
        modulesTbody.innerHTML = "<tr><td colspan=\"8\" class=\"empty-hint\">" + emptyMsg + "</td></tr>";
      }
      if (modulesCardsWrap) {
        modulesCardsWrap.innerHTML = "<div class=\"empty-hint ui-grid-full\">" + emptyMsg + "</div>";
      }
      return;
    }

    // Render Table Mode
    if (modulesTbody) {
      modulesTbody.innerHTML = modules.map(function(m) {
        const isEnabled = m.status === "enabled";
        const isBuiltin = m.kind === "builtin";
        const isBusy = moduleRequestsInFlight.has(m.id);
        const caps = (m.capabilities || []).map(function(c) {
          return "<span class=\"cap\">" + escapeHtml(c) + "</span>";
        }).join("");

        const actionBtns = renderModuleActions(m, isBuiltin, isEnabled, isBusy);
        const versionStr = m.version ? ("v" + escapeHtml(m.version)) : "—";
        const qItem = upgradeQueue.getItem(m.id);
        const queuePill = formatQueueStatusPill(qItem);

        return "<tr>" +
          "<td><button class=\"name-link module-detail\" data-module-id=\"" + escapeHtml(m.id) + "\">" + escapeHtml(m.id) + "</button></td>" +
          "<td>" + escapeHtml(m.name) + queuePill + "</td>" +
          "<td><span class=\"pill gray\">" + versionStr + "</span></td>" +
          "<td><span class=\"pill " + (isBuiltin ? "gray" : "personal") + "\">" + escapeHtml(m.kind) + "</span></td>" +
          "<td><code>" + escapeHtml(m.namespace) + "</code></td>" +
          "<td>" + (caps || "<span class=\"hint\">None</span>") + "</td>" +
          "<td><span class=\"pill " + (isEnabled ? "good" : "gray") + "\">" + (isEnabled ? "Enabled" : "Disabled") + "</span></td>" +
          "<td>" + actionBtns + "</td>" +
        "</tr>";
      }).join("");
    }

    // Render Card Mode
    if (modulesCardsWrap) {
      modulesCardsWrap.innerHTML = modules.map(function(m) {
        const isEnabled = m.status === "enabled";
        const isBuiltin = m.kind === "builtin";
        const isBusy = moduleRequestsInFlight.has(m.id);
        const caps = (m.capabilities || []).map(function(c) {
          return "<span class=\"cap\">" + escapeHtml(c) + "</span>";
        }).join(" ");

        const actionBtns = renderModuleActions(m, isBuiltin, isEnabled, isBusy);
        const versionBadge = m.version ? (" <span class=\"pill gray\">v" + escapeHtml(m.version) + "</span>") : "";
        const qItem = upgradeQueue.getItem(m.id);
        const queuePill = formatQueueStatusPill(qItem);

        return "<div class=\"card catalogitem\">" +
          "<div class=\"catalogtitle\">" +
            "<button class=\"name-link module-detail\" data-module-id=\"" + escapeHtml(m.id) + "\">" + escapeHtml(m.name) + "</button> " +
            "<span class=\"pill " + (isBuiltin ? "gray" : "personal") + "\">" + escapeHtml(m.kind) + "</span>" +
            versionBadge +
            queuePill +
          "</div>" +
          "<div class=\"catalogdesc\"><code>" + escapeHtml(m.namespace) + "</code><br>" + (caps || "None") + "</div>" +
          "<div class=\"minirow\">" +
            "<span class=\"pill " + (isEnabled ? "good" : "gray") + "\">" + (isEnabled ? "Enabled" : "Disabled") + "</span>" +
            actionBtns +
          "</div>" +
        "</div>";
      }).join("");
    }
  }

  function renderCatalog(catalog) {
    if (!catalogGrid) return;
    if (!catalog?.length) {
      catalogGrid.innerHTML = "<div class=\"empty-hint ui-grid-full\">No catalog entries declared.</div>";
      return;
    }

    catalogGrid.innerHTML = catalog.map(function(item) {
      const isInstalled = allModules.some(function(m) {
        return m.id === item.id
          || (m.namespace && m.namespace.toLowerCase() === item.namespace?.toLowerCase())
          || (item.id === "tiktok-studio" && (m.namespace === "/tiktok" || m.id?.toLowerCase().includes("tiktok")));
      });
      const caps = (item.capabilities || []).map(function(c) {
        return "<span class=\"cap\">" + escapeHtml(c) + "</span>";
      }).join(" ");

      const sourceHtml = item.source
        ? ("<br><span class=\"hint\">Repo: <code>" + escapeHtml(item.source) + "</code></span>")
        : "";
      const versionBadge = item.version ? (" <span class=\"pill gray\">v" + escapeHtml(item.version) + "</span>") : "";

      const qItem = upgradeQueue.getItem(item.id);
      let upgBtnLabel = "Upgrade";
      let upgDisabled = "";
      if (qItem && (qItem.status === "upgrading" || qItem.status === "queued")) {
        upgBtnLabel = qItem.status === "upgrading" ? "Upgrading..." : "Queued";
        upgDisabled = " disabled";
        if (qItem.status === "upgrading") upgDisabled += " aria-busy=\"true\"";
      }

      const docUrl = item.doc_url || ("/modules/" + item.id + "/doc");
      const docLink = " <a class=\"btn catalog-doc-btn\" href=\"" + escapeHtml(docUrl) + "\" target=\"_blank\" rel=\"noopener noreferrer\" title=\"View documentation\">Docs ↗</a>";

      return "<div class=\"card catalogitem\">" +
        "<span class=\"pill gray\">Catalog template</span>" +
        versionBadge +
        "<div class=\"catalogtitle\">" + escapeHtml(item.name) + "</div>" +
        "<div class=\"catalogdesc\">" + escapeHtml(item.description) + "<br><code>" + escapeHtml(item.namespace) + "</code>" + sourceHtml + "<br>" + caps + "</div>" +
        "<div class=\"minirow\">" +
          (isInstalled
            ? "<span class=\"pill good\">Installed</span> <button class=\"btn catalog-upgrade-btn\" data-catalog-id=\"" + escapeHtml(item.id) + "\"" + upgDisabled + " title=\"Upgrade to latest version\">" + upgBtnLabel + "</button>"
            : "<button class=\"btn catalog-install-btn\" data-catalog-id=\"" + escapeHtml(item.id) + "\">Explore &amp; install</button>") +
          docLink +
        "</div>" +
      "</div>";
    }).join("");
  }

  // Catalog grid install click handler
  function initCatalogGrid() {
    if (!catalogGrid) return;
    catalogGrid.addEventListener("click", function(ev) {
      const upgBtn = ev.target.closest(".catalog-upgrade-btn");
      if (upgBtn) {
        const id = upgBtn.dataset.catalogId;
        if (!id) return;
        const catalogItem = allCatalogItems.find(function(c) { return c.id === id; });
        executeModuleUpgrade({ id: id, source: catalogItem?.source }, upgBtn);
        return;
      }
      const btn = ev.target.closest(".catalog-install-btn");
      if (!btn) return;
      const id = btn.dataset.catalogId;
      if (!id) return;
      btn.disabled = true;
      btn.textContent = "Installing...";
      executeModuleInstall({ id: id }, btn);
    });
  }

  function testModule(id, btn) {
    if (!id) return;
    const origText = btn ? btn.textContent : "Test";
    if (btn) {
      btn.disabled = true;
      btn.textContent = "Testing...";
    }
    showModulesFeedback("Testing module '" + id + "'...", false);
    postJson("/api/v1/dashboard/modules/test", { id: id })
      .then(function(result) {
        if (btn) {
          btn.disabled = false;
          btn.textContent = origText;
        }
        if (!result.ok) {
          const errMsg = result.json?.message || ("HTTP " + result.status);
          showModulesFeedback("Module test failed: " + errMsg, true);
        } else {
          const data = result.json;
          const latency = data.latency_ms != null ? (" (" + data.latency_ms + "ms)") : "";
          const msg = data.message || "Module is healthy";
          showModulesFeedback("Module '" + id + "' test " + (data.ok ? "passed" : "failed") + latency + ": " + msg, !data.ok);
        }
      })
      .catch(function(err) {
        if (btn) {
          btn.disabled = false;
          btn.textContent = origText;
        }
        showModulesFeedback("Network error testing module: " + err.message, true);
      });
  }

  function executeModuleUpgrade(payload, catalogButton) {
    upgradeQueue.enqueue(payload.id, payload.source, payload.branch, { catalogButton: catalogButton });
  }

  function executeModuleInstall(payload, catalogButton) {
    postJson("/api/v1/dashboard/modules/install", payload)
      .then(function(result) {
        if (catalogButton) {
          catalogButton.disabled = false;
          catalogButton.textContent = "Explore & install";
        }
        if (!result.ok) {
          const errorDetail = result.json.message || ("HTTP " + result.status);
          showModulesFeedback('Failed to install module: ' + errorDetail, true);
        } else {
          showModulesFeedback("Module '" + (result.json.module ? result.json.module.id : "package") + "' installed successfully.", false);
          loadOverview();
        }
      })
      .catch(function(err) {
        if (catalogButton) {
          catalogButton.disabled = false;
          catalogButton.textContent = "Explore & install";
        }
        showModulesFeedback('Network error: ' + err.message, true);
      });
  }

  function sendModuleRequest(id, endpoint, payload, initialMsg, successMsg, failPrefix) {
    moduleRequestsInFlight.add(id);
    renderModules(renderedModules, true);
    if (initialMsg) {
      showModulesFeedback(initialMsg, false);
    }

    postJson(endpoint, payload)
      .then(function(result) {
        moduleRequestsInFlight.delete(id);
        if (!result.ok) {
          const errorDetail = result.json.message || ("HTTP " + result.status);
          showModulesFeedback(failPrefix + ": " + errorDetail, true);
          renderModules(renderedModules, true);
        } else {
          showModulesFeedback(successMsg, false);
          loadOverview();
        }
      })
      .catch(function(err) {
        moduleRequestsInFlight.delete(id);
        renderModules(renderedModules, true);
        showModulesFeedback("Network error: " + err.message, true);
      });
  }

  window.toggleModule = function(id, enable) {
    sendModuleRequest(
      id,
      "/api/v1/dashboard/modules/state",
      { id: id, enabled: enable },
      (enable ? "Enabling" : "Disabling") + " module '" + id + "'...",
      "Module '" + id + "' is now " + (enable ? "enabled" : "disabled") + ".",
      "Failed to update module state"
    );
  };

  window.updateModulePosition = function(id, opts) {
    sendModuleRequest(
      id,
      "/api/v1/dashboard/modules/position",
      { id: id, ...opts },
      null,
      "Module '" + id + "' menu position updated.",
      "Failed to update module menu position"
    );
  };

  function renderDynamicConfigField(f, m, cfg) {
    const key = f.key;
    const label = f.label || key;
    const type = f.type || "text";
    const isSecret = Boolean(f.secret || type === "password");
    const inputId = "dyn-cfg-" + m.id + "-" + key;
    if (isSecret) {
      const masked = cfg["masked_" + key] || "";
      return "<div class=\"field-group formgroup\">" +
        "<label for=\"" + escapeHtml(inputId) + "\">" + escapeHtml(label) + "</label>" +
        "<input type=\"password\" id=\"" + escapeHtml(inputId) + "\" data-key=\"" + escapeHtml(key) + "\" data-type=\"password\" autocomplete=\"off\" placeholder=\"Leave empty to keep existing\">" +
        "<div class=\"hint\">" + escapeHtml(masked ? ("Current: " + masked) : "Current: not set") + "</div>" +
      "</div>";
    }
    if (type === "boolean") {
      const boolVal = cfg[key] !== undefined ? Boolean(cfg[key]) : (f.default !== false);
      return "<div class=\"field-group formgroup\">" +
        "<label for=\"" + escapeHtml(inputId) + "\">" + escapeHtml(label) + "</label>" +
        "<select id=\"" + escapeHtml(inputId) + "\" data-key=\"" + escapeHtml(key) + "\" data-type=\"boolean\">" +
          "<option value=\"true\"" + (boolVal ? " selected" : "") + ">Enabled</option>" +
          "<option value=\"false\"" + (!boolVal ? " selected" : "") + ">Disabled</option>" +
        "</select>" +
      "</div>";
    }
    if (type === "number") {
      let numVal = 30;
      if (cfg[key] != null) {
        numVal = cfg[key];
      } else if (f.default != null) {
        numVal = f.default;
      }
      return "<div class=\"field-group formgroup\">" +
        "<label for=\"" + escapeHtml(inputId) + "\">" + escapeHtml(label) + "</label>" +
        "<input type=\"number\" id=\"" + escapeHtml(inputId) + "\" data-key=\"" + escapeHtml(key) + "\" data-type=\"number\" value=\"" + escapeHtml(numVal) + "\">" +
      "</div>";
    }
    if (type === "textarea") {
      const strVal = cfg[key] != null ? String(cfg[key]) : "";
      return "<div class=\"field-group formgroup\" style=\"grid-column: 1 / -1;\">" +
        "<label for=\"" + escapeHtml(inputId) + "\">" + escapeHtml(label) + "</label>" +
        "<textarea id=\"" + escapeHtml(inputId) + "\" data-key=\"" + escapeHtml(key) + "\" data-type=\"textarea\" rows=\"4\" placeholder=\"" + escapeHtml(f.placeholder || "") + "\">" + escapeHtml(strVal) + "</textarea>" +
        (f.description ? ("<div class=\"hint\">" + escapeHtml(f.description) + "</div>") : "") +
      "</div>";
    }
    const strVal = cfg[key] != null ? String(cfg[key]) : "";
    return "<div class=\"field-group formgroup\">" +
      "<label for=\"" + escapeHtml(inputId) + "\">" + escapeHtml(label) + "</label>" +
      "<input type=\"text\" id=\"" + escapeHtml(inputId) + "\" data-key=\"" + escapeHtml(key) + "\" data-type=\"text\" value=\"" + escapeHtml(strVal) + "\" placeholder=\"" + escapeHtml(f.placeholder || "") + "\">" +
    "</div>";
  }

  function resolveDynamicHarEndpoint(schema, m) {
    if (!schema.har_endpoint) {
      return "";
    }
    if (schema.har_endpoint.startsWith(m.namespace)) {
      return schema.har_endpoint;
    }
    return m.namespace.replace(/\/$/, "") + "/v1/config/har";
  }

  function renderDynamicProviderMenus(modules, moduleConfigs) {
    const visibleModules = (modules || []).filter(function(m) {
      return (m.menu_position || "providers") !== "hidden";
    });

    // 1. Overview Provider Modules list
    const overviewList = byId("overview-provider-list");
    if (overviewList && visibleModules.length) {
      overviewList.innerHTML = visibleModules.map(function(m) {
        const tabKey = m.settings_tab || (m.id === "omniroute" ? "omni" : m.id);
        const icon = m.icon || "◫";
        const kindLabel = m.kind === "builtin" ? "Built-in" : "Personal";
        const desc = m.description || ("Routed at " + m.namespace);
        return "<a class=\"provider-row\" data-go=\"providers\" href=\"#provider-settings\" data-tab=\"" + escapeHtml(tabKey) + "\">" +
          "<div class=\"provider-icon\" aria-hidden=\"true\">" + escapeHtml(icon) + "</div>" +
          "<div class=\"provider-main\">" +
            "<div class=\"provider-name\">" + escapeHtml(m.name) + " <span class=\"pill gray\">" + escapeHtml(kindLabel) + "</span></div>" +
            "<div class=\"provider-desc\">" + escapeHtml(desc) + "</div>" +
          "</div>" +
          "<div class=\"provider-cta\" aria-hidden=\"true\">›</div>" +
        "</a>";
      }).join("");
    }

    // 2. Sidebar Pinned Modules
    const sidebarPinned = byId("sidebar-pinned-modules");
    if (sidebarPinned) {
      const pinned = (modules || []).filter(function(m) {
        return m.menu_position === "sidebar";
      });
      if (!pinned.length) {
        sidebarPinned.innerHTML = "";
      } else {
        const activeTabEl = document.querySelector("#provider-tabline .tab.active");
        const currentTab = activeTabEl ? activeTabEl.dataset.provider : "omni";
        const isProvidersView = views.providers?.classList.contains("visible");

        sidebarPinned.innerHTML = "<div class=\"sidebar-label ui-sidebar-label\">PINNED PROVIDERS</div>" +
          pinned.map(function(m) {
            const tabKey = m.settings_tab || (m.id === "omniroute" ? "omni" : m.id);
            const icon = m.icon || "◫";
            const displayName = m.short_name || m.name;
            const isActive = isProvidersView && currentTab === tabKey;
            return "<a class=\"navitem ui-nav-link" + (isActive ? " active" : "") + "\" data-go=\"providers\" data-tab=\"" + escapeHtml(tabKey) + "\" href=\"#provider-settings\" title=\"" + escapeHtml(m.name) + "\"" + (isActive ? " aria-current=\"page\"" : "") + ">" +
              "<span class=\"navicon\" aria-hidden=\"true\">" + escapeHtml(icon) + "</span>" +
              "<span>" + escapeHtml(displayName) + "</span>" +
            "</a>";
          }).join("");
      }
    }

    // 3. Provider Settings Tabs & Automatic Module UI Config Panels
    const tabline = byId("provider-tabline");
    const dynamicPanelsContainer = byId("dynamic-provider-panels");
    if (tabline && dynamicPanelsContainer) {
      const activeTabEl = tabline.querySelector(".tab.active");
      const currentTab = activeTabEl ? activeTabEl.dataset.provider : "omni";

      // Remove previously generated dynamic tabs
      tabline.querySelectorAll(".tab[data-dynamic='true']").forEach(function(el) {
        el.remove();
      });

      const builtinTabMap = {
        omniroute: byId("tab-omni"),
        jev: byId("tab-jev"),
        muse: byId("tab-muse"),
      };

      const dynamicModules = [];
      (modules || []).forEach(function(m) {
        if (builtinTabMap[m.id]) {
          tabline.appendChild(builtinTabMap[m.id]);
        } else {
          const btn = document.createElement("button");
          btn.className = "tab" + (currentTab === m.id ? " active" : "");
          btn.dataset.provider = m.id;
          btn.dataset.dynamic = "true";
          btn.setAttribute("role", "tab");
          btn.setAttribute("aria-selected", currentTab === m.id ? "true" : "false");
          btn.id = "tab-" + m.id;
          btn.textContent = m.name || m.id;
          tabline.appendChild(btn);
          dynamicModules.push(m);
        }
      });

      dynamicPanelsContainer.innerHTML = dynamicModules.map(function(m) {
        const cfg = moduleConfigs?.[m.id] || {};
        const schema = m.config_schema || {};
        const fields = schema.fields || [];
        const isCurrent = currentTab === m.id;
        const cfgUrl = m.config_url || ("/modules/" + m.id + "/config");
        const fieldsHtml = fields.map(function(f) {
          return renderDynamicConfigField(f, m, cfg);
        }).join("");

        const resolvedHarEndpoint = resolveDynamicHarEndpoint(schema, m);
        const harHtml = resolvedHarEndpoint
          ? ("<div class=\"field-group formgroup\">" +
              "<label for=\"dyn-har-" + escapeHtml(m.id) + "\">Or Import HAR Capture (.har / .json)</label>" +
              "<input type=\"file\" id=\"dyn-har-" + escapeHtml(m.id) + "\" class=\"dynamic-har-file\" data-module-id=\"" + escapeHtml(m.id) + "\" data-har-endpoint=\"" + escapeHtml(resolvedHarEndpoint) + "\" accept=\".har,.json\">" +
              "<div class=\"hint\">" + escapeHtml(schema.har_hint || ("Posts HAR to " + resolvedHarEndpoint)) + "</div>" +
            "</div>")
          : "";

        const docUrl = m.doc_url || ("/modules/" + m.id + "/doc");
        const dashUrl = (m.kind !== "builtin" && m.namespace && m.namespace.startsWith("/custom/"))
          ? (m.namespace.replace(/\/+$/, "") + "/ui")
          : null;

        return "<div class=\"provider-panel" + (isCurrent ? "" : " is-hidden") + "\" id=\"panel-" + escapeHtml(m.id) + "\" role=\"tabpanel\" aria-labelledby=\"tab-" + escapeHtml(m.id) + "\">" +
          "<div class=\"card-header\">" +
            "<h2>" + escapeHtml(m.name) + " Configuration</h2>" +
            "<span class=\"tag ok\"><code>" + escapeHtml(m.namespace) + "</code></span>" +
          "</div>" +
          "<p class=\"card-sub\">Automatic UI configuration for module <code>" + escapeHtml(m.id) + "</code>. Secrets are masked and persisted securely.</p>" +
          "<form class=\"dynamic-module-config-form\" data-module-id=\"" + escapeHtml(m.id) + "\">" +
            "<div class=\"grid-2 formgrid\">" + fieldsHtml + "</div>" +
            harHtml +
            "<div class=\"btns\">" +
              "<button type=\"submit\" class=\"btn primary btn-primary\">Save " + escapeHtml(m.name) + " Settings</button>" +
              (dashUrl ? ("<a class=\"btn\" href=\"" + escapeHtml(dashUrl) + "\" target=\"_blank\" rel=\"noopener noreferrer\">Open Dashboard (" + escapeHtml(dashUrl) + ") ↗</a>") : "") +
              "<a class=\"btn\" href=\"" + escapeHtml(docUrl) + "\" target=\"_blank\" rel=\"noopener noreferrer\">Docs (" + escapeHtml(docUrl) + ") ↗</a>" +
              "<a class=\"btn\" href=\"" + escapeHtml(cfgUrl) + "\">Open Standalone UI Config (" + escapeHtml(cfgUrl) + ") ↗</a>" +
            "</div>" +
          "</form>" +
        "</div>";
      }).join("");
    }
  }

  document.addEventListener("submit", function(e) {
    const dynForm = e.target.closest(".dynamic-module-config-form");
    if (!dynForm) return;
    e.preventDefault();
    const modId = dynForm.dataset.moduleId;
    if (!modId) return;
    const harInput = dynForm.querySelector(".dynamic-har-file");
    const harFile = harInput?.files?.[0];
    if (harFile && harInput?.dataset.harEndpoint) {
      harFile.text().then(function(rawText) {
        return fetch(harInput.dataset.harEndpoint, {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: rawText
        });
      })
      .then(function(r) { return r.json().then(function(j) { return { ok: r.ok, json: j }; }); })
      .then(function(res) {
        if (!res.ok) {
          showToast(res.json?.error?.message || res.json?.message || "HAR import failed", true);
        } else {
          showToast(res.json?.message || ("Imported HAR for " + modId), false);
          loadOverview();
        }
      })
      .catch(function(err) {
        showToast("HAR import failed: " + err.message, true);
      })
      .finally(function() {
        if (harInput) harInput.value = "";
      });
      return;
    }

    const cfg = {};
    dynForm.querySelectorAll("[data-key]").forEach(function(inp) {
      const k = inp.dataset.key;
      const t = inp.dataset.type;
      if (t === "password") {
        if (inp.value?.trim()) cfg[k] = inp.value.trim();
      } else if (t === "boolean") {
        cfg[k] = inp.value === "true";
      } else if (t === "number") {
        const n = Number(inp.value);
        if (!Number.isNaN(n)) cfg[k] = n;
      } else {
        cfg[k] = inp.value.trim();
      }
    });

    fetch("/api/v1/dashboard/modules/config", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ id: modId, config: cfg })
    })
    .then(function(r) { return r.json().then(function(j) { return { ok: r.ok, json: j }; }); })
    .then(function(res) {
      if (!res.ok) {
        showToast(res.json.message || "Failed to save module config", true);
      } else {
        showToast(res.json.message || ("Saved configuration for " + modId), false);
        loadOverview();
      }
    })
    .catch(function(err) {
      showToast("Network error: " + err.message, true);
    });
  });

  window.removeModule = function(id) {
    sendModuleRequest(
      id,
      "/api/v1/dashboard/modules/remove",
      { id: id },
      "Removing personal module '" + id + "'...",
      "Personal module '" + id + "' was successfully removed.",
      "Failed to remove module"
    );
  };

  window.upgradeModule = function(id, source, branch) {
    upgradeQueue.enqueue(id, source, branch);
  };

  window.testModule = function(id) {
    testModule(id);
  };

  function clearInstallModuleInputs() {
    if (modSource) modSource.value = "";
    if (modZipFile) modZipFile.value = "";
    if (modId) modId.value = "";
    if (modName) modName.value = "";
    if (modNamespace) modNamespace.value = "";
    if (modEntrypoint) modEntrypoint.value = "";
    if (modCaps) modCaps.value = "";
    if (modValCard) modValCard.classList.add("is-hidden");
  }

  function handleInstallModuleSuccess(moduleData) {
    const modIdText = moduleData?.id || "installed";
    modOkMsg.textContent = "Success! Module '" + modIdText + "' registered and ready.";
    setMessageVisible(modOkMsg, true);
    clearInstallModuleInputs();
    loadOverview();
  }

  function handleInstallModuleFailure(result) {
    const errorDetail = result.json?.message || ("HTTP " + result.status);
    modErrMsg.textContent = "Installation error: " + errorDetail;
    setMessageVisible(modErrMsg, true);
  }

  function autoInferFromSource(raw) {
    if (!raw) return;
    const clean = raw.trim().replace(/\/+$/, "");
    const parts = clean.split("/").filter(Boolean);
    if (!parts.length) return;
    const last = parts[parts.length - 1].replace(/\.git$/, "").replace(/\.zip$/, "");
    if (!last || last === "main" || last === "master") {
      if (parts.length >= 2) {
        const prev = parts[parts.length - 2].replace(/\.git$/, "");
        if (prev) return autoInferFromSource(prev);
      }
      return;
    }
    const cleanId = last.toLowerCase().replace(/[^a-z0-9_-]/g, "-");
    const cleanName = last.replace(/[-_]/g, " ").replace(/\b\w/g, function(c) { return c.toUpperCase(); });
    if (modId && !modId.value.trim()) modId.value = cleanId;
    if (modName && !modName.value.trim()) modName.value = cleanName;
    if (modNamespace && !modNamespace.value.trim()) modNamespace.value = "/custom/" + cleanId;
  }

  function runModuleValidation(sourceVal, zipBase64) {
    if (!validateModuleBtn) return;
    validateModuleBtn.disabled = true;
    validateModuleBtn.textContent = "Validating...";
    setMessageVisible(modErrMsg, false);
    setMessageVisible(modOkMsg, false);
    if (modValCard) modValCard.classList.add("is-hidden");

    const payload = buildModuleInstallPayload(sourceVal, zipBase64);
    postJson("/api/v1/dashboard/modules/validate", payload)
      .then(function(result) {
        validateModuleBtn.disabled = false;
        validateModuleBtn.textContent = "Validate Config";
        const data = result.json || {};
        if (data.valid) {
          const mod = data.module || {};
          if (mod.id && modId && !modId.value.trim()) modId.value = mod.id;
          if (mod.name && modName && !modName.value.trim()) modName.value = mod.name;
          if (mod.namespace && modNamespace && !modNamespace.value.trim()) modNamespace.value = mod.namespace;
          if (mod.capabilities && mod.capabilities.length && modCaps && !modCaps.value.trim()) {
            modCaps.value = mod.capabilities.join(", ");
          }
          if (mod.entrypoint && modEntrypoint && !modEntrypoint.value.trim()) {
            modEntrypoint.value = mod.entrypoint;
          }

          if (modValCard && modValDetails) {
            modValCard.classList.remove("is-hidden");
            if (modValBadge) {
              modValBadge.textContent = mod.is_update ? "Valid (Update)" : "Valid";
              modValBadge.className = "tag ok";
            }
            let infoHtml = "<div><strong>ID:</strong> " + escapeHtml(mod.id || "") +
              " &nbsp;|&nbsp; <strong>Namespace:</strong> <code>" + escapeHtml(mod.namespace || "") + "</code>" +
              " &nbsp;|&nbsp; <strong>Entrypoint:</strong> " + escapeHtml(mod.entrypoint_type || "detected") +
              "</div>";
            if (Array.isArray(data.warnings) && data.warnings.length) {
              infoHtml += "<div class=\"warning-hint\"><strong>Notice:</strong> " + escapeHtml(data.warnings.join("; ")) + "</div>";
            }
            if (Array.isArray(data.diagnostics) && data.diagnostics.length) {
              infoHtml += "<div class=\"diag-hint\">" + escapeHtml(data.diagnostics.join(" • ")) + "</div>";
            }
            modValDetails.innerHTML = infoHtml;
          }
        } else {
          const err = data.message || result.json?.message || "Validation failed";
          modErrMsg.textContent = "Validation error: " + err;
          setMessageVisible(modErrMsg, true);
          if (modValCard && modValDetails) {
            modValCard.classList.remove("is-hidden");
            if (modValBadge) {
              modValBadge.textContent = "Invalid";
              modValBadge.className = "tag err";
            }
            modValDetails.textContent = err;
          }
        }
      })
      .catch(function(err) {
        validateModuleBtn.disabled = false;
        validateModuleBtn.textContent = "Validate Config";
        modErrMsg.textContent = "Network error validating module: " + err.message;
        setMessageVisible(modErrMsg, true);
      });
  }

  function submitCustomModuleInstall(payload) {
    installBtn.disabled = true;
    installBtn.textContent = "Installing...";

    postJson("/api/v1/dashboard/modules/install", payload)
      .then(function(result) {
        installBtn.disabled = false;
        installBtn.textContent = "Install Module";
        if (!result.ok) {
          handleInstallModuleFailure(result);
        } else {
          handleInstallModuleSuccess(result.json?.module);
        }
      })
      .catch(function(err) {
        installBtn.disabled = false;
        installBtn.textContent = "Install Module";
        modErrMsg.textContent = "Network error: " + err.message;
        setMessageVisible(modErrMsg, true);
      });
  }

  function buildModuleInstallPayload(sourceVal, zipBase64) {
    return {
      source: sourceVal || undefined,
      zip_base64: zipBase64 || undefined,
      id: modId?.value.trim() || undefined,
      name: modName?.value.trim() || undefined,
      namespace: modNamespace?.value.trim() || undefined,
      entrypoint: modEntrypoint?.value.trim() || undefined,
      capabilities: modCaps?.value.trim()
        ? modCaps.value.split(",").map(function(c) { return c.trim(); }).filter(Boolean)
        : undefined
    };
  }

  function handleZipFileAndInstall(zipFileInput, sourceVal) {
    const reader = new FileReader();
    reader.onload = function() {
      const base64 = reader.result.split(",")[1];
      submitCustomModuleInstall(buildModuleInstallPayload(sourceVal, base64));
    };
    reader.onerror = function() {
      installBtn.disabled = false;
      installBtn.textContent = "Install Module";
      modErrMsg.textContent = "Error reading selected file.";
      setMessageVisible(modErrMsg, true);
    };
    reader.readAsDataURL(zipFileInput);
  }

  // Custom module install form
  function initCustomInstallForm() {
    if (!installForm) return;

    if (modSource) {
      modSource.addEventListener("blur", function() {
        autoInferFromSource(modSource.value);
      });
      modSource.addEventListener("input", function() {
        const val = modSource.value.trim();
        if (val.length > 8) {
          autoInferFromSource(val);
        }
      });
    }

    if (modZipFile) {
      modZipFile.addEventListener("change", function() {
        const file = modZipFile.files?.[0];
        if (file) {
          autoInferFromSource(file.name);
        }
      });
    }

    if (validateModuleBtn) {
      validateModuleBtn.addEventListener("click", function() {
        const sourceVal = modSource ? modSource.value.trim() : "";
        const zipFileInput = modZipFile?.files?.[0] ?? null;
        if (!sourceVal && !zipFileInput && (!modId || !modId.value.trim())) {
          modErrMsg.textContent = "Please specify a GitHub/ZIP URL, select a ZIP file, or enter module parameters to validate.";
          setMessageVisible(modErrMsg, true);
          return;
        }
        if (zipFileInput) {
          const reader = new FileReader();
          reader.onload = function() {
            const base64 = reader.result.split(",")[1];
            runModuleValidation(sourceVal, base64);
          };
          reader.onerror = function() {
            modErrMsg.textContent = "Error reading selected zip file for validation.";
            setMessageVisible(modErrMsg, true);
          };
          reader.readAsDataURL(zipFileInput);
        } else {
          runModuleValidation(sourceVal, null);
        }
      });
    }

    installForm.addEventListener("submit", function(e) {
      e.preventDefault();
      setMessageVisible(modOkMsg, false);
      setMessageVisible(modErrMsg, false);

      const sourceVal = modSource ? modSource.value.trim() : "";
      const zipFileInput = modZipFile?.files?.[0] ?? null;

      if (!sourceVal && !zipFileInput && (!modId || !modId.value.trim())) {
        modErrMsg.textContent = "Please specify a GitHub/ZIP URL, select a ZIP archive file, or provide module identifier.";
        setMessageVisible(modErrMsg, true);
        return;
      }

      if (zipFileInput) {
        handleZipFileAndInstall(zipFileInput, sourceVal);
      } else {
        submitCustomModuleInstall(buildModuleInstallPayload(sourceVal, null));
      }
    });
  }

  function updateOmniOverviewCard(config, omni) {
    if (omniTarget) omniTarget.textContent = (omni.target_host || config.target_host || "127.0.0.1") + ":" + (omni.target_port || config.target_port || "20128");
    if (omniDesc) omniDesc.textContent = "Model: " + (omni.default_model || config.default_model || "gpt-5.6-sol");
  }

  function updateJevOverviewCard(config, jev) {
    const jevAccountsCount = (jev.accounts || []).length;
    if (jevStatus) {
      const suffix = jevAccountsCount === 1 ? "" : "s";
      jevStatus.textContent = jevAccountsCount > 0 ? `${jevAccountsCount} account${suffix}` : "Configured";
    }
    if (jevDesc) jevDesc.textContent = "Base URL: " + (config.jev_base_url || "https://api.jev.ai");
  }

  function updateOpenRouterOverviewCard(config, orJev) {
    const orAccountsCount = (orJev.accounts || []).length;
    if (openrouterStatus) {
      const suffix = orAccountsCount === 1 ? "" : "s";
      const fallback = orJev.enabled ? "Enabled" : "Disabled";
      openrouterStatus.textContent = orAccountsCount > 0 ? `${orAccountsCount} browser/key account${suffix}` : fallback;
    }
    if (openrouterDesc) openrouterDesc.textContent = "Model: " + (config.jev_openrouter_model || "anthropic/claude-3.5-sonnet");
  }

  function updateMuseOverviewCard(muse, approval) {
    const accCount = Number(muse.total_accounts || 0);
    const healthy = Number(muse.healthy_accounts || 0);
    const queued = Number(muse.queue_depth || 0);
    if (museStatus) {
      if (accCount > 0) {
        museStatus.textContent = healthy + "/" + accCount + " accounts";
      } else {
        museStatus.textContent = muse.configured ? "Configured" : "Default Config";
      }
    }
    if (museDesc) {
      museDesc.textContent = "Approval: " + (approval.mode || "off") + (queued > 0 ? (" · Queue: " + queued) : "");
    }
  }

  function updateOverviewCards(config, providers) {
    const omni = providers.omniroute || {};
    const jev = providers.jev || {};
    const orJev = providers.openrouter_jev || {};
    const muse = providers.museai || {};
    const approval = muse.approval || {};

    updateOmniOverviewCard(config, omni);
    updateJevOverviewCard(config, jev);
    updateOpenRouterOverviewCard(config, orJev);
    updateMuseOverviewCard(muse, approval);
  }

  function populateOmniConfigForm(config) {
    if (cfgHost) cfgHost.value = config.target_host || "127.0.0.1";
    if (cfgPort) cfgPort.value = config.target_port || 20128;
    if (cfgDefaultModel) cfgDefaultModel.value = config.default_model || "gpt-5.6-sol";
    if (cfgTimeout) cfgTimeout.value = config.io_timeout_secs || 120;
    if (cfgFallbacks) cfgFallbacks.value = (config.fallbacks || []).join(", ");
  }

  function populateJevConfigForm(config, orJev) {
    if (cfgJevBase) cfgJevBase.value = config.jev_base_url || "https://api.jev.ai";
    if (cfgJevOrBase) cfgJevOrBase.value = config.jev_openrouter_base_url || "https://openrouter.ai/api/v1";
    if (cfgJevOrModel) cfgJevOrModel.value = config.jev_openrouter_model || "anthropic/claude-3.5-sonnet";
    if (cfgJevOrFallbackModels) cfgJevOrFallbackModels.value = (config.jev_openrouter_fallback_models || []).join(", ");
    if (cfgJevOrEnabled) cfgJevOrEnabled.value = (config.jev_openrouter_enabled !== false) ? "true" : "false";
    if (cfgJevCooldown) {
      const cooldown = orJev.credit_cooldown_secs != null ? orJev.credit_cooldown_secs : config.jev_credit_cooldown_secs;
      cfgJevCooldown.value = cooldown != null ? cooldown : 300;
    }
  }

  function setValue(el, value) {
    if (el) el.value = value;
  }

  function setMaskedHint(el, masked) {
    if (el) el.textContent = masked ? ("Current: " + masked) : "Current: not set";
  }

  function populateMuseConfigForm(config, muse, approval) {
    setValue(cfgMuseBase, muse.base_url || config.museai_base_url || "https://muse.ai");
    const wsVal = muse.ws_url || config.museai_ws_url || "";
    setValue(cfgMuseWs, wsVal);
    if (cfgMuseWs) {
      cfgMuseWs.dataset.maskedWsUrl = wsVal.endsWith("?[credentials masked]") ? wsVal : "";
    }
    setValue(cfgMuseVmid, muse.vm_id || config.museai_vm_id || "");
    setMaskedHint(hintToken, muse.masked_access_token);
    setMaskedHint(hintNotary, muse.masked_notary_token);
    setMaskedHint(hintCookie, muse.masked_cookie);
    setValue(cfgMuseVideoPrompt, muse.default_video_prompt || config.default_video_prompt || "");
    setValue(cfgMuseApprovalMode, approval.mode || "off");
    setValue(cfgMuseApprovalTimeout, approval.timeout_secs != null ? approval.timeout_secs : 30);
    setValue(cfgMuseApprovalDestinations, (approval.allowed_destinations || []).join(", "));
    setValue(cfgMuseApprovalTypes, (approval.allowed_types || []).join(", "));
    if (cfgMuseAutoCleanup) {
      cfgMuseAutoCleanup.checked = muse.auto_cleanup_threads !== false && config.museai_auto_cleanup_threads !== false;
    }
    setValue(cfgMuseThreadRetention, muse.thread_retention_secs != null ? muse.thread_retention_secs : (config.museai_thread_retention_secs || 172800));
    setValue(cfgMuseCleanupInterval, muse.cleanup_interval_secs != null ? muse.cleanup_interval_secs : (config.museai_cleanup_interval_secs || 300));
    setValue(cfgMuseMaxConcurrent, muse.max_concurrent_per_account != null ? muse.max_concurrent_per_account : 2);
    setValue(cfgMuseCooldown, muse.account_cooldown_secs != null ? muse.account_cooldown_secs : 120);
    setValue(cfgMuseSessionTtl, muse.session_cache_ttl_secs != null ? muse.session_cache_ttl_secs : 300);
    setValue(cfgMuseQueueWorkers, muse.queue_workers != null ? muse.queue_workers : 32);
    setValue(cfgMuseMaxQueue, muse.max_queue_depth != null ? muse.max_queue_depth : (muse.queue_max_depth != null ? muse.queue_max_depth : 2000));
    setValue(cfgMusePoolWait, muse.pool_wait_timeout_secs != null ? muse.pool_wait_timeout_secs : (config.museai_pool_wait_timeout_secs || 180));
    setValue(cfgMuseRotationStrategy, muse.rotation_strategy || config.museai_rotation_strategy || "least_loaded_round_robin");
    if (cfgMuseRoundRobin) {
      cfgMuseRoundRobin.checked = muse.round_robin_enabled !== false && config.museai_round_robin_enabled !== false;
    }
    setValue(cfgMuseProxy, config.museai_proxy_url || "");
  }

  function populateProviderConfigForms(config, providers) {
    const orJev = providers.openrouter_jev || {};
    const muse = providers.museai || {};
    const approval = muse.approval || {};

    populateOmniConfigForm(config);
    populateJevConfigForm(config, orJev);
    populateMuseConfigForm(config, muse, approval);
  }

  function renderOverviewAccountsTable(providers) {
    const jev = providers.jev || {};
    const orJev = providers.openrouter_jev || {};
    const rows = [];
    (jev.accounts || []).forEach(function(acc) {
      rows.push({ provider: "Jev Native", label: acc.label || "default", secret: acc.masked_key, type: "API Key" });
    });
    (orJev.accounts || []).forEach(function(acc) {
      const isCookie = Boolean(acc.masked_cookie);
      rows.push({
        provider: "OpenRouter (Jev)",
        label: acc.label || "default",
        secret: isCookie ? acc.masked_cookie : acc.masked_api_key,
        type: isCookie ? "Session Cookie" : "API Key"
      });
    });
    const muse = providers.museai || {};
    (muse.accounts || []).forEach(function(acc) {
      const statusText = acc.on_cooldown
        ? ("Cooldown (" + acc.cooldown_remaining_secs + "s)")
        : (acc.enabled ? "Active" : "Disabled");
      rows.push({
        provider: "Muse AI",
        label: acc.label || acc.id || "default",
        secret: acc.vm_id || "auto-vm",
        type: statusText + (acc.in_flight > 0 ? (" · " + acc.in_flight + " running") : "")
      });
    });

    if (countBadge) countBadge.textContent = rows.length + " account" + (rows.length === 1 ? "" : "s");
    if (tableBody) {
      if (!rows.length) {
        tableBody.innerHTML = "<tr><td colspan=\"4\" class=\"empty-hint\">No accounts registered in pool. Add keys below.</td></tr>";
      } else {
        tableBody.innerHTML = rows.map(function(r) {
          return "<tr>" +
            "<td><strong>" + escapeHtml(r.provider) + "</strong></td>" +
            "<td>" + escapeHtml(r.label) + "</td>" +
            "<td><code>" + escapeHtml(r.secret) + "</code></td>" +
            "<td><span class=\"pill gray\">" + escapeHtml(r.type) + "</span></td>" +
          "</tr>";
        }).join("");
      }
    }
  }

  function formatMuseAccountStatus(acc) {
    let base = acc.enabled ? "Active" : "Disabled";
    if (acc.on_cooldown) {
      base = "Cooldown (" + acc.cooldown_remaining_secs + "s)";
    }
    if (acc.in_flight > 0) {
      return base + " · " + acc.in_flight + " running";
    }
    return base;
  }

  function renderMusePoolTable(muse) {
    const accounts = (muse && muse.accounts) || [];
    if (musePoolCountBadge) {
      const suffix = accounts.length === 1 ? " account" : " accounts";
      musePoolCountBadge.textContent = accounts.length + suffix;
    }
    if (!musePoolTbody) return;
    if (!accounts.length) {
      musePoolTbody.innerHTML = "<tr><td colspan=\"4\" class=\"empty-hint\">No Muse accounts in pool yet. Add cookies below or import a labelled HAR above.</td></tr>";
      return;
    }
    musePoolTbody.innerHTML = accounts.map(function(acc) {
      const id = escapeHtml(acc.id || "");
      const label = escapeHtml(acc.label || acc.id || "default");
      const vm = escapeHtml(acc.vm_id || "auto-vm");
      const statusText = escapeHtml(formatMuseAccountStatus(acc));
      const toggleLabel = acc.enabled ? "Disable" : "Enable";
      const nextEnabled = acc.enabled ? "false" : "true";
      return "<tr>" +
        "<td><strong>" + label + "</strong></td>" +
        "<td><code>" + vm + "</code></td>" +
        "<td><span class=\"pill gray\">" + statusText + "</span></td>" +
        "<td>" +
          "<button type=\"button\" class=\"btn secondary\" data-muse-action=\"toggle\" data-account-id=\"" + id + "\" data-next-enabled=\"" + nextEnabled + "\">" + toggleLabel + "</button> " +
          "<button type=\"button\" class=\"btn secondary\" data-muse-action=\"reset\" data-account-id=\"" + id + "\">Reset</button> " +
          "<button type=\"button\" class=\"btn secondary\" data-muse-action=\"remove\" data-account-id=\"" + id + "\">Remove</button>" +
        "</td>" +
      "</tr>";
    }).join("");
  }

  // Load Overview Data
  function loadOverview() {
    fetch("/api/v1/dashboard/overview")
      .then(function(res) { return res.json(); })
      .then(function(data) {
        const gwVersionEl = byId("gateway-version-label");
        if (gwVersionEl && data.version) {
          gwVersionEl.textContent = "Gateway v" + data.version;
        }
        const config = data.config || {};
        const providers = data.providers || {};
        updateOverviewCards(config, providers);
        populateProviderConfigForms(config, providers);
        renderOverviewAccountsTable(providers);
        renderMusePoolTable(providers.museai || {});

        // Modules & Catalog
        allModules = data.modules || [];
        allCatalogItems = data.catalog || [];
        renderDynamicProviderMenus(allModules, data.module_configs || {});
        filterModules();
        renderCatalog(allCatalogItems);
        upgradeQueue.syncWithServer();
        loadModuleDbTables();
      })
      .catch(function(err) {
        if (omniDesc) omniDesc.textContent = "Error loading overview: " + err.message;
      });
  }

  // OmniRoute Form Submission
  function initOmniRouteForm() {
    if (!cfgForm) return;
    cfgForm.addEventListener("submit", function(e) {
      e.preventDefault();
      setMessageVisible(cfgOkMsg, false);
      setMessageVisible(cfgErrMsg, false);
      if (saveCfgBtn) {
        saveCfgBtn.disabled = true;
        saveCfgBtn.textContent = "Saving...";
      }

      const fallbacksArray = cfgFallbacks ? cfgFallbacks.value.split(",").map(function(s) { return s.trim(); }).filter(Boolean) : [];
      const payload = {
        target_host: cfgHost ? cfgHost.value.trim() : undefined,
        target_port: cfgPort ? Number.parseInt(cfgPort.value, 10) : undefined,
        default_model: cfgDefaultModel ? cfgDefaultModel.value.trim() : undefined,
        io_timeout_secs: cfgTimeout ? Number.parseInt(cfgTimeout.value, 10) : undefined,
        fallbacks: fallbacksArray
      };

      postJson("/api/v1/dashboard/config", payload)
      .then(function(result) {
        if (saveCfgBtn) {
          saveCfgBtn.disabled = false;
          saveCfgBtn.textContent = "Save Gateway Settings";
        }
        if (!result.ok) {
          cfgErrMsg.textContent = result.json.message || ("Error updating settings (HTTP " + result.status + ")");
          setMessageVisible(cfgErrMsg, true);
        } else {
          cfgOkMsg.textContent = "Gateway configuration updated and saved.";
          setMessageVisible(cfgOkMsg, true);
          loadOverview();
        }
      })
      .catch(function(err) {
        if (saveCfgBtn) {
          saveCfgBtn.disabled = false;
          saveCfgBtn.textContent = "Save Gateway Settings";
        }
        cfgErrMsg.textContent = "Network error: " + err.message;
        setMessageVisible(cfgErrMsg, true);
      });
    });
  }

  // Muse Form Submission
  function initMuseForm() {
    if (!museForm) return;
    museForm.addEventListener("submit", function(e) {
      e.preventDefault();
      setMessageVisible(museOkMsg, false);
      setMessageVisible(museErrMsg, false);
      if (saveMuseBtn) {
        saveMuseBtn.disabled = true;
        saveMuseBtn.textContent = "Saving...";
      }

      const destinationsArray = cfgMuseApprovalDestinations ? cfgMuseApprovalDestinations.value.split(",").map(function(s) { return s.trim(); }).filter(Boolean) : [];
      const typesArray = cfgMuseApprovalTypes ? cfgMuseApprovalTypes.value.split(",").map(function(s) { return s.trim(); }).filter(Boolean) : [];

      function parseOptionalIntegerInput(inputEl) {
        if (!inputEl) return undefined;
        const raw = typeof inputEl.value === "string" ? inputEl.value.trim() : "";
        if (raw === "") return undefined;
        const numeric = Number.isFinite(inputEl.valueAsNumber) ? inputEl.valueAsNumber : Number(raw);
        if (!Number.isFinite(numeric) || !Number.isInteger(numeric)) return undefined;
        return numeric;
      }

      const rawWsUrl = cfgMuseWs ? cfgMuseWs.value.trim() : "";
      const maskedWsUrl = cfgMuseWs?.dataset?.maskedWsUrl || "";
      const wsUrlToSend = !cfgMuseWs || (maskedWsUrl && rawWsUrl === maskedWsUrl) || rawWsUrl.endsWith("?[credentials masked]")
        ? undefined
        : rawWsUrl;

      const payload = {
        base_url: cfgMuseBase ? cfgMuseBase.value.trim() : undefined,
        ws_url: wsUrlToSend,
        vm_id: cfgMuseVmid ? cfgMuseVmid.value.trim() : undefined,
        access_token: cfgMuseToken?.value || undefined,
        notary_token: cfgMuseNotary?.value || undefined,
        cookie: cfgMuseCookie?.value || undefined,
        default_video_prompt: cfgMuseVideoPrompt ? cfgMuseVideoPrompt.value : undefined,
        approval: {
          mode: cfgMuseApprovalMode ? cfgMuseApprovalMode.value : undefined,
          timeout_secs: cfgMuseApprovalTimeout ? Number.parseInt(cfgMuseApprovalTimeout.value, 10) : undefined,
          allowed_destinations: destinationsArray,
          allowed_types: typesArray,
        },
        auto_cleanup_threads: cfgMuseAutoCleanup ? cfgMuseAutoCleanup.checked : undefined,
        thread_retention_secs: cfgMuseThreadRetention?.value ? Number.parseInt(cfgMuseThreadRetention.value, 10) : undefined,
        cleanup_interval_secs: cfgMuseCleanupInterval?.value ? Number.parseInt(cfgMuseCleanupInterval.value, 10) : undefined,
        max_concurrent_per_account: parseOptionalIntegerInput(cfgMuseMaxConcurrent),
        account_cooldown_secs: parseOptionalIntegerInput(cfgMuseCooldown),
        session_cache_ttl_secs: parseOptionalIntegerInput(cfgMuseSessionTtl),
        queue_workers: parseOptionalIntegerInput(cfgMuseQueueWorkers),
        max_queue_depth: parseOptionalIntegerInput(cfgMuseMaxQueue),
        pool_wait_timeout_secs: parseOptionalIntegerInput(cfgMusePoolWait),
        rotation_strategy: cfgMuseRotationStrategy ? cfgMuseRotationStrategy.value : undefined,
        round_robin_enabled: cfgMuseRoundRobin ? cfgMuseRoundRobin.checked : undefined,
        proxy_url: cfgMuseProxy ? cfgMuseProxy.value.trim() : undefined,
      };

      postJson("/api/v1/dashboard/muse-config", payload)
      .then(function(result) {
        if (saveMuseBtn) {
          saveMuseBtn.disabled = false;
          saveMuseBtn.textContent = "Save Muse AI Settings";
        }
        if (!result.ok) {
          museErrMsg.textContent = result.json.message || ("Error updating Muse AI config (HTTP " + result.status + ")");
          setMessageVisible(museErrMsg, true);
        } else {
          if (cfgMuseToken) cfgMuseToken.value = "";
          if (cfgMuseNotary) cfgMuseNotary.value = "";
          if (cfgMuseCookie) cfgMuseCookie.value = "";
          museOkMsg.textContent = result.json.message || "Muse AI configuration updated and saved.";
          setMessageVisible(museOkMsg, true);
          loadOverview();
        }
      })
      .catch(function(err) {
        if (saveMuseBtn) {
          saveMuseBtn.disabled = false;
          saveMuseBtn.textContent = "Save Muse AI Settings";
        }
        museErrMsg.textContent = "Network error: " + err.message;
        setMessageVisible(museErrMsg, true);
      });
    });

    if (runMuseCleanupBtn) {
      runMuseCleanupBtn.addEventListener("click", function() {
        runMuseCleanupBtn.disabled = true;
        runMuseCleanupBtn.textContent = "Running cleanup...";
        setMessageVisible(museCleanupMsg, false);
        const ttl = cfgMuseThreadRetention?.value ? Number.parseInt(cfgMuseThreadRetention.value, 10) : undefined;
        postJson("/api/v1/dashboard/muse/cleanup", { ttl_secs: ttl })
          .then(function(result) {
            runMuseCleanupBtn.disabled = false;
            runMuseCleanupBtn.textContent = "Run Cleanup Now";
            if (museCleanupMsg) {
              museCleanupMsg.textContent = result.json.message || "Cleanup cycle completed.";
              setMessageVisible(museCleanupMsg, true);
            }
            loadOverview();
          })
          .catch(function(err) {
            runMuseCleanupBtn.disabled = false;
            runMuseCleanupBtn.textContent = "Run Cleanup Now";
            if (museCleanupMsg) {
              museCleanupMsg.textContent = "Cleanup failed: " + err.message;
              setMessageVisible(museCleanupMsg, true);
            }
          });
      });
    }

    if (museHarFile) {
      museHarFile.addEventListener("change", function() {
        const file = museHarFile.files ? museHarFile.files[0] : null;
        if (!file) return;
        setMessageVisible(museHarOkMsg, false);
        setMessageVisible(museHarErrMsg, false);
        showToast("Parsing capture file: " + file.name + "...", false);

        const poolLabel = museHarAccountLabel ? museHarAccountLabel.value.trim() : "";
        const harUrl = poolLabel
          ? ("/muse-ai/v1/config/har?account=" + encodeURIComponent(poolLabel))
          : "/muse-ai/v1/config/har";

        file.text().then(function(text) {
          return fetch(harUrl, {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: text,
          });
        }).then(function(r) {
          return r.json().then(function(d) { return { ok: r.ok, status: r.status, data: d }; });
        }).then(function(res) {
          museHarFile.value = "";
          if (!res.ok) {
            const err = (res.data && res.data.error && res.data.error.message) || res.data.message || "Failed to import capture file";
            if (museHarErrMsg) {
              museHarErrMsg.textContent = err;
              setMessageVisible(museHarErrMsg, true);
            }
            showToast("Import failed: " + err, true);
            return;
          }
          if (!poolLabel) {
            const configFields = res.data.config || res.data.applied || [];
            configFields.forEach(function(item) {
              if (!item || item.masked) return;
              if (item.key === "base_url") setValue(cfgMuseBase, item.value || "");
              if (item.key === "ws_url") {
                setValue(cfgMuseWs, item.value || "");
                if (cfgMuseWs) cfgMuseWs.dataset.maskedWsUrl = "";
              }
              if (item.key === "vm_id") setValue(cfgMuseVmid, item.value || "");
            });
          } else if (museHarAccountLabel) {
            museHarAccountLabel.value = "";
          }
          const appliedKeys = (res.data.applied || []).map(function(item) { return item.key; }).join(", ");
          const targetDesc = res.data.account
            ? ("Added pool account \"" + res.data.account + "\"")
            : "Configuration applied successfully";
          const msg = targetDesc + " (" + (res.data.applied ? res.data.applied.length : 0) + " fields): " + (appliedKeys || "live configuration updated.");
          if (museHarOkMsg) {
            museHarOkMsg.textContent = msg;
            setMessageVisible(museHarOkMsg, true);
          }
          showToast(res.data.account ? ("Added pool account: " + res.data.account) : "Configuration imported and saved!", false);
          if (poolLabel) {
            refreshAccountPoolDisplays(null);
          } else {
            loadOverview();
          }
        }).catch(function(err) {
          museHarFile.value = "";
          if (museHarErrMsg) {
            museHarErrMsg.textContent = "Error reading HAR: " + err.message;
            setMessageVisible(museHarErrMsg, true);
          }
          showToast("Error reading HAR: " + err.message, true);
        });
      });
    }
  }

  function refreshAccountPoolDisplays(museSnapshot) {
    if (museSnapshot && Array.isArray(museSnapshot.accounts)) {
      renderMusePoolTable(museSnapshot);
    }
    fetch("/api/v1/dashboard/overview")
      .then(function(res) { return res.json(); })
      .then(function(data) {
        const config = data.config || {};
        const providers = data.providers || {};
        updateOverviewCards(config, providers);
        renderOverviewAccountsTable(providers);
        renderMusePoolTable(providers.museai || {});
      })
      .catch(function() { /* keep optimistic pool table rendered above */ });
  }

  function runMusePoolAction(endpoint, payload, successMsg) {
    setMessageVisible(musePoolOkMsg, false);
    setMessageVisible(musePoolErrMsg, false);
    postJson(endpoint, payload)
      .then(function(result) {
        if (!result.ok) {
          const err = (result.json && (result.json.message || (result.json.error && result.json.error.message))) || ("Request failed (HTTP " + result.status + ")");
          if (musePoolErrMsg) {
            musePoolErrMsg.textContent = err;
            setMessageVisible(musePoolErrMsg, true);
          }
          showToast(err, true);
          return;
        }
        if (musePoolOkMsg) {
          musePoolOkMsg.textContent = successMsg;
          setMessageVisible(musePoolOkMsg, true);
        }
        refreshAccountPoolDisplays(result.json);
      })
      .catch(function(err) {
        if (musePoolErrMsg) {
          musePoolErrMsg.textContent = "Network error: " + err.message;
          setMessageVisible(musePoolErrMsg, true);
        }
      });
  }

  function initMusePoolControls() {
    if (musePoolAddForm) {
      musePoolAddForm.addEventListener("submit", function(ev) {
        ev.preventDefault();
        setMessageVisible(musePoolOkMsg, false);
        setMessageVisible(musePoolErrMsg, false);
        const raw = musePoolCookiesInput ? musePoolCookiesInput.value.trim() : "";
        const lines = raw.split(/[\r\n]+/).map(function(s) { return s.trim(); }).filter(Boolean);
        if (!lines.length) {
          if (musePoolErrMsg) {
            musePoolErrMsg.textContent = "Enter at least one Muse session cookie (one per line).";
            setMessageVisible(musePoolErrMsg, true);
          }
          return;
        }
        if (musePoolAddBtn) {
          musePoolAddBtn.disabled = true;
          musePoolAddBtn.textContent = "Adding...";
        }
        const labelPrefix = musePoolLabelInput ? musePoolLabelInput.value.trim() : "";
        postJson("/api/v1/dashboard/muse/accounts", {
          accounts: lines,
          label: labelPrefix || undefined,
        })
          .then(function(result) {
            if (musePoolAddBtn) {
              musePoolAddBtn.disabled = false;
              musePoolAddBtn.textContent = "Add Muse Accounts";
            }
            if (!result.ok) {
              const err = (result.json && result.json.message) || ("Error adding Muse accounts (HTTP " + result.status + ")");
              if (musePoolErrMsg) {
                musePoolErrMsg.textContent = err;
                setMessageVisible(musePoolErrMsg, true);
              }
              return;
            }
            if (musePoolCookiesInput) musePoolCookiesInput.value = "";
            if (musePoolLabelInput) musePoolLabelInput.value = "";
            if (musePoolOkMsg) {
              musePoolOkMsg.textContent = "Added " + result.json.added_count + " Muse account(s). Total in pool: " + result.json.total_accounts + ".";
              setMessageVisible(musePoolOkMsg, true);
            }
            refreshAccountPoolDisplays(result.json);
          })
          .catch(function(err) {
            if (musePoolAddBtn) {
              musePoolAddBtn.disabled = false;
              musePoolAddBtn.textContent = "Add Muse Accounts";
            }
            if (musePoolErrMsg) {
              musePoolErrMsg.textContent = "Network error: " + err.message;
              setMessageVisible(musePoolErrMsg, true);
            }
          });
      });
    }

    if (musePoolResetAllBtn) {
      musePoolResetAllBtn.addEventListener("click", function() {
        runMusePoolAction("/api/v1/dashboard/muse/accounts/reset-cooldown", {}, "Cleared cooldown on all Muse accounts.");
      });
    }

    if (musePoolTbody) {
      musePoolTbody.addEventListener("click", function(ev) {
        const btn = ev.target.closest("button[data-muse-action]");
        if (!btn) return;
        const action = btn.dataset.museAction;
        const id = btn.dataset.accountId;
        if (!id) return;
        if (action === "toggle") {
          const enabled = btn.dataset.nextEnabled === "true";
          runMusePoolAction("/api/v1/dashboard/muse/accounts/toggle", { id: id, enabled: enabled }, enabled ? "Account enabled." : "Account disabled.");
        } else if (action === "reset") {
          runMusePoolAction("/api/v1/dashboard/muse/accounts/reset-cooldown", { id: id }, "Account cooldown reset.");
        } else if (action === "remove") {
          runMusePoolAction("/api/v1/dashboard/muse/accounts/remove", { id: id }, "Account removed from pool.");
        }
      });
    }
  }

  // Jev Form Submission
  function initJevConfigForm() {
    if (!jevConfigForm) return;
    jevConfigForm.addEventListener("submit", function(e) {
      e.preventDefault();
      setMessageVisible(jevOkMsg, false);
      setMessageVisible(jevErrMsg, false);
      if (saveJevBtn) {
        saveJevBtn.disabled = true;
        saveJevBtn.textContent = "Saving...";
      }

      const payload = {
        jev_base_url: cfgJevBase ? cfgJevBase.value.trim() : undefined,
        jev_openrouter_base_url: cfgJevOrBase ? cfgJevOrBase.value.trim() : undefined,
        jev_openrouter_model: cfgJevOrModel ? cfgJevOrModel.value.trim() : undefined,
        jev_openrouter_fallback_models: cfgJevOrFallbackModels ? cfgJevOrFallbackModels.value.trim() : undefined,
        jev_openrouter_enabled: cfgJevOrEnabled ? (cfgJevOrEnabled.value === "true") : true,
        jev_credit_cooldown_secs: cfgJevCooldown?.value ? Number.parseInt(cfgJevCooldown.value, 10) : undefined,
      };

      postJson("/api/v1/dashboard/jev-config", payload)
      .then(function(result) {
        if (saveJevBtn) {
          saveJevBtn.disabled = false;
          saveJevBtn.textContent = "Save Jev & OpenRouter Settings";
        }
        if (!result.ok) {
          jevErrMsg.textContent = result.json.message || ("Error saving settings (HTTP " + result.status + ")");
          setMessageVisible(jevErrMsg, true);
        } else {
          jevOkMsg.textContent = "Success! Jev & OpenRouter configuration persisted.";
          setMessageVisible(jevOkMsg, true);
          loadOverview();
        }
      })
      .catch(function(err) {
        if (saveJevBtn) {
          saveJevBtn.disabled = false;
          saveJevBtn.textContent = "Save Jev & OpenRouter Settings";
        }
        jevErrMsg.textContent = "Network error: " + err.message;
        setMessageVisible(jevErrMsg, true);
      });
    });
  }

  // Accounts Form Submission
  function initAddAccountForm() {
    if (!addForm) return;
    const keysLabel = addForm.querySelector('label[for="jev-keys-input"]');
    function syncAccountInputHint() {
      const selectedProvider = providerSelect?.value || "jev";
      const isCookieProvider = selectedProvider === "openrouter_browser" || selectedProvider === "muse";
      if (keysLabel) {
        keysLabel.textContent = isCookieProvider
          ? "Session Cookies (one session cookie per line)"
          : "API Keys (one per line, or comma separated)";
      }
      if (keysInput) {
        keysInput.placeholder = isCookieProvider
          ? "team-alpha:datr=...; hatch_sess=...\nteam-beta:datr=...; hatch_sess=..."
          : "jev_key_primary\njev_key_secondary";
      }
    }
    if (providerSelect) {
      providerSelect.addEventListener("change", syncAccountInputHint);
      syncAccountInputHint();
    }
    addForm.addEventListener("submit", function(ev) {
      ev.preventDefault();
      setMessageVisible(okMsg, false);
      setMessageVisible(errMsg, false);

      const raw = keysInput ? keysInput.value.trim() : "";
      if (!raw) {
        errMsg.textContent = "Please enter at least one key or session cookie.";
        setMessageVisible(errMsg, true);
        return;
      }

      const selectedProvider = providerSelect?.value || "jev";
      const isCookieProvider = selectedProvider === "openrouter_browser" || selectedProvider === "muse";
      const keys = (isCookieProvider ? raw.split(/[\r\n]+/) : raw.split(/[\r\n,]+/))
        .map(function(k) { return k.trim(); })
        .filter(Boolean);
      if (!keys.length) {
        errMsg.textContent = "No valid keys detected.";
        setMessageVisible(errMsg, true);
        return;
      }

      submitBtn.disabled = true;
      submitBtn.textContent = "Adding...";

      const payload = selectedProvider === "muse"
        ? {
            provider: "muse",
            accounts: keys,
            label: labelInput?.value.trim() || undefined
          }
        : {
            provider: selectedProvider,
            api_keys: keys,
            label: labelInput?.value.trim() || undefined
          };

      postJson("/api/v1/dashboard/accounts", payload)
      .then(function(result) {
        submitBtn.disabled = false;
        submitBtn.textContent = "Add to Account Pool";
        if (!result.ok) {
          errMsg.textContent = result.json.message || ("Error adding accounts (HTTP " + result.status + ")");
          setMessageVisible(errMsg, true);
        } else {
          if (keysInput) keysInput.value = "";
          if (labelInput) labelInput.value = "";
          okMsg.textContent = "Success! Added " + result.json.added_count + " new key(s). Total accounts in pool: " + result.json.total_accounts + ".";
          setMessageVisible(okMsg, true);
          loadOverview();
        }
      })
      .catch(function(err) {
        submitBtn.disabled = false;
        submitBtn.textContent = "Add to Account Pool";
        errMsg.textContent = "Network error: " + err.message;
        setMessageVisible(errMsg, true);
      });
    });
  }

  function loadModuleDbTables() {
    const tbody = byId("module-db-tbody");
    if (!tbody) return;
    fetch("/api/v1/dashboard/module-db/tables")
      .then(function(res) { return res.json(); })
      .then(function(data) {
        const tables = data.tables || [];
        if (!tables.length) {
          tbody.innerHTML = "<tr><td colspan=\"5\" class=\"empty-hint\">No module database tables registered yet.</td></tr>";
          return;
        }
        tbody.innerHTML = tables.map(function(t) {
          return "<tr>" +
            "<td><strong>" + escapeHtml(t.module_id) + "</strong></td>" +
            "<td>" + escapeHtml(t.table_name) + "</td>" +
            "<td><code>" + escapeHtml(t.physical_table) + "</code></td>" +
            "<td><span class=\"pill gray\">" + Number(t.row_count || 0) + "</span></td>" +
            "<td><button type=\"button\" class=\"btn small module-db-inspect-btn\" data-mod-id=\"" + escapeHtml(t.module_id) + "\" data-tbl-name=\"" + escapeHtml(t.table_name) + "\">Inspect Rows</button></td>" +
          "</tr>";
        }).join("");
        tbody.querySelectorAll(".module-db-inspect-btn").forEach(function(btn) {
          btn.addEventListener("click", function() {
            inspectModuleDbRows(btn.dataset.modId, btn.dataset.tblName);
          });
        });
      })
      .catch(function() {
        tbody.innerHTML = "<tr><td colspan=\"5\" class=\"empty-hint\">Unable to load module tables.</td></tr>";
      });
  }

  function inspectModuleDbRows(moduleId, tableName) {
    const preview = byId("module-db-rows-preview");
    if (!preview || !moduleId || !tableName) return;
    fetch("/api/v1/dashboard/module-db/rows?module_id=" + encodeURIComponent(moduleId) + "&table=" + encodeURIComponent(tableName) + "&limit=20")
      .then(function(res) { return res.json(); })
      .then(function(data) {
        preview.classList.remove("u-hidden");
        preview.textContent = JSON.stringify(data.rows || [], null, 2);
      })
      .catch(function(err) {
        preview.classList.remove("u-hidden");
        preview.textContent = "Error querying rows: " + err.message;
      });
  }

  function initModuleDbSection() {
    const refreshBtn = byId("module-db-refresh-btn");
    if (refreshBtn) refreshBtn.addEventListener("click", loadModuleDbTables);
    const form = byId("module-db-create-form");
    if (!form) return;
    form.addEventListener("submit", function(e) {
      e.preventDefault();
      const modId = (byId("module-db-mod-id")?.value || "").trim();
      const tbl = (byId("module-db-table-name")?.value || "").trim();
      const rawCols = (byId("module-db-columns")?.value || "").trim();
      const fb = byId("module-db-feedback");
      const columns = rawCols ? rawCols.split(",").map(function(entry) {
        const parts = entry.trim().split(":");
        return {
          name: (parts[0] || "").trim(),
          type: (parts[1] || "TEXT").trim(),
          primary_key: (parts[2] || "").trim().toLowerCase() === "pk"
        };
      }).filter(function(c) { return c.name.length > 0; }) : [];
      postJson("/api/v1/dashboard/module-db/tables", { module_id: modId, table: tbl, columns: columns })
        .then(function(res) {
          if (res.ok && res.json.ok) {
            if (fb) fb.textContent = "Created table " + res.json.physical_table + " in gateway.db.";
            if (byId("module-db-table-name")) byId("module-db-table-name").value = "";
            if (byId("module-db-columns")) byId("module-db-columns").value = "";
            loadModuleDbTables();
          } else if (fb) {
            fb.textContent = res.json.message || "Failed to create module table.";
          }
        })
        .catch(function(err) {
          if (fb) fb.textContent = "Error: " + err.message;
        });
    });
  }

  function setInputValueIfPresent(id, val) {
    const el = byId(id);
    if (el) el.value = val;
  }

  function applyAuthPasswordUpdateResult(result, okBox, errBox) {
    if (!result.ok) {
      if (errBox) {
        errBox.textContent = result.json?.error?.message
          || result.json?.message
          || ("Failed to update credentials (HTTP " + result.status + ")");
        setMessageVisible(errBox, true);
      }
      return;
    }
    setInputValueIfPresent("auth-current-password", "");
    setInputValueIfPresent("auth-new-password", "");
    setInputValueIfPresent("auth-confirm-password", "");
    const userPill = byId("ui-auth-user");
    if (result.json?.username && userPill) {
      userPill.textContent = result.json.username;
    }
    if (okBox) {
      okBox.textContent = result.json?.message || "UI credentials updated.";
      setMessageVisible(okBox, true);
    }
  }

  function initAuthPasswordForm() {
    const form = byId("auth-password-form");
    if (!form) return;
    form.addEventListener("submit", function(ev) {
      ev.preventDefault();
      const okBox = byId("auth-pw-ok-msg");
      const errBox = byId("auth-pw-err-msg");
      const btn = byId("save-auth-pw-btn");
      setMessageVisible(okBox, false);
      setMessageVisible(errBox, false);

      const username = (byId("auth-username")?.value || "").trim();
      const currentPassword = byId("auth-current-password")?.value || "";
      const newPassword = byId("auth-new-password")?.value || "";
      const confirmPassword = byId("auth-confirm-password")?.value || "";

      const validationErr = newPassword.length < 8
        ? "New password must be at least 8 characters."
        : (newPassword !== confirmPassword ? "New password and confirmation do not match." : "");
      if (validationErr) {
        if (errBox) {
          errBox.textContent = validationErr;
          setMessageVisible(errBox, true);
        }
        return;
      }

      if (btn) {
        btn.disabled = true;
        btn.textContent = "Updating...";
      }
      postJson("/api/v1/auth/change-password", {
        username: username || undefined,
        current_password: currentPassword,
        new_password: newPassword
      })
        .then(function(result) {
          if (btn) {
            btn.disabled = false;
            btn.textContent = "Update UI Credentials";
          }
          applyAuthPasswordUpdateResult(result, okBox, errBox);
        })
        .catch(function(err) {
          if (btn) {
            btn.disabled = false;
            btn.textContent = "Update UI Credentials";
          }
          if (errBox) {
            errBox.textContent = "Network error: " + err.message;
            setMessageVisible(errBox, true);
          }
        });
    });
  }

  // App Shell Console Facade
  const GatewayConsole = {
    syncHashNavigation: function() {
      const hash = window.location.hash;
      const raw = (hash || "").replace(/^#/, "").trim().toLowerCase();
      const targetKey = normalizeRoute(hash);
      const tab = raw === "muse-settings" ? "muse" : undefined;
      navigateTo(targetKey, tab);
    },
    start: function() {
      document.documentElement.classList.add("ui-shell-ready");
      initToolbarAndNavigation();
      initUpgradeQueueDialog();
      initModuleActionDialog();
      initCatalogGrid();
      initCustomInstallForm();
      initModuleDbSection();
      initOmniRouteForm();
      initMuseForm();
      initMusePoolControls();
      initJevConfigForm();
      initAddAccountForm();
      initAuthPasswordForm();
      this.syncHashNavigation();
      window.addEventListener("hashchange", this.syncHashNavigation.bind(this));
      loadOverview();
    }
  };

  window.GatewayConsole = GatewayConsole;
  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", function() { GatewayConsole.start(); });
  } else {
    GatewayConsole.start();
  }
})();
