# Shared helpers for the secret generators. Sourced, not executed.
#
# site/secrets-tool.nix gives the site's secrets, and the rules agenix finds their recipients in,
# both from the declarations. The files are those of the repository this is run in.

: "${SITE_SECRETS:?run this as nix run .#secrets, or secrets/make.sh}"
: "${tool_name:=secrets}"

readonly secrets_pid=$$

readonly colour_present=$'\e[32m'
readonly colour_absent=$'\e[31m'
readonly colour_partial=$'\e[33m'
readonly colour_muted=$'\e[2m'
readonly colour_off=$'\e[0m'
readonly mark_present="${colour_present}✓${colour_off}"
readonly mark_absent="${colour_absent}✗${colour_off}"
readonly mark_partial="${colour_partial}~${colour_off}"
readonly mark_wrote=$'\e[35m→\e[0m'

function die() {
    echo "$tool_name: $*" >&2
    exit 1
}

secrets_dir="$(git rev-parse --show-toplevel)/secrets" || die "not in a site's repository; run this from inside it"
readonly secrets_dir
readonly keys_dir="$secrets_dir/keys"
readonly recipients_file="$secrets_dir/recipients.nix"
cmp -s "$recipients_file" "$SITE_RECIPIENTS" ||
    die "$recipients_file is not the one of the site this was built for; run it from inside that site's repository"

# Every declared secret's path matching a pattern, which may be none.
function declared_secrets() {
    jq -r 'keys[]' "$SITE_SECRETS" | grep "$1" || true
}

# Those of them a host uses.
function used_secrets() {
    jq -r 'to_entries[] | select(.value.used).key' "$SITE_SECRETS" | grep "$1" || true
}

# `<name>:<generator>` for every key in use that the scripts generate.
function generated_keys() {
    jq -r 'to_entries[] | select(.value.used and .value.generate != null)
        | "\(.key | ltrimstr("keys/") | rtrimstr(".age")):\(.value.generate)"' "$SITE_SECRETS"
}

function secret_description() {
    jq -r --arg path "$1" '.[$path].description' "$SITE_SECRETS"
}

# agenix works in its rules' folder, so give it one with those and links to the secrets.
function site_agenix() (
    dir="$(mktemp -d)"
    trap 'rm -r "$dir"' EXIT
    for kind in credentials keys oidc passwords; do
        mkdir -p "$secrets_dir/$kind"
        ln -s "$secrets_dir/$kind" "$dir/$kind"
    done
    ln -s "$SITE_RULES" "$dir/agenix-rules.nix"
    # Its own Nix, reading only the rules, would warn of any newer setting in this machine's nix.conf
    NIX_CONF_DIR="$dir" NIX_USER_CONF_FILES=/dev/null NIX_CONFIG="" \
        AGENIX_RULES="$dir/agenix-rules.nix" agenix "$@"
)

# Encrypts stdin to a declared secret's recipients. At the end of a pipe a failure ends only this,
# so callers exit on it themselves.
function encrypt_secret() {
    declared_secrets . | grep -qxF "$1" ||
        die "$1 is not declared; declare it in the site.nix of the app or module that uses it (site.secrets)," \
            "and git add that if it is new"
    site_agenix -e "$1" || die "agenix failed to encrypt $1"
}

# A secret typed at the terminal, echoed as asterisks so its length is visible
# and a typo is correctable. The value goes to stdout, everything else to
# stderr, so callers can capture it. Empty when stdin is not a terminal, which
# leaves the caller's own default in play.
function read_secret() {
    local char prompt="" value="" count=0
    [ -t 0 ] || { IFS= read -r value; printf '%s' "$value"; return; }
    # Reading one character at a time means the terminal cannot turn ^C and ^D
    # into a signal and an end-of-file, so they arrive as bytes and are acted on
    # here: ^C abandons the whole run, ^D ends entry as an empty answer.
    while IFS= read -p "$prompt" -r -s -n 1 char; do
        case "$char" in
            $'\0'|$'\n') break ;;
            $'\3') printf '\n' >&2; kill -INT "$secrets_pid"; return 130 ;;
            $'\4') value=""; break ;;
            $'\177'|$'\b')
                if [ "$count" -gt 0 ]; then
                    count=$((count - 1)); prompt=$'\b \b'; value="${value%?}"
                else
                    prompt=""
                fi ;;
            *) count=$((count + 1)); prompt='*'; value+="$char" ;;
        esac
    done >&2
    printf '\n' >&2
    printf '%s' "$value"
}

# Matched on the key body alone: the trailing comment is free text.
function local_binding() {
    local pub body binding
    for pub in "$HOME"/.ssh/id_*.pub; do
        [ -e "$pub" ] || continue
        body="$(cut -d' ' -f1,2 <"$pub")"
        binding="$(grep -F "$body" "$recipients_file" | sed -n 's/^\s*\([a-z][a-zA-Z0-9_-]*\)\s*=.*/\1/p')"
        [ -n "$binding" ] || continue
        printf '%s' "$binding"
        return
    done
}

function warn_undecryptable() {
    [ -n "$(local_binding)" ] ||
        echo "$tool_name: warning: no ~/.ssh/id_*.pub is a recipient in recipients.nix;" \
             "you will not be able to decrypt these secrets" >&2
}
