// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
// `npm audit` gate for the docs site: fails on any high or critical advisory except the ones
// listed below. npm has no built-in way to ignore a single advisory.
import { spawnSync } from "node:child_process";

// domutils <=4.0.2 (slow or crashing on deeply nested markup). The only patched line, 4.x, breaks
// cheerio (via cheerio-select and css-select), which Docusaurus runs at build time over this
// repo's own docs. Remove these once cheerio works with domutils 4.
const IGNORED = new Set([
  "GHSA-42h4-gpjh-8xhf",
  "GHSA-qx47-vpjg-465w",
  "GHSA-f3vc-4w2g-4762",
  "GHSA-5pwf-qwq7-cwxj",
  "GHSA-pvqx-4ghw-x6gp",
  "GHSA-67qx-9g9r-35qr",
]);

const run = spawnSync("npm", ["audit", "--json", "--package-lock-only"], {
  encoding: "utf8",
  maxBuffer: 64 * 1024 * 1024,
});

let report;
try {
  report = JSON.parse(run.stdout);
} catch {
  report = undefined;
}
// A registry or lockfile error must fail the gate, not pass it with nothing to check.
if (!report?.vulnerabilities) {
  console.error("npm audit did not return a report:\n" + run.stdout + run.stderr);
  process.exit(1);
}

const found = new Map();
for (const { via } of Object.values(report.vulnerabilities)) {
  // String entries only point at another package in the same report.
  for (const advisory of via) {
    if (typeof advisory === "string") continue;
    if (advisory.severity !== "high" && advisory.severity !== "critical") continue;
    const id = advisory.url.split("/").pop();
    if (advisory.name === "domutils" && IGNORED.has(id)) continue;
    found.set(id, `${advisory.severity} ${advisory.name}: ${advisory.title} ${advisory.url}`);
  }
}

if (found.size) {
  console.error([...found.values()].join("\n"));
  process.exit(1);
}
console.log("npm audit: no high or critical advisories outside the listed exceptions");
