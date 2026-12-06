# Teal

A fast, cross-platform, feature-rich, GPU accelerated terminal in pure Rust.

## Why?
Originally, Teal was a quick, agent-driven port of Ghostty to Rust. For much of the
terminal core, it still is. However, for sake of optimizing the Rust implementation
and having day-one support of the Windows platform as well as the others,
Teal is now more than just a Ghostty port. 

Teal aims to introduce a greater feature set, compatibility and behavioral parity with
the most mature and battle tested terminals on the market. It's predecessor, Partty,
utilized the WebView2 rendering target (was a Tauri application), and supported only
Windows.

There are some other reasons for rewriting in Rust (trying to minimize memory bugs via
the compiler's checks), but the main benefit is language maturity (Zig is still sub-1.0),
community support, and language *tooling*. 

## Compatibility

The first thing you'll be happy to hear is that teal can read and load all of Ghostty's
themes; so any custom ones you may have, or the hundreds you can easily find, can work
seamlessly here.

As this is a work in progress, there are many basic or non-basic features not implemented
yet, but an example of one often important feature is Kitty Image Protocol support.

## Features
One of the features I thought I would miss from Partty was floating terminals.
So of course, the floating terminal had to be reimplemented. 

You can pop it in or out (which means existing terminals can be set to float, or popped
back in); you can resize them arbitrarily, the same being possible for tiled terminals.

Tabs, with a numerical index for quick, intuitive switching. 

Native cursor trail (we'll expand this to support custom shaders...) with configurable
options.

Window management bindings, binding configuration. 

## Building

Windows release bundles (teal.exe, OpenConsole.exe, conpty.dll, and a Scoop
manifest) are produced with:

```powershell
pwsh scripts/bundle-windows.ps1
```

See [BUILDING.md](BUILDING.md) for prerequisites, artifact layout, and the
Scoop install/update flow.

## Roadmap?

A *whole* lot. Keep watching.
