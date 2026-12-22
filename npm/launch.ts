#!/usr/bin/env node
// Starts the purgeon program from the package for this platform.
// build.ts ships this as JavaScript: Node does not run TypeScript inside node_modules.
import { spawn } from "node:child_process";
import { createRequire } from "node:module";

const platform = `${process.platform}-${process.arch}`;
let program: string;
try {
  program = createRequire(import.meta.url).resolve(`@vonzweigbergksamuel/purgeon-${platform}/bin/purgeon`);
} catch {
  console.error(
    `purgeon: no program for ${platform}. It runs on macOS and Linux (arm64 and x64); ` +
      "if this is one of those, reinstall without --omit=optional.",
  );
  process.exit(1);
}

const child = spawn(program, process.argv.slice(2), { stdio: "inherit" });

// The terminal sends Ctrl-C and hangups to purgeon too. Wait for it to hand over and
// report; passing them on would count as a second Ctrl-C, which ends it right away.
process.on("SIGINT", () => {});
process.on("SIGHUP", () => {});
process.on("SIGTERM", () => child.kill("SIGTERM"));

child.on("error", (e) => {
  console.error(`purgeon: ${e.message}`);
  process.exit(1);
});
child.on("exit", (code, signal) => {
  if (signal) {
    process.removeAllListeners(signal);
    process.kill(process.pid, signal);
  } else {
    process.exit(code ?? 1);
  }
});
