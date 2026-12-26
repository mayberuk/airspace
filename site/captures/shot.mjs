// Screenshot one page with the installed Chrome.
//
// With AIRSPACE_DASHBOARD_TOKEN set, the page is the airspace dashboard: the shot waits for a
// running and a waiting row, and the page's markup goes to stdout for the privacy scan.
import { statSync, writeFileSync } from "node:fs";
import { createRequire } from "node:module";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { parseArgs } from "node:util";

const USAGE =
  "usage: shot.mjs --url URL --size WxH --out FILE [--scheme light|dark] [--scale N] [--selector CSS] [--type webp|png]";
const BYTE_LIMIT = 90_000;
const WEBP_QUALITIES = [90, 80, 70, 60, 50];

function usage(problem) {
  console.error(`shot: ${problem}\n${USAGE}`);
  process.exit(2);
}

function options() {
  let values;
  try {
    ({ values } = parseArgs({
      options: {
        url: { type: "string" },
        size: { type: "string" },
        scheme: { type: "string", default: "dark" },
        scale: { type: "string", default: "2" },
        selector: { type: "string" },
        type: { type: "string", default: "webp" },
        out: { type: "string" },
      },
    }));
  } catch (error) {
    usage(error.message);
  }
  const size = /^([1-9]\d*)x([1-9]\d*)$/.exec(values.size ?? "");
  const scale = Number(values.scale);
  if (!values.url || !values.out) usage("--url and --out are required");
  if (!size) usage("--size must be WxH");
  if (!(scale > 0)) usage("--scale must be a positive number");
  if (!["light", "dark"].includes(values.scheme)) usage("--scheme must be light or dark");
  if (!["webp", "png"].includes(values.type)) usage("--type must be webp or png");
  return { ...values, width: Number(size[1]), height: Number(size[2]), scale };
}

function loadPuppeteer() {
  const repo = resolve(dirname(fileURLToPath(import.meta.url)), "../..");
  const cache = resolve(process.env.AIRSPACE_SITE_CACHE || join(repo, "target/site-cache"), "captures");
  try {
    return createRequire(join(cache, "package.json"))("puppeteer-core").default;
  } catch (error) {
    if (error.code !== "MODULE_NOT_FOUND") throw error;
    throw new Error(
      `puppeteer-core is not installed in ${cache}: copy site/captures/package*.json there and run npm ci`,
    );
  }
}

const args = options();
const token = process.env.AIRSPACE_DASHBOARD_TOKEN;
const browser = await loadPuppeteer().launch({
  executablePath: process.env.CHROME || "/usr/bin/google-chrome",
  headless: true,
});
try {
  const page = await browser.newPage();
  await page.setViewport({ width: args.width, height: args.height, deviceScaleFactor: args.scale });
  await page.emulateMediaFeatures([
    { name: "prefers-color-scheme", value: args.scheme },
    { name: "prefers-reduced-motion", value: "reduce" },
  ]);
  if (token) await page.setExtraHTTPHeaders({ authorization: `Bearer ${token}` });
  // Not network idle: the dashboard holds an event stream open.
  const response = await page.goto(args.url, { waitUntil: "load", timeout: 15_000 });
  if (response && !response.ok() && response.status() !== 304) {
    throw new Error(`${args.url} answered ${response.status()}`);
  }
  if (token) {
    for (const region of ["running", "waiting"]) {
      await page.waitForSelector(`[data-region="${region}"] li`, { timeout: 15_000 });
    }
  }
  await page.evaluate(() => document.fonts.ready.then(() => true));

  let target = page;
  if (args.selector) {
    target = await page.waitForSelector(args.selector, { visible: true, timeout: 15_000 });
  }
  if (args.type === "png") {
    await target.screenshot({ type: "png", path: args.out });
  } else {
    for (const quality of WEBP_QUALITIES) {
      writeFileSync(args.out, await target.screenshot({ type: "webp", quality }));
      if (statSync(args.out).size < BYTE_LIMIT) break;
    }
  }
  if (token) process.stdout.write(await page.content());
} finally {
  await browser.close();
}
