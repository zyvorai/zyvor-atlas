// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//
// Layout gate for the built docs site: serves build/ under the site's baseUrl, opens every HTML
// page in headless Chrome at a phone and a desktop width, and fails on a same-origin image that
// does not load or a page that scrolls sideways. Cross-origin images are not checked, so a badge
// host being down cannot fail the build. No dependencies: Chrome is driven over the DevTools
// protocol. Run `npm run build` first, then `npm run check-layout`. CHROME=/path/to/chrome
// overrides the browser.
import { spawn } from "node:child_process";
import { accessSync, mkdtempSync, readdirSync, readFileSync, rmSync, statSync } from "node:fs";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { delimiter, extname, join, relative, resolve, sep } from "node:path";
import { fileURLToPath } from "node:url";

const BASE = "/zyvor-atlas/"; // keep in step with baseUrl in docusaurus.config.ts
const WIDTHS = [375, 1280];
const BUILD = resolve(fileURLToPath(import.meta.url), "../../build");
const TIMEOUT_MS = 30_000;

const TYPES = {
  ".css": "text/css",
  ".gif": "image/gif",
  ".html": "text/html; charset=utf-8",
  ".ico": "image/x-icon",
  ".jpg": "image/jpeg",
  ".jpeg": "image/jpeg",
  ".js": "text/javascript",
  ".json": "application/json",
  ".png": "image/png",
  ".svg": "image/svg+xml",
  ".webp": "image/webp",
  ".woff2": "font/woff2",
};

const isFile = (path) => statSync(path, { throwIfNoEntry: false })?.isFile() ?? false;

// Resolves URLs the way GitHub Pages does, including the redirect that adds a directory's slash
// (without it, relative image paths would resolve differently here than on the live site).
function serve(request, response) {
  const { pathname } = new URL(request.url, "http://localhost");
  const send = (status, file) => {
    response.writeHead(status, { "content-type": TYPES[extname(file)] ?? "application/octet-stream" });
    response.end(readFileSync(file));
  };
  const path = pathname.startsWith(BASE)
    ? resolve(BUILD, decodeURIComponent(pathname.slice(BASE.length)))
    : "";
  if (path === BUILD || path.startsWith(BUILD + sep)) {
    if (isFile(path)) return send(200, path);
    if (isFile(join(path, "index.html"))) {
      if (pathname.endsWith("/")) return send(200, join(path, "index.html"));
      response.writeHead(301, { location: `${pathname}/` });
      return response.end();
    }
    if (isFile(`${path}.html`)) return send(200, `${path}.html`);
  }
  return send(404, join(BUILD, "404.html"));
}

function findChrome() {
  if (process.env.CHROME) return process.env.CHROME;
  const names = ["google-chrome", "google-chrome-stable", "chromium", "chromium-browser"];
  const candidates = [
    ...process.env.PATH.split(delimiter).flatMap((dir) => names.map((name) => join(dir, name))),
    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
  ];
  for (const candidate of candidates) {
    try {
      accessSync(candidate);
      return candidate;
    } catch {
      // try the next one
    }
  }
  throw new Error("Chrome not found; set CHROME to its path");
}

function launchChrome(profile) {
  const chrome = spawn(
    findChrome(),
    [
      "--headless=new",
      "--remote-debugging-port=0",
      `--user-data-dir=${profile}`,
      "--no-first-run",
      "--no-default-browser-check",
      "--disable-gpu",
      "about:blank",
    ],
    { stdio: ["ignore", "ignore", "pipe"] },
  );
  const endpoint = new Promise((done, fail) => {
    let log = "";
    const timer = setTimeout(() => fail(new Error(`Chrome did not start:\n${log}`)), TIMEOUT_MS);
    chrome.on("error", fail);
    chrome.on("exit", (code) => fail(new Error(`Chrome exited with ${code}:\n${log}`)));
    chrome.stderr.on("data", (chunk) => {
      log = (log + chunk).slice(-4000);
      const match = log.match(/DevTools listening on (ws:\S+)/);
      if (match) {
        clearTimeout(timer);
        done(match[1]);
      }
    });
  });
  return { chrome, endpoint };
}

async function connect(url) {
  const socket = new WebSocket(url);
  await new Promise((done, fail) => {
    socket.onopen = done;
    socket.onerror = () => fail(new Error(`cannot connect to ${url}`));
  });
  const pending = new Map();
  const listeners = [];
  let id = 0;
  socket.onmessage = ({ data }) => {
    const message = JSON.parse(data);
    if (!message.id) return listeners.forEach((listener) => listener(message));
    const { done, fail, timer } = pending.get(message.id);
    pending.delete(message.id);
    clearTimeout(timer);
    if (message.error) fail(new Error(message.error.message));
    else done(message.result);
  };
  socket.onclose = () => {
    for (const { fail } of pending.values()) fail(new Error("Chrome closed the connection"));
  };
  const send = (method, params = {}, sessionId) =>
    new Promise((done, fail) => {
      id += 1;
      const timer = setTimeout(() => fail(new Error(`${method} timed out`)), 2 * TIMEOUT_MS);
      pending.set(id, { done, fail, timer });
      socket.send(JSON.stringify({ id, method, params, sessionId }));
    });
  return { send, listeners, close: () => socket.close() };
}

// Runs inside the page; it is sent as source text, so it can use nothing from this file.
async function inspect(timeoutMs) {
  const sleep = (ms) => new Promise((done) => setTimeout(done, ms));
  const images = [...document.images].filter((image) => {
    const source = image.getAttribute("src") || image.getAttribute("srcset");
    return !source || new URL(image.currentSrc || image.src, location.href).origin === location.origin;
  });
  // Lazy images below the fold, or hidden by the colour theme, would otherwise never be requested.
  for (const image of images) image.loading = "eager";
  const deadline = Date.now() + timeoutMs;
  while (images.some((image) => !image.complete) && Date.now() < deadline) await sleep(50);
  const broken = [];
  for (const image of images) {
    // decode() also covers an SVG with no intrinsic size, whose naturalWidth can be 0.
    const ok = image.complete && (image.naturalWidth > 0 || (await image.decode().then(() => true, () => false)));
    if (!ok) broken.push(image.getAttribute("src") || image.getAttribute("srcset") || "(no src)");
  }
  await document.fonts.ready;
  await new Promise((done) => requestAnimationFrame(() => requestAnimationFrame(done)));

  const page = document.documentElement;
  const overflow = page.scrollWidth - page.clientWidth;
  const culprits = [];
  if (overflow > 0) {
    // Name the outermost elements that stick out, ignoring those inside their own scroll box.
    const contained = (element) => {
      for (let up = element.parentElement; up && up !== document.body; up = up.parentElement) {
        if (getComputedStyle(up).overflowX !== "visible") return true;
        if (up.getBoundingClientRect().right > page.clientWidth) return true;
      }
      return false;
    };
    for (const element of document.body.querySelectorAll("*")) {
      const { right, width } = element.getBoundingClientRect();
      // A fixed element never makes the page scrollable, wherever it sits.
      if (width && right > page.clientWidth + 0.5 && getComputedStyle(element).position !== "fixed" && !contained(element)) {
        const classes = element.getAttribute("class")?.trim().split(/\s+/).slice(0, 2).join(".");
        culprits.push(`<${element.tagName.toLowerCase()}${classes ? ` class="${classes}"` : ""}> ends at ${Math.round(right)}px`);
        if (culprits.length === 3) break;
      }
    }
  }
  return { broken, overflow, culprits };
}

async function main() {
  if (!isFile(join(BUILD, "index.html"))) throw new Error(`${BUILD} is empty; run npm run build first`);
  const pages = readdirSync(BUILD, { recursive: true })
    .filter((file) => file.endsWith(".html"))
    .map((file) => relative(BUILD, join(BUILD, file)).split(sep).join("/"))
    .sort();

  const server = createServer(serve);
  await new Promise((done) => server.listen(0, "127.0.0.1", done));
  const origin = `http://127.0.0.1:${server.address().port}`;
  const profile = mkdtempSync(join(tmpdir(), "check-layout-"));
  const { chrome, endpoint } = launchChrome(profile);
  const failures = [];

  try {
    const browser = await connect(await endpoint);
    const { targetId } = await browser.send("Target.createTarget", { url: "about:blank" });
    const { sessionId } = await browser.send("Target.attachToTarget", { targetId, flatten: true });
    const send = (method, params) => browser.send(method, params, sessionId);
    const evaluate = async (expression) => {
      const { result, exceptionDetails } = await send("Runtime.evaluate", {
        expression,
        awaitPromise: true,
        returnByValue: true,
      });
      if (exceptionDetails) throw new Error(exceptionDetails.exception?.description ?? exceptionDetails.text);
      return result.value;
    };

    // Also catches same-origin images that are not <img> elements, such as CSS backgrounds.
    let failedRequests = [];
    browser.listeners.push(({ method, params }) => {
      if (method !== "Network.responseReceived" || params.type !== "Image") return;
      const { url, status } = params.response;
      if (status >= 400 && url.startsWith(origin)) failedRequests.push(url.slice(origin.length));
    });
    await send("Network.enable");
    await send("Network.setCacheDisabled", { cacheDisabled: true });
    // A scrollbar would take width from the page on Linux but not on a phone.
    await send("Emulation.setScrollbarsHidden", { hidden: true });

    for (const width of WIDTHS) {
      await send("Emulation.setDeviceMetricsOverride", { width, height: 800, deviceScaleFactor: 1, mobile: false });
      for (const file of pages) {
        const path = BASE + file.replace(/(^|\/)index\.html$/, "$1");
        failedRequests = [];
        await send("Page.navigate", { url: "about:blank" });
        const { errorText } = await send("Page.navigate", { url: origin + path });
        if (errorText) throw new Error(`${path}: ${errorText}`);
        // Docusaurus pages must have hydrated; the standalone HTML pages only need to be parsed.
        const ready = `location.pathname === ${JSON.stringify(encodeURI(path))} && document.readyState !== "loading"
          && (!document.getElementById("__docusaurus") || document.documentElement.dataset.hasHydrated === "true")`;
        const deadline = Date.now() + TIMEOUT_MS;
        while (!(await evaluate(ready).catch(() => false))) {
          if (Date.now() > deadline) throw new Error(`${path}: not ready after ${TIMEOUT_MS / 1000}s`);
          await new Promise((done) => setTimeout(done, 50));
        }
        const { broken, overflow, culprits } = await evaluate(`(${inspect})(${TIMEOUT_MS})`);
        for (const source of new Set([...broken, ...failedRequests])) {
          failures.push(`${path} @${width}px: broken image ${source}`);
        }
        if (overflow > 0) {
          failures.push(`${path} @${width}px: scrolls sideways by ${overflow}px ${culprits.join("; ")}`);
        }
      }
    }
    browser.close();
  } finally {
    const exited = new Promise((done) => chrome.once("exit", done));
    if (chrome.exitCode === null && chrome.kill()) await exited;
    rmSync(profile, { recursive: true, force: true, maxRetries: 5 });
    server.closeAllConnections();
    server.close();
  }

  if (failures.length) {
    console.error(failures.join("\n"));
    console.error(`check-layout: ${failures.length} problem(s) on ${pages.length} pages`);
    process.exit(1);
  }
  console.log(`check-layout: ${pages.length} pages OK at ${WIDTHS.join("px and ")}px`);
}

await main();
