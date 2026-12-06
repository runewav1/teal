# Use zsh's prompt and ZLE hooks. Keep the user's prompt text and widgets.
[[ -o interactive ]] || return

_teal_zsh_precmd() {
    local status_code=$?
    if (( ${_teal_zsh_command_running:-0} )); then
        builtin printf '\e]133;D;%s\a' "$status_code"
        _teal_zsh_command_running=0
    fi
    local safe_pwd=${PWD//[[:cntrl:]]/}
    if [[ "$safe_pwd" == "$PWD" ]]; then
        local encoded_pwd=${PWD//\%/%25}
        builtin printf '\e]7;file://localhost%s\a' "${encoded_pwd// /%20}"
        if [[ ",$TEAL_SHELL_FEATURES," == *,title,* ]]; then
            builtin printf '\e]2;%s\a' "$safe_pwd"
        fi
    fi
    builtin printf '\e]133;A\a'
}

_teal_zsh_line_init() {
    builtin printf '\e]133;B\a'
    case ",$TEAL_SHELL_FEATURES," in
        (*,cursor:blink,*) builtin printf '\e[5 q' ;;
        (*,cursor:steady,*) builtin printf '\e[6 q' ;;
    esac
}

_teal_zsh_preexec() {
    _teal_zsh_command_running=1
    if [[ ",$TEAL_SHELL_FEATURES," == *,title,* ]]; then
        builtin printf '\e]2;%s\a' "${1//[[:cntrl:]]/}"
    fi
    if [[ ",$TEAL_SHELL_FEATURES," == *,cursor:*,* ]]; then
        builtin printf '\e[0 q'
    fi
    builtin printf '\e]133;C\a'
}

_teal_zsh_setup() {
    builtin autoload -Uz add-zsh-hook add-zle-hook-widget
    add-zsh-hook -d precmd _teal_zsh_setup
    add-zsh-hook precmd _teal_zsh_precmd
    add-zsh-hook preexec _teal_zsh_preexec
    add-zle-hook-widget line-init _teal_zsh_line_init
    if [[ ",$TEAL_SHELL_FEATURES," == *,sudo,* && -n "$TERMINFO" ]] &&
        (( $+commands[sudo] && ! $+aliases[sudo] && ! $+functions[sudo] )); then
        function sudo {
            local arg
            for arg in "$@"; do
                case "$arg" in
                    (-e|--edit) command sudo "$@"; return ;;
                    (--) break ;;
                    (-*|*=*) ;;
                    (*) break ;;
                esac
            done
            command sudo --preserve-env=TERMINFO "$@"
        }
    fi
    _teal_zsh_precmd
}

# Register after .zshrc and .zlogin have had a chance to install their hooks.
builtin autoload -Uz add-zsh-hook
add-zsh-hook precmd _teal_zsh_setup
