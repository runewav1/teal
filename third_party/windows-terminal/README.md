# Windows Terminal ConPTY host

Teal can run its pseudoconsole through the Windows Terminal ConPTY
implementation (`conpty.dll` + `OpenConsole.exe`) instead of the inbox
conhost. The Windows Terminal host forwards DCS/APC sequences that the inbox
host drops, which Kitty graphics and Sixel need.

The binaries are **not** committed. `scripts/fetch-conpty.ps1` downloads the
NuGet package, verifies it, extracts the requested architecture, and copies the
two files next to a Teal build. Release bundles always include the pair; dev
builds fetch it next to `target/<profile>/teal.exe`.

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
# Newest stable version next to target/release/teal.exe
pwsh scripts/fetch-conpty.ps1 -Latest

# Pinned version
pwsh scripts/fetch-conpty.ps1

# Debug build, or a distribution directory
pwsh scripts/fetch-conpty.ps1 -Profile debug
pwsh scripts/fetch-conpty.ps1 -Destination dist

# Windows on ARM
pwsh scripts/fetch-conpty.ps1 -Architecture arm64 -Latest

# Cross-compiled output (target/<triple>/<profile>)
pwsh scripts/fetch-conpty.ps1 -Architecture arm64 -Destination target/aarch64-pc-windows-msvc/release
```

The script also copies `LICENSE` and `NOTICE.md` to
`<Destination>/third_party/windows-terminal/`. Ship that directory with any
distribution that includes the two binaries. Close Teal before re-fetching; the
loaded DLL cannot be replaced.

Teal loads the host from the directory containing `teal.exe`; there is no
environment override. If the pair is incomplete or its DLL cannot be loaded,
Teal uses the inbox ConPTY. The choice is fixed when the first PTY starts.

## Update

```powershell
pwsh scripts/fetch-conpty.ps1 -Check      # pinned vs latest stable
pwsh scripts/fetch-conpty.ps1 -Update     # bump version + SHA256, then fetch
pwsh scripts/fetch-conpty.ps1 -Update -Version 1.25.261109001
pwsh scripts/fetch-conpty.ps1 -Update -IncludePreview
```

`-Update` rewrites `conpty.version` and `conpty.sha256` only after the new
package downloads successfully. `-Latest` fetches the newest stable version
without changing the pin; the Microsoft Authenticode signature is checked
instead of a pinned package hash. Review the diff, refresh `LICENSE` and
`NOTICE.md` from the matching Windows Terminal source when they change, then
re-run the Windows smoke and performance checks.

## Packaging

[`scripts/bundle-windows.ps1`](../../scripts/bundle-windows.ps1) builds Teal,
fetches the host, and writes the flat Windows ZIP. See the
[build guide](../../BUILDING.md) for the artifact layout and Scoop flow.
