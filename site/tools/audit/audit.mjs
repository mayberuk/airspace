// Run through site/audit.sh, which copies this file next to the installed packages so the bare
// imports resolve.
import {spawn} from 'node:child_process';
import {mkdtempSync, readFileSync} from 'node:fs';
import {tmpdir} from 'node:os';
import {join} from 'node:path';
import {createInterface} from 'node:readline';

import lighthouse from 'lighthouse';
import desktopConfig from 'lighthouse/core/config/desktop-config.js';
import puppeteer from 'puppeteer-core';

const [chrome, serveScript, out, port, prefix, ...wanted] = process.argv.slice(2);
const host = `127.0.0.1:${port}`;
const NEEDED = 95;
const CATEGORIES = ['performance', 'accessibility', 'best-practices', 'seo'];
const FORMS = [['phone', undefined], ['laptop', desktopConfig]];
const failures = new Set();

function stop(message) {
  console.error(`audit: ${message}`);
  process.exit(2);
}

function fail(route, problem) {
  const line = `audit: ${route}: ${problem.replace(/\s+/g, ' ')}`;
  if (failures.has(line)) return;
  failures.add(line);
  console.error(line);
}

function unescapeXml(text) {
  const named = {amp: '&', lt: '<', gt: '>', quot: '"', apos: "'"};
  return text.replace(/&(#x[0-9a-f]+|#\d+|\w+);/gi, (all, entity) => {
    if (entity[0] !== '#') return named[entity] ?? all;
    const hex = entity[1].toLowerCase() === 'x';
    return String.fromCodePoint(parseInt(entity.slice(hex ? 2 : 1), hex ? 16 : 10));
  });
}

function routes() {
  if (wanted.length) {
    return wanted.map((route) => prefix + (route.startsWith(prefix) ? route.slice(prefix.length) : route.replace(/^\/+/, '')));
  }
  let xml;
  try {
    xml = readFileSync(join(out, 'sitemap.xml'), 'utf8');
  } catch (error) {
    stop(`cannot read sitemap.xml: ${error.message}`);
  }
  const listed = [...xml.matchAll(/<loc>\s*([^<]*?)\s*<\/loc>/g)].map((loc) => new URL(unescapeXml(loc[1])).pathname);
  if (!listed.length) stop('sitemap.xml lists no pages');
  return listed;
}

async function serve() {
  const server = spawn('python3', ['-B', serveScript, out, '--port', port, '--prefix', prefix], {
    stdio: ['ignore', 'pipe', 'pipe'],
  });
  process.on('exit', () => server.kill());
  let errors = '';
  server.stderr.on('data', (chunk) => (errors += chunk));
  const ready = await new Promise((resolve) => {
    createInterface({input: server.stdout}).once('line', resolve);
    server.once('close', () => resolve(null));
  });
  if (ready === null) stop(`cannot serve on port ${port}: ${errors.trim()}`);
  return server;
}

function watch(page, route) {
  page.on('console', (message) => {
    if (message.type() === 'error') fail(route, `console error: ${message.text()}`);
  });
  page.on('pageerror', (error) => fail(route, `console error: ${error?.message ?? error}`));
  page.on('request', (request) => {
    const url = new URL(request.url());
    if (/^(https?|wss?):$/.test(url.protocol) && url.host !== host) fail(route, `request to another host: ${url.href}`);
  });
  page.on('requestfailed', (request) => fail(route, `failed request: ${request.url()} (${request.failure()?.errorText})`));
  page.on('response', (response) => {
    if (response.status() >= 400) fail(route, `failed request: ${response.url()} (status ${response.status()})`);
  });
}

async function visit(browser, route, options, inspect) {
  const {width = 1280, height = 800, scheme = 'light', motion = 'no-preference', script = true, until = 'load', watched = true} = options;
  const page = await browser.newPage();
  try {
    if (watched) watch(page, route);
    await page.setCacheEnabled(false);
    await page.setViewport({width, height});
    await page.emulateMediaFeatures([
      {name: 'prefers-color-scheme', value: scheme},
      {name: 'prefers-reduced-motion', value: motion},
    ]);
    await page.setJavaScriptEnabled(script);
    const response = await page.goto(`http://${host}${route}`, {waitUntil: until});
    return await inspect(page, response);
  } finally {
    await page.close();
  }
}

// Returns the name of an element that sticks out, or null when the page does not scroll sideways.
function sideways() {
  const root = document.documentElement;
  if (root.scrollWidth <= root.clientWidth) return null;
  const scrolls = (element) => {
    for (let parent = element.parentElement; parent && parent !== document.body; parent = parent.parentElement) {
      if (getComputedStyle(parent).overflowX !== 'visible') return true;
    }
    return false;
  };
  // The last match is the innermost; unwrapped text overflows its box without widening it.
  const wide = [...document.body.querySelectorAll('*')].findLast((element) => {
    const box = element.getBoundingClientRect();
    const spills = getComputedStyle(element).overflowX === 'visible' ? element.scrollWidth : 0;
    return Math.max(box.right, box.left + spills) > root.clientWidth + 0.5 && !scrolls(element);
  });
  if (!wide) return 'body';
  return wide.tagName.toLowerCase() + (wide.id ? `#${wide.id}` : [...wide.classList].map((name) => `.${name}`).join(''));
}

// The browser's font size setting moves rem, em and their media queries; sizes written in
// pixels ignore it, so those are doubled by hand.
async function doubleText(page) {
  const before = await page.evaluateHandle(() =>
    [...document.querySelectorAll('*')]
      .filter((element) => element instanceof HTMLElement)
      .map((element) => [element, parseFloat(getComputedStyle(element).fontSize)]),
  );
  const session = await page.createCDPSession();
  await session.send('Page.setFontSizes', {fontSizes: {standard: 32, fixed: 26}});
  await page.evaluate((sizes) => {
    for (const [element, size] of sizes) {
      if (parseFloat(getComputedStyle(element).fontSize) < size * 2 - 0.5) {
        element.style.setProperty('font-size', `${size * 2}px`, 'important');
      }
    }
  }, before);
}

async function checkWidths(browser, route) {
  for (const [width, resize] of [[390], [768], [1280], [1280, true]]) {
    const motion = resize ? 'reduce' : 'no-preference';
    const wide = await visit(browser, route, {width, motion}, async (page) => {
      if (resize) await doubleText(page);
      return page.evaluate(sideways);
    });
    const text = resize ? ' with 200 percent text' : '';
    if (wide) fail(route, `scrolls sideways at ${width} pixels${text}, at ${wide}`);
  }
}

async function checkMotion(browser, route) {
  for (const width of [390, 1280]) {
    const running = await visit(browser, route, {width, motion: 'reduce'}, (page) =>
      page.evaluate(() =>
        document
          .getAnimations()
          .filter((animation) => animation.playState === 'running')
          .map((animation) => {
            const target = animation.effect?.target;
            const name = animation.animationName ?? animation.transitionProperty ?? (animation.id || 'unnamed');
            return `${name} on ${target?.tagName.toLowerCase()}${target?.id ? `#${target.id}` : ''}`;
          }),
      ),
    );
    for (const animation of running) fail(route, `animation runs under reduced motion: ${animation}`);
  }
}

async function checkWithoutScript(browser, route) {
  const [on, off] = [
    await visit(browser, route, {until: 'networkidle0'}, mainText),
    await visit(browser, route, {until: 'networkidle0', script: false}, mainText),
  ];
  if (on === null || off === null) return fail(route, 'no main element');
  if (on === off) return;
  let at = 0;
  while (on[at] === off[at]) at += 1;
  const excerpt = (text) => JSON.stringify(text.slice(Math.max(0, at - 20), at + 40));
  fail(route, `text of main differs with JavaScript off: ${excerpt(off)} without it, ${excerpt(on)} with it`);
}

function mainText(page) {
  return page.evaluate(() => {
    const main = document.querySelector('main');
    if (!main) return null;
    for (const element of document.querySelectorAll('[data-enhanced]')) element.remove();
    return main.innerText.replace(/\s+/g, ' ').trim();
  });
}

async function screenshots(browser, route, folder) {
  const slug = route.slice(prefix.length).replace(/\/+$/, '').replace(/[^\w-]+/g, '-') || 'home';
  for (const [width, height] of [[1280, 800], [390, 844]]) {
    for (const scheme of ['light', 'dark']) {
      await visit(browser, route, {width, height, scheme}, async (page) => {
        await page.evaluate(async () => {
          await document.fonts.ready;
          await Promise.all(
            [...document.images].map((image) => {
              image.loading = 'eager';
              return image.complete || new Promise((done) => (image.onload = image.onerror = done));
            }),
          );
        });
        const name = join(folder, `${slug}-${width}x${height}-${scheme}`);
        await page.screenshot({path: `${name}-first.png`});
        await page.screenshot({path: `${name}-full.png`, fullPage: true});
      });
    }
  }
}

async function measure(browser, route, config, scheme, categories) {
  const page = await browser.newPage();
  try {
    await page.emulateMediaFeatures([{name: 'prefers-color-scheme', value: scheme}]);
    const flags = {onlyCategories: categories, output: 'json', logLevel: 'error'};
    const {lhr} = await lighthouse(`http://${host}${route}`, flags, config, page);
    if (lhr.runtimeError) fail(route, `Lighthouse: ${lhr.runtimeError.message}`);
    // Contrast weighs too little to pull the category under the threshold by itself.
    const contrast = lhr.audits['color-contrast'];
    if (contrast?.score === 0) {
      for (const {node} of contrast.details?.items ?? []) {
        fail(route, `${scheme} scheme: low contrast on ${node.selector} ${node.snippet}`);
      }
    }
    return lhr;
  } finally {
    await page.close();
  }
}

function score(lhr, category) {
  const value = lhr.categories[category]?.score;
  return typeof value === 'number' ? Math.round(value * 100) : null;
}

function judge(route, label, lhr, category, shown) {
  const value = score(lhr, category);
  if (value !== null && value >= NEEDED) return;
  const weak = lhr.categories[category]?.auditRefs
    .filter((ref) => ref.weight > 0 && lhr.audits[ref.id].score !== null && lhr.audits[ref.id].score < 0.9)
    .map((ref) => ref.id);
  fail(route, `${label} ${category} ${shown} (needs ${NEEDED})${weak?.length ? `: ${weak.join(', ')}` : ''}`);
}

async function scores(browser, route) {
  const row = [];
  for (const [form, config] of FORMS) {
    let lhr = await measure(browser, route, config, 'light', CATEGORIES);
    const short = CATEGORIES.filter((category) => !(score(lhr, category) >= NEEDED));
    let first = null;
    if (short.length === 1 && short[0] === 'performance') {
      first = score(lhr, 'performance');
      lhr = await measure(browser, route, config, 'light', CATEGORIES);
    }
    for (const category of CATEGORIES) {
      let shown = String(score(lhr, category) ?? 'none');
      if (category === 'performance' && first !== null) shown = `${first}, then ${shown}`;
      row.push(shown);
      judge(route, form, lhr, category, shown);
    }
  }
  for (const [form, config] of FORMS) {
    const lhr = await measure(browser, route, config, 'dark', ['accessibility']);
    row.push(String(score(lhr, 'accessibility') ?? 'none'));
    judge(route, `${form} dark scheme`, lhr, 'accessibility', row.at(-1));
  }
  return row;
}

function table(rows) {
  const columns = ['perf', 'a11y', 'best', 'seo'];
  const header = [
    'page',
    ...FORMS.flatMap(([form]) => columns.map((column) => `${form} ${column}`)),
    ...FORMS.map(([form]) => `dark ${form} a11y`),
  ];
  const all = [header, ...rows];
  const widths = header.map((_, i) => Math.max(...all.map((row) => (row[i] ?? '-').length)));
  for (const row of all) console.log(widths.map((width, i) => (row[i] ?? '-').padEnd(width)).join('  ').trimEnd());
}

const list = routes();
const server = await serve();
let browser;
try {
  browser = await puppeteer.launch({executablePath: chrome, headless: true});
} catch (error) {
  stop(`cannot start Chrome at ${chrome}; set CHROME_PATH to a Chrome or Chromium binary (${error.message.split('\n')[0]})`);
}
const folder = mkdtempSync(join(tmpdir(), 'airspace-audit-'));
const rows = [];
try {
  for (const route of list) {
    try {
      const status = await visit(browser, route, {watched: false}, (_, response) => response.status());
      if (status !== 200) {
        fail(route, `answered ${status}`);
        rows.push([route]);
        continue;
      }
      await checkWidths(browser, route);
      await checkMotion(browser, route);
      await checkWithoutScript(browser, route);
      await screenshots(browser, route, folder);
      rows.push([route, ...(await scores(browser, route))]);
    } catch (error) {
      fail(route, `could not be audited: ${error.message}`);
      rows.push([route]);
    }
  }
} finally {
  await browser.close();
  server.kill();
}
table(rows);
console.log(`screenshots: ${folder}`);
process.exitCode = failures.size ? 1 : 0;
