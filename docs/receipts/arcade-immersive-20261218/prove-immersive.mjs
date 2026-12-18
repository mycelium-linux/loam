import fs from 'node:fs';
import path from 'node:path';
import crypto from 'node:crypto';

const OUT = process.env.OUT || '/Users/ajmwagar/artifacts/arcade-immersive-1218';
const URL_BASE = 'https://arcade.myc';
const playwrightModule = process.env.PLAYWRIGHT_MODULE || '/Users/ajmwagar/.hermes/hermes-agent/node_modules/.pnpm/playwright@1.64.0/node_modules/playwright/index.mjs';
const executablePath = process.env.CHROMIUM_PATH || '/Users/ajmwagar/.hermes/tools/chromium-1248/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing';
const certPath = process.env.FRONTDOOR_CLIENT_CERT || path.join(process.env.HOME, '.mycelium/office-identity-browser/client.pem');
const keyPath = process.env.FRONTDOOR_CLIENT_KEY || path.join(process.env.HOME, '.mycelium/office-identity-browser/client-key.pem');
const { chromium } = await import(playwrightModule);
const browser = await chromium.launch({ executablePath, headless: true, args: ['--no-sandbox', '--no-proxy-server'] });

async function newPage(viewport = { width: 1440, height: 1000 }) {
  const context = await browser.newContext({
    ignoreHTTPSErrors: true,
    viewport,
    clientCertificates: [{ origin: URL_BASE, certPath, keyPath }],
  });
  const page = await context.newPage();
  const errors = { consoleErrors: [], pageErrors: [], failedRequests: [] };
  page.on('console', (msg) => { if (msg.type() === 'error') errors.consoleErrors.push(msg.text()); });
  page.on('pageerror', (err) => errors.pageErrors.push(String(err)));
  page.on('requestfailed', (request) => errors.failedRequests.push({ url: request.url(), error: request.failure()?.errorText }));
  return { context, page, errors };
}

async function settleImages(page) {
  await page.evaluate(async () => {
    const imgs = [...document.images];
    await Promise.all(imgs.map((img) => img.complete ? Promise.resolve() : new Promise((resolve) => {
      img.addEventListener('load', resolve, { once: true });
      img.addEventListener('error', resolve, { once: true });
      setTimeout(resolve, 4000);
    })));
  });
  await page.waitForTimeout(250);
}

async function snapshot(page, urlPath, name, { focusTest = false, scroll = true } = {}) {
  const response = await page.goto(URL_BASE + urlPath, { waitUntil: 'networkidle', timeout: 60000 });
  if (scroll) {
    await page.evaluate(async () => {
      for (let y = 0; y < document.body.scrollHeight; y += 700) {
        window.scrollTo(0, y);
        await new Promise((resolve) => setTimeout(resolve, 35));
      }
      window.scrollTo(0, 0);
    });
  }
  await settleImages(page);
  let focus = null;
  if (focusTest) {
    await page.locator('.arcade-tile').first().focus();
    focus = await page.evaluate(() => {
      const active = document.activeElement;
      const style = active ? getComputedStyle(active) : null;
      return active && style ? { id: active.id, className: active.className, outline: style.outlineStyle + ' ' + style.outlineWidth } : null;
    });
  }
  const result = await page.evaluate(async () => {
    const api = await fetch('/api/arcade/library', { cache: 'no-store' });
    const data = await api.json();
    const cards = [...document.querySelectorAll('.arcade-tile')];
    const images = [...document.images];
    const imgs = images.map((img) => ({ src: img.currentSrc || img.src, complete: img.complete, nw: img.naturalWidth, nh: img.naturalHeight }));
    const grid = document.querySelector('#arcade-library-grid');
    const shell = document.querySelector('.arcade-shell');
    const topbar = document.querySelector('.arcade-topbar');
    const summary = document.querySelector('.arcade-summary');
    const gridRect = grid?.getBoundingClientRect();
    const shellStyle = shell ? getComputedStyle(shell) : null;
    const gridStyle = grid ? getComputedStyle(grid) : null;
    const topbarRect = topbar?.getBoundingClientRect();
    const summaryRect = summary?.getBoundingClientRect();
    const text = document.body.innerText;
    return {
      title: document.title,
      apiStatus: api.status,
      expectedTitleIds: (data.titles || []).map((t) => t.id).sort(),
      expectedCounts: {
        all: data.titles.length,
        installed: data.titles.filter((t) => t.installed).length,
        ready: data.titles.filter((t) => t.ready).length,
        'owned-uninstalled': data.titles.filter((t) => t.owned && !t.installed).length,
      },
      readyIds: data.titles.filter((t) => t.ready).map((t) => t.id).sort(),
      installedIds: data.titles.filter((t) => t.installed).map((t) => t.id).sort(),
      cardCount: cards.length,
      cardIds: cards.map((c) => c.getAttribute('data-title-id')).sort(),
      uniqueCardIds: new Set(cards.map((c) => c.getAttribute('data-title-id'))).size,
      imagesLoaded: imgs.filter((img) => img.complete && img.nw > 0).length,
      imagesFailed: imgs.filter((img) => !img.complete || img.nw === 0),
      imageCount: images.length,
      cidImages: imgs.filter((img) => img.src.includes('/api/arcade/artwork/cid/')).length,
      svgFallbackImages: imgs.filter((img) => img.src.includes('/api/arcade/artwork/') && img.src.includes('.svg')).length,
      activeFilter: document.querySelector('.arcade-filter.is-active')?.getAttribute('data-filter') || null,
      filterCounts: Object.fromEntries([...document.querySelectorAll('.arcade-filter')].map((a) => [a.getAttribute('data-filter'), Number(a.getAttribute('data-filter-count'))])),
      searchValue: document.getElementById('arcade-search')?.value ?? null,
      resultCountText: document.getElementById('arcade-result-count')?.textContent?.trim() || '',
      emptyState: document.querySelector('[data-empty-state="true"]') !== null,
      emptyText: document.querySelector('[data-empty-state="true"]')?.innerText?.trim() || '',
      cardHref: cards[0]?.getAttribute('href') || null,
      hasTable: !!document.querySelector('table'),
      hasHostPathLeak: /\/home\/ajmwagar|\/Users\/ajmwagar|"save_root":|"reference":|"manifest_path":|"command":|"local_path":/.test(text + JSON.stringify(data)),
      layout: {
        viewportWidth: window.innerWidth,
        scrollWidth: document.documentElement.scrollWidth,
        shellPaddingLeft: shellStyle?.paddingLeft || null,
        shellPaddingRight: shellStyle?.paddingRight || null,
        gridLeft: gridRect ? Math.round(gridRect.left * 10) / 10 : null,
        gridRight: gridRect ? Math.round(gridRect.right * 10) / 10 : null,
        gridWidth: gridRect ? Math.round(gridRect.width * 10) / 10 : null,
        gridColumns: gridStyle ? gridStyle.gridTemplateColumns.split(' ').filter(Boolean).length : 0,
        topbarHeight: topbarRect ? Math.round(topbarRect.height * 10) / 10 : null,
        summaryHeight: summaryRect ? Math.round(summaryRect.height * 10) / 10 : null,
      },
      bindingsScript: [...document.scripts].some((s) => (s.getAttribute('src') || '').includes('/arcade-bindings.js')),
    };
  });
  const file = `${name}.png`;
  await page.screenshot({ path: path.join(OUT, file), fullPage: true });
  const image = fs.readFileSync(path.join(OUT, file));
  return {
    file, urlPath, status: response?.status() ?? 0, ...result, focus,
    sha256: crypto.createHash('sha256').update(image).digest('hex'), bytes: image.length,
  };
}

async function interact(page, fn) {
  const navigation = page.waitForNavigation({ waitUntil: 'networkidle', timeout: 60000 });
  await fn();
  await navigation;
  await settleImages(page);
}

const main = await newPage({ width: 1440, height: 1000 });
const desktop = await snapshot(main.page, '/', 'arcade-immersive-desktop-1440', { focusTest: true });

const readyShot = await newPage({ width: 1440, height: 1000 });
const readyPage = await snapshot(readyShot.page, '/?filter=ready', 'arcade-immersive-ready-desktop-1440');

const emptyShot = await newPage({ width: 1440, height: 1000 });
const emptyPage = await snapshot(emptyShot.page, '/?filter=owned-uninstalled', 'arcade-immersive-empty-desktop-1440');

const mobileMain = await newPage({ width: 390, height: 844 });
const mobile = await snapshot(mobileMain.page, '/', 'arcade-immersive-mobile-390');

const tvMain = await newPage({ width: 1920, height: 1080 });
const tv = await snapshot(tvMain.page, '/', 'arcade-immersive-tv-1920', { focusTest: true });

// Behavioral keyboard/controller-style flow on one desktop page.
const flow = await newPage({ width: 1440, height: 1000 });
const p = flow.page;
await p.goto(URL_BASE + '/', { waitUntil: 'networkidle' });
const initial = await p.evaluate(() => ({
  cards: document.querySelectorAll('.arcade-tile').length,
  activeFilter: document.querySelector('.arcade-filter.is-active')?.getAttribute('data-filter'),
  filterCounts: Object.fromEntries([...document.querySelectorAll('.arcade-filter')].map((a) => [a.getAttribute('data-filter'), Number(a.getAttribute('data-filter-count'))])),
}));
// Filter: Installed via focused anchor + Enter.
await p.locator('#arcade-filter-installed').focus();
await interact(p, () => p.keyboard.press('Enter'));
const installedState = await p.evaluate(() => ({
  url: location.pathname + location.search,
  cards: document.querySelectorAll('.arcade-tile').length,
  ids: [...document.querySelectorAll('.arcade-tile')].map((c) => c.getAttribute('data-title-id')).sort(),
  activeFilter: document.querySelector('.arcade-filter.is-active')?.getAttribute('data-filter'),
  focused: document.activeElement?.id || null,
}));
// Filter: Ready to Play via focused anchor + Enter.
await p.locator('#arcade-filter-ready').focus();
await interact(p, () => p.keyboard.press('Enter'));
const readyState = await p.evaluate(() => ({
  url: location.pathname + location.search,
  cards: document.querySelectorAll('.arcade-tile').length,
  ids: [...document.querySelectorAll('.arcade-tile')].map((c) => c.getAttribute('data-title-id')).sort(),
  activeFilter: document.querySelector('.arcade-filter.is-active')?.getAttribute('data-filter'),
  focused: document.activeElement?.id || null,
}));
// Filter: Owned / not installed -> explicit empty state.
await p.locator('#arcade-filter-owned-uninstalled').focus();
await interact(p, () => p.keyboard.press('Enter'));
const ownedEmptyState = await p.evaluate(() => ({
  url: location.pathname + location.search,
  cards: document.querySelectorAll('.arcade-tile').length,
  activeFilter: document.querySelector('.arcade-filter.is-active')?.getAttribute('data-filter'),
  focused: document.activeElement?.id || null,
  empty: document.querySelector('[data-empty-state="true"]') !== null,
  emptyText: document.querySelector('[data-empty-state="true"]')?.innerText?.trim() || '',
  hasClear: !!document.getElementById('arcade-empty-all'),
}));
// Keyboard `/` focuses search; type; Enter navigates; focus restored to search.
await p.goto(URL_BASE + '/', { waitUntil: 'networkidle' });
await p.keyboard.press('/');
const slashFocused = await p.evaluate(() => document.activeElement?.id || null);
await p.locator('#arcade-search').fill('house');
await interact(p, () => p.keyboard.press('Enter'));
const searchState = await p.evaluate(() => ({
  url: location.pathname + location.search,
  cards: document.querySelectorAll('.arcade-tile').length,
  ids: [...document.querySelectorAll('.arcade-tile')].map((c) => c.getAttribute('data-title-id')),
  value: document.getElementById('arcade-search')?.value,
  focused: document.activeElement?.id || null,
  resultCount: document.getElementById('arcade-result-count')?.textContent?.trim(),
}));
// Alias search.
await p.locator('#arcade-search').fill('itch-house-party');
await interact(p, () => p.keyboard.press('Enter'));
const aliasState = await p.evaluate(() => ({
  url: location.pathname + location.search,
  cards: document.querySelectorAll('.arcade-tile').length,
  ids: [...document.querySelectorAll('.arcade-tile')].map((c) => c.getAttribute('data-title-id')),
  value: document.getElementById('arcade-search')?.value,
  focused: document.activeElement?.id || null,
}));
// No-match empty state + clear link.
await p.locator('#arcade-search').fill('no-such-title-xyz');
await interact(p, () => p.keyboard.press('Enter'));
const noMatchState = await p.evaluate(() => ({
  url: location.pathname + location.search,
  cards: document.querySelectorAll('.arcade-tile').length,
  empty: document.querySelector('[data-empty-state="true"]') !== null,
  emptyText: document.querySelector('[data-empty-state="true"]')?.innerText?.trim() || '',
  clearHref: document.getElementById('arcade-empty-clear')?.getAttribute('href') || null,
  allHref: document.getElementById('arcade-empty-all')?.getAttribute('href') || null,
  focused: document.activeElement?.id || null,
}));
// Escape clears search and returns all titles.
await interact(p, () => p.keyboard.press('Escape'));
const escapeState = await p.evaluate(() => ({
  url: location.pathname + location.search,
  cards: document.querySelectorAll('.arcade-tile').length,
  value: document.getElementById('arcade-search')?.value,
  focused: document.activeElement?.id || null,
}));
// Combined filter+search -> detail -> back preserves canonical URL + restores card focus.
await p.goto(URL_BASE + '/?filter=ready', { waitUntil: 'networkidle' });
await p.locator('#arcade-search').fill('house');
await interact(p, () => p.keyboard.press('Enter'));
const combinedState = await p.evaluate(() => ({
  url: location.pathname + location.search,
  cards: document.querySelectorAll('.arcade-tile').length,
  ids: [...document.querySelectorAll('.arcade-tile')].map((c) => c.getAttribute('data-title-id')),
  cardHref: document.querySelector('.arcade-tile')?.getAttribute('href') || null,
  focused: document.activeElement?.id || null,
}));
await p.locator('#arcade-title-house-party').focus();
await interact(p, () => p.keyboard.press('Enter'));
const detailState = await p.evaluate(() => ({
  url: location.pathname + location.search,
  backHref: document.getElementById('arcade-back-library')?.getAttribute('href') || null,
  returnHref: document.getElementById('arcade-return-library')?.getAttribute('href') || null,
  hasLifecycle: document.querySelector('.arcade-lifecycle-panel') !== null,
  hasScript: [...document.scripts].some((s) => (s.getAttribute('src') || '').includes('/arcade-bindings.js')),
}));
await interact(p, () => p.locator('#arcade-back-library').click());
const backState = await p.evaluate(() => ({
  url: location.pathname + location.search,
  cards: document.querySelectorAll('.arcade-tile').length,
  ids: [...document.querySelectorAll('.arcade-tile')].map((c) => c.getAttribute('data-title-id')),
  focused: document.activeElement?.id || null,
  activeFilter: document.querySelector('.arcade-filter.is-active')?.getAttribute('data-filter'),
}));

const allErrors = [desktop, mobile, tv, readyPage, emptyPage, ...Object.values(flow.errors)].reduce((acc, item) => {
  const e = item.consoleErrors ? item : item.errors || {};
  const ce = item.consoleErrors || e.consoleErrors || [];
  const pe = item.pageErrors || e.pageErrors || [];
  const fr = item.failedRequests || e.failedRequests || [];
  acc.console.push(...ce); acc.page.push(...pe); acc.failed.push(...fr); return acc;
}, { console: [], page: [], failed: [] });

const expectedReady = desktop.readyIds;
const expectedInstalled = desktop.installedIds;
const checks = {
  auth_status_200: [desktop, mobile, tv, readyPage, emptyPage].every((x) => x.status === 200),
  desktop_all_46_unique_matches_api: desktop.cardCount === 46 && desktop.uniqueCardIds === 46 && JSON.stringify(desktop.cardIds) === JSON.stringify(desktop.expectedTitleIds),
  mobile_all_46_unique: mobile.cardCount === 46 && mobile.uniqueCardIds === 46,
  tv_all_46_unique: tv.cardCount === 46 && tv.uniqueCardIds === 46,
  all_images_loaded: [desktop, mobile, tv].every((x) => x.imagesFailed.length === 0 && x.imagesLoaded === x.imageCount),
  official_cid_42_and_fallback_svg_4: desktop.cidImages === 42 && desktop.svgFallbackImages === 4,
  counts_match_canonical_api: JSON.stringify(initial.filterCounts) === JSON.stringify(desktop.expectedCounts) && initial.filterCounts.all === 46 && initial.filterCounts.installed === 46 && initial.filterCounts.ready === 4 && initial.filterCounts['owned-uninstalled'] === 0,
  installed_filter_works_and_focus_restored: installedState.url.includes('filter=installed') && installedState.cards === initial.filterCounts.installed && JSON.stringify(installedState.ids) === JSON.stringify(expectedInstalled) && installedState.activeFilter === 'installed' && installedState.focused === 'arcade-filter-installed',
  ready_filter_works_and_focus_restored: readyState.url.includes('filter=ready') && readyState.cards === 4 && JSON.stringify(readyState.ids) === JSON.stringify(expectedReady) && readyState.activeFilter === 'ready' && readyState.focused === 'arcade-filter-ready' && readyPage.cardCount === 4,
  owned_not_installed_empty_state_and_focus: ownedEmptyState.url.includes('filter=owned-uninstalled') && ownedEmptyState.cards === 0 && ownedEmptyState.activeFilter === 'owned-uninstalled' && ownedEmptyState.focused === 'arcade-filter-owned-uninstalled' && ownedEmptyState.empty && ownedEmptyState.emptyText.includes('Owned / not installed') && ownedEmptyState.hasClear && emptyPage.cardCount === 0 && emptyPage.emptyState,
  slash_shortcut_focuses_search: slashFocused === 'arcade-search',
  title_search_works_and_focus_restored: searchState.url.includes('q=house') && searchState.cards === 1 && searchState.ids[0] === 'house-party' && searchState.value === 'house' && searchState.focused === 'arcade-search' && searchState.resultCount.includes('1 of 46'),
  alias_search_works_and_focus_restored: aliasState.url.includes('q=itch-house-party') && aliasState.cards === 1 && aliasState.ids[0] === 'house-party' && aliasState.value === 'itch-house-party' && aliasState.focused === 'arcade-search',
  no_match_empty_state_clear_actions: noMatchState.cards === 0 && noMatchState.empty && noMatchState.emptyText.includes('no-such-title-xyz') && noMatchState.clearHref === '/' && noMatchState.allHref === '/' && noMatchState.focused === 'arcade-search',
  escape_clears_search_and_restores_focus: escapeState.url === '/' && escapeState.cards === 46 && escapeState.value === '' && escapeState.focused === 'arcade-search',
  combined_filter_search_detail_back_focus: combinedState.url.includes('filter=ready') && combinedState.url.includes('q=house') && combinedState.cards === 1 && combinedState.cardHref.includes('/title/house-party?filter=ready&q=house') && detailState.hasLifecycle && detailState.backHref === '/?filter=ready&q=house' && detailState.returnHref === '/?filter=ready&q=house' && backState.url.includes('filter=ready') && backState.url.includes('q=house') && backState.cards === 1 && backState.activeFilter === 'ready' && backState.focused === 'arcade-title-house-party',
  edge_to_edge_grid_and_compact_chrome: desktop.layout.gridWidth / desktop.layout.viewportWidth > 0.92 && mobile.layout.gridWidth / mobile.layout.viewportWidth > 0.90 && tv.layout.gridWidth / tv.layout.viewportWidth > 0.88 && desktop.layout.topbarHeight < 80 && desktop.layout.summaryHeight < 130 && tv.layout.topbarHeight < 100 && mobile.layout.topbarHeight < 80,
  responsive_columns_and_no_horizontal_overflow: desktop.layout.gridColumns >= 5 && tv.layout.gridColumns >= 6 && mobile.layout.gridColumns === 2 && [desktop, mobile, tv].every((x) => x.layout.scrollWidth <= x.layout.viewportWidth + 1),
  tv_safe_overscan_gutter: parseFloat(tv.layout.shellPaddingLeft) >= 30 && tv.layout.gridLeft >= 30 && parseFloat(mobile.layout.shellPaddingLeft) <= 12 && parseFloat(desktop.layout.shellPaddingLeft) <= 30,
  controller_focus_visible_card: desktop.focus?.outline === 'solid 4px' && tv.focus?.outline === 'solid 4px' && String(desktop.focus?.className).includes('arcade-tile'),
  bindings_script_loaded_library_only: desktop.bindingsScript && mobile.bindingsScript && tv.bindingsScript && !detailState.hasScript,
  no_tables: [desktop, mobile, tv, readyPage, emptyPage].every((x) => !x.hasTable),
  no_host_path_leak: [desktop, mobile, tv, readyPage, emptyPage].every((x) => !x.hasHostPathLeak),
  no_browser_errors: allErrors.console.length === 0 && allErrors.page.length === 0 && allErrors.failed.length === 0,
};
const passed = Object.values(checks).every(Boolean);
const summary = {
  schema: 'fpl.arcade.immersive.browser-proof.v1',
  date: new Date().toISOString(),
  url: URL_BASE + '/',
  browser: executablePath,
  playwright: playwrightModule,
  captures: { desktop, mobile, tv, readyPage, emptyPage },
  interactions: { initial, installedState, readyState, ownedEmptyState, slashFocused, searchState, aliasState, noMatchState, escapeState, combinedState, detailState, backState },
  checks,
  errors: { console: allErrors.console, page: allErrors.page, failed: allErrors.failed },
  passed,
};
fs.writeFileSync(path.join(OUT, 'immersive-browser-proof.json'), JSON.stringify(summary, null, 2) + '\n');
console.log(JSON.stringify({
  passed,
  checks,
  captures: Object.fromEntries(Object.entries(summary.captures).map(([k, v]) => [k, { file: v.file, sha256: v.sha256, bytes: v.bytes, cards: v.cardCount, images: [v.imagesLoaded, v.imageCount], layout: v.layout, focus: v.focus }])),
  interactions: summary.interactions,
  errors: { console: allErrors.console.length, page: allErrors.page.length, failed: allErrors.failed.length },
}, null, 2));
await Promise.race([browser.close(), new Promise((resolve) => setTimeout(resolve, 5000))]).catch(() => {});
process.exit(passed ? 0 : 1);
