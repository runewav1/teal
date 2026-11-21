# Mina

Mina is a Rust port and reimplementation of Ghostty with a native Direct3D 12
renderer. Module-specific guidance lives in the `AGENTS.md` next to each
module (`src/config`, `src/input`, `src/renderer`, `src/font`, ...).

## Commits

Commit incrementally. Never leave a large body of work uncommitted.

- Commit each logical unit of work as soon as it builds and its tests pass:
  one feature, one fix, or one refactor per commit. A unit that touches
  several modules is still one commit; unrelated changes are separate commits.
- Before committing, run `cargo build` and `cargo test --lib`. Do not commit a
  tree that fails to build.
- Several agents may work in this tree at once. Stage only the files that
  belong to your unit (`git add <paths>`), not `git add -A`, and check
  `git status` for changes that are not yours before committing.
- Messages follow the existing style: `feat:`, `fix:`, `refactor:`, `docs:`,
  `test:`, or `chore:`, a short summary line, then a body explaining what
  changed and why when it is not obvious.
