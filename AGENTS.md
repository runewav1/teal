# Mina

Mina is a Rust port and reimplementation of Ghostty with a native Direct3D 12
renderer. Module-specific guidance lives in the `AGENTS.md` next to each
module (`src/config`, `src/input`, `src/renderer`, `src/font`, ...).

## Commits and increments

Agents do not make commits. The user commits.

- Work incrementally: deliver one logical unit per task (one feature, one fix,
  or one refactor), sized so it can be reviewed and committed on its own. A
  unit that touches several modules is still one unit; unrelated changes
  belong to separate units.
- Non-incremental work happens only when the user explicitly asks for it for a
  specific task, for example porting a subsystem in its entirety or fleshing
  out an existing scaffold.
- Leave the tree building at the end of each unit: run `cargo build` and
  `cargo test --lib` and report the result.
- Finish each unit with a suggested commit message in the existing style:
  `feat:`, `fix:`, `refactor:`, `docs:`, `test:`, or `chore:`, a short summary
  line, then a body explaining what changed and why when it is not obvious.
  List the files that belong to the unit so the user can stage exactly those;
  several agents may share the tree.
- Run `git commit`, `git add`, or other history-changing commands only when
  the user explicitly asks for that specific commit.
