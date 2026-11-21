# Input

Keyboard, mouse, and paste handling ported from Ghostty's `src/input/`.

## Status

Ported:

- `key.rs` — `Action`, `Key`, `KeyEvent`, key metadata helpers
- `key_mods.rs` — modifiers, sides, remapping, parsing
- `keycodes.rs` — W3C/USB/native keycode tables and lookups
- `function_keys.rs` — legacy PC function-key sequences
- `key_encode.rs` — legacy and Kitty keyboard encoding
- `kitty.rs` — Kitty functional-key table
- `mouse.rs` — mouse buttons, actions, scroll modifiers
- `mouse_encode.rs` — X10/UTF-8/SGR/urxvt/SGR-pixels encoding
- `paste.rs` — bracketed paste and unsafe-byte sanitization
- `winit_bridge.rs` — winit key/mouse/scroll conversions and key encoding
- `scroll.rs` — host glue (not a Ghostty port): line accumulation and touchpad
  momentum ported from xterm.js `Gesture._inertia`
- `binding.rs` — keybinding triggers, parser, flags, action data, and set
- `command.rs` — command palette table and default commands

Not yet ported:

- `keyboard.zig` — keyboard layout detection (macOS-oriented)
- `KeymapDarwin.zig` / `KeymapNoop.zig` — platform keymaps

`binding.rs` is data-only: actions are not executed until an apprt/action layer
exists. Actions own their string payloads, and the binding set uses
`std::collections::HashMap`, so insertion order is not observable and duplicate
reverse-map entries may resolve differently than upstream's ordered map.

## Contracts

- `KeyEvent<'a>` borrows its UTF-8 text (`&'a str`). Callers own the event
  string for the duration of encoding.
- `Mods` uses public boolean fields. The `super` field is named `super_key`
  because `super` is a Rust keyword.
- Encoders append to `&mut Vec<u8>` and do not return write errors. This
  matches the existing `terminal::focus` port and keeps call sites simple.
- Modules are std-only. Do not add dependencies here.
- Do not reach into `terminal::Terminal` fields that are not already public;
  extend the terminal layer separately if needed.

## Testing

Committed tests must mirror upstream Ghostty tests. The ported modules include
their upstream test suites. Additional integration checks are run from a
temporary crate outside the repository so the default test suite stays aligned
with upstream.
