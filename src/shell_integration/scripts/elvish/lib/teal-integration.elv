# Import from rc.elv with `use teal-integration` when TERM_PROGRAM is teal.
use platform
use re
use str

if (has-env TEAL_SHELL_XDG_DIR) {
  var separator = ':'
  if $platform:is-windows { set separator = ';' }
  var prefix = $E:TEAL_SHELL_XDG_DIR$separator
  if (eq $E:XDG_DATA_DIRS $E:TEAL_SHELL_XDG_DIR) {
    unset-env XDG_DATA_DIRS
  } elif (str:has-prefix $E:XDG_DATA_DIRS $prefix) {
    set-env XDG_DATA_DIRS (str:trim-prefix $E:XDG_DATA_DIRS $prefix)
  }
  unset-env TEAL_SHELL_XDG_DIR
}

var cursor = ''
if (has-env TEAL_SHELL_FEATURES) {
  var features = [(str:split ',' $E:TEAL_SHELL_FEATURES)]
  if (has-value $features 'cursor:blink') { set cursor = '5' }
  if (has-value $features 'cursor:steady') { set cursor = '6' }
}

fn report-cwd {
  # A path with a control character can't be sent verbatim in an OSC.
  var safe = (re:replace '[\x00-\x1f\x7f-\x9f]' '' $pwd)
  if (eq $safe $pwd) {
    var encoded = (str:replace ' ' '%20' (str:replace '%' '%25' $pwd))
    if $platform:is-windows {
      set encoded = (str:replace '\' '/' $encoded)
      if (str:has-prefix $encoded '//') {
        printf "\e]7;file:%s\a" $encoded
      } else {
        printf "\e]7;file:///%s\a" $encoded
      }
    } else {
      printf "\e]7;file://localhost%s\a" $encoded
    }
  }
}

fn before-prompt {
  report-cwd
  printf "\e]133;A\a"
  if (not-eq $cursor '') { printf "\e[%s q" $cursor }
}

fn before-command {|_|
  printf "\e]133;C\a"
  if (not-eq $cursor '') { printf "\e[0 q" }
}

fn after-command {|cmd|
  var code = 0
  if (not-eq $cmd[error] $nil) {
    set code = 1
    if (and (has-key $cmd[error] reason) (has-key $cmd[error][reason] exit-status)) {
      set code = $cmd[error][reason][exit-status]
    }
  }
  printf "\e]133;D;%s\a" $code
}

set edit:before-readline = (conj $edit:before-readline $before-prompt~)
set edit:after-readline = (conj $edit:after-readline $before-command~)
set edit:after-command = (conj $edit:after-command $after-command~)
