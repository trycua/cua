# shellcheck shell=bash
# Source this in a step that sets GH_TOKEN: git then uses that token, and only
# that token, for this server until the step ends.
#
# actions/checkout stores the job's GITHUB_TOKEN in a file .git/config includes,
# as an Authorization header, and git sends that header even when the URL carries
# another token. A push then arrives as github-actions[bot] and is refused, or
# is accepted and starts no CI. The empty value below drops the stored header.
#
# The token travels in the environment. In a URL or a -c option every process
# on the machine could read it from the command line.
: "${GH_TOKEN:?set GH_TOKEN to the token git should use}"

_git_auth_key="http.${GITHUB_SERVER_URL:-https://github.com}/.extraheader"
_git_auth_basic="$(printf 'x-access-token:%s' "$GH_TOKEN" | base64 | tr -d '\r\n')"
echo "::add-mask::$_git_auth_basic"

export GIT_CONFIG_COUNT=2
export GIT_CONFIG_KEY_0="$_git_auth_key" GIT_CONFIG_VALUE_0=""
export GIT_CONFIG_KEY_1="$_git_auth_key" GIT_CONFIG_VALUE_1="AUTHORIZATION: basic $_git_auth_basic"
export GIT_TERMINAL_PROMPT=0
unset _git_auth_key _git_auth_basic
