// Preloaded into the Paseo daemon (NODE_OPTIONS=--require) by start.mjs.
// The worktree's channels/paseo-plugin.json allows paseo <0.20.0, so 0.21
// refuses it. The compiler rejects plugin files outside the plugin directory
// (after realpath), so a staged directory of symlinks cannot load the worktree
// sources. Instead, reads of that one manifest return harness/paseo-plugin.json,
// a copy with the paseo range widened. Nothing on disk changes.
const fs = require("node:fs");
const fsp = require("node:fs/promises");
const path = require("node:path");
const { syncBuiltinESMExports } = require("node:module");

const target = process.env.HARNESS_MANIFEST_TARGET;
const replacement = process.env.HARNESS_MANIFEST_REPLACEMENT;
if (target && replacement) {
  const matches = (file) => {
    try { return typeof file === "string" && path.resolve(file) === target; } catch { return false; }
  };
  const readFile = fsp.readFile;
  fsp.readFile = function (file, ...rest) { return readFile.call(this, matches(file) ? replacement : file, ...rest); };
  const readFileSync = fs.readFileSync;
  fs.readFileSync = function (file, ...rest) { return readFileSync.call(this, matches(file) ? replacement : file, ...rest); };
  const cbReadFile = fs.readFile;
  fs.readFile = function (file, ...rest) { return cbReadFile.call(this, matches(file) ? replacement : file, ...rest); };
  syncBuiltinESMExports();
}
