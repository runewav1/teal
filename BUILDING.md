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
~/.teal/config                         configuration file
~/.teal/themes/                        user themes
~/.teal/app/                           teal.exe, OpenConsole.exe, conpty.dll
~/.teal/app/resources/cache/           shell-integration scripts (persisted)
~/.teal/app/resources/docs/            bundled documentation (future)
```

`~/.teal/app` is the app directory. With Scoop it is a junction to the current
Scoop version, so `~/.teal/app/teal.exe` follows updates. `resources/cache` is
a Scoop persisted path, so caches survive version upgrades.

## Scoop

The generated `dist/teal.json` is a complete manifest. To publish:

1. Upload the ZIPs to the directory used for `-ScoopBaseUrl` (for example a
   GitHub release).
2. Copy `dist/teal.json` into a bucket repository (for example
   `runewav1/scoop-bucket`) under `bucket/teal.json`, then commit and push.
3. Users install once with:

   ```powershell
   scoop bucket add runewav1 https://github.com/runewav1/scoop-bucket
   scoop install teal
   ```

Scoop verifies the ZIP hash, extracts into its own versioned app directory,
creates the `teal` shim in `~/scoop/shims` (on `PATH`), writes the Start menu
shortcut, and runs the manifest hooks that expose the tree at `~/.teal/app`.

To update, `scoop update teal` installs the next manifest version and
re-points the current version. There is one Windows constraint: a running
`teal.exe` cannot be replaced. Scoop refuses updates while Teal is running, and
a `scoop update teal` typed inside Teal itself will fail for the same reason.
Updating from inside the terminal therefore needs a small detached updater
that waits for Teal to exit, runs `scoop update teal`, and optionally relaunches
Teal. Until that exists, close Teal and update from another shell.

Future manifests can add Scoop `checkver` and `autoupdate` entries once the
release asset naming and bucket repository are final.
