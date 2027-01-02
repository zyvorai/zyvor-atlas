// Copyright (c) 2027 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

// html-minifier-terser (GHSA-8hjf-fpv2-qp3w, GHSA-fqqw-8w82-9whr) is not installed. @docusaurus/bundler
// requires this module at load time but only calls it when future.faster.swcHtmlMinimizer is off, and
// html-webpack-plugin only calls it when minification is on, which Docusaurus leaves off.
exports.minify = async () => {
  throw new Error(
    "html-minifier-terser was removed: keep future.faster.swcHtmlMinimizer enabled in docusaurus.config.ts",
  );
};
