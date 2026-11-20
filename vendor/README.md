# Vendored PTY crates

These crates are vendored from the patched ParTTY working tree:

- `portable-pty` 0.9.0 (WezTerm)
- `filedescriptor` 0.8.3 (WezTerm)

Source:
`ParTTY/main/src-tauri/patches/{portable-pty,filedescriptor}`

The copies here include both committed and uncommitted ParTTY fixes, notably:

- `PSEUDOCONSOLE_PASSTHROUGH_MODE` for ConPTY, required for DCS/APC/Kitty
- `windows-sys`-based Windows layer instead of `winapi`
- the `TerminateProcess` success-check fix
- a 128 KiB ConPTY output pipe and `try_clone_output`
- removal of the unused serial backend
- Unix-only gating for `libc`, `nix`, and `shell-words`
- clippy/format cleanups

Cross-platform notes:

- The Unix backend and its target-specific dependencies are preserved.
- ParTTY-specific Windows behavior (large ConPTY pipe and output cloning) is
  additive and does not affect Unix builds.
- The vendored crates are excluded from the Mina workspace and built as path
  dependencies, so their standalone manifests stay authoritative.

See each crate's `PATCH_NOTES.md` for the upstream base commits and the exact
patch history.
