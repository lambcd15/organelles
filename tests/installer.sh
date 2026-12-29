# Tests the prompts of site/install.sh ($installer) with scripted answers

set -euo pipefail

fail() { echo "FAILED: $*" >&2; exit 1; }

# Returns the next answer, and logs commands and errors to files, as most calls are in subshells
gum() {
    local answer offered drive
    case $1 in
        input | confirm | filter)
            # exit the whole case, as the prompt may repeat forever
            [ -s answers ] || { echo "no answer left for: $*" >&2; kill $case; }
            answer=$(head -n 1 answers)
            sed -i 1d answers ;;&
        input) echo "$answer" ;;
        confirm) [ "$answer" = yes ] ;;
        filter)
            offered=$(cat)
            for drive in $answer; do grep "^$drive " <<<"$offered" || echo "$drive" >> not-offered; done ;;
        spin) echo "$*" >> commands ;;
        log) echo "${*: -1}" | tee -a errors ;;
    esac
}
lsblk() {
    case "$*" in
        *PATH,SIZE,MODEL*) for drive in $attached; do echo "$drive 1T Model"; done ;;
        *SIZE*) echo 1T ;;
        *rota*) echo 0 ;;
    esac
}
fdisk() { :; }
findmnt() { :; }
clevis() { cat > sealed; echo token; }

answers() { printf '%s\n' "$@" > answers; }

# Runs a case, which must use every answer and either succeed or fail with the given error
run() {
    local name=$1 error=${2-} expected=0 status
    [ -z "$error" ] || expected=1
    echo "== $name"
    cd "$(mktemp -d)"
    touch errors
    set +e
    (case=$BASHPID; . "$installer"; COLUMNS=80; "$name")
    status=$?
    set -e
    [ $status = $expected ] || fail "$name: exited $status, not $expected"
    [ -z "$error" ] || grep -qF "$error" errors || fail "$name: gave no error of '$error'"
    [ ! -e not-offered ] || fail "$name: was not offered $(cat not-offered)"
    [ ! -s answers ] || fail "$name: did not ask for $(cat answers)"
}

size_needs_no_unit() {
    attached="/dev/nvme0n1"
    answers /dev/nvme0n1 "" lots 100
    interactive_format_boot_bcachefs
    grep -q 'format_boot_bcachefs /dev/nvme0n1 100G ' commands || fail "ran $(cat commands)"
}

size_may_have_a_unit() {
    attached="/dev/nvme0n1"
    answers /dev/nvme0n1 100g
    interactive_format_boot_bcachefs
    grep -q 'format_boot_bcachefs /dev/nvme0n1 100G ' commands || fail "ran $(cat commands)"
}

no_boot_drive() {
    attached=""
    interactive_format_boot_bcachefs
}

passphrase_is_given_and_confirmed() {
    sysname=alpha site_dir=$PWD
    mkdir -p secrets/keys
    echo token > secrets/keys/clevis-alpha.jwe
    # encrypt; empty passphrase; mismatch; confirmed; no Tang server; token pushed
    answers yes "" secret typo secret secret "" yes
    interactive_set_encryption
    [ "$data_password" = secret ] || fail "the passphrase is '$data_password'"
    [ "$(cat sealed)" = secret ] || fail "sealed '$(cat sealed)'"
    format_bcachefs_drive_args
    [[ " ${bcachefs_drive_args[*]} " = *" --encrypted "* ]] || fail "formats with ${bcachefs_drive_args[*]}"
}

no_data_drive() {
    attached="/dev/nvme0n1" bootdrive=/dev/nvme0n1
    interactive_set_data_drives
}

no_warm_drive_chosen() {
    attached="/dev/nvme0n1 /dev/sda" bootdrive=/dev/nvme0n1
    answers "" yes
    interactive_set_data_drives
}

every_drive_warm() {
    attached="/dev/nvme0n1 /dev/sda /dev/sdb" bootdrive=/dev/nvme0n1
    answers "/dev/sda /dev/sdb" yes
    interactive_set_data_drives
    [ "${data_drives_warm[*]}/${data_drives_hot[*]}" = "/dev/sda /dev/sdb/" ] || fail "warm ${data_drives_warm[*]}, hot ${data_drives_hot[*]}"
    data_password=""
    format_bcachefs_drive_args
    [[ "${bcachefs_drive_args[*]}" != *data.hot* ]] || fail "formats with ${bcachefs_drive_args[*]}"
}

no_hot_drive_chosen() {
    attached="/dev/sda /dev/sdb"
    answers /dev/sda yes "" yes
    interactive_set_data_drives
    [ "${data_drives_warm[*]}/${data_drives_hot[*]}" = "/dev/sda/" ] || fail "warm ${data_drives_warm[*]}, hot ${data_drives_hot[*]}"
}

drives_changed() {
    attached="/dev/sda /dev/sdb"
    answers "/dev/sda /dev/sdb" no /dev/sda yes /dev/sdb yes
    interactive_set_data_drives
    [ "${data_drives_warm[*]}/${data_drives_hot[*]}" = "/dev/sda//dev/sdb" ] || fail "warm ${data_drives_warm[*]}, hot ${data_drives_hot[*]}"
}

run size_needs_no_unit
run size_may_have_a_unit
run no_boot_drive "No unused SATA or NVMe drive for the boot drive"
run passphrase_is_given_and_confirmed
run no_data_drive "needs at least one unused"
run no_warm_drive_chosen "needs at least one unused"
run every_drive_warm
run no_hot_drive_chosen
run drives_changed
