# Modernization intent — npkill

Date: 2026-12-21

- **Goal:** transform — rewrite in a different technology. The rewrite already exists: `purgeon/` (Rust, single binary, no dependencies).
- **From:** npkill 1.0.0 (TypeScript compiled to JavaScript on Node.js; `legacy/npkill` → the globally installed npm package, 98 JS files, about 7.4k lines, MIT).
- **To:** Rust (purgeon).
- **What must stay true** (the user's words, 2026-12-21):
  - "functionality parity jämfört med npkill" → the behavior must match npkill where purgeon claims parity. Deliberate differences are listed in purgeon/README.md.
  - "jämföra hastigheten för borttagning också, inte bara att hitta" → benchmarks cover both search and deletion.
  - "så att vi inte tar bort massa andra jag har på min dator utan tillåtelse" → tests and benchmarks only touch synthetic fixture trees that they create themselves.
  - "CI ska vara så säker och snabb som det bara går och vi ska alltid kunna lita på den att bara släppa igenom uppdateringar som funkar".
- The old system keeps running: yes. npkill stays installed and serves as the reference implementation (oracle) in the parity tests.

## Target versions
No version check needed: the target is the stable Rust toolchain (1.100.1 via Homebrew today). CI pins it in `rust-toolchain.toml`.
