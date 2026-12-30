# The service: copies the drive named in $REQUEST to the store, then into the shared folder.
# Running it again carries on, and adds what is new on a drive imported before.

mapfile -t request < "$REQUEST"
rm -f "$REQUEST"
device=${request[0]} name=${request[1]} partial=${request[2]:-} once=${request[3]:-}
staging=$STORE/.staging

say() { echo "$*"; }
fail() {
  say "$*"
  say "Nothing was added to the shared folder."
  journalctl "_SYSTEMD_INVOCATION_ID=$INVOCATION_ID" -n 30 --no-pager -o cat | notify "Import of $name stopped" || true
  exit 1
}

[ -d "$SHARED" ] || fail "There is no $SHARED yet."
if [ -e "$SHARED/$name" ] && [ ! -d "$STORE/$name" ]; then
  fail "The shared folder already has a \"$name\" that did not come from an import. Pick another name."
fi

type=$(blkid -p -s TYPE -o value "$device" || true)
case $type in
  # Without these, a drive that was unplugged badly is repaired by writing to it
  ext2|ext3|ext4) options=ro,noload types=("$type") ;;
  xfs) options=ro,norecovery types=(xfs) ;;
  ntfs) options=ro types=(ntfs3 ntfs) ;;
  "") fail "$device has no filesystem that can be read." ;;
  crypto_LUKS|BitLocker) fail "$device is encrypted ($type), which import-drive cannot open." ;;
  *) options=ro types=("$type") ;;
esac

# From here the kernel refuses every write to the partition, whatever a program tries
blockdev --setro "$device"
source=/run/drive-import/drive
mkdir -p "$source"
mounted=
for try in "${types[@]}"; do
  if mount -t "$try" -o "$options,nosuid,nodev,noexec" "$device" "$source"; then mounted=1; break; fi
done
[ -n "$mounted" ] || fail "$device ($type) could not be opened."

mkdir -p "$STORE"
say "Copying $device ($type, $(df --output=used -h "$source" | tail -n 1 | tr -d ' ') used) as \"$name\""
status=0 interrupted=
# sendoff calls an interrupted copy a success
trap 'interrupted=1' INT
sendoff "$STORE" "$source" -n "$name" < /dev/null || status=$?
[ -z "$interrupted" ] || { say "Stopped. Import the drive again under the same name to carry on."; exit 0; }
trap - INT
# It exits alike when only some files failed and when it gives up, as when the name is another drive's,
# but only a run that got through the drive ends with a summary
if [ "$status" -ne 0 ]; then
  journalctl --sync
  journalctl "_SYSTEMD_INVOCATION_ID=$INVOCATION_ID" --no-pager -o cat | grep '^run: ' > /dev/null || fail "sendoff gave up."
fi
[ -d "$STORE/$name" ] || fail "sendoff copied nothing."

# Counted apart from sendoff, which only mentions folders it could not open
found=$(find "$source" -type f -printf x | wc -c) || status=1
copied=$(find "$STORE/$name" -type l -printf x | wc -c)
if [ "$status" -ne 0 ] || [ "$copied" -lt "$found" ]; then
  say "Not everything was copied: $copied files, where the drive shows $found."
  [ -n "$partial" ] || fail "Import it again to retry what is missing, or with --partial to add what there is."
fi

say "Adding it to the shared folder"
if [ -n "$once" ]; then
  if ! import-once add "$name"; then
    say "The files could not all be added to the shared folder. Import the drive again to carry on."
    journalctl "_SYSTEMD_INVOCATION_ID=$INVOCATION_ID" -n 30 --no-pager -o cat | notify "Import of $name stopped" || true
    exit 1
  fi
  say "Done: \"$name\" is in the shared folder. The drive was not changed, and can be unplugged."
  journalctl "_SYSTEMD_INVOCATION_ID=$INVOCATION_ID" -n 30 --no-pager -o cat | notify "Import of $name finished" || true
  exit
fi
rm -rf "$staging"
cp -rL --reflink=always --preserve=timestamps "$STORE/$name" "$staging" || fail "The files could not be laid out."
made=$(find "$staging" -type f -printf x | wc -c)
[ "$made" -eq "$copied" ] || fail "$made files were laid out instead of $copied."
chown -R sftpgo:users "$staging"
find "$staging" -type d -exec chmod 0770 {} + -o -type f -exec chmod 0660 {} +
if [ -e "$SHARED/$name" ]; then
  # Hard links appear whole, so an interruption leaves no half-written file
  cp -al --update=none "$staging/." "$SHARED/$name/" || fail "Some files could not be added to $SHARED/$name."
  rm -rf "$staging"
else
  mv -T "$staging" "$SHARED/$name"
fi
say "Done: $copied files from \"$name\" are in the shared folder. The drive was not changed, and can be unplugged."
journalctl "_SYSTEMD_INVOCATION_ID=$INVOCATION_ID" -n 30 --no-pager -o cat | notify "Import of $name finished" || true
