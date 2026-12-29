#!/usr/bin/env node
// Makes the npm packages (.tgz) from the release archives:
//   node npm/build.ts ARCHIVE_DIR OUT_DIR
// One small package per platform holds the program. `vampkill` holds launch.ts (as JavaScript) and lists them
// as optional dependencies, so npm installs only the one that fits. No install scripts.
import { execFileSync } from "node:child_process";
import { chmodSync, copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { stripTypeScriptTypes } from "node:module";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

// Also in the two matrices of .github/workflows/release.yml.
const PLATFORMS = [
  { os: "darwin", cpu: "arm64", target: "aarch64-apple-darwin" },
  { os: "darwin", cpu: "x64", target: "x86_64-apple-darwin" },
  { os: "linux", cpu: "arm64", target: "aarch64-unknown-linux-gnu" },
  { os: "linux", cpu: "x64", target: "x86_64-unknown-linux-gnu" },
];

const [archives, out] = process.argv.slice(2);
if (!archives || !out) throw new Error("usage: build.ts ARCHIVE_DIR OUT_DIR");
if (existsSync(out)) throw new Error(`${out} already exists`);
mkdirSync(out, { recursive: true });
const packages = resolve(out);
const work = mkdtempSync(join(tmpdir(), "vampkill-npm-"));
const root = join(import.meta.dirname, "..");
const version = readFileSync(join(root, "package.blood"), "utf8").match(/^ *version: "(.+)"$/m)?.[1];
if (!version) throw new Error("no version in package.blood");

const common = {
  version,
  license: "MIT",
  homepage: "https://github.com/vonzweigbergksamuel/vampkill#readme",
  repository: { type: "git", url: "git+https://github.com/vonzweigbergksamuel/vampkill.git" },
  publishConfig: { access: "public" },
};

interface Package {
  name: string;
  description: string;
  version: string;
  license: string;
  homepage: string;
  repository: { type: string; url: string };
  publishConfig: { access: string };
  files: string[];
  os?: string[];
  cpu?: string[];
  preferUnplugged?: boolean;
  keywords?: string[];
  bin?: Record<string, string>;
  engines?: { node: string };
  optionalDependencies?: Record<string, string>;
}

function pack(dir: string, pkg: Package, readme: string) {
  writeFileSync(join(dir, "package.json"), JSON.stringify(pkg, null, 2) + "\n");
  writeFileSync(join(dir, "README.md"), readme);
  copyFileSync(join(root, "LICENSE"), join(dir, "LICENSE"));
  execFileSync("npm", ["pack", "--silent", "--pack-destination", packages], { cwd: dir, stdio: ["ignore", "ignore", "inherit"] });
}

const optionalDependencies: Record<string, string> = {};
for (const { os, cpu, target } of PLATFORMS) {
  const platform = `${os}-${cpu}`;
  const name = `@vonzweigbergksamuel/vampkill-${platform}`;
  const dir = join(work, platform);
  mkdirSync(join(dir, "bin"), { recursive: true });
  const archive = join(archives, `vampkill-${target}.tar.gz`);
  execFileSync("tar", ["-xzf", archive, "-C", join(dir, "bin"), "vampkill"]);
  chmodSync(join(dir, "bin/vampkill"), 0o755);
  pack(
    dir,
    {
      name,
      description: `The ${platform} program of vampkill`,
      ...common,
      os: [os],
      cpu: [cpu],
      files: ["bin/vampkill"],
      preferUnplugged: true,
    },
    `# ${name}\n\nThe ${platform} program of [vampkill](https://www.npmjs.com/package/vampkill). Install that instead.\n`,
  );
  optionalDependencies[name] = version;
}

const dir = join(work, "vampkill");
mkdirSync(join(dir, "bin"), { recursive: true });
const launcher = join(dir, "bin/vampkill.mjs");
writeFileSync(launcher, stripTypeScriptTypes(readFileSync(join(root, "npm/launch.ts"), "utf8")));
chmodSync(launcher, 0o755);
pack(
  dir,
  {
    name: "vampkill",
    description: "Find and delete node_modules and other build folders, fast (npkill alternative)",
    keywords: ["npkill", "node_modules", "cleanup", "disk-space", "cli"],
    ...common,
    bin: { vampkill: "bin/vampkill.mjs" },
    files: ["bin/vampkill.mjs"],
    engines: { node: ">=18" },
    optionalDependencies,
  },
  readFileSync(join(root, "README.md"), "utf8"),
);
rmSync(work, { recursive: true });
console.log(`vampkill ${version}: npm packages in ${out}`);
