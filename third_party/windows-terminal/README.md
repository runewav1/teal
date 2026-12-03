# Windows Terminal ConPTY host

Teal can run its pseudoconsole through the Windows Terminal ConPTY
implementation (`conpty.dll` + `OpenConsole.exe`) instead of the inbox
conhost. The Windows Terminal host forwards DCS/APC sequences that the inbox
host drops, which Kitty graphics and Sixel need.

The binaries are **not** committed. `scripts/fetch-conpty.ps1` downloads the
pinned NuGet package, verifies its SHA256, extracts the requested
architecture, and copies the two files next to a Teal build.

## Pin

- Package: `Microsoft.Windows.Console.ConPTY`
- Version: [`conpty.version`](conpty.version)
- Package SHA256: [`conpty.sha256`](conpty.sha256)
- Publisher: Microsoft; built by the Windows Terminal release pipeline
- Source: <https://github.com/microsoft/terminal>
- Package: <https://www.nuget.org/packages/Microsoft.Windows.Console.ConPTY>
- License: MIT, see [`LICENSE`](LICENSE)
- Third-party notices: [`NOTICE.md`](NOTICE.md)

The package contains `conpty.dll` and `OpenConsole.exe` for x86, x64, and
ARM64. Teal only uses the pair for the architecture it was built for.

## Fetch

```powershell
# Release x64, next to target/release/teal.exe
pwsh scripts/fetch-conpty.ps1

# Debug build, or a distribution directory
pwsh scripts/fetch-conpty.ps1 -Profile debug
pwsh scripts/fetch-conpty.ps1 -Destination dist

# Windows on ARM
pwsh scripts/fetch-conpty.ps1 -Architecture arm64

# Cross-compiled output (target/<triple>/<profile>)
pwsh scripts/fetch-conpty.ps1 -Architecture arm64 -Destination target/aarch64-pc-windows-msvc/release
```

The script also copies `LICENSE` and `NOTICE.md` to
`<Destination>/third_party/windows-terminal/`. Ship that directory with any
distribution that includes the two binaries. Close Teal before
re-fetching; the loaded DLL cannot be replaced.

Then run Teal with:

```powershell
$env:TEAL_CONPTY = 'openconsole'
```

Installed Teal automatically uses the bundled pair in `teal-conpty\` next to
`teal.exe`. A manually fetched pair next to `teal.exe` still requires
`TEAL_CONPTY=openconsole`. Set `TEAL_CONPTY=inbox` to override either layout.
If the pair is incomplete or its DLL cannot be loaded, Teal uses the inbox
ConPTY. The choice is fixed when the first PTY starts.

## Update

```powershell
pwsh scripts/fetch-conpty.ps1 -Check      # pinned vs latest stable
pwsh scripts/fetch-conpty.ps1 -Update     # bump version + SHA256, then fetch
pwsh scripts/fetch-conpty.ps1 -Update -Version 1.25.261109001
pwsh scripts/fetch-conpty.ps1 -Update -IncludePreview
```

`-Update` rewrites `conpty.version` and `conpty.sha256` only after the new
package downloads successfully. Review the diff, refresh `LICENSE` and
`NOTICE.md` from the matching Windows Terminal source when they change, then
re-run the Windows smoke and performance checks.

## Packaging

Use [`scripts/build-windows-installer.ps1`](../../scripts/build-windows-installer.ps1)
to stage the pinned package for Windows Setup and Scoop. See the
[Windows packaging guide](../../installer/windows/BUILDING.md) for commands
and install modes. Ordinary Cargo builds do not download or install ConPTY.
