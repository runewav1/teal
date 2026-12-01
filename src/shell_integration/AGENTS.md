# Shell integration

Automatic injection of shell startup hooks so the child reports cwd (OSC 7)
and prompt marks (OSC 133). Mirrors Ghostty's `termio/shell_integration.zig`
plus a Windows PowerShell path inspired by Partty.

## Layout

- `mod.rs` — detect, feature env encoding, argv/env wrapping
- `scripts.rs` — extract embedded scripts to a cache directory
- `scripts/` — `mina.ps1`, Ghostty `ghostty.bash` + `bash-preexec.sh`

## Behavior

- Windows default shell is `pwsh` then Windows PowerShell
  (`default_command_builder`), not `%ComSpec%` / cmd. Unix still uses
  portable-pty `$SHELL`.
- `shell-integration-features` always become `GHOSTTY_SHELL_FEATURES` and
  `MINA_SHELL_FEATURES` (even when `shell-integration = none`).
- `detect` / forced bash|pwsh wrap the launch argv; fish/zsh/elvish/nushell
  are detected for features only until their trees are vendored.
- Scripts land under `%LOCALAPPDATA%/mina/shell-integration` (or
  `MINA_RESOURCES_DIR/shell-integration`).

## Next

Vendor Ghostty fish / zsh / elvish / nushell trees and wire XDG / ZDOTDIR
injection. Optional OSC 633 acceptance for VS Code–style shells.
