# Fish loads this vendor file before the user's config.
if set -q TEAL_SHELL_XDG_DIR
    set -l --path data_dirs "$XDG_DATA_DIRS"
    if test "$data_dirs[1]" = "$TEAL_SHELL_XDG_DIR"
        set -e data_dirs[1]
        if set -q data_dirs[1]
            set -gx --unpath XDG_DATA_DIRS (string join : -- $data_dirs)
        else
            set -e XDG_DATA_DIRS
        end
    end
    set -e TEAL_SHELL_XDG_DIR
end

status is-interactive; or return
functions -q __teal_fish_setup; and return

function __teal_fish_cwd --on-variable PWD
    status is-command-substitution; and return
    printf '\e]7;file://localhost/%s\a' (string escape --style=url -- "$PWD")
end

function __teal_fish_prompt
    printf '\e]133;A\a'
    if not functions -q fish_vi_cursor_handle
        switch (string split , -- "$TEAL_SHELL_FEATURES")
            case cursor:blink
                printf '\e[5 q'
            case cursor:steady
                printf '\e[6 q'
        end
    end
end

function __teal_fish_setup --on-event fish_prompt
    functions -e __teal_fish_setup
    if contains sudo (string split , -- "$TEAL_SHELL_FEATURES"); and test -n "$TERMINFO"
        if not functions -q sudo; and type -qP sudo
            function sudo --wraps=sudo
                for arg in $argv
                    switch $arg
                        case -e --edit
                            command sudo $argv
                            return $status
                        case --
                            break
                        case '-*' '*=*'
                            continue
                        case '*'
                            break
                    end
                end
                command sudo --preserve-env=TERMINFO $argv
            end
        end
    end
    function __teal_fish_before_prompt --on-event fish_prompt
        __teal_fish_prompt
    end
    function __teal_fish_preexec --on-event fish_preexec
        printf '\e]133;C\a'
        if not functions -q fish_vi_cursor_handle
            if string match -q 'cursor:*' -- (string split , -- "$TEAL_SHELL_FEATURES")
                printf '\e[0 q'
            end
        end
    end
    function __teal_fish_postexec --on-event fish_postexec
        printf '\e]133;D;%s\a' $status
    end
    __teal_fish_cwd
    __teal_fish_prompt
end
