# sudo import-drive                            pick a drive and import it
# sudo import-drive DEVICE NAME [--partial]    the same without questions
# sudo import-drive status|stop

unit=drive-import.service

die() { echo "import-drive: $*" >&2; exit 1; }
running() { case $(systemctl show -P ActiveState $unit) in active|activating|deactivating) ;; *) false ;; esac; }
follow() {
  echo "It carries on if you close this. Ctrl-C stops watching, not the import."
  invocation=$(systemctl show -P InvocationID $unit)
  journalctl -f -n 50 -o cat "_SYSTEMD_INVOCATION_ID=$invocation" & watcher=$!
  trap 'kill $watcher 2>/dev/null; exit 0' INT
  while running; do sleep 1; done
  sleep 1
  kill $watcher 2>/dev/null || true
  [ "$(systemctl show -P Result $unit)" = success ]
}

[ "$(id -u)" -eq 0 ] || die "run it with sudo"

case ${1:-} in
  -h|--help|help)
    echo "usage: sudo import-drive [DEVICE NAME [--partial] | status | stop]"
    exit ;;
  status)
    if [ -e "$STORE/files.sqlite" ]; then sendoff --status "$STORE"; else echo "Nothing has been imported yet."; fi
    if running; then follow; else echo "No import is running."; fi
    exit ;;
  stop)
    running || die "no import is running"
    systemctl stop $unit
    echo "Stopped. Import the drive again under the same name to carry on."
    exit ;;
esac

if running; then
  echo "An import is already running."
  follow
  exit
fi

device=${1:-} name=${2:-} partial=${3:-}
[ -z "$partial" ] || [ "$partial" = --partial ] || die "unknown option $partial"

if [ -z "$device" ]; then
  # Partitions, and drives without any, that came in over USB
  choices=()
  for disk in $(lsblk -dnpo NAME,TRAN | awk '$2 == "usb" { print $1 }'); do
    while read -r part; do
      [ -z "$(lsblk -dno FSTYPE "$part")" ] || choices+=("$part")
    done < <(lsblk -nrpo NAME "$disk")
  done
  [ ${#choices[@]} -gt 0 ] || die "no USB drive with files on it is plugged in"
  echo "USB drives:"
  for i in "${!choices[@]}"; do
    printf '  %d) %s\n' $((i + 1)) "$(lsblk -dnpo NAME,SIZE,FSTYPE,LABEL "${choices[i]}")"
  done
  read -rp "Which one? " pick
  [[ $pick =~ ^[0-9]+$ ]] && [ "$pick" -ge 1 ] && [ "$pick" -le ${#choices[@]} ] || die "there is no drive $pick"
  device=${choices[pick - 1]}
fi
device=$(readlink -f "$device")
[ -b "$device" ] || die "$device is not a drive"
[ -n "$(lsblk -dno FSTYPE "$device")" ] || die "$device has no files on it; give one of its partitions, which lsblk -f lists"
[ -z "$(lsblk -no MOUNTPOINTS "$device" | tr -d '[:space:]')" ] || die "$device is in use"

if [ -z "$name" ]; then
  echo "Everyone with a storage account can open what is in the shared folder."
  read -rp "Name for its folder there: " name
fi
[[ $name =~ ^[A-Za-z0-9][A-Za-z0-9\ ._-]*$ ]] || die "use letters, numbers, spaces, dots, - and _ in the name"
case $name in content|files.sqlite*) die "sendoff uses that name itself; pick another" ;; esac

install -d -m 0700 "$(dirname "$REQUEST")"
printf '%s\n' "$device" "$name" "$partial" > "$REQUEST"
systemctl start $unit
follow
