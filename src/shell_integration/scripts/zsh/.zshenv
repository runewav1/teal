# Temporarily selected by Teal so the real startup files can run as usual.
if [[ -v TEAL_ZSH_ORIGINAL_ZDOTDIR ]]; then
    builtin export ZDOTDIR="$TEAL_ZSH_ORIGINAL_ZDOTDIR"
    builtin unset TEAL_ZSH_ORIGINAL_ZDOTDIR
else
    builtin unset ZDOTDIR
fi

() {
    local integration="${${(%):-%x}:A:h}/teal.zsh"
    local user_env="${ZDOTDIR-$HOME}/.zshenv"
    {
        if [[ -r "$user_env" && ! -d "$user_env" ]]; then
            'builtin' 'source' "$user_env"
        fi
    } always {
        if [[ -o interactive ]]; then
            'builtin' 'source' "$integration"
        fi
    }
}
