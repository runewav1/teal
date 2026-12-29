# Building

## Windows

Prerequisites: a Rust MSVC toolchain and PowerShell 7.3+. Add the target you
want to cross-build:

```powershell
rustup target add x86_64-pc-windows-msvc aarch64-pc-windows-msvc
```

Build the native architecture and write `dist/teal-<version>-windows-<arch>.zip`:

```powershell
pwsh scripts/bundle-windows.ps1
```

Build and publish artifacts for both architectures (the ZIPs still have to be
uploaded to `-ScoopBaseUrl`):

```powershell
pwsh scripts/bundle-windows.ps1 -Architecture x64,arm64 `
    -ScoopBaseUrl 'https://github.com/runewav1/teal/releases/download/v0.1.0/' `
    -Homepage 'https://github.com/runewav1/teal'
```

Each ZIP has a flat root and contains:

```
teal.exe
OpenConsole.exe
conpty.dll
resources/
third_party/windows-terminal/LICENSE
third_party/windows-terminal/NOTICE.md
```

Because the ConPTY host and DLL live next to the executable, Teal always loads
them from its own directory. A plain `cargo build` without the pair falls back
to the Windows inbox conhost, so development builds need no extra setup.

By default the newest stable `Microsoft.Windows.Console.ConPTY` package is
fetched. Use `-Pinned` for the version in
[`third_party/windows-terminal/conpty.version`](third_party/windows-terminal/conpty.version),
or `-ConptyVersion <version>` for a specific build. The fetch script verifies
the Microsoft Authenticode signature for floating versions and the pinned
NuGet package hash for pinned versions.

`-NoBuild` reuses `target/<triple>/release/teal.exe`.

## Runtime layout (Windows)

```
~/.teal/config.toml                    configuration file
~/.teal/themes/                        user themes
~/.teal/cache/shell/<content-hash>/    extracted shell-integration scripts
<scoop app>/teal.exe                   executable plus ConPTY host
<scoop app>/OpenConsole.exe
<scoop app>/conpty.dll
<scoop app>/resources/docs/            bundled documentation (future)
```

The application creates `~/.teal` and `~/.teal/themes` on first launch. The
config file can be created with `teal +config edit`. User
data is intentionally outside Scoop's app directory: uninstalling, updating, or
even `scoop uninstall --purge` leaves the config, themes, and cache in
`~/.teal`.

Use `teal +config show --default` for TOML examples, `teal +config get font.size`
for an effective setting, and `teal +config validate` to check the file.
`TEAL_CONFIG` overrides the path. Includes are TOML, relative to the including
file; theme files retain their Ghostty syntax. The old `config` file is ignored.
CLI overrides use the same paths as the file, e.g. `teal --font.size=14`.
Use TOML arrays for font fallbacks, asymmetric padding and cursor trail pairs.

```toml
include = ["?local.toml"]

[font]
size = 12
family = ["Iosevka", "JetBrains Mono"]

[window.padding]
x = [4, 8]

[keys]
"alt+v" = { action = "pane.split", direction = "right" }
"alt+o" = "pane.float"
"ctrl+shift+p" = { action = "script.run", name = "command-palette" }
```

Shell-integration scripts are embedded in the executable and written lazily to
a content-addressed cache directory, for example
`~/.teal/cache/shell/4f2c9a1d0b7e6c33/`. The directory name is a compile-time
hash of the script bytes plus a cache-format version. An update that changes a
script selects a new directory, which is written exactly once; app startup
never scans or hashes the cache. Old hashes are pruned best-effort only when a
new one is written.

The executable lives under Scoop's normal versioned app directory. The old
`~/.teal/app` junction is gone; Teal does not depend on its own location for
config, themes, or cache.

## Scoop

The generated `dist/teal.json` is a complete, script-free manifest. To publish:

1. Upload the ZIPs to the directory used for `-ScoopBaseUrl` (for example a
   GitHub release).
2. Copy `dist/teal.json` into a bucket repository under `bucket/teal.json`
   (for example `runewav1/scoop-bucket`), then commit and push.
3. Users install with:

   ```powershell
   scoop bucket add runewav1 https://github.com/runewav1/scoop-bucket
   scoop install teal
   ```

Scoop verifies the ZIP hash, extracts into its own versioned app directory,
creates the `teal` shim in `~/scoop/shims` (on `PATH`), and writes the Start
menu shortcut. There are no pre/post install or uninstall scripts and no
`persist` paths; all mutable user data is app-owned under `~/.teal`.

When the homepage is a GitHub repository, the manifest also gets `checkver`
(GitHub) and an `autoupdate` block for the `teal-$version-windows-<arch>.zip`
asset names. The generated manifest still contains a hash for the current
release; Scoop's updater recomputes hashes when it parks a new version. If the
artifacts are not hosted on GitHub releases, `checkver`/`autoupdate` are
omitted and the manifest has to be updated by the publish script.

This shape is intended to be acceptable for `ScoopInstaller/Extras`: GUI app,
standard install, no `persist` requirement, and no hook scripts. Submit an
issue first, then a PR once the release is considered stable.

To update, `scoop update teal` installs the next manifest version and re-points
the current version. There is one Windows constraint: a running `teal.exe`
cannot be replaced. Scoop refuses updates while Teal is running, and a
`scoop update teal` typed inside Teal itself will fail for the same reason.
Run `teal +quit --no-persist` and update from another shell. Closing the window
or choosing **Quit** leaves the resident process running and does not release
the executable for replacement.

## Resident sessions

**Quit** and closing the window release the window and renderer. The same Teal
process keeps its workspace, shells, and terminal state. Run `teal` without
arguments to reopen the resident workspace. An explicit `-e` command or CLI
config override still starts its own instance.

Use `teal +quit --no-persist` for a full exit, which ends the local sessions.
Inside a Teal pane this targets its owning process; from another terminal it
targets the resident instance. Use `--pid=PID` to select a different instance.
