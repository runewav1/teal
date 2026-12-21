# Teal

A fast, cross-platform, feature-rich, GPU accelerated terminal.

## Getting Started

> As of 12-20-26, no built binaries have been released;
> MacOS is also unsupported for the time being (I don't have a Mac).

Teal is designed to be pretty configurable and customizable.
It has little to no graphical user interface components (yet),
*on purpose* (see [[#Action Terminals]] in features), but is fast, resource efficient,
and malleable. 

You will find that the config is similar to Ghostty's config, in that it uses a
flat key-value structure. As such, you will also be pleased to know that Teal
natively supports loading Ghostty's themes (which means there are hundreds
of themes you can install and use immediately, rather than having to wait
for Teal to establish a community). 

### Configuration 

Teal's configuration and resource directory is the same on all platforms,
*except* Windows. On Linux (and eventually, when I get to it, MacOS), 
Teal's configuration and resource directory is `~/.config/teal/`. 

On Windows, this directory is `~/.teal/` instead.

Other than that, the structure and organization of the directories across
all platforms are (and likely will be) the same. 

Complete documentation of Teal's configuration options and their effects
is coming soon (I promise). 

## Supported Features

> As of 12-20-26; Teal is an actively maintained/developed and fast-moving
> project, and this README document may not be up to date with newer
> features and or feature completion.
### Basic Features

Teal has many basic features that most terminals do, with a good few missing
(they can be implemented, but much of it is simply not wired to the renderers yet);

Tabs, splits, and floating terminals (floating terminals are not basic, of course) 
-- in the future, we will also support *follow* terminals like Partty does 
(floating terminals set to follow will remain visible across tab changes so you 
can keep an eye on logs or any other content while moving around). 

Size management for terminal sizes, selection, scroll-back, font controls, 
appearance controls, and other common configuration options.

### Additional Features

Additional features (for me) is defined as features that not all terminals support, and 
features that are not really "required" (as in, a terminal is still easily considered a complete
terminal emulator and a *use-able* terminal emulator even if it does not support these
features). 

Kitty Image Protocol is supported, and functions reasonably correct (has not been stress
tested in various use cases interactively). 

Kitty Keyboard Protocol is also supported, as is OSC 66 Text Sizing (variable size text inline). 

A native cursor trail (which will be extended to support custom trail shaders in the future),
which can also render the trail when moving focus across terminals. 

Persistent remote shell sessions natively integrated within the terminal surface is
currently up and running (see [[#+ssh]], which will explain the architecture and behavior), 
which means you no longer need a multiplexer on remotes to double parse PTY 
output (you might know this sort of thing from Rex, by Superlogical). It is, however,
constantly changing and updating. 

Background opacity/appearance controls and focus-based dimming/opacity variability.

Profiles that define a name and environment of a shell or program for specific terminal
types. You can, for example, set up a profile for the Python REPL for quick invocation.

Shell integration for the following shell programs (much of which is sourced from Ghostty
and/or modified/re-implemented):
- elvish
- fish
- zsh
- bash
- Powershell

#### Action Terminals

One of the more unique features of Teal are action terminals (which can also be known
as or addressed as pop-ups, if you come from `tmux`, which is similar). 

Action terminals can run any shell script (which means it can pretty much run anything
else through that script), and can be used to design custom keybinds for any sort of action.

A couple of such use cases, as I tend to use (since I have avoided implementing additionally
GUI components) is creating a command palette by piping the Teal CLI's actions list
into `fzf`, then passing the selection to be executed by Teal, based on environment
variables that are dynamically set by the current state of the application (for example, what
terminal is currently focused). You can execute commands, then, like splitting a pane, closing
it, and additionally, opening other actions from there. 

I also have a theme picker using a similar approach using `fzf`, which reads and lists all the
installed themes and overwrites the theme line in my config.

You can, however, do a lot more. You can also paste the output to the current terminal,
which means you can use it as a popup in place of something like `nvim $(fzf)` to do 
the same thing (I don't, because I already have a pretty good function for this in my shell 
directly). 

Or, render an image using `chafa`, presenting your `fastfetch`, run a specific command 
(in the working directory of the terminal of origin), and more.

### +ssh

`teal +ssh` is a sort of complex mechanism you can use in place of regular OpenSSH.
Of course, as a terminal emulator Teal works perfectly fine when you use OpenSSH, so 
no worries there. 

Teal's ssh utility, given that both the host and the client device have Teal installed, provides
persistent PTYs that can be detached from and reconnected to, *without* the need
for an intermediate multiplexer like tmuxCa n or [zellij](https://github.com/zellij-org/zellij). 

Teal implements it's own ssh client and server embedded within the same binary. It does
so using [[










