# Nushell emits prompt markers, title, and cwd from its REPL. Only wrap sudo
# when requested and a custom terminfo location needs to survive elevation.
@complete external
export def --wrapped sudo [...args] {
  let options = ($args | take until {|arg|
    not (($arg | str starts-with "-") or ($arg | str contains "="))
  })
  if ("-e" in $options or "--edit" in $options) {
    ^sudo ...$args
  } else {
    ^sudo --preserve-env=TERMINFO ...$args
  }
}
