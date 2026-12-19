#!/usr/bin/env node
/*
 * Deterministic browser workflow checks for the embedded pages and modern UI shell.
 * Zero waitForTimeout sleeps: all assertions synchronize on explicit network/DOM/layout conditions.
 */
"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const { chromium } = require(process.env.PLAYWRIGHT_MODULE || "playwright");
const baseUrl = process.env.GATEWAY_BASE_URL || "http://127.0.0.1:28130";
const DEFAULT_VIEWPORT = Object.freeze({ width: 1440, height: 900 });
const UI_USERNAME = process.env.GW_UI_USERNAME || "admin";
const UI_PASSWORD = process.env.GW_UI_PASSWORD || "TestGatewayAuth123!";
const SCREENSHOT_DIR = path.resolve(__dirname, "../../target/screenshots");
fs.mkdirSync(SCREENSHOT_DIR, { recursive: true });

let sharedStorageState = null;

async function newPage(browser, viewport = DEFAULT_VIEWPORT) {
  const options = sharedStorageState ? { viewport, storageState: sharedStorageState } : { viewport };
  const context = await browser.newContext(options);
  const page = await context.newPage();
  const pageErrors = [];
  page.on("pageerror", (error) => pageErrors.push(error.message));
  return { context, page, pageErrors };
}

async function waitForMinWidth(page, selector, minWidth) {
  await page.waitForFunction(
    ({ sel, min }) => {
      const el = document.querySelector(sel);
      return Boolean(el) && el.getBoundingClientRect().width >= min;
    },
    { sel: selector, min: minWidth }
  );
}

async function waitForBodyDarkState(page, expectedDark) {
  await page.waitForFunction(
    (expected) => document.body.classList.contains("dark") === expected,
    expectedDark
  );
}

async function authAndLoginWorkflow(browser) {
  const context = await browser.newContext({ viewport: DEFAULT_VIEWPORT });
  const page = await context.newPage();
  const pageErrors = [];
  page.on("pageerror", (error) => pageErrors.push(error.message));

  const apiRes = await page.request.get(`${baseUrl}/muse-ai/models`);
  assert.equal(apiRes.status(), 200);

  const statusResponsePromise = page.waitForResponse(
    (res) => res.url().includes("/api/v1/auth/status") && res.status() === 200
  );
  await page.goto(`${baseUrl}/dashboard`, { waitUntil: "domcontentloaded" });
  assert.equal(new URL(page.url()).pathname, "/login");
  await page.locator("#login-form").waitFor({ state: "visible" });
  const statusResponse = await statusResponsePromise;
  const statusBody = await statusResponse.json();
  await page.waitForFunction(() => {
    const btn = document.getElementById("login-submit-btn");
    return Boolean(btn) && !btn.disabled;
  });

  await page.locator("#login-username").fill(UI_USERNAME);
  await page.locator("#login-password").fill(UI_PASSWORD);
  if (statusBody.needs_setup) {
    await page.locator("#confirm-password-group").waitFor({ state: "visible" });
    await page.locator("#login-password-confirm").fill(UI_PASSWORD);
  } else {
    assert.equal(await page.locator("#confirm-password-group").isVisible(), false);
  }
  await page.screenshot({ path: path.join(SCREENSHOT_DIR, "gateway_login_desktop.png"), fullPage: true });
  await page.locator("#login-theme-btn").click();
  await waitForBodyDarkState(page, true);
  await page.screenshot({ path: path.join(SCREENSHOT_DIR, "gateway_login_dark.png"), fullPage: true });
  await page.locator("#login-theme-btn").click();
  await waitForBodyDarkState(page, false);
  await page.locator("#login-submit-btn").click();
  await page.waitForURL((url) => url.pathname === "/dashboard");
  await page.locator("#ui-logout-btn").waitFor({ state: "visible" });

  sharedStorageState = await context.storageState();
  assert.deepEqual(pageErrors, []);
  await context.close();
}

async function logoutWorkflow(browser) {
  const { context, page, pageErrors } = await newPage(browser);
  await page.goto(`${baseUrl}/dashboard`, { waitUntil: "domcontentloaded" });
  await page.locator("#ui-logout-btn").waitFor({ state: "visible" });
  await page.locator("#ui-logout-btn").click();
  await page.waitForURL((url) => url.pathname === "/login");
  await page.goto(`${baseUrl}/image-template`, { waitUntil: "domcontentloaded" });
  assert.equal(new URL(page.url()).pathname, "/login");
  assert.deepEqual(pageErrors, []);
  await context.close();
}

async function imageSuccess(browser) {
  const { context, page, pageErrors } = await newPage(browser);
  await page.route("**/muse-ai/v1/images/fixture/content", (route) => route.fulfill({
    contentType: "image/svg+xml",
    body: '<svg xmlns="http://www.w3.org/2000/svg" width="1" height="1"/>',
  }));
  await page.route("**/muse-ai/v1/create-image*", (route) => route.fulfill({
    contentType: "application/json",
    body: JSON.stringify({ status: "completed", image_url: "/muse-ai/v1/images/fixture/content" }),
  }));
  await page.goto(`${baseUrl}/image-template`, { waitUntil: "domcontentloaded" });
  await page.locator("#prompt").fill("A fixture image");
  const contentResponse = page.waitForResponse((response) => response.url().endsWith("/muse-ai/v1/images/fixture/content"));
  await page.locator("#btn-create").click();
  await page.locator("#result-card").waitFor({ state: "visible" });
  assert.equal(await page.locator("#image-viewer").getAttribute("src"), "/muse-ai/v1/images/fixture/content");
  assert.equal((await contentResponse).ok(), true);
  await page.waitForFunction(() => {
    const image = document.getElementById("image-viewer");
    return Boolean(image) && image.complete && image.naturalWidth > 0;
  });
  await page.screenshot({ path: path.join(SCREENSHOT_DIR, "image_studio_desktop.png"), fullPage: true });
  assert.deepEqual(pageErrors, []);
  await context.close();
}

async function imageFailure(browser) {
  const { context, page, pageErrors } = await newPage(browser);
  await page.route("**/muse-ai/v1/create-image*", (route) => route.fulfill({
    status: 400,
    contentType: "application/json",
    body: JSON.stringify({ error: { message: "Fixture image failure" } }),
  }));
  await page.goto(`${baseUrl}/image-template`, { waitUntil: "domcontentloaded" });
  await page.locator("#prompt").fill("A rejected fixture image");
  await page.locator("#btn-create").click();
  await page.getByText("Fixture image failure").waitFor();
  await page.waitForFunction(() => {
    const btn = document.getElementById("btn-create");
    return Boolean(btn) && !btn.disabled;
  });
  assert.deepEqual(pageErrors, []);
  await context.close();
}

async function videoSuccess(browser) {
  const { context, page, pageErrors } = await newPage(browser);
  await page.route("**/muse-ai/v1/videos/fixture/content", (route) => route.fulfill({
    status: 200,
    contentType: "video/mp4",
    body: Buffer.alloc(1024),
  }));
  await page.route("**/muse-ai/v1/create-video", (route) => route.fulfill({
    contentType: "application/json",
    body: JSON.stringify({ status: "completed", media_validated: true, video_url: "/muse-ai/v1/videos/fixture/content" }),
  }));
  await page.goto(`${baseUrl}/video-template`, { waitUntil: "domcontentloaded" });
  await page.locator("#topic").fill("a fixture sunrise");
  await page.locator("#character").fill("a fixture fox");
  const contentResponse = page.waitForResponse((response) => response.url().endsWith("/muse-ai/v1/videos/fixture/content"));
  await page.locator("#go").click();
  await page.locator("#video-player").waitFor({ state: "visible" });
  assert.equal(await page.locator("#video-player").getAttribute("src"), "/muse-ai/v1/videos/fixture/content");
  assert.equal((await contentResponse).ok(), true);
  await page.evaluate(() => window.scrollTo(0, 0));
  await page.screenshot({ path: path.join(SCREENSHOT_DIR, "video_studio_desktop.png"), fullPage: true });
  assert.deepEqual(pageErrors, []);
  await context.close();
}

async function videoNetworkFailure(browser) {
  const { context, page, pageErrors } = await newPage(browser);
  await page.route("**/muse-ai/v1/create-video", (route) => route.abort("failed"));
  await page.goto(`${baseUrl}/video-template`, { waitUntil: "domcontentloaded" });
  await page.locator("#topic").fill("a fixture outage");
  await page.locator("#character").fill("a fixture fox");
  await page.locator("#go").click();
  await page.locator("#errbox").waitFor({ state: "visible" });
  await page.waitForFunction(() => {
    const btn = document.getElementById("go");
    return Boolean(btn) && !btn.disabled;
  });
  assert.deepEqual(pageErrors, []);
  await context.close();
}

async function harFailure(browser) {
  const { context, page, pageErrors } = await newPage(browser);
  await page.route("**/muse-ai/v1/config", (route) => route.fulfill({
    contentType: "application/json",
    body: JSON.stringify({ config: [] }),
  }));
  await page.route("**/muse-ai/v1/config/har", (route) => route.fulfill({
    status: 400,
    contentType: "application/json",
    body: JSON.stringify({ error: { message: "Fixture HAR failure" } }),
  }));
  await page.goto(`${baseUrl}/muse-config`, { waitUntil: "domcontentloaded" });
  await page.locator("#har-file").setInputFiles({
    name: "fixture.har",
    mimeType: "application/json",
    buffer: Buffer.from('{"log":{"entries":[]}}'),
  });
  await page.locator("#apply").click();
  await page.getByText("Fixture HAR failure").waitFor();
  await page.waitForFunction(() => {
    const btn = document.getElementById("apply");
    return Boolean(btn) && !btn.disabled;
  });
  await page.screenshot({ path: path.join(SCREENSHOT_DIR, "muse_config_desktop.png"), fullPage: true });
  assert.deepEqual(pageErrors, []);
  await context.close();
}

async function museAccountsPoolAndQuotaWorkflow(browser) {
  const { context, page, pageErrors } = await newPage(browser, { width: 1920, height: 1080 });

  const initialLoad = page.waitForResponse(
    (res) => res.url().includes("/api/v1/dashboard/muse/accounts") && res.request().method() === "GET"
  );
  await page.goto(`${baseUrl}/muse-accounts`, { waitUntil: "domcontentloaded" });
  await initialLoad;
  await page.locator("#kpi-video-ready").waitFor({ state: "visible" });
  await page.locator("#btn-reset-video").waitFor({ state: "visible" });
  await waitForMinWidth(page, "main.wrap", 1880);

  const wrapBox = await page.locator("main.wrap").boundingBox();
  assert.equal(
    Boolean(wrapBox && wrapBox.width >= 1880),
    true,
    `/muse-accounts main.wrap must expand full fluid width on 1920px viewport (got ${wrapBox ? wrapBox.width : 0})`
  );
  assert.match(await page.locator("thead").textContent(), /7d Video Quota/);

  await page.locator("#acc-label").fill("E2E Muse Video2 US");
  await page.locator("#acc-cookie").fill("datr=e2e_muse_video2_cookie;");
  await page.locator("#btn-save-account").click();
  await page.locator("#editor-ok-msg").waitFor({ state: "visible" });
  await page.waitForFunction(() => {
    const kpi = document.getElementById("kpi-video-ready");
    const tbody = document.getElementById("accounts-tbody");
    return (
      Boolean(kpi) &&
      kpi.textContent.trim() === "1" &&
      Boolean(tbody) &&
      tbody.textContent.includes("0 clips · 0s · Video Ready")
    );
  });
  assert.equal((await page.locator("#kpi-video-ready").textContent()).trim(), "1");
  assert.match(await page.locator("#accounts-tbody").textContent(), /0 clips · 0s · Video Ready/);

  let capturedResetBody = null;
  await page.route("**/api/v1/dashboard/muse/accounts/reset-cooldown", async (route) => {
    capturedResetBody = JSON.parse(route.request().postData() || "{}");
    await route.fulfill({
      status: 200,
      contentType: "application/json",
      body: JSON.stringify({
        total_accounts: 3,
        healthy_accounts: 3,
        cooldown_accounts: 0,
        video_eligible_accounts: 2,
        video_cooldown_accounts: 0,
        video_region_blocked_accounts: 1,
        total_in_flight: 0,
        total_capacity: 6,
        accounts: [
          {
            id: "acc-ready",
            label: "CA Ready",
            vm_id: "vm-ca-1",
            enabled: true,
            has_cookie: true,
            video_eligible: true,
            clips_7d: 2,
            seconds_7d: 60,
            on_cooldown: false,
            on_video_cooldown: false,
            video_region_blocked: false
          },
          {
            id: "acc-reset",
            label: "CA Unlocked",
            vm_id: "vm-ca-2",
            enabled: true,
            has_cookie: true,
            video_eligible: true,
            clips_7d: 3,
            seconds_7d: 75,
            on_cooldown: false,
            on_video_cooldown: false,
            video_region_blocked: false
          },
          {
            id: "acc-region",
            label: "VN Region Blocked",
            vm_id: "vm-vn-1",
            enabled: true,
            has_cookie: true,
            video_eligible: false,
            clips_7d: 0,
            seconds_7d: 0,
            on_cooldown: false,
            on_video_cooldown: false,
            video_region_blocked: true,
            last_video_error: "not available for the country/region"
          }
        ]
      })
    });
  });

  await page.locator("#btn-reset-video").click();
  await page.locator("#list-ok-msg").waitFor({ state: "visible" });
  await page.waitForFunction(() => {
    const kpi = document.getElementById("kpi-video-ready");
    const tbody = document.getElementById("accounts-tbody");
    return (
      Boolean(kpi) &&
      kpi.textContent.trim() === "2" &&
      Boolean(tbody) &&
      tbody.textContent.includes("2 clips · 60s · Video Ready")
    );
  });
  assert.deepEqual(capturedResetBody, { scope: "video" });
  assert.equal((await page.locator("#kpi-video-ready").textContent()).trim(), "2");
  const tableText = await page.locator("#accounts-tbody").textContent();
  assert.match(tableText, /2 clips · 60s · Video Ready/);
  assert.match(tableText, /Region Blocked/);
  assert.match(tableText, /Active \(Chat\/Img\)/);
  await page.unroute("**/api/v1/dashboard/muse/accounts/reset-cooldown");

  const listRes = await page.request.get(`${baseUrl}/api/v1/dashboard/muse/accounts`);
  const listJson = await listRes.json();
  for (const acc of listJson.accounts || []) {
    if (acc.label === "E2E Muse Video2 US") {
      const delRes = await page.request.post(`${baseUrl}/api/v1/dashboard/muse/accounts/remove`, {
        data: { id: acc.id }
      });
      assert.equal(delRes.ok(), true);
    }
  }

  await page.screenshot({ path: path.join(SCREENSHOT_DIR, "muse_accounts_desktop.png"), fullPage: true });
  assert.deepEqual(pageErrors, []);
  await context.close();
}

async function moduleConfigAndDocsWorkflow(browser) {
  const { context, page, pageErrors } = await newPage(browser, { width: 1920, height: 1080 });

  await page.goto(`${baseUrl}/modules/omniroute/config`, { waitUntil: "domcontentloaded" });
  await page.locator("#dynamic-config-form").waitFor({ state: "visible" });
  await page.locator("#save-btn").waitFor({ state: "visible" });
  await waitForMinWidth(page, "main.wrap", 1880);
  const cfgWrapBox = await page.locator("main.wrap").boundingBox();
  assert.equal(
    Boolean(cfgWrapBox && cfgWrapBox.width >= 1880),
    true,
    `Standalone studio .wrap must expand full fluid width on 1920px viewport (got ${cfgWrapBox ? cfgWrapBox.width : 0})`
  );
  await page.screenshot({ path: path.join(SCREENSHOT_DIR, "module_config_desktop.png"), fullPage: true });

  await page.locator("#theme-toggle").click();
  await waitForBodyDarkState(page, true);
  await page.locator("#theme-toggle").click();
  await waitForBodyDarkState(page, false);

  await page.goto(`${baseUrl}/modules/omniroute/doc`, { waitUntil: "domcontentloaded" });
  await page.locator("article.doc-prose").waitFor({ state: "visible" });
  assert.match(await page.locator("article.doc-prose").textContent(), /OmniRoute LLM Proxy/);
  await page.screenshot({ path: path.join(SCREENSHOT_DIR, "module_doc_desktop.png"), fullPage: true });
  await page.locator("#theme-toggle").click();
  await waitForBodyDarkState(page, true);
  await page.screenshot({ path: path.join(SCREENSHOT_DIR, "module_doc_dark.png"), fullPage: true });
  await page.locator("#theme-toggle").click();
  await waitForBodyDarkState(page, false);

  await page.goto(`${baseUrl}/logout`, { waitUntil: "domcontentloaded" });
  await page.getByText("Confirm Sign Out").waitFor({ state: "visible" });
  await page.screenshot({ path: path.join(SCREENSHOT_DIR, "gateway_logout_desktop.png"), fullPage: true });
  await page.goto(`${baseUrl}/dashboard`, { waitUntil: "domcontentloaded" });
  assert.equal(new URL(page.url()).pathname, "/dashboard");
  await page.locator("#ui-logout-btn").waitFor({ state: "visible" });

  assert.deepEqual(pageErrors, []);
  await context.close();
}

async function verifySingleSidebarAndPinnedMode(page) {
  assert.equal(await page.locator("aside").count(), 1);
  const tablineDir = await page.locator("#provider-tabline").evaluate(
    (el) => globalThis.getComputedStyle(el).flexDirection
  );
  assert.equal(tablineDir, "row");

  const pinRes = await page.request.post(`${baseUrl}/api/v1/dashboard/modules/position`, {
    data: { id: "jev", menu_position: "sidebar", menu_order: 5 },
  });
  assert.equal(pinRes.ok(), true);
  try {
    await page.reload({ waitUntil: "domcontentloaded" });
    await page.locator('#sidebar-pinned-modules [data-tab="jev"]').waitFor({ state: "visible" });

    await page.locator('#sidebar-pinned-modules [data-tab="jev"]').click();
    await page.locator("#view-providers").waitFor({ state: "visible" });
    await page.locator("#panel-jev").waitFor({ state: "visible" });
    assert.equal(await page.locator("#provider-tabline").isVisible(), false);
    await page.waitForFunction(() => {
      const el = document.getElementById("panel-jev");
      if (!el) return false;
      const rect = el.getBoundingClientRect();
      return rect.x < 340 && rect.width >= 1560;
    });
    const panelBox = await page.locator("#panel-jev").boundingBox();
    assert.equal(
      Boolean(panelBox && panelBox.x < 340 && panelBox.width >= 1560),
      true,
      `Panel must sit flush beside main sidebar and stretch full fluid width on 1920px screen (got x=${panelBox ? panelBox.x : -1}, width=${panelBox ? panelBox.width : 0})`
    );
    const providerSettingsLink = page.locator('.side-nav > [data-go="providers"]:not([data-tab])');
    assert.equal(
      await providerSettingsLink.evaluate((el) => el.classList.contains("active")),
      false,
      "Provider Settings link must not stay highlighted when a Pinned Provider is active"
    );
    assert.equal(
      await page.locator('#sidebar-pinned-modules [data-tab="jev"]').evaluate((el) => el.classList.contains("active")),
      true
    );

    await page.locator("#pinned-all-providers-link").click();
    await page.locator("#provider-tabline").waitFor({ state: "visible" });
    assert.equal(await providerSettingsLink.evaluate((el) => el.classList.contains("active")), true);
  } finally {
    await page.request.post(`${baseUrl}/api/v1/dashboard/modules/position`, {
      data: { id: "jev", menu_position: "providers", menu_order: 30 },
    });
  }
}

async function dashboardOverviewAndNavigation(browser) {
  const { context, page, pageErrors } = await newPage(browser, { width: 1920, height: 1080 });
  await page.goto(`${baseUrl}/dashboard`, { waitUntil: "domcontentloaded" });

  await page.locator(".brand").waitFor({ state: "visible" });
  assert.match(await page.locator(".brand-name").textContent(), /Gateway Dashboard/i);
  await page.locator("#view-overview").waitFor({ state: "visible" });
  await waitForMinWidth(page, "#dashboard-main", 1630);
  const mainBox = await page.locator("#dashboard-main").boundingBox();
  assert.equal(
    Boolean(mainBox && mainBox.width >= 1630),
    true,
    `Dashboard main.wrap must expand full remaining viewport width beside 260px sidebar on 1920px screen (got ${mainBox ? mainBox.width : 0})`
  );

  await page.locator("#omni-target").waitFor({ state: "visible" });
  await page.locator("#jev-status").waitFor({ state: "visible" });
  await page.locator("#muse-status").waitFor({ state: "visible" });

  await page.locator('.side-nav [data-go="modules"]').click();
  await page.locator("#view-modules").waitFor({ state: "visible" });
  assert.equal(await page.locator("#view-overview").isVisible(), false);
  assert.match(await page.locator("#dashboard-breadcrumb").textContent(), /Installed Modules/);

  await page.waitForFunction(() => document.querySelectorAll("#modules-tbody tr").length >= 1);
  await page.locator("#modules-search").fill("omniroute");
  await page.waitForFunction(() => {
    const rows = Array.from(document.querySelectorAll("#modules-tbody tr"));
    return (
      rows.length >= 1 &&
      rows.every((row) => row.textContent.toLowerCase().includes("omniroute"))
    );
  });
  assert.equal((await page.locator("#modules-tbody tr").count()) >= 1, true);

  await page.locator("#cardMode").click();
  await page.locator("#modules-cards-wrap").waitFor({ state: "visible" });
  await page.locator("#listMode").click();
  await page.locator("#modules-table-wrap").waitFor({ state: "visible" });

  await page.locator('.side-nav [data-go="catalog"]').click();
  await page.locator("#view-catalog").waitFor({ state: "visible" });
  assert.match(await page.locator("#dashboard-breadcrumb").textContent(), /Catalog/);

  await page.locator('.side-nav [data-go="providers"]:not([data-tab])').click();
  await page.locator("#view-providers").waitFor({ state: "visible" });
  await page.locator("#panel-omni").waitFor({ state: "visible" });

  await page.locator("#tab-muse").click();
  await page.locator("#panel-muse").waitFor({ state: "visible" });
  assert.equal(await page.locator("#panel-omni").isVisible(), false);
  await verifySingleSidebarAndPinnedMode(page);

  await page.locator('.side-nav [data-go="accounts"]').click();
  await page.locator("#view-accounts").waitFor({ state: "visible" });
  await page.locator("#accounts-table").waitFor({ state: "visible" });

  await page.locator('.side-nav [data-go="mcp"]').click();
  await page.locator("#view-mcp").waitFor({ state: "visible" });
  await page.locator("#mcp-tools-list").waitFor({ state: "visible" });

  await page.locator('.side-nav [data-go="overview"]').click();
  await page.locator("#view-overview").waitFor({ state: "visible" });
  await page.locator("#themebtn").waitFor({ state: "visible" });
  await page.locator("#themebtn").click();
  await waitForBodyDarkState(page, true);
  await page.screenshot({ path: path.join(SCREENSHOT_DIR, "gateway_desktop_overview_dark.png"), fullPage: true });

  await page.goto(`${baseUrl}/image-template`, { waitUntil: "domcontentloaded" });
  await waitForBodyDarkState(page, true);

  await page.goto(`${baseUrl}/dashboard`, { waitUntil: "domcontentloaded" });
  await page.locator("#themebtn").waitFor({ state: "visible" });
  await waitForBodyDarkState(page, true);
  await page.locator("#themebtn").click();
  await waitForBodyDarkState(page, false);
  await page.locator('.side-nav [data-go="overview"]').click();
  await page.locator("#view-overview").waitFor({ state: "visible" });
  await page.screenshot({ path: path.join(SCREENSHOT_DIR, "gateway_desktop_overview.png"), fullPage: true });

  assert.deepEqual(pageErrors, []);
  await context.close();
}

async function dashboardResponsiveMobile(browser) {
  const { context, page, pageErrors } = await newPage(browser, { width: 390, height: 844 });
  await page.goto(`${baseUrl}/dashboard`, { waitUntil: "domcontentloaded" });

  await page.locator("#menubtn").waitFor({ state: "visible" });
  await page.locator("#sidebar").waitFor({ state: "hidden" });

  await page.locator("#menubtn").click();
  await page.locator("#sidebar").waitFor({ state: "visible" });

  await page.keyboard.press("Escape");
  await page.locator("#sidebar").waitFor({ state: "hidden" });

  await page.screenshot({ path: path.join(SCREENSHOT_DIR, "gateway_mobile_overview.png"), fullPage: true });

  assert.deepEqual(pageErrors, []);
  await context.close();
}

async function dashboardModuleUpgradeQueueWorkflow(browser) {
  const { context, page, pageErrors } = await newPage(browser, { width: 1440, height: 900 });

  let upgradeFulfill;
  const upgradeGate = new Promise((resolve) => { upgradeFulfill = resolve; });

  await page.route("**/api/v1/dashboard/modules/upgrade", async (route) => {
    await upgradeGate;
    await route.fulfill({
      status: 200,
      contentType: "application/json",
      body: JSON.stringify({
        ok: true,
        id: "mock-queue-module",
        version: "3.0.0",
        message: "Module 'mock-queue-module' upgraded successfully to version 3.0.0."
      }),
    });
  });

  await page.goto(`${baseUrl}/dashboard#modules-section`, { waitUntil: "load" });
  await page.locator("#view-modules").waitFor({ state: "visible" });
  await page.waitForFunction(() => typeof globalThis.upgradeModule === "function");

  await page.evaluate(() => {
    window.upgradeModule("mock-queue-module", "https://github.com/mock/repo.git", "main");
  });

  await page.locator("#upgrade-queue-pill").waitFor({ state: "visible" });
  assert.match(await page.locator("#upgrade-queue-pill").textContent(), /mock-queue-module/i);

  await page.locator('.side-nav [data-go="overview"]').click();
  await page.locator("#view-overview").waitFor({ state: "visible" });
  assert.equal(await page.locator("#view-modules").isVisible(), false);
  assert.equal(await page.locator("#upgrade-queue-pill").isVisible(), true);

  upgradeFulfill();

  await page.locator("#toast.toast-success").waitFor({ state: "visible" });
  const toastText = await page.locator("#toast").textContent();
  assert.match(toastText, /mock-queue-module.*upgraded successfully.*3\.0\.0/i);

  await page.locator("#upgrade-queue-pill").click();
  await page.locator("#upgrade-queue-dialog").waitFor({ state: "visible" });
  const queueListText = await page.locator("#upgrade-queue-list").textContent();
  assert.match(queueListText, /mock-queue-module/);
  assert.match(queueListText, /v3\.0\.0/);

  await page.locator('#upgrade-queue-dialog button[value="close"]').click();
  await page.locator('.side-nav [data-go="modules"]').click();
  await page.locator("#view-modules").waitFor({ state: "visible" });

  assert.deepEqual(pageErrors, []);
  await context.close();
}

(async () => {
  const launchOpts = {
    headless: true,
    args: ["--no-sandbox", "--disable-dev-shm-usage"],
  };
  if (process.env.PLAYWRIGHT_EXECUTABLE_PATH) {
    launchOpts.executablePath = process.env.PLAYWRIGHT_EXECUTABLE_PATH;
  }
  const browser = await chromium.launch(launchOpts);
  try {
    console.log("Running UI auth middleware & login workflow tests...");
    await authAndLoginWorkflow(browser);
    console.log("Running image workflow tests...");
    await imageSuccess(browser);
    await imageFailure(browser);
    console.log("Running video workflow tests...");
    await videoSuccess(browser);
    await videoNetworkFailure(browser);
    console.log("Running HAR workflow tests...");
    await harFailure(browser);
    console.log("Running /muse-accounts 7d Video Quota & scoped reset workflow tests...");
    await museAccountsPoolAndQuotaWorkflow(browser);
    console.log("Running module config, docs, and logout confirmation page tests...");
    await moduleConfigAndDocsWorkflow(browser);
    console.log("Running dashboard overview and navigation tests...");
    await dashboardOverviewAndNavigation(browser);
    console.log("Running module upgrade queue and notification across different pages tests...");
    await dashboardModuleUpgradeQueueWorkflow(browser);
    console.log("Running mobile responsive and drawer tests...");
    await dashboardResponsiveMobile(browser);
    console.log("Running logout workflow test...");
    await logoutWorkflow(browser);
    console.log("ALL 12 browser workflows and UI/UX checks passed successfully!");
  } finally {
    await browser.close();
  }
})().catch((error) => {
  console.error("Browser test error:", error);
  process.exit(1);
});
