# Contributing

Thanks for your interest in contributing to qontinui. This document explains how to submit changes and what you're agreeing to when you do.

**Outside pull requests are not accepted at present.** Every change to this repository comes from a branch of this repository, pushed by the maintainer or the maintainer's automation, and a pull request from a fork will not be merged. The terms and steps below are the ones that apply if outside contributions open.

## License: AGPL-3.0-or-later

This project is licensed under the **GNU Affero General Public License v3 or later** (`AGPL-3.0-or-later`). The full text is in [`LICENSE`](LICENSE).

What this means for you as a contributor:

- Anyone can use, modify, and redistribute the code under the same AGPL terms.
- If you (or anyone else) runs a modified version of qontinui as a network service, the AGPL requires you to publish your modifications under AGPL too — this is the "network copyleft" provision and the reason this project chose AGPL.
- For typical self-hosting, internal use, forking, or contributing back, AGPL is no different from GPL in practice.

If your employer has policies about contributing to AGPL projects, please confirm with them before you submit a PR.

## Contributor License Agreement (CLA)

All non-trivial contributions require signing the qontinui CLA before they can be merged. The CLA grants Joshua Spinak (the project author) the right to relicense your contribution under any future license — this is the standard open-core pattern (Apache, Google, MongoDB, GitLab all use a similar CLA) and exists so the project can adapt its license posture in the future without re-litigating contributor consent.

The CLA does **not** transfer copyright. You retain copyright in your contributions; you grant a relicensing right.

**How to sign:** follow [`CLA.md`](CLA.md) §7 — a pull request that adds your name and the date to a `CONTRIBUTORS` file. There is no CLA bot. A signature applies across all qontinui repositories.

Trivial changes (typo fixes, single-line documentation tweaks) do not require a CLA, at the maintainer's discretion.

## Code style

This repository follows the conventions documented in `CLAUDE.md` (project root). Highlights:

- Edit existing files in preference to creating new ones; keep changes scoped to the task.
- No comments unless the *why* is non-obvious. Don't narrate what well-named code already says.
- No backwards-compatibility shims unless explicitly requested.
- Rust: format with `cargo fmt`, lint with `cargo clippy -- -D warnings`, and test with `cargo test`, on the toolchain `rust-toolchain.toml` pins. The crate depends on `../qontinui-schemas` by path (`Cargo.toml`), so check out [qontinui-schemas](https://github.com/qontinui/qontinui-schemas) beside this repository, at the commit `.github/sibling-pins.conf` names, before building (`bash .github/scripts/schemas-pin.sh checkout ..` does that on bash 4.4 or later, and resets an existing `../qontinui-schemas` checkout, discarding its uncommitted changes and its untracked and ignored files).
- Frontend (`frontend/`, Node 20 as CI uses): install with `npm ci`, then type-check with `npx tsc --noEmit`, lint with `npm run lint` (ESLint, `frontend/eslint.config.js`), check formatting with `npm run format:check` (Prettier, `frontend/.prettierrc`), and test with `npm test` (Vitest).
- Style values, pictures, videos and fonts of the frontend: see "Style values and media" below.
- CI (`.github/workflows/ci.yml`, on every pull request) runs all of the above: the `Rust Check` job runs `cargo fmt --check`, `cargo clippy -- -D warnings`, `cargo test` and `cargo build`, and the `Frontend Check` job runs the frontend commands plus `npm run build` and the two design-kit checks. The same workflow also runs `CI script tests` and `Compose Parity (cross-repo fixture drift)`, and `.github/workflows/powershell-parse.yml` parses every `.ps1`/`.psm1` file. `pre-commit run --all-files` (`.pre-commit-config.yaml`) runs `cargo fmt -- --check`, `cargo clippy -- -D warnings` and the YAML, TOML, large-file and merge-conflict checks, but not the tests or the frontend checks.

### Style values and media

`frontend/design/language.dtcg.json` holds the values that `frontend/src/index.css` uses. Components still hold some values of their own, such as the colours in `frontend/src/pages/VelocityImprovement.tsx`. `frontend/design/assets.json` declares every picture, video and font. design-kit writes `frontend/src/design/` and `frontend/design/compiled.json`; never edit those by hand.

Run every command in `frontend/`. Install design-kit once:

```bash
npm ci --prefix design/kit
```

To change a style value, edit `design/language.dtcg.json`, then compile:

```bash
design/kit/node_modules/.bin/design-kit compile --root . --out src/design
```

To add a picture, a video or a font:

1. Put the file in `public/media/<category>/`. The category is `brand`, `icons`, `images`, `video` or `fonts`.
2. Add an entry to `files` in `design/assets.json`. Leave out `sha256` and `bytes`; step 3 fills them. CI refuses a new file whose `origin`, `licence` or `ai_generated` is not known. For a replaced file, correct its existing entry instead. A font needs `family` and takes no `alt`. An example for a picture:

   ```json
   {
     "path": "public/media/images/empty-queue.png",
     "category": "images",
     "title": "Empty queue",
     "used_for": "Shown when no build is waiting.",
     "alt": "An empty queue",
     "origin": "created",
     "licence": "own",
     "ai_generated": false
   }
   ```

3. Run these in this order:

   ```bash
   git add public/media
   design/kit/node_modules/.bin/design-kit assets sync --root .
   design/kit/node_modules/.bin/design-kit compile --root . --out src/design
   design/kit/node_modules/.bin/design-kit assets check --root .
   ```

## Submitting a change

1. Fork the repository and create a feature branch.
2. Make your change. Add tests where appropriate.
3. Run the local checks (format, lint, tests, and the frontend checks if you touched `frontend/`) — the Code style section above names the commands.
4. Open a pull request against `main`. Describe the *why* in the PR body, not the *what* — the diff already shows the *what*.
5. Sign the CLA as [`CLA.md`](CLA.md) §7 describes, if you have not signed it already.
6. A maintainer will review. Expect feedback; we keep the bar high because every change becomes part of the shipped product.

## Reporting bugs / requesting features

Open a GitHub issue. For security vulnerabilities, please email the maintainers directly rather than filing a public issue.

## Code of conduct

Be kind. Be specific. No harassment. Discussions stay on the technical merits.
