#!/usr/bin/env node
// Makes the npm packages from the release archives:
//   node npm/build.mjs ARCHIVE_DIR OUT_DIR
// One small package per platform holds the program. `purgeon` holds launch.js and lists them
// as optional dependencies, so npm installs only the one that fits. No install scripts.
import { execFileSync } from "node:child_process";
import { chmodSync, copyFileSync, existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const TARGETS = {
  "darwin-arm64": "aarch64-apple-darwin",
  "darwin-x64": "x86_64-apple-darwin",
  "linux-arm64": "aarch64-unknown-linux-musl",
  "linux-x64": "x86_64-unknown-linux-musl",
};

const [archives, out] = process.argv.slice(2);
if (!archives || !out) throw new Error("usage: build.mjs ARCHIVE_DIR OUT_DIR");
if (existsSync(out)) throw new Error(`${out} already exists`);
const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const version = readFileSync(join(root, "Cargo.toml"), "utf8").match(/^version = "(.+)"$/m)[1];

const common = {
  version,
  license: "MIT",
  homepage: "https://github.com/vonzweigbergksamuel/purgeon#readme",
  repository: { type: "git", url: "git+https://github.com/vonzweigbergksamuel/purgeon.git" },
  publishConfig: { access: "public" },
};

function write(dir, pkg, readme) {
  writeFileSync(join(dir, "package.json"), JSON.stringify(pkg, null, 2) + "\n");
  writeFileSync(join(dir, "README.md"), readme);
  copyFileSync(join(root, "LICENSE"), join(dir, "LICENSE"));
}

const optionalDependencies = {};
for (const [platform, target] of Object.entries(TARGETS)) {
  const name = `@vonzweigbergksamuel/purgeon-${platform}`;
  const dir = join(out, platform);
  mkdirSync(join(dir, "bin"), { recursive: true });
  const archive = join(archives, `purgeon-v${version}-${target}.tar.gz`);
  execFileSync("tar", ["-xzf", archive, "-C", join(dir, "bin"), "purgeon"]);
  chmodSync(join(dir, "bin/purgeon"), 0o755);
  const [os, cpu] = platform.split("-");
  write(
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

const dir = join(out, "purgeon");
mkdirSync(join(dir, "bin"), { recursive: true });
copyFileSync(join(root, "npm/launch.js"), join(dir, "bin/purgeon.js"));
chmodSync(join(dir, "bin/purgeon.js"), 0o755);
write(
  dir,
  {
    name: "purgeon",
    description: "Find and delete node_modules and other build folders, fast (npkill alternative)",
    keywords: ["npkill", "node_modules", "cleanup", "disk-space", "cli"],
    ...common,
    bin: { purgeon: "bin/purgeon.js" },
    files: ["bin/purgeon.js"],
    engines: { node: ">=18" },
    optionalDependencies,
  },
  readFileSync(join(root, "README.md"), "utf8"),
);
console.log(`purgeon ${version}: npm packages in ${out}`);
