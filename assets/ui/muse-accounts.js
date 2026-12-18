(function() {
  "use strict";

  function byId(id) {
    return document.getElementById(id);
  }

  function escapeHtml(text) {
    return String(text == null ? "" : text)
      .replaceAll("&", "&amp;")
      .replaceAll("<", "&lt;")
      .replaceAll(">", "&gt;")
      .replaceAll("\"", "&quot;")
      .replaceAll("'", "&#39;");
  }

  function showBox(el, msg) {
    if (!el) return;
    el.textContent = msg || "";
    el.classList.toggle("is-hidden", !msg);
  }

  function postJson(url, payload) {
    return fetch(url, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(payload || {}),
    }).then(function(res) {
      return res.json().catch(function() { return {}; }).then(function(json) {
        return { ok: res.ok, status: res.status, json: json };
      });
    });
  }

  function extractError(result, fallback) {
    const j = result && result.json ? result.json : {};
    if (j.error && j.error.message) return j.error.message;
    if (j.message) return j.message;
    return fallback + " (HTTP " + (result ? result.status : "?") + ")";
  }

  function formatDurationShort(totalSecs) {
    const secs = Math.max(0, Number(totalSecs) || 0);
    if (secs >= 86400) {
      const days = Math.floor(secs / 86400);
      const hrs = Math.floor((secs % 86400) / 3600);
      return days + "d " + hrs + "h";
    }
    if (secs >= 3600) {
      const hrs = Math.floor(secs / 3600);
      const mins = Math.floor((secs % 3600) / 60);
      return hrs + "h " + mins + "m";
    }
    if (secs >= 60) {
      return Math.ceil(secs / 60) + "m";
    }
    return secs + "s";
  }

  const kpiTotal = byId("kpi-total");
  const kpiHealthy = byId("kpi-healthy");
  const kpiVideoReady = byId("kpi-video-ready");
  const kpiCooldown = byId("kpi-cooldown");
  const kpiCapacity = byId("kpi-capacity");
  const tbody = byId("accounts-tbody");
  const btnRefresh = byId("btn-refresh");
  const btnResetVideo = byId("btn-reset-video");
  const btnResetAll = byId("btn-reset-all");
  const listOk = byId("list-ok-msg");
  const listErr = byId("list-err-msg");

  const editorForm = byId("account-editor-form");
  const editorBadge = byId("editor-mode-badge");
  const editIdInput = byId("edit-account-id");
  const labelInput = byId("acc-label");
  const baseUrlInput = byId("acc-base-url");
  const wsUrlInput = byId("acc-ws-url");
  const vmIdInput = byId("acc-vm-id");
  const cookieInput = byId("acc-cookie");
  const tokenInput = byId("acc-access-token");
  const notaryInput = byId("acc-notary-token");
  const proxyInput = byId("acc-proxy-url");
  const enabledInput = byId("acc-enabled");
  const clearProxyWrap = byId("clear-proxy-wrap");
  const clearProxyInput = byId("acc-clear-proxy");
  const btnSave = byId("btn-save-account");
  const btnCancelEdit = byId("btn-cancel-edit");
  const editorOk = byId("editor-ok-msg");
  const editorErr = byId("editor-err-msg");

  const harLabelInput = byId("har-pool-label");
  const harFileInput = byId("har-pool-file");
  const harOk = byId("har-ok-msg");
  const harErr = byId("har-err-msg");

  const bulkForm = byId("bulk-cookie-form");
  const bulkPrefixInput = byId("bulk-label-prefix");
  const bulkCookiesInput = byId("bulk-cookies");
  const btnBulkAdd = byId("btn-bulk-add");
  const bulkOk = byId("bulk-ok-msg");
  const bulkErr = byId("bulk-err-msg");

  let accountsById = {};
  let snapshotGen = 0;
  let editorRev = 0;

  function applyMutationSnapshot(data) {
    snapshotGen += 1;
    renderSnapshot(data);
  }

  function formatStatus(acc) {
    let label = acc.enabled ? "Active" : "Disabled";
    if (acc.on_cooldown) {
      label = "Global Cooldown (" + formatDurationShort(acc.cooldown_remaining_secs) + ")";
    } else if (acc.enabled && (acc.video_region_blocked || acc.on_video_cooldown)) {
      label = "Active (Chat/Img)";
    }
    if (acc.in_flight > 0) {
      return label + " · " + acc.in_flight + " running";
    }
    return label;
  }

  function formatVideoQuotaCell(acc) {
    const clips = Number(acc.clips_7d) || 0;
    const secs = Number(acc.seconds_7d) || 0;
    const usage = clips + " clips · " + secs + "s";
    let stateText = "Video Ready";
    let badgeClass = "badge badge-ok tabular-nums";
    if (!acc.enabled) {
      stateText = "Disabled";
      badgeClass = "badge badge-idle tabular-nums";
    } else if (acc.video_region_blocked) {
      stateText = "Region Blocked";
      badgeClass = "badge badge-idle tabular-nums";
    } else if (acc.on_video_cooldown) {
      stateText = "7d Cap (" + formatDurationShort(acc.video_cooldown_remaining_secs) + ")";
      badgeClass = "badge badge-accent tabular-nums";
    } else if (acc.on_cooldown) {
      stateText = "Token Cooldown";
      badgeClass = "badge badge-idle tabular-nums";
    }

    let subHint = "";
    if (acc.last_video_error && (acc.on_video_cooldown || acc.video_region_blocked)) {
      subHint = "<div class=\"hint\">" + escapeHtml(acc.last_video_error) + "</div>";
    } else if (acc.next_video_slot_at && clips > 0) {
      const nowEpoch = Math.floor(Date.now() / 1000);
      const rollOff = Math.max(0, Number(acc.next_video_slot_at) - nowEpoch);
      if (rollOff > 0) {
        subHint = "<div class=\"hint\">Next 7d slot in " + escapeHtml(formatDurationShort(rollOff)) + "</div>";
      }
    }

    return "<div><span class=\"" + badgeClass + "\">" + escapeHtml(usage + " · " + stateText) + "</span></div>" + subHint;
  }

  function formatBadges(acc) {
    const parts = [];
    if (acc.has_cookie) parts.push("Cookie");
    if (acc.has_access_token) parts.push("Token");
    if (acc.has_notary_token) parts.push("Notary");
    if (acc.has_proxy) parts.push("Proxy");
    if (!parts.length) return "None";
    return parts.join(" · ");
  }

  function renderSnapshot(data) {
    const accounts = (data && data.accounts) || [];
    accountsById = {};
    accounts.forEach(function(acc) {
      if (acc && acc.id) accountsById[acc.id] = acc;
    });

    if (kpiTotal) kpiTotal.textContent = String(data.total_accounts != null ? data.total_accounts : accounts.length);
    if (kpiHealthy) kpiHealthy.textContent = String(data.healthy_accounts != null ? data.healthy_accounts : 0);
    if (kpiVideoReady) {
      const fallbackVideoReady = accounts.filter(function(a) { return a && a.video_eligible; }).length;
      kpiVideoReady.textContent = String(
        data.video_eligible_accounts != null ? data.video_eligible_accounts : fallbackVideoReady
      );
    }
    if (kpiCooldown) {
      const globalCd = data.cooldown_accounts != null ? data.cooldown_accounts : 0;
      const videoCd = data.video_cooldown_accounts != null ? data.video_cooldown_accounts : 0;
      kpiCooldown.textContent = videoCd > 0 ? (globalCd + " / " + videoCd) : String(globalCd);
    }
    if (kpiCapacity) {
      kpiCapacity.textContent = (data.total_in_flight || 0) + " / " + (data.total_capacity || 0);
    }

    if (!tbody) return;
    if (!accounts.length) {
      tbody.innerHTML = "<tr><td colspan=\"6\" class=\"empty-hint\">No Muse accounts registered yet. Add one below or import a HAR file.</td></tr>";
      return;
    }

    tbody.innerHTML = accounts.map(function(acc) {
      const id = escapeHtml(acc.id);
      const label = escapeHtml(acc.label || acc.id);
      const vm = escapeHtml(acc.vm_id || "auto-vm");
      const ws = acc.ws_url ? ("<div class=\"hint\"><code>" + escapeHtml(acc.ws_url) + "</code></div>") : "";
      const errHint = acc.last_error ? ("<div class=\"hint\">" + escapeHtml(acc.last_error) + "</div>") : "";
      const toggleText = acc.enabled ? "Disable" : "Enable";
      const nextEnabled = acc.enabled ? "false" : "true";
      return "<tr>" +
        "<td><strong>" + label + "</strong><div class=\"hint\"><code>" + id + "</code></div></td>" +
        "<td><code>" + vm + "</code>" + ws + "</td>" +
        "<td><span class=\"pill gray\">" + escapeHtml(formatBadges(acc)) + "</span></td>" +
        "<td>" + formatVideoQuotaCell(acc) + "</td>" +
        "<td><span class=\"pill gray\">" + escapeHtml(formatStatus(acc)) + "</span>" + errHint + "</td>" +
        "<td>" +
          "<button type=\"button\" class=\"btn secondary\" data-action=\"edit\" data-id=\"" + id + "\">Edit</button> " +
          "<button type=\"button\" class=\"btn secondary\" data-action=\"toggle\" data-id=\"" + id + "\" data-next=\"" + nextEnabled + "\">" + toggleText + "</button> " +
          "<button type=\"button\" class=\"btn secondary\" data-action=\"reset\" data-id=\"" + id + "\">Reset</button> " +
          "<button type=\"button\" class=\"btn secondary\" data-action=\"delete\" data-id=\"" + id + "\">Delete</button>" +
        "</td>" +
      "</tr>";
    }).join("");
  }

  function loadAccounts() {
    showBox(listErr, "");
    const reqGen = ++snapshotGen;
    fetch("/api/v1/dashboard/muse/accounts")
      .then(function(res) { return res.json().then(function(json) { return { ok: res.ok, status: res.status, json: json }; }); })
      .then(function(result) {
        if (reqGen !== snapshotGen) return;
        if (!result.ok) {
          showBox(listErr, extractError(result, "Failed to load Muse accounts"));
          return;
        }
        renderSnapshot(result.json);
      })
      .catch(function(err) {
        if (reqGen !== snapshotGen) return;
        showBox(listErr, "Network error loading accounts: " + err.message);
      });
  }

  function resetEditorToAddMode() {
    editorRev += 1;
    if (editIdInput) editIdInput.value = "";
    if (editorBadge) editorBadge.textContent = "Add New";
    if (btnSave) btnSave.textContent = "Add Account";
    if (btnCancelEdit) btnCancelEdit.classList.add("is-hidden");
    if (clearProxyWrap) clearProxyWrap.classList.add("is-hidden");
    if (clearProxyInput) clearProxyInput.checked = false;
    if (labelInput) labelInput.value = "";
    if (baseUrlInput) baseUrlInput.value = "https://muse.ai";
    if (wsUrlInput) wsUrlInput.value = "";
    if (vmIdInput) vmIdInput.value = "";
    if (cookieInput) cookieInput.value = "";
    if (tokenInput) tokenInput.value = "";
    if (notaryInput) notaryInput.value = "";
    if (proxyInput) proxyInput.value = "";
    if (enabledInput) enabledInput.checked = true;
  }

  function enterEditMode(acc) {
    if (!acc) return;
    editorRev += 1;
    showBox(editorOk, "");
    showBox(editorErr, "");
    if (editIdInput) editIdInput.value = acc.id;
    if (editorBadge) editorBadge.textContent = "Editing: " + (acc.label || acc.id);
    if (btnSave) btnSave.textContent = "Save Changes";
    if (btnCancelEdit) btnCancelEdit.classList.remove("is-hidden");
    if (clearProxyWrap) clearProxyWrap.classList.toggle("is-hidden", !acc.has_proxy);
    if (clearProxyInput) clearProxyInput.checked = false;
    if (labelInput) labelInput.value = acc.label || "";
    if (baseUrlInput) baseUrlInput.value = acc.base_url || "https://muse.ai";
    if (wsUrlInput) {
      const rawWs = acc.ws_url || "";
      if (rawWs.includes("[credentials masked]")) {
        wsUrlInput.value = "";
        wsUrlInput.placeholder = rawWs + " (leave blank to keep)";
      } else {
        wsUrlInput.value = rawWs;
      }
    }
    if (vmIdInput) vmIdInput.value = acc.vm_id || "";
    if (cookieInput) cookieInput.value = "";
    if (tokenInput) tokenInput.value = "";
    if (notaryInput) notaryInput.value = "";
    if (proxyInput) proxyInput.value = "";
    if (enabledInput) enabledInput.checked = acc.enabled !== false;
    if (labelInput) labelInput.focus();
  }

  function handleTableAction(action, id, btn) {
    showBox(listOk, "");
    showBox(listErr, "");
    if (action === "edit") {
      enterEditMode(accountsById[id]);
      return;
    }
    if (action === "toggle") {
      const enabled = btn.dataset.next === "true";
      postJson("/api/v1/dashboard/muse/accounts/toggle", { id: id, enabled: enabled })
        .then(function(res) {
          if (!res.ok) {
            showBox(listErr, extractError(res, "Failed to update account state"));
            return;
          }
          applyMutationSnapshot(res.json);
          showBox(listOk, enabled ? "Account enabled." : "Account disabled.");
        })
        .catch(function(err) { showBox(listErr, "Network error: " + err.message); });
      return;
    }
    if (action === "reset") {
      postJson("/api/v1/dashboard/muse/accounts/reset-cooldown", { id: id })
        .then(function(res) {
          if (!res.ok) {
            showBox(listErr, extractError(res, "Failed to reset cooldown"));
            return;
          }
          applyMutationSnapshot(res.json);
          showBox(listOk, "Cooldown cleared for account.");
        })
        .catch(function(err) { showBox(listErr, "Network error: " + err.message); });
      return;
    }
    if (action === "delete") {
      const target = accountsById[id];
      const name = (target && target.label) || id;
      if (!window.confirm("Remove Muse account \"" + name + "\" from the pool?")) {
        return;
      }
      postJson("/api/v1/dashboard/muse/accounts/remove", { id: id })
        .then(function(res) {
          if (!res.ok) {
            showBox(listErr, extractError(res, "Failed to remove account"));
            return;
          }
          if (editIdInput && editIdInput.value === id) {
            resetEditorToAddMode();
          }
          applyMutationSnapshot(res.json);
          showBox(listOk, "Removed account \"" + name + "\".");
        })
        .catch(function(err) { showBox(listErr, "Network error: " + err.message); });
    }
  }

  if (tbody) {
    tbody.addEventListener("click", function(ev) {
      const btn = ev.target.closest("button[data-action]");
      if (!btn) return;
      const action = btn.dataset.action;
      const id = btn.dataset.id;
      if (action && id) {
        handleTableAction(action, id, btn);
      }
    });
  }

  if (btnRefresh) {
    btnRefresh.addEventListener("click", loadAccounts);
  }

  if (btnResetVideo) {
    btnResetVideo.addEventListener("click", function() {
      showBox(listOk, "");
      showBox(listErr, "");
      postJson("/api/v1/dashboard/muse/accounts/reset-cooldown", { scope: "video" })
        .then(function(res) {
          if (!res.ok) {
            showBox(listErr, extractError(res, "Failed to reset video cooldowns"));
            return;
          }
          applyMutationSnapshot(res.json);
          showBox(listOk, "Cleared 7-day video cooldown on all Muse accounts (global & region states preserved).");
        })
        .catch(function(err) { showBox(listErr, "Network error: " + err.message); });
    });
  }

  if (btnResetAll) {
    btnResetAll.addEventListener("click", function() {
      showBox(listOk, "");
      showBox(listErr, "");
      postJson("/api/v1/dashboard/muse/accounts/reset-cooldown", {})
        .then(function(res) {
          if (!res.ok) {
            showBox(listErr, extractError(res, "Failed to reset cooldowns"));
            return;
          }
          applyMutationSnapshot(res.json);
          showBox(listOk, "Cleared cooldown on all Muse accounts.");
        })
        .catch(function(err) { showBox(listErr, "Network error: " + err.message); });
    });
  }

  if (btnCancelEdit) {
    btnCancelEdit.addEventListener("click", function() {
      showBox(editorOk, "");
      showBox(editorErr, "");
      resetEditorToAddMode();
    });
  }

  if (editorForm) {
    editorForm.addEventListener("submit", function(ev) {
      ev.preventDefault();
      showBox(editorOk, "");
      showBox(editorErr, "");
      const editingId = editIdInput ? editIdInput.value.trim() : "";
      const isEdit = Boolean(editingId);
      const wsVal = wsUrlInput ? wsUrlInput.value.trim() : "";
      const payload = {
        label: labelInput ? labelInput.value.trim() : "",
        base_url: baseUrlInput ? baseUrlInput.value.trim() : "https://muse.ai",
        vm_id: vmIdInput ? vmIdInput.value.trim() : "",
        cookie: cookieInput ? cookieInput.value.trim() : "",
        access_token: tokenInput ? tokenInput.value.trim() : "",
        notary_token: notaryInput ? notaryInput.value.trim() : "",
        proxy_url: proxyInput ? proxyInput.value.trim() : "",
        enabled: enabledInput ? enabledInput.checked : true,
      };
      if (!isEdit || (wsVal.length > 0 && !wsVal.includes("[credentials masked]"))) {
        payload.ws_url = wsVal;
      }
      if (isEdit) {
        payload.id = editingId;
        if (clearProxyInput && clearProxyInput.checked) {
          payload.clear_proxy = true;
        }
      } else if (!payload.cookie && !payload.access_token) {
        showBox(editorErr, "Provide at least a Session Cookie or Access Token for a new account.");
        return;
      }

      const submitRev = editorRev;
      const endpoint = isEdit
        ? "/api/v1/dashboard/muse/accounts/update"
        : "/api/v1/dashboard/muse/accounts";
      if (btnSave) btnSave.disabled = true;

      postJson(endpoint, payload)
        .then(function(res) {
          if (btnSave) btnSave.disabled = false;
          if (!res.ok) {
            showBox(editorErr, extractError(res, isEdit ? "Failed to update account" : "Failed to add account"));
            return;
          }
          applyMutationSnapshot(res.json);
          if (submitRev === editorRev) {
            resetEditorToAddMode();
          }
          showBox(editorOk, isEdit ? "Account updated and persisted." : "Account added to pool.");
        })
        .catch(function(err) {
          if (btnSave) btnSave.disabled = false;
          showBox(editorErr, "Network error: " + err.message);
        });
    });
  }

  if (harFileInput) {
    harFileInput.addEventListener("change", function() {
      const file = harFileInput.files ? harFileInput.files[0] : null;
      if (!file) return;
      showBox(harOk, "");
      showBox(harErr, "");
      const label = harLabelInput ? harLabelInput.value.trim() : "";
      const url = label
        ? ("/muse-ai/v1/config/har?account=" + encodeURIComponent(label))
        : "/muse-ai/v1/config/har?mode=add";
      file.text()
        .then(function(text) {
          return fetch(url, {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: text,
          });
        })
        .then(function(res) {
          return res.json().catch(function() { return {}; }).then(function(json) {
            return { ok: res.ok, status: res.status, json: json };
          });
        })
        .then(function(res) {
          harFileInput.value = "";
          if (!res.ok) {
            showBox(harErr, extractError(res, "HAR import failed"));
            return;
          }
          if (harLabelInput) harLabelInput.value = "";
          const acct = res.json.account || label || "new pool account";
          showBox(harOk, "Imported HAR into pool account \"" + acct + "\".");
          loadAccounts();
        })
        .catch(function(err) {
          harFileInput.value = "";
          showBox(harErr, "Error reading HAR: " + err.message);
        });
    });
  }

  if (bulkForm) {
    bulkForm.addEventListener("submit", function(ev) {
      ev.preventDefault();
      showBox(bulkOk, "");
      showBox(bulkErr, "");
      const raw = bulkCookiesInput ? bulkCookiesInput.value.trim() : "";
      const lines = raw.split(/[\r\n]+/).map(function(s) { return s.trim(); }).filter(Boolean);
      if (!lines.length) {
        showBox(bulkErr, "Enter at least one session cookie (one per line).");
        return;
      }
      if (btnBulkAdd) btnBulkAdd.disabled = true;
      postJson("/api/v1/dashboard/muse/accounts", {
        accounts: lines,
        label: bulkPrefixInput && bulkPrefixInput.value.trim() ? bulkPrefixInput.value.trim() : undefined,
      })
        .then(function(res) {
          if (btnBulkAdd) btnBulkAdd.disabled = false;
          if (!res.ok) {
            showBox(bulkErr, extractError(res, "Bulk add failed"));
            return;
          }
          if (bulkCookiesInput) bulkCookiesInput.value = "";
          if (bulkPrefixInput) bulkPrefixInput.value = "";
          applyMutationSnapshot(res.json);
          showBox(bulkOk, "Added " + res.json.added_count + " account(s). Total in pool: " + res.json.total_accounts + ".");
        })
        .catch(function(err) {
          if (btnBulkAdd) btnBulkAdd.disabled = false;
          showBox(bulkErr, "Network error: " + err.message);
        });
    });
  }

  loadAccounts();
})();
