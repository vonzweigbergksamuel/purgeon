#!/usr/bin/env node
// Makes the npm packages (.tgz) from the release archives:
//   node npm/build.ts ARCHIVE_DIR OUT_DIR
// One small package per platform holds the program. `purgeon` holds launch.ts (as JavaScript) and lists them
// as optional dependencies, so npm installs only the one that fits. No install scripts.
import { execFileSync } from "node:child_process";
import { chmodSync, copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { stripTypeScriptTypes } from "node:module";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

const TARGETS = {
  "darwin-arm64": "aarch64-apple-darwin",
  "darwin-x64": "x86_64-apple-darwin",
  "linux-arm64": "aarch64-unknown-linux-gnu",
  "linux-x64": "x86_64-unknown-linux-gnu",
};

const [archives, out] = process.argv.slice(2);
if (!archives || !out) throw new Error("usage: build.ts ARCHIVE_DIR OUT_DIR");
if (existsSync(out)) throw new Error(`${out} already exists`);
mkdirSync(out, { recursive: true });
const packages = resolve(out);
const work = mkdtempSync(join(tmpdir(), "purgeon-npm-"));
const root = join(import.meta.dirname, "..");
const version = readFileSync(join(root, "Cargo.toml"), "utf8").match(/^version = "(.+)"$/m)?.[1];
if (!version) throw new Error("no version in Cargo.toml");

const common = {
  version,
  license: "MIT",
  homepage: "https://github.com/vonzweigbergksamuel/purgeon#readme",
  repository: { type: "git", url: "git+https://github.com/vonzweigbergksamuel/purgeon.git" },
  publishConfig: { access: "public" },
};

interface Package {
  name: string;
  description: string;
  version: string;
  files: string[];
  [field: string]: unknown;
}

function pack(dir: string, pkg: Package, readme: string) {
  writeFileSync(join(dir, "package.json"), JSON.stringify(pkg, null, 2) + "\n");
  writeFileSync(join(dir, "README.md"), readme);
  copyFileSync(join(root, "LICENSE"), join(dir, "LICENSE"));
  execFileSync("npm", ["pack", "--silent", "--pack-destination", packages], { cwd: dir, stdio: ["ignore", "ignore", "inherit"] });
}

const optionalDependencies: Record<string, string> = {};
for (const [platform, target] of Object.entries(TARGETS)) {
  const name = `@vonzweigbergksamuel/purgeon-${platform}`;
  const dir = join(work, platform);
  mkdirSync(join(dir, "bin"), { recursive: true });
  const archive = join(archives, `purgeon-v${version}-${target}.tar.gz`);
  execFileSync("tar", ["-xzf", archive, "-C", join(dir, "bin"), "purgeon"]);
  chmodSync(join(dir, "bin/purgeon"), 0o755);
  const [os, cpu] = platform.split("-");
  pack(
    dir,
    {
      name,
      description: `The ${platform} program of purgeon`,
      ...common,
      os: [os],
      cpu: [cpu],
      files: ["bin/purgeon"],
      preferUnplugged: true,
    },
    `# ${name}\n\nThe ${platform} program of [purgeon](https://www.npmjs.com/package/purgeon). Install that instead.\n`,
  );
  optionalDependencies[name] = version;
}

const dir = join(work, "purgeon");
mkdirSync(join(dir, "bin"), { recursive: true });
const launcher = join(dir, "bin/purgeon.mjs");
writeFileSync(launcher, stripTypeScriptTypes(readFileSync(join(root, "npm/launch.ts"), "utf8")));
chmodSync(launcher, 0o755);
pack(
  dir,
  {
    name: "purgeon",
    description: "Find and delete node_modules and other build folders, fast (npkill alternative)",
    keywords: ["npkill", "node_modules", "cleanup", "disk-space", "cli"],
    ...common,
    bin: { purgeon: "bin/purgeon.mjs" },
    files: ["bin/purgeon.mjs"],
    engines: { node: ">=18" },
    optionalDependencies,
  },
  readFileSync(join(root, "README.md"), "utf8"),
);
rmSync(work, { recursive: true });
console.log(`purgeon ${version}: npm packages in ${out}`);
