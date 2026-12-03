# Windows packaging

Run from Windows with PowerShell, the MSVC build tools, and the Rust targets
you want to package. Setup builds also require [Inno Setup](https://jrsoftware.org/isinfo.php)
6.3 or later (`ISCC.exe` on PATH, installed in a standard location, or passed
as `-Iscc`).

```powershell
rustup target add x86_64-pc-windows-msvc aarch64-pc-windows-msvc
pwsh scripts/build-windows-installer.ps1

# Build only the native x64 setup EXE
pwsh scripts/build-windows-installer.ps1 -Architecture x64 -Format Setup
```

By default the script builds x64 and ARM64 Setup EXEs and ZIPs in
`target/windows-packages`. It takes the version from Cargo and fetches the
[pinned Microsoft package](../../third_party/windows-terminal/README.md) into
a separate staging directory. The output of `cargo build --release` is still
the Teal executable; for development, use `scripts/fetch-conpty.ps1` as before.

## Windows Setup

- **Current user:** `%LOCALAPPDATA%\Programs\Teal`, no elevation required.
- **All users:** `%ProgramFiles%\Teal`, with elevation.
- **Custom bin:** choose the exact destination directory in either scope. Setup
  can add the folder to your user PATH if requested. For all-users installs,
  only the default Program Files location can be added to machine PATH.

Setup registers an uninstaller and creates a Start menu shortcut. OpenConsole
and `conpty.dll` are selected by default: the Windows inbox host can filter
Kitty graphics and newer terminal protocols. Select **Use the Windows inbox
console host** to omit them. You can rerun Setup in the same location to change
that choice. Close Teal before upgrading or changing the host.

```powershell
# Unattended per-user install to an existing bin, using the inbox host
.\teal-0.1.0-windows-x64-setup.exe /CURRENTUSER /VERYSILENT /NORESTART /DIR="C:\my-bin" /COMPONENTS=teal
```

Use `/ALLUSERS` for a machine install, `/COMPONENTS=teal,openconsole` to
explicitly select OpenConsole, and `/TASKS=path` to request PATH integration.
Start a new shell to pick up PATH changes. `TEAL_CONPTY=inbox` can also force
the inbox host at runtime without changing the installation.

## Scoop

Pass the release directory URL to produce Scoop manifests alongside the ZIPs:

```powershell
pwsh scripts/build-windows-installer.ps1 -Format Scoop `
    -ScoopBaseUrl 'https://example.org/teal/releases/0.1.0/' `
    -Homepage 'https://example.org/teal/'
```

Upload the ZIPs to that URL and distribute `teal.json` and `teal-inbox.json`
through a Scoop bucket, or install one of the generated manifests directly:

```powershell
scoop install .\target\windows-packages\teal.json
# Or, without OpenConsole:
scoop install .\target\windows-packages\teal-inbox.json
```

Install one variant at a time; both expose the `teal` shim. Scoop verifies the
ZIP hashes, selects the architecture, and manages upgrades and uninstallation
without running Windows Setup.
