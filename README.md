# Teal

Teal is a terminal emulator that ports parts of Ghostty to Rust. Its Windows
frontend uses Direct3D 12 and supports tiled and floating panes, tabs, and Kitty
graphics.

## Build and run on Windows

```powershell
cargo build --release
.\target\release\teal.exe
```

To enable Kitty graphics passthrough, install the pinned Windows Terminal
ConPTY host next to `teal.exe`:

```powershell
pwsh scripts/fetch-conpty.ps1 -Profile release
$env:TEAL_CONPTY = 'openconsole'
.\target\release\teal.exe
```

See the [ConPTY documentation](third_party/windows-terminal/README.md) for
other architectures and packaging. To install Ghostty themes for the build,
run `pwsh scripts/install-ghostty-themes.ps1`.

## Migrating from Mina

Use `teal` in commands and change Mina-specific environment overrides from
`MINA_*` to `TEAL_*`. Shell profiles that check `TERM_PROGRAM` should look for
`teal`.

The default config path is `$XDG_CONFIG_HOME/teal/config`, or
`~/.config/teal/config` if `XDG_CONFIG_HOME` is unset. Teal still loads an
existing `mina/config` from the same config root when the Teal file is absent.
Use `TEAL_CONFIG` to specify a different file.
