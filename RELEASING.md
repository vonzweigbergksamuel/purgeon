# Releasing

1. Set the version in `Cargo.toml`, run `cargo build` (updates `Cargo.lock`), and merge that to `main`.
2. Tag it: `git tag v0.1.0 origin/main && git push origin v0.1.0`.

`.github/workflows/release.yml` then builds and tests purgeon for macOS and Linux (arm64 and x64), tries the npm packages on each, and makes a GitHub release with the archives, the npm packages and `SHA256SUMS`.

## npm

There are five packages: `purgeon` (a small launcher) and one per platform, `@vonzweigbergksamuel/purgeon-<os>-<cpu>`, with the program. They have no install scripts. The scripts in `npm/` are TypeScript that Node 24 or later runs as it is; the launcher is shipped as JavaScript. Check the types with `npm --prefix npm ci && npm --prefix npm run check`.

**The first time** they are published by hand, because npm can only trust a workflow for a package that exists. With the release made and `npm login` done:

```bash
npm/publish.sh v0.1.0
```

It publishes the package files of that GitHub release, byte for byte, after verifying their checksums and versions and trying them. Nothing is built locally, and there is nothing to publish without a release. If it stops halfway, run it again: what is already published is skipped.

**After that**, let GitHub do it. For each of the five packages, on npmjs.com under Settings → Trusted publishing: GitHub Actions, user `vonzweigbergksamuel`, repository `purgeon`, workflow `release.yml`. Then turn it on:

```bash
gh variable set NPM_PUBLISH --body true
```
