#!/usr/bin/env nix-shell
#!nix-shell -i bash -p bash bcachefs-tools btrfs-progs curl clevis git gptfdisk gum nixVersions.latest tailscale util-linux

set -euo pipefail

if [ "$EUID" -ne 0 ]
  then echo "Please run as root for mount permissions!"
  exit 2
fi

scriptdir="$(dirname "$(realpath "$0")")"

if [ ! -d "$scriptdir/.git" ]
  then echo "Please clone from git repository!"
  exit 3
fi

function self_update() {
    local old_rev="$(git -C "$scriptdir" rev-parse HEAD)"
    gum spin -s line --spinner.foreground=185 --title="Checking for updates" -- git -C "$scriptdir" pull --rebase
    if [ "$(git -C "$scriptdir" rev-parse HEAD)" != "$old_rev" ] && \
        ! git -C "$scriptdir" diff --quiet "$old_rev"..HEAD -- "$(realpath "$0")"; then
        gum style --foreground=221 " New version available, restarting installer..."
        exec env INHIBIT_UPDATE_CHECK=1 "$0" "$@"
    fi
}

if [ -z "${INHIBIT_UPDATE_CHECK:-}" ]; then
    self_update
fi

# 
# common vars/utils

export GUM_CHOOSE_CURSOR_FOREGROUND="72"
export GUM_CHOOSE_HEADER_FOREGROUND="37"
export GUM_CHOOSE_SELECTED_FOREGROUND="72"
export GUM_CONFIRM_PROMPT_FOREGROUND="37"
export GUM_CONFIRM_SELECTED_BACKGROUND="72"
export GUM_FILTER_HEADER_FOREGROUND="37"
export GUM_FILTER_INDICATOR_FOREGROUND="72"
export GUM_FILTER_SELECTED_PREFIX_FOREGROUND="72"
export GUM_INPUT_CURSOR_FOREGROUND="72"
export GUM_INPUT_HEADER_FOREGROUND="72"
export GUM_SPIN_SPINNER_FOREGROUND="72"
export GUM_SPIN_SPINNER="line"
export GUM_SPIN_SHOW_ERROR="true"
export BORDER_FOREGROUND="72"
export PADDING="0 1"

# A question about the flake's own settings would be hidden behind a spinner
export NIX_CONFIG="extra-experimental-features = nix-command flakes
accept-flake-config = true"

MNT="/mnt"
export MNT

sysname=""
bootdrive=""
data_drives_warm=()
data_drives_hot=()

function unassigned_devices() {
    lsblk -nd -o PATH,SIZE,MODEL --filter='!MOUNTPOINTS && (TRAN == "nvme" || TRAN == "sata")' | while IFS= read -r line; do
        printf '%s:' $bootdrive "${data_drives_warm[@]}" "${data_drives_hot[@]}" | grep -q "$(echo  "$line" | cut -d' ' -f1)" || echo "$line"
    done
}

function pick_unassigned_device() {
    local devtable
    devtable="$(unassigned_devices)"
    if [ -z "$devtable" ]; then
        gum log --level=error "No unused SATA or NVMe drive for the $1"
        exit 1
    fi
    echo "$devtable" | gum filter --header=" Select $1" --height="$((4 + $(echo "$devtable" | wc -l)))" "${@:2}" | cut -d' ' -f1
}

function drive_kind() {
    [[ "$(lsblk -dn -o rota "$1")" == "0" ]] && echo "ssd" || echo "hdd"
}

function drive_partition_count() {
    lsblk -n "$1" --filter='TYPE == "part"' | wc -l
}

function generate_ssh_key() {
    gum style --border="thick" "SSH Keys"
    if [ -f "${MNT}/etc/ssh/ssh_host_ed25519_key" ]; then
        gum join "$(gum style --foreground=72 "Public key (restored):")" "$(cat "${MNT}/etc/ssh/ssh_host_ed25519_key.pub")"
        return 0
    fi
    mkdir -p "${MNT}/etc/ssh"
    ssh-keygen -q -t ed25519 -N '' -C "root@${sysname}" -f "${MNT}/etc/ssh/ssh_host_ed25519_key"
    chmod 600 "${MNT}/etc/ssh/ssh_host_ed25519_key"
    gum join "$(gum style --foreground=72 "Public key:")" "$(cat "${MNT}/etc/ssh/ssh_host_ed25519_key.pub")"
}

# Leaves the installed system signed in, so that it can be reached wherever it is.
function interactive_join_tailnet() {
    local login_server tag socket=/run/install-tailscaled.sock state="${MNT}/var/lib/tailscale" daemon
    gum style --border="thick" "Tailscale"
    gum confirm --affirmative="Join" --negative="Skip" "Join a tailnet?" || return 0
    login_server="$(gum input --header=" Login server" --placeholder="leave blank for Tailscale's own")"
    tag="$(gum input --header=" Tag, needed to serve apps at tailnet names" --placeholder="tag:server (leave blank for none)")"
    mkdir -p -m 0700 "$state"
    tailscaled --statedir="$state" --socket="$socket" --tun=userspace-networking &>/tmp/tailscaled.log &
    daemon=$!
    tailscale --socket="$socket" up --hostname="$sysname" --accept-dns=false ${login_server:+--login-server="$login_server"} ${tag:+--advertise-tags="$tag"}
    gum join "$(gum style --foreground=72 "Address:")" "$(tailscale --socket="$socket" ip -4)"
    kill "$daemon"
    wait "$daemon" || true
}

# Writes a flake of one minimal system: the machine's hardware, the base system and Tailscale,
# enough to boot, be reached and be deployed to. Without site.hosts nothing is any host's, so
# it holds no secrets.
function write_minimal_flake() {
    local hardware
    hardware="$(sed -n "/^ *$sysname = {/,/^        };/p" "$scriptdir/flake.nix" | grep -om1 'hardware-[a-z0-9-]*')" ||
        { gum log --level=error "No hardware- module among ${sysname}'s in flake.nix"; exit 1; }
    minimal_flake="$(mktemp -d)"
    {
        echo "{ inputs.conf.url = \"git+file://$scriptdir\";"
        echo "  outputs = { conf, ... }: let name = \"$sysname\"; hardware = \"$hardware\";"
        cat <<'EOF'
    inherit (conf.inputs) nixpkgs agenix flake-utils-plus;
    full = conf.nixosConfigurations.${name};
    site-lib = import "${conf}/site/lib.nix" { inherit (nixpkgs) lib; };
  in {
    nixosConfigurations.${name} = nixpkgs.lib.nixosSystem {
      system = "x86_64-linux";
      specialArgs = { inputs = conf.inputs // { self = conf; }; inherit site-lib; };
      modules = site-lib.site-modules [ "${conf}/apps" "${conf}/modules" ] ++ [
        agenix.nixosModules.default
        flake-utils-plus.nixosModules.autoGenFromInputs
        "${conf}/site"
        "${conf}/modules/system"
        "${conf}/modules/tailscale"
        "${conf}/modules/${hardware}.nix"
        {
          networking.hostName = name;
          site = {
            inherit (full.config.site) domain server;
            ports = { ssh.hosts = [ name ]; tailscale.hosts = [ name ]; };
            confine.mode = "off";
            meilisearch.host = name;
          };
        }
      ];
    };
  };
}
EOF
    } > "$minimal_flake/flake.nix"
}

# 
# Btrfs

BTRFS_OPTS="compress=zstd,noatime"

function format_boot_btrfs() {
    sgdisk --zap-all "$1"
    sgdisk -a1 -n1:2048:4095 -t1:EF02 "$1"
    sgdisk     -n2:0:0       -t2:8300 "$1"

    [[ $1 == *nvme* ]] && partsep='p' || partsep=''

    wipefs -a -f "$1${partsep}1" "$1${partsep}2"

    mkfs.btrfs -f -L NIXOS "$1${partsep}2"

    mkdir -p "${MNT}"
    umount -R "${MNT}" || :
    mount "$1${partsep}2" "${MNT}"
    btrfs subvolume create "${MNT}"/@rootfs
    btrfs subvolume create "${MNT}"/@nix
    btrfs subvolume create "${MNT}"/@boot
    btrfs subvolume create "${MNT}"/@swap
    umount "${MNT}"

    mount -o "$BTRFS_OPTS,subvol=@rootfs" "$1${partsep}2" "${MNT}"
    mkdir "${MNT}"/{nix,boot,swap}
    mount -o "$BTRFS_OPTS,subvol=@nix" "$1${partsep}2" "${MNT}"/nix
    mount -o "$BTRFS_OPTS,subvol=@swap" "$1${partsep}2" "${MNT}"/swap
    mount -o "$BTRFS_OPTS,subvol=@boot" "$1${partsep}2" "${MNT}"/boot
}

export BTRFS_OPTS
export -f format_boot_btrfs

function interactive_format_boot_btrfs() {
    gum style --border="thick" "Boot drive"

    bootdrive="$(pick_unassigned_device "boot drive" --select-if-one)"
    gum join "$(gum style --foreground=72 "Boot drive:")" "$bootdrive"

    if [ "$(drive_partition_count "$bootdrive")" != "0" ]; then
       gum confirm --affirmative="Continue" --negative="Abort" "Overwrite $(drive_partition_count "$bootdrive") existing partition(s) on $bootdrive?" || exit 1
    fi

    gum spin --title="Formatting boot drive" -- bash -c "set -e; format_boot_btrfs $bootdrive"

    gum join --align=center --vertical \
        "$(gum style --foreground=37 "Boot Disk")" \
        "$(fdisk -l "$bootdrive" | gum style --bold=false  --border=rounded --border-foreground=37)"
    gum join --align=center --vertical \
        "$(gum style --foreground=37 "Boot Mounts")" \
        "$(findmnt -R --target "$MNT" | cut -c1-"$(($COLUMNS - 4))" | gum style --bold=false  --border=rounded --border-foreground=37)"
}

# 
# Bcachefs

bcachefs_root_opts=(
    --block_size=4096 --errors=fix_safe
    --fs_label=NixOS --label=root
    --compression=lz4 --discard # Assume flash storage
)

bcachefs_data_opts=(
    --block_size=4096 --errors=fix_safe
    --fs_label=Data --replicas=2
    --force # In case of existing partition(s)
)

bcachefs_drive_args=()

function data_members() {
    lsblk -nd -o PATH --filter='FSTYPE == "bcachefs" && LABEL == "Data"'
}

function format_boot_bcachefs() {
    mkdir -p "${MNT}"
    umount -R "${MNT}" || :

    sgdisk --zap-all "$1"
    sgdisk -a1 -n1:1M:+512M -t1:EF00 -c1:ESP \
               -n2:0:+"$2"  -t2:8300 -c2:nixos \
               -n3:0:0      -t3:8200 -c3:swap "$1"

    [[ $1 == *nvme* ]] && partsep='p' || partsep=''

    partprobe "$1" || :
    udevadm settle
    wipefs -a -f "$1${partsep}1" "$1${partsep}2" "$1${partsep}3"

    mkfs.vfat "$1${partsep}1"
    mkswap -L swap "$1${partsep}3"
    bcachefs format "${@:3}" "$1${partsep}2"

    mount "$1${partsep}2" "${MNT}"
    # TODO: Re-enable once the subvolume situation is better
    # mkdir -p "${MNT}"
    # umount -R "${MNT}" || :
    # mount "$1${partsep}2" "${MNT}"
    # bcachefs subvolume create "${MNT}/root"
    # bcachefs subvolume create "${MNT}/nix"
    # bcachefs subvolume create "${MNT}/log"
    # umount "${MNT}"

    # mount -o X-mount.subdir=root "$1${partsep}2" "${MNT}"
    # mkdir -p "${MNT}"/{boot,home,nix,var/log}
    # mount -o X-mount.subdir=nix "$1${partsep}2" "${MNT}/nix"
    # mount -o X-mount.subdir=log "$1${partsep}2" "${MNT}/var/log"

    mkdir -p "${MNT}"/boot # for while the above is commented out
    mount -o umask=0077 "$1${partsep}1" "${MNT}/boot"
}

export -f format_boot_bcachefs

function interactive_format_boot_bcachefs() {
    gum style --border="thick" "Boot drive"

    bootdrive="$(pick_unassigned_device "boot drive" --select-if-one)"
    gum join "$(gum style --foreground=72 "Boot drive:")" "$bootdrive"

    if [ "$(drive_partition_count "$bootdrive")" != "0" ]; then
       gum confirm --affirmative="Continue" --negative="Abort" "Overwrite $(drive_partition_count "$bootdrive") existing partition(s) on $bootdrive?" || exit 1
    fi

    # Without a unit, sgdisk would take it as sectors
    local rootsize=""
    until [[ "$rootsize" =~ ^[0-9]+G$ ]]; do
        rootsize="$(gum input --prompt=" $(lsblk -nd -o SIZE "$bootdrive") available> " --header=" Root partition size in GiB (rest is used for swap)" --placeholder="<n>")"
        rootsize="${rootsize%[Gg]}G"
    done

    gum spin --title="Formatting boot drive" -- bash -c "set -e; format_boot_bcachefs $bootdrive $rootsize ${bcachefs_root_opts[@]}"

    gum join --align=center --vertical \
        "$(gum style --foreground=37 "Boot Disk")" \
        "$(fdisk -l "$bootdrive" | gum style --bold=false --border=rounded --border-foreground=37)"
    gum join --align=center --vertical \
        "$(gum style --foreground=37 "Boot Mounts")" \
        "$(findmnt -R --target "$MNT" | cut -c1-"$(($COLUMNS - 4))" | gum style --bold=false --border=rounded --border-foreground=37)"
}

declare -A drive_counters

function format_bcachefs_drive_args() {
    bcachefs_drive_args=()
    if [ -n "$data_password" ]; then
        bcachefs_drive_args+=(--encrypted)
    fi
    ((drive_counters['bg']=1))
    for dev in "${data_drives_warm[@]}"; do
        bcachefs_drive_args+=(
            --label="data.warm.$((drive_counters['bg']++))"
            --compression=zstd
        )
        if [[ "$(drive_kind "$dev")" == "ssd" ]]; then
            bcachefs_drive_args+=(--discard)
        fi
        bcachefs_drive_args+=("$dev")
    done
    ((drive_counters['fg']=1))
    for dev in "${data_drives_hot[@]}"; do
        [ -n "$dev" ] || continue # no hot drives
        bcachefs_drive_args+=(
            --label="data.hot.$((drive_counters['fg']++))"
            --compression=lz4
        )
        if [[ "$(drive_kind "$dev")" == "ssd" ]]; then
            bcachefs_drive_args+=(--discard)
        fi
        bcachefs_drive_args+=("$dev")
    done
    if [ -n "$data_drives_hot" ]; then
        bcachefs_drive_args+=(
            --foreground_target=data.hot
            --promote_target=data.hot
            --background_target=data.warm
        )
    fi
}

function interactive_set_data_drives() {
    gum style --border="thick" "Data drives"

    readarray -t data_drives_warm <<<"$(pick_unassigned_device "warm data drives" --no-limit)"
    gum join "$(gum style --foreground=72 "Warm data drives:")" \
        "$(echo "$(IFS=':' ; echo "${data_drives_warm[*]}")")"

    while ! gum confirm --affirmative="Confirm" --negative="Change" "Use these drives for warm data?"; do
        data_drives_warm=""
        readarray -t data_drives_warm <<<"$(pick_unassigned_device "warm data drives" --no-limit)"
        gum join "$(gum style --foreground=72 "Warm data drives:")" \
            "$(echo "$(IFS=':' ; echo "${data_drives_warm[*]}")")"
    done

    data_drives_hot=""
    if [ -n "$(unassigned_devices)" ]; then
        readarray -t data_drives_hot <<<"$(pick_unassigned_device "hot data drives" --no-limit)"
        gum join "$(gum style --foreground=72 "Hot data drives:")" \
            "$(echo "$(IFS=':' ; echo "${data_drives_hot[*]}")")"

        while ! gum confirm --affirmative="Confirm" --negative="Change" "Use these drives for hot data?"; do
            data_drives_hot=""
            readarray -t data_drives_hot <<<"$(pick_unassigned_device "hot data drives" --no-limit)"
            gum join "$(gum style --foreground=72 "Hot data drives:")" \
                "$(echo "$(IFS=':' ; echo "${data_drives_hot[*]}")")"
        done
    fi
}

function interactive_set_encryption() {
    data_password=""

    if ! gum confirm "Encrypt data drives?"; then
        return 0
    fi

    data_password="$(gum input --header=" Data filesystem encryption key" --placeholder="password" --cursor.mode="hide" --password)"

    while [[ -z "$data_password" || "$data_password" != "$(gum input --header=" Confirm password" --placeholder="password" --cursor.mode="hide" --password)" ]]; do
        data_password="$(gum input --header=" Data filesystem encryption key (empty or mismatched, try again)" --placeholder="password" --cursor.mode="hide" --password)"
    done

    tang_server="$(gum input --header=" Tang server (network signing)" --placeholder="address:port (leave blank to skip)")"

    if [ -n "$tang_server" ] && ! curl -fs "http://$tang_server/adv" >/dev/null; then
        gum log --level=error "Could not connect to Tang server: http://$tang_server"
        tang_server="$(gum input --header=" Tang server (network signing)" --placeholder="address:port")"
        if [ -n "$tang_server" ] && ! curl -fs "http://$tang_server/adv" >/dev/null; then
            gum log --level=error "Could not connect to Tang server: http://$tang_server"
            if ! gum confirm --affirmative="Use unreachable Tang server" --negative="Skip Tang" --selected.background=209 --prompt.foreground=181 "Proceed anyway?"; then
                tang_server=""
            fi
        fi
    fi

    if [ -n "$tang_server" ]; then
        gum join "$(gum style --foreground=72 "Tang server:")" "$tang_server"
        clevis_conf="{\"t\": 2, \"pins\": {\"tpm2\": {}, \"tang\": {\"url\": \"http://$tang_server\"}}}"
    else
        clevis_conf="{\"t\": 1, \"pins\": {\"tpm2\": {}}}"
    fi

    clevis_jwe="$(echo "$data_password" | clevis encrypt sss "$clevis_conf")"

    gum style --bold --foreground="72" "== Clevis JWE token =="
    echo "$clevis_jwe"
    gum style --bold --foreground="72" "== Clevis JWE token =="

    gum style --border=rounded --border-foreground="45" \
        "Paste the Clevis JWE content into secrets/keys/clevis-$sysname.jwe and then push it"
    gum confirm --affirmative="Done" --negative="Abort" "Is the Clevis JWE file committed and pushed?"
    gum spin --title="Pulling..." --show-stdout -- git -C "$scriptdir" pull --rebase
    while [ ! -f "$scriptdir/secrets/keys/clevis-$sysname.jwe" ]; do
        gum confirm --affirmative="Retry" --negative="Abort" --selected.background=209 --prompt.foreground=181 "File does not exist!" || exit 1
        gum spin --title="Pulling..." --show-stdout -- git -C "$scriptdir" pull --rebase
    done
    while [ "$(cat "$scriptdir/secrets/keys/clevis-$sysname.jwe")" != "$clevis_jwe" ]; do
        gum confirm --affirmative="Retry" --negative="Abort" --selected.background=209 --prompt.foreground=181 "File content does not match!" || exit 1
        gum spin --title="Pulling..." --show-stdout -- git -C "$scriptdir" pull --rebase
    done
}

function interactive_format_data_bcachefs() {
    local old_members
    old_members="$(data_members)"
    if [ -n "$old_members" ] && \
        ! gum confirm --affirmative="Overwrite" --negative="Keep" --default=false "Data filesystem already exists, overwrite?"; then
        gum style "Reusing existing Data filesystem"
        return 0
    fi
    interactive_set_data_drives
    interactive_set_encryption
    format_bcachefs_drive_args
    gum join --align=center --vertical \
        "$(gum style --foreground=37 "bcachefs format command")" \
        "$(echo "bcachefs format ${bcachefs_data_opts[@]} ${bcachefs_drive_args[@]}" |
           gum style --border=rounded --border-foreground=37 --width="$(($COLUMNS - 4))")"
    # Stale superblocks would leave LABEL=Data ambiguous.
    [ -z "$old_members" ] || wipefs -a -f $old_members >/dev/null
    if [ -z "$data_password" ]; then
        gum spin --title="Formatting data drives" -- bcachefs format "${bcachefs_data_opts[@]}" "${bcachefs_drive_args[@]}"
    else
        echo "$data_password" |
            gum spin --title="Formatting data drives" -- bcachefs format "${bcachefs_data_opts[@]}" "${bcachefs_drive_args[@]}"
    fi
}

# 
# Host state

# Mirrors hostFiles in modules/data-mounts.nix.
declare -A host_files=(
    [id-maps]="/var/lib/nixos/uid-map /var/lib/nixos/gid-map"
    [ssh-host-key]="/etc/ssh/ssh_host_ed25519_key /etc/ssh/ssh_host_ed25519_key.pub"
)

function mount_data() {
    gum style --border="thick" "Data filesystem"
    udevadm settle
    mkdir -p "${MNT}/data"
    # Not under gum spin: bcachefs prompts for the passphrase when encrypted.
    until bcachefs mount "LABEL=Data" "${MNT}/data"; do
        case "$(gum choose --header=" Mounting the Data filesystem failed" "Retry" "Repair (offline fsck)" "Abort")" in
            Retry) ;;
            # Offline until bcachefs can fsck a mounted filesystem (roadmap item).
            Repair*) bcachefs fsck -y $(data_members) || true ;;
            *) exit 1 ;;
        esac
    done
    gum join "$(gum style --foreground=72 "Mounted at:")" "${MNT}/data"
}

function interactive_restore_host_state() {
    local present=() chosen group path
    for group in "${!host_files[@]}"; do
        [ -d "${MNT}/data/host/${group}" ] && present+=("$group")
    done
    [ "${#present[@]}" -gt 0 ] || return 0
    gum style --border="thick" "Host state"
    chosen="$(printf '%s\n' "${present[@]}" | sort |
        gum choose --no-limit --header=" Reuse from the previous install" --selected="$(IFS=','; echo "${present[*]}")")" ||
        { gum log --level=error "Aborted while choosing host state to reuse"; exit 1; }
    for group in $chosen; do
        for path in ${host_files[$group]}; do
            mkdir -p "$(dirname "${MNT}${path}")"
            cp -p "${MNT}/data/host/${group}/$(basename "$path")" "${MNT}${path}" ||
                { gum log --level=error "Missing $(basename "$path") in /data/host/${group}"; exit 1; }
        done
    done
    gum join "$(gum style --foreground=72 "Restored:")" "$(printf ' %s' ${chosen:-nothing})"
}

# 
# Entrypoint

sysname="$(gum spin --title="Reading the flake" --show-stdout -- nix eval --raw "$scriptdir#nixosConfigurations" \
    --apply 'systems: builtins.concatStringsSep "\n" (builtins.attrNames systems)' | gum choose --header=" System designation")"
gum join "$(gum style --foreground=72 "System:")" "$sysname"
write_minimal_flake

# What the system mounts says how to lay out its drives.
layout="$(gum spin --title="Reading ${sysname}'s configuration" --show-stdout -- \
    nix eval --raw "$minimal_flake#nixosConfigurations.$sysname.config.fileSystems" \
    --apply 'mounts: mounts."/".fsType + (if mounts ? "/data" then " data" else "")')"
read -r root_fs has_data <<<"$layout"

case "$root_fs" in
    btrfs) interactive_format_boot_btrfs ;;
    bcachefs) interactive_format_boot_bcachefs ;;
    *)
        gum log --level=error "Cannot lay out ${sysname}'s drives: its root is ${root_fs}, and only btrfs and bcachefs are supported"
        exit 1 ;;
esac
if [ -n "$has_data" ]; then
    interactive_format_data_bcachefs
    mount_data
    interactive_restore_host_state
fi
generate_ssh_key
interactive_join_tailnet

gum style --border=thick "Installing a minimal NixOS"

# Its lock holds it to our flake as first read, before the drives' unlock file was pulled
gum spin --title="Updating the configuration" -- nix flake update --flake "$minimal_flake"

if ! gum confirm --affirmative="Continue" --negative="Abort" "Proceed with NixOS install?"; then
    gum join --align=center --vertical \
        "$(gum style --foreground=217 "Remaining install steps")" \
        "$(gum style --border=rounded --border-foreground=217 \
"1. nixos-install --root ${MNT} --flake ${minimal_flake}#${sysname} --no-root-passwd
2. umount -R ${MNT}
3. shutdown -h now")"
    exit 1
fi

nixos-install --root "$MNT" --flake "$minimal_flake#$sysname" --no-root-passwd
umount -R "${MNT}"

gum confirm --affirmative="Shutdown" --negative="No" "Installation complete, shutdown now?" &&
    shutdown -h now
