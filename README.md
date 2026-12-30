<p align="center">
  <img src="assets/demo.png" alt="Teal terminal screenshot" width="100%" />
</p>

# Teal

A fast, cross-platform, feature-rich, GPU accelerated terminal.

## Getting Started

> As of 12-20-26, no built binaries have been released;
> MacOS is also unsupported for the time being (I don't have a Mac).

Teal is designed to be pretty configurable and customizable.
It has little to no graphical user interface components (yet),
*on purpose* (see [Action Terminals](#action-terminals) in features), but is fast, resource efficient,
and malleable. 

### Configuration 

Teal's configuration and resource directory is the same on all platforms,
*except* Windows. On Linux (and eventually, when I get to it, MacOS), 
Teal's configuration and resource directory is `~/.config/teal/`. 

On Windows, this directory is `~/.teal/` instead.

Other than that, the structure and organization of the subdirectories within
that directory across all platforms are (and likely will be) the same.

The main config file is in TOML (config.toml) and uses a rather
intuitive approach. Profiles use a simple key-value structure.

Themes are [Ghostty](https://github.com/ghostty-org/ghostty) compatible, which means you can install any Ghostty
theme and use it directly. We don't currently extend the ability of
Teal's theme manifests, or guarantee complete compatibility coverage
with Ghostty's themes.

Complete documentation of Teal's configuration options and their effects
is coming soon (I promise).

## Supported Features

> As of 12-20-26; Teal is an actively maintained/developed and fast-moving
> project, and this README document may not be up to date with newer
> features and or feature completion.

### Basic Features

Teal has many basic features that most terminals do, with a good few missing
(they can be implemented, but much of it is simply not wired to the renderers yet);

Tabs, splits, and floating terminals (as well as setting floating terminals
to follow, which allows you to keep a terminal on screen when switching tabs). 

Size management for terminal sizes, selection, scroll-back, font controls, 
appearance controls, and other common configuration options.

### Additional Features

Additional features (for me) is defined as features that not all terminals support, and 
features that are not really "required" (as in, a terminal is still easily considered a complete
terminal emulator and a *use-able* terminal emulator even if it does not support these
features). 

[Kitty](https://github.com/kovidgoyal/kitty) Image Protocol is supported, and functions reasonably correct (has not been stress
tested in various use cases interactively). 

Kitty Keyboard Protocol is also supported, as is OSC 66 Text Sizing (variable size text inline). 

A native cursor trail (which will be extended to support custom trail shaders in the future),
which can also render the trail when moving focus across terminals. 

Persistent remote shell sessions natively integrated within the terminal surface is
currently up and running (see [+ssh](#ssh), which will explain the architecture and behavior), 
which means you no longer need a multiplexer on remotes to double parse PTY 
output (you might know this sort of thing from [Rex](https://superlogical.com/rex), by Superlogical). It is, however,
constantly changing and updating. 

Background opacity/appearance controls and focus-based dimming/opacity variability.

Profiles that define a name and environment of a shell or program for specific terminal
types. You can, for example, set up a profile for the Python REPL for quick invocation.

Shell integration for the following shell programs (much of which is sourced from Ghostty
and/or modified/re-implemented):
- [elvish](https://github.com/elves/elvish)
- [fish](https://github.com/fish-shell/fish-shell)
- [zsh](https://github.com/zsh-users/zsh)
- [bash](https://github.com/bminor/bash)
- [Powershell](https://github.com/PowerShell/PowerShell)

Using this shell integration, we also get working directory inheritance (configurable)
for terminal splits, and the future, we can even show notifications, status, etc.

#### Action Terminals

One of the more unique features of Teal are action terminals (which can also be known
as or addressed as pop-ups, if you come from `tmux`, which is similar). 

Action terminals can run any shell script (which means it can pretty much run anything
else through that script), and can be used to design custom key-binds for any sort of action.

A couple of such use cases, as I tend to use (since I have avoided implementing additionally
GUI components) is creating a command palette by piping the Teal CLI's actions list
into [`fzf`](https://github.com/junegunn/fzf), then passing the selection to be executed by Teal, based on environment
variables that are dynamically set by the current state of the application (for example, what
terminal is currently focused). You can execute commands, then, like splitting a pane, closing
it, and additionally, opening other actions from there. 

I also have a theme picker using a similar approach using `fzf`, which reads and lists all the
installed themes and overwrites the theme line in my config.

You can, however, do a lot more. You can also paste the output to the current terminal,
which means you can use it as a popup in place of something like `nvim $(fzf)` to do 
the same thing (I don't, because I already have a pretty good function for this in my shell 
directly). 

Or, render an image using [`chafa`](https://github.com/hpjansson/chafa), presenting your [`fastfetch`](https://github.com/fastfetch-cli/fastfetch), run a specific command 
(in the working directory of the terminal of origin), and more.

### +ssh

`teal +ssh` is a sort of complex mechanism you can use in place of regular [OpenSSH](https://github.com/openssh/openssh-portable).
Of course, as a terminal emulator Teal works perfectly fine when you use whatever else, so 
no worries there if you want to stick with what you have.

Teal's ssh utility, given that both the host and the client device have Teal installed, provides
persistent PTYs that can be detached from and reconnected to, *without* the need
for an intermediate multiplexer like [tmux](https://github.com/tmux/tmux) or [zellij](https://github.com/zellij-org/zellij). 

Teal implements it's own ssh client and server embedded within the same binary. It does
so using [russh](https://github.com/Eugeny/russh). Teal will try using QUIC (via [quinn](https://github.com/quinn-rs/quinn)) as the transport protocol if possible,
but will fallback to using TCP (wrapping system SSH if available) when it's not. 

The PTY will send bytes directly to the client of that connection. The terminal parses and
renders as usual, so practically speaking, it's just like the regular old ssh you know. The 
difference is in that you can *detach* from this session by either closing the terminal
or using a key-bind. When you do so, the connection is closed, but the service on the host
still holds the PTYs, so you're able to simply drop back in.

Now, a common concern (and valid, might I add) is that if the PTY has output *after*
the client detaches, you have to flood the bytes back into the client unchanged,
which is... not very performant, and quite fragile. In order to keep future attachments
fast, Teal's service runs a headless terminal core (mirroring the client's own VT parser
and state machine) that consumes a duplicate byte stream at all times. 

When a client needs to connect again, the service provides a snapshot of the
viewport that the client needs to render so you drop in exactly where the PTY is
and without delay of additional parsing. 

Now of course, this would mean we lose the intermediate scroll-back, right? Absolutely
not. Teal will lazily fill the scroll-back history in increments, which prevents
responsiveness regressions after fresh reconnections, and gives you the history
you might want to see pretty quickly. 

We also support tmp scaffolding of drag/drops on remotes, which allows
you to drag a file onto a remote terminal and work with that file
using it's path remotely (transfers the file automatically and
pastes the path). I won't get into the details there.

#### TPM and mTLS

You can also use the `device` authentication path for +ssh, which has some important
differences; for example, it uses mTLS with hardware backing using TPM, rather than
using `russh` for ssh based authentication. The behavior is almost exactly the same
in practical use, with the main benefit being that we can use this secure approach to
define persistent enrollment.

On the first connection attempt using device authentication, you will be prompted for the
user password from the host service (using the `authistic` crate); upon valid input, you gain 
access to *that* shell, but also continued trust for future connection attempts, even after
your device shuts down and returns.

The service side can revoke that permission. If, for example, you've provided access to
a specific device from the service side, and don't want it to be able to access it anymore,
you (of course) have to change your user password, and have to revoke access to the device
using the command line interface.

This should be enough information to understand that, with the current architecture, you
should be using this path for a service you control and a device you control. It's
meant for seamless entry, and you cannot provide password-less entry using keys
*yet*. 

You can *sort of* emulate similar behavior by changing your user password after
allowing that device to use your current (by which they have persisted access, but
do not have your user password); but of course, that means you have to change your
user password (and perhaps constantly). 

## Development

Development is rather straightforward. To build the application:

```shell
cargo build --release
```

There are thousands of tests, and a few benchmarks. You can run them targeted of course, but for the most part we tend to run all tests to ensure one thing that might effect something else doesn't cause
a domino effect (and in the case that it does, where it shouldn't, we should fix it):

```shell
cargo test
```

Debug logging is off by default and controlled through `TEAL_DEBUG`:

```shell
TEAL_DEBUG=1                 # app, api, action, config, control, renderer
TEAL_DEBUG=api,config        # only the listed topics
TEAL_DEBUG=1,scroll,input    # normal topics plus noisy ones
TEAL_DEBUG=stats,gpu         # render statistics and GPU details
```

The normal topics are `app`, `api`, `action`, `config`, `control`, and `renderer`. `input`, `scroll`, `scrollback`, `stats`, and `gpu` are opt-in since they can get noisy, so a bare `1`, `true`, or `all` leaves them out. Separate topics with commas or spaces; unset the variable or use `0`/`false`/`off` to disable debug output. Warnings and errors always print, and debug lines look like `teal: debug[api]: ...`.

GPU validation is separate:

```shell
TEAL_DX12_DEBUG=1 # Windows
TEAL_VULKAN_VALIDATION=1 # Linux
```

There are also performance/behavior overrides:

```shell
TEAL_SIMD=0 # All platforms; forces scalar scanning for perf comparisons
TEAL_RENDER_CACHE=0 # All platforms; disables pane geometry caching (forces rebuilds)
TEAL_IME=0 # All platforms; disables input method handling
TEAL_WIDE_ZOOM=1 # All platforms; expands font zoom from 6-32 to 2-128
TEAL_FRAME_DUMP=<path> # Linux; Saves the first frame containing glyphs as PPM
TEAL_LINUX_FORCE_COMPOSITE=1 # Linux; forces isolated-layer compositing for every pane
```

There are also various config overrides for specific keys (cursor trail and associated configurable options, backdrop, opacity, tint, theme, etc.). 

You can also override the configuration path, runtime directory (Unix), and the installed resources directory:

``` shell
TEAL_CONFIG # override the configuration file path
TEAL_RESOURCES_DIR # override the installed resources directory
TEAL_RUNTIME_DIR # Override the Unix runtime directory used for local sockets.
```


### OpenConsole

As you might know, on Windows the inbox host for PTYs is sort of slow; in order to perform well (and even receive throughput to parse quickly), Teal needs [OpenConsole.exe and ConPTY.dll](https://github.com/microsoft/terminal) beside it. The [Scoop](https://github.com/ScoopInstaller/Scoop) installation method (not published yet) would handle this, but if you're developing locally there's a nice script to drop in the necessary binaries in the release profile build directory:

```shell
# from the repository root
./scripts/fetch-conpty.ps1
```

The vendored [portable-pty](https://github.com/wezterm/wezterm/tree/main/pty) crate is compatible *with and without* those binaries, so if you launch the application without those binaries you might not find anything wrong unless your use case is particularly
stressful. It's suggested to use them, though. 

## Why (and Philosophy)

I wouldn't say there is anything particularly wrong, bad, or slow about any of the mature terminals that exist and are available today. Kitty is great, Ghostty is great, [Alacritty](https://github.com/alacritty/alacritty) is very fast (I dare not speak further), and [WezTerm](https://github.com/wezterm/wezterm) is a very good example of a capable, extensible, malleable cross-platform terminal.

But they weren't for me, and (no offense), their teams have their own vision and prioritize different
features over others.

Teal began as a 1:1 semantic and logical port of Ghostty to Rust. When you see the repository structure,
you will see that it has very familiar file names and implementation patterns, because, well, that's what it is. Agent-driven, nonetheless, so it likely has much room to improve.

Since then a lot of work has been put in, and a lot of design decisions, structural changes, refinements, improvements, so on and so forth. But at the core is the idea of minimalism, that the terminal
can and should be self-sufficient. A GUI is not necessary in order to provide additional features. 

I really do like Rex's idea of removing multiplexers in favor of directly rendered persistent sessions, and
perhaps that was my motivation to implement the same here. 

You'll also notice that Teal has no separate binaries for things like a client or server. That's because it's designed to function as both, regardless. My belief is if you can get everything in within a reasonable size,
there's no point designing additional repositories or build paths for various clients/servers, and both can be one. Plus, that means you won't have to go out of your way to install either one when it's missing (it can't be missing).

This takes a different direction from Rex, which I assume is more-so for enterprise use-cases; it's illogical to install both the GUI
and the service on a cloud instance without a desktop environment, if your only goal is to access shells using the service side
exclusively. 

If I were to modify the approach, the *single* binary approach would still need to exist, and server implementations would
have to be separately maintained; it would keep the philosophy but also provide the ability to only install the server
component where needed.

## What's Next?

To be honest, I'm not entirely sure. It's interesting to see new ideas and new protocols come out, and I will
try to support them all (if they make sense and gain any traction). There's a lot to finish up in terms of more common things, like Sixel, or getting Kitty's protocols finished up (drag and drop especially, which sort of works right now).. 

But I intend to continue to polish, improve, and strengthen Teal, such that it is deserving to be a daily
driver for most, if not all people.
