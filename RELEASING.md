# Releasing

1. Set the version in `Cargo.toml`, run `cargo build` (updates `Cargo.lock`), and merge that to `main`.
2. Tag it: `git tag v0.1.0 origin/main && git push origin v0.1.0`.

`.github/workflows/release.yml` then builds and tests purgeon for macOS and Linux (arm64 and x64), tries the npm packages on each, and makes a GitHub release with the archives, the npm packages and `SHA256SUMS`.

## Prereleases

Use a version like `0.2.0-rc.1` and the tag `v0.2.0-rc.1`. It becomes a prerelease on GitHub and gets the tag `next` on npm, so only `npx purgeon@next` gives it; `npx purgeon` stays on the latest real release.

## npm

There are five packages: `purgeon` (a small launcher) and one per platform, `@vonzweigbergksamuel/purgeon-<os>-<cpu>`, with the program. They have no install scripts. The scripts in `npm/` are TypeScript that Node 24 or later runs as it is; the launcher is shipped as JavaScript. Check the types with `npm --prefix npm ci && npm --prefix npm run check`.

**The first time** they are published by hand, because npm can only trust a workflow for a package that exists. With the release made and `npm login` done:

```bash
npm/publish.sh v0.1.0
```

It publishes the package files of that GitHub release, byte for byte, after verifying their checksums and versions and trying them. Nothing is built locally, and there is nothing to publish without a release. If it stops halfway, run it again: what is already published is skipped.

**After that**, let GitHub do it. Do this just before the next release, not earlier: npm drops a trusted publisher that has not published within 2 days. It has to be done from your own login, because it is what gives GitHub the right to publish.

```bash
for p in purgeon @vonzweigbergksamuel/purgeon-{darwin,linux}-{arm64,x64}; do npm trust github "$p" --repo vonzweigbergksamuel/purgeon --file release.yml --allow-publish --yes; done
```

```bash
gh variable set NPM_PUBLISH --body true
```

If the `npm` job still fails, the GitHub release is not affected: fix the cause and choose "Re-run failed jobs".
