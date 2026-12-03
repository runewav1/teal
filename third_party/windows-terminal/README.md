# Windows Terminal ConPTY host

Mina can run its pseudoconsole through the Windows Terminal ConPTY
implementation (`conpty.dll` + `OpenConsole.exe`) instead of the inbox
conhost. The Windows Terminal host forwards DCS/APC sequences that the inbox
host drops, which Kitty graphics and Sixel need.

The binaries are **not** committed. `scripts/fetch-conpty.ps1` downloads the
pinned NuGet package, verifies its SHA256, extracts the requested
architecture, and copies the two files next to a Mina build.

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
ARM64. Mina only uses the pair for the architecture it was built for.

## Fetch

```powershell
# Release x64, next to target/release/mina.exe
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
distribution that includes the two binaries. Close a running Mina before
re-fetching; the loaded DLL cannot be replaced.

Then run Mina with:

```powershell
$env:MINA_CONPTY = 'openconsole'
```

Without `MINA_CONPTY`, or when `conpty.dll` is missing next to `mina.exe`,
Mina uses the inbox ConPTY. The choice is fixed when the first PTY starts.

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

## Pipeline

```powershell
cargo build --release
pwsh scripts/fetch-conpty.ps1 -Profile release
```

For a packaged layout, point `-Destination` at the directory that will hold
`mina.exe`. A pinned fetch is deterministic and fails if the package hash does
not match.
