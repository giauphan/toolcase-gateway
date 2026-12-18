#!/usr/bin/env node
/*
 * Browser workflow checks for the embedded pages and modern UI shell.
 * Run against a local gateway:
 * NODE_PATH=/home/ubuntu/codeatlas-platform/node_modules \
 * PLAYWRIGHT_EXECUTABLE_PATH=/home/ubuntu/.cache/ms-playwright/chromium-1228/chrome-linux/chrome \
 * GATEWAY_BASE_URL=http://127.0.0.1:28130 \
 *   node tests/uiux/browser_e2e.cjs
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

async function authAndLoginWorkflow(browser) {
  const context = await browser.newContext({ viewport: DEFAULT_VIEWPORT });
  const page = await context.newPage();
  const pageErrors = [];
  page.on("pageerror", (error) => pageErrors.push(error.message));

  // 1. Non-UI API endpoint works without browser UI login
  const apiRes = await page.request.get(`${baseUrl}/muse-ai/models`);
  assert.equal(apiRes.status(), 200);

  // 2. Unauthenticated UI page redirects to /login; wait for auth status probe before inspecting setup/login mode
  const statusResponsePromise = page.waitForResponse(
    (res) => res.url().includes("/api/v1/auth/status") && res.status() === 200
  );
  await page.goto(`${baseUrl}/dashboard`, { waitUntil: "domcontentloaded" });
  assert.equal(new URL(page.url()).pathname, "/login");
  await page.locator("#login-form").waitFor({ state: "visible" });
  const statusResponse = await statusResponsePromise;
  const statusBody = await statusResponse.json();
  // login.js keeps the submit button disabled until it has applied the status to the DOM.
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
  // Verify dark theme toggle on /login
  await page.locator("#login-theme-btn").click();
  assert.equal(await page.evaluate(() => document.body.classList.contains("dark")), true);
  await page.screenshot({ path: path.join(SCREENSHOT_DIR, "gateway_login_dark.png"), fullPage: true });
  await page.locator("#login-theme-btn").click();
  assert.equal(await page.evaluate(() => document.body.classList.contains("dark")), false);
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
    return image.complete && image.naturalWidth > 0;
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
  assert.equal(await page.locator("#btn-create").isDisabled(), false);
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
  assert.equal(await page.locator("#go").isDisabled(), false);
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
  assert.equal(await page.locator("#apply").isDisabled(), false);
  await page.screenshot({ path: path.join(SCREENSHOT_DIR, "muse_config_desktop.png"), fullPage: true });
  assert.deepEqual(pageErrors, []);
  await context.close();
}

async function moduleConfigAndDocsWorkflow(browser) {
  const { context, page, pageErrors } = await newPage(browser, { width: 1920, height: 1080 });

  // 1. Module Configuration page (/modules/omniroute/config) — verify full fluid width on 1920px viewport
  await page.goto(`${baseUrl}/modules/omniroute/config`, { waitUntil: "domcontentloaded" });
  await page.locator("#dynamic-config-form").waitFor({ state: "visible" });
  await page.locator("#save-btn").waitFor({ state: "visible" });
  await page.waitForTimeout(250);
  const cfgWrapBox = await page.locator("main.wrap").boundingBox();
  assert.equal(
    Boolean(cfgWrapBox && cfgWrapBox.width >= 1880),
    true,
    `Standalone studio .wrap must expand full fluid width on 1920px viewport (got ${cfgWrapBox ? cfgWrapBox.width : 0})`
  );
  await page.screenshot({ path: path.join(SCREENSHOT_DIR, "module_config_desktop.png"), fullPage: true });

  // Theme toggle on module config
  await page.locator("#theme-toggle").click();
  assert.equal(await page.evaluate(() => document.body.classList.contains("dark")), true);
  await page.locator("#theme-toggle").click();
  assert.equal(await page.evaluate(() => document.body.classList.contains("dark")), false);

  // 2. Module Documentation page (/modules/omniroute/doc)
  await page.goto(`${baseUrl}/modules/omniroute/doc`, { waitUntil: "domcontentloaded" });
  await page.locator("article.doc-prose").waitFor({ state: "visible" });
  assert.match(await page.locator("article.doc-prose").textContent(), /OmniRoute LLM Proxy/);
  await page.screenshot({ path: path.join(SCREENSHOT_DIR, "module_doc_desktop.png"), fullPage: true });
  await page.locator("#theme-toggle").click();
  assert.equal(await page.evaluate(() => document.body.classList.contains("dark")), true);
  await page.screenshot({ path: path.join(SCREENSHOT_DIR, "module_doc_dark.png"), fullPage: true });
  await page.locator("#theme-toggle").click();
  assert.equal(await page.evaluate(() => document.body.classList.contains("dark")), false);

  // 3. Logout confirmation page (/logout GET does not revoke session)
  await page.goto(`${baseUrl}/logout`, { waitUntil: "domcontentloaded" });
  await page.getByText("Confirm Sign Out").waitFor({ state: "visible" });
  await page.screenshot({ path: path.join(SCREENSHOT_DIR, "gateway_logout_desktop.png"), fullPage: true });
  // Revisit a protected page in the SAME browser context to prove GET /logout preserved the session cookie
  await page.goto(`${baseUrl}/dashboard`, { waitUntil: "domcontentloaded" });
  assert.equal(new URL(page.url()).pathname, "/dashboard");
  await page.locator("#ui-logout-btn").waitFor({ state: "visible" });

  assert.deepEqual(pageErrors, []);
  await context.close();
}

async function verifySingleSidebarAndPinnedMode(page) {
  // Verify strictly 1 <aside> sidebar and horizontal top provider pill bar (no double vertical sidebar)
  assert.equal(await page.locator("aside").count(), 1);
  const tablineDir = await page.locator("#provider-tabline").evaluate(
    (el) => globalThis.getComputedStyle(el).flexDirection
  );
  assert.equal(tablineDir, "row");

  // Pin jev to sidebar temporarily and verify exclusive sidebar active highlight + hidden duplicate tabline
  const pinRes = await page.request.post(`${baseUrl}/api/v1/dashboard/modules/position`, {
    data: { id: "jev", menu_position: "sidebar", menu_order: 5 },
  });
  assert.equal(pinRes.ok(), true);
  await page.reload({ waitUntil: "domcontentloaded" });
  await page.locator('#sidebar-pinned-modules [data-tab="jev"]').waitFor({ state: "visible" });

  await page.locator('#sidebar-pinned-modules [data-tab="jev"]').click();
  assert.equal(await page.locator("#view-providers").isVisible(), true);
  assert.equal(await page.locator("#panel-jev").isVisible(), true);
  assert.equal(await page.locator("#provider-tabline").isVisible(), false);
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

  // Clicking All Providers returns to the horizontal Provider Settings Hub
  await page.locator("#pinned-all-providers-link").click();
  assert.equal(await page.locator("#provider-tabline").isVisible(), true);
  assert.equal(await providerSettingsLink.evaluate((el) => el.classList.contains("active")), true);

  await page.request.post(`${baseUrl}/api/v1/dashboard/modules/position`, {
    data: { id: "jev", menu_position: "providers", menu_order: 30 },
  });
}

async function dashboardOverviewAndNavigation(browser) {
  const { context, page, pageErrors } = await newPage(browser, { width: 1920, height: 1080 });
  await page.goto(`${baseUrl}/dashboard`, { waitUntil: "domcontentloaded" });

  // 1. Verify Topbar, Shell & Full-Width Fluid Workspace on 1920px Monitor
  await page.locator(".brand").waitFor({ state: "visible" });
  assert.match(await page.locator(".brand-name").textContent(), /Gateway Dashboard/i);
  assert.equal(await page.locator("#view-overview").isVisible(), true);
  const mainBox = await page.locator("#dashboard-main").boundingBox();
  assert.equal(
    Boolean(mainBox && mainBox.width >= 1630),
    true,
    `Dashboard main.wrap must expand full remaining viewport width beside 260px sidebar on 1920px screen (got ${mainBox ? mainBox.width : 0})`
  );

  // 2. Verify Stats
  await page.locator("#omni-target").waitFor({ state: "visible" });
  await page.locator("#jev-status").waitFor({ state: "visible" });
  await page.locator("#muse-status").waitFor({ state: "visible" });

  // 3. Test Navigation to Installed Modules
  await page.locator('.side-nav [data-go="modules"]').click();
  assert.equal(await page.locator("#view-modules").isVisible(), true);
  assert.equal(await page.locator("#view-overview").isVisible(), false);
  assert.match(await page.locator("#dashboard-breadcrumb").textContent(), /Installed Modules/);

  // 4. Test Search filter in Installed Modules
  await page.locator("#modules-search").fill("omniroute");
  await page.waitForTimeout(100);
  assert.equal(await page.locator("#modules-tbody tr").count() >= 1, true);

  // 5. Test List vs Card Mode toggle
  await page.locator("#cardMode").click();
  assert.equal(await page.locator("#modules-cards-wrap").isVisible(), true);
  await page.locator("#listMode").click();
  assert.equal(await page.locator("#modules-table-wrap").isVisible(), true);

  // 6. Test Navigation to Module Catalog
  await page.locator('.side-nav [data-go="catalog"]').click();
  assert.equal(await page.locator("#view-catalog").isVisible(), true);
  assert.match(await page.locator("#dashboard-breadcrumb").textContent(), /Catalog/);

  // 7. Test Navigation to Provider Settings & Single-Sidebar Contract
  await page.locator('.side-nav [data-go="providers"]:not([data-tab])').click();
  assert.equal(await page.locator("#view-providers").isVisible(), true);
  assert.equal(await page.locator("#panel-omni").isVisible(), true);

  // Switch Provider Tab
  await page.locator("#tab-muse").click();
  assert.equal(await page.locator("#panel-muse").isVisible(), true);
  assert.equal(await page.locator("#panel-omni").isVisible(), false);
  await verifySingleSidebarAndPinnedMode(page);

  // 8. Test Navigation to Accounts
  await page.locator('.side-nav [data-go="accounts"]').click();
  assert.equal(await page.locator("#view-accounts").isVisible(), true);
  await page.locator("#accounts-table").waitFor({ state: "visible" });

  // 9. Test Navigation to MCP Control Plane
  await page.locator('.side-nav [data-go="mcp"]').click();
  assert.equal(await page.locator("#view-mcp").isVisible(), true);
  assert.equal(await page.locator("#mcp-tools-list").isVisible(), true);

  // 10. Test Theme Toggle & Capture Dark Overview Screenshot
  await page.locator('.side-nav [data-go="overview"]').click();
  await page.locator("#themebtn").click();
  const isDark = await page.evaluate(() => document.body.classList.contains("dark"));
  assert.equal(isDark, true);
  await page.screenshot({ path: path.join(SCREENSHOT_DIR, "gateway_desktop_overview_dark.png"), fullPage: true });

  // Verify dark theme persists across navigation to Image Studio via shared gw_theme key
  await page.goto(`${baseUrl}/image-template`, { waitUntil: "domcontentloaded" });
  const studioInheritedDark = await page.evaluate(() => document.body.classList.contains("dark"));
  assert.equal(studioInheritedDark, true, "Dark theme must persist from dashboard to studios");

  // Switch back to light on dashboard and capture light overview screenshot
  await page.goto(`${baseUrl}/dashboard`, { waitUntil: "domcontentloaded" });
  await page.locator("#themebtn").click();
  const isLight = await page.evaluate(() => document.body.classList.contains("dark"));
  assert.equal(isLight, false);
  await page.locator('.side-nav [data-go="overview"]').click();
  await page.screenshot({ path: path.join(SCREENSHOT_DIR, "gateway_desktop_overview.png"), fullPage: true });

  assert.deepEqual(pageErrors, []);
  await context.close();
}

async function dashboardResponsiveMobile(browser) {
  const { context, page, pageErrors } = await newPage(browser, { width: 390, height: 844 });
  await page.goto(`${baseUrl}/dashboard`, { waitUntil: "domcontentloaded" });

  // Mobile menu button is visible, sidebar is hidden initially
  await page.locator("#menubtn").waitFor({ state: "visible" });
  assert.equal(await page.locator("#sidebar").isVisible(), false);

  // Open mobile menu
  await page.locator("#menubtn").click();
  assert.equal(await page.locator("#sidebar").isVisible(), true);

  // Close with Escape key
  await page.keyboard.press("Escape");
  assert.equal(await page.locator("#sidebar").isVisible(), false);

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

  // 1. Enqueue upgrade via client queue API without blocking or waiting on the page
  await page.evaluate(() => {
    window.upgradeModule("mock-queue-module", "https://github.com/mock/repo.git", "main");
  });

  // 2. Verify non-blocking enqueue: topbar queue pill shows upgrading
  await page.locator("#upgrade-queue-pill").waitFor({ state: "visible" });
  assert.match(await page.locator("#upgrade-queue-pill").textContent(), /mock-queue-module/i);

  // 3. User navigates to a DIFFERENT page (Overview) while upgrade is in progress
  await page.locator('.side-nav [data-go="overview"]').click();
  await page.locator("#view-overview").waitFor({ state: "visible" });
  assert.equal(await page.locator("#view-modules").isVisible(), false);

  // 4. Verify queue pill remains active and visible on the different page
  assert.equal(await page.locator("#upgrade-queue-pill").isVisible(), true);

  // 5. Upgrade completes successfully while user is on the different page -> notify user!
  upgradeFulfill();

  // 6. Verify toast notification appears on this different page
  await page.locator("#toast.toast-success").waitFor({ state: "visible" });
  const toastText = await page.locator("#toast").textContent();
  assert.match(toastText, /mock-queue-module.*upgraded successfully.*3\.0\.0/i);

  // 7. Verify queue pill and dialog reflect completion
  await page.locator("#upgrade-queue-pill").click();
  await page.locator("#upgrade-queue-dialog").waitFor({ state: "visible" });
  const queueListText = await page.locator("#upgrade-queue-list").textContent();
  assert.match(queueListText, /mock-queue-module/);
  assert.match(queueListText, /v3\.0\.0/);

  // 8. Close queue dialog
  await page.locator('#upgrade-queue-dialog button[value="close"]').click();

  // 9. Navigate back to modules page and verify layout
  await page.locator('.side-nav [data-go="modules"]').click();
  await page.locator("#view-modules").waitFor({ state: "visible" });

  assert.deepEqual(pageErrors, []);
  await context.close();
}

(async () => {
  const executablePath = process.env.PLAYWRIGHT_EXECUTABLE_PATH || "/home/ubuntu/.cache/ms-playwright/chromium-1228/chrome-linux/chrome";
  const browser = await chromium.launch({
    headless: true,
    executablePath,
  });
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
    console.log("ALL browser workflow and UI/UX checks passed successfully!");
  } finally {
    await browser.close();
  }
})().catch((error) => {
  console.error("Browser test error:", error);
  process.exit(1);
});
