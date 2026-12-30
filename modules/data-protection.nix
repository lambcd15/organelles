{ config, lib, pkgs, notify, ... }:

# Looks after /data over time: dated read-only snapshots to undo deletions, and a monthly scrub
# that reports what it found. Another machine can fetch the snapshots over ssh, and nothing else.
#
# Nothing here is a subvolume of its own, so one snapshot of /data's root covers every app's files
# and databases at the same instant.

let
  cfg = config.site.data-protection;
  dir = "/data/.snapshots";
  bcachefs = config.boot.bcachefs.package;
  tool = name: text: pkgs.writeShellApplication {
    inherit name text;
    runtimeInputs = [ bcachefs notify pkgs.coreutils pkgs.gawk pkgs.gnugrep pkgs.util-linux config.systemd.package ];
  };
  snapshot = tool "data-snapshot" ''
    mountpoint -q /data || { echo "/data is not mounted" >&2; exit 1; }
    install -d -m 0700 ${dir}
    today=$(date +%F)
    [ -e "${dir}/$today" ] || bcachefs subvolume snapshot --read-only /data "${dir}/$today"

    # Every one of the last few days, then the first of each week, then the first of the newest month
    daily=$(date -d "$today - ${toString cfg.keep-daily} days" +%F)
    weekly=$(date -d "$today - ${toString (cfg.keep-daily + cfg.keep-weekly * 7)} days" +%F)
    last_week="" last_month="" monthly=()
    for path in "${dir}"/????-??-??; do
      day=''${path##*/}
      week=$(date -d "$day" +%G-%V)
      if [[ $day > $daily ]] || [[ $day > $weekly && $week != "$last_week" ]]; then
        last_week=$week last_month=''${day%-*}
      elif [[ ! $day > $weekly && ''${day%-*} != "$last_month" ]]; then
        last_month=''${day%-*}
        monthly+=("$path")
      else
        echo "expired: $day"
        bcachefs subvolume delete "$path"
      fi
    done
    while [ "''${#monthly[@]}" -gt ${toString cfg.keep-monthly} ]; do
      echo "expired: ''${monthly[0]##*/}"
      bcachefs subvolume delete "''${monthly[0]}"
      monthly=("''${monthly[@]:1}")
    done
  '';
  # One snapshot a run: the space of a deleted one takes a while to come back
  space = tool "data-snapshot-space" ''
    avail=$(df --output=avail -B1 /data | tail -n 1)
    [ "$avail" -lt ${toString cfg.min-free-bytes} ] || { rm -f "$STATE_DIRECTORY/warned"; exit 0; }
    free="$(numfmt --to=iec-i --suffix=B "$avail") free on /data"
    snapshots=("${dir}"/????-??-??)
    if [ "''${#snapshots[@]}" -gt ${toString cfg.keep-minimum} ]; then
      oldest=''${snapshots[0]}
      bcachefs subvolume delete "$oldest"
      echo "$free: dropped the snapshot of ''${oldest##*/}"
      echo "$free, so the snapshot of ''${oldest##*/} was dropped early. Files deleted before the next one can no longer be recovered." |
        notify "low on space, dropped a snapshot"
    elif [ ! -e "$STATE_DIRECTORY/warned" ]; then
      touch "$STATE_DIRECTORY/warned"
      echo "$free, and only the newest snapshots are left. Something needs deleting, or a drive adding." |
        notify --urgent "low on space"
    fi
  '';
  # `bcachefs scrub` calls a drive complete however far it got, so compare checked with total too
  scrub = tool "data-scrub" ''
    since=$(date '+%F %T')
    status=0
    out=$(bcachefs scrub /data 2>&1) || status=$?
    echo "$out"
    problems=$(echo "$out" | awk '
      function size(s,  n, u) {
        n = s + 0; u = s; gsub(/[0-9.]/, "", u); u = substr(u, 1, 1)
        return n * 1024 ^ (index("kMGTP", u) ? index("kMGTP", u) : (u == "K" ? 1 : 0))
      }
      /^device/ { table = 1; next }
      table && NF >= 6 {
        seen++
        if (size($3) > 0) print $1 ": repaired " $3 " from the other copy"
        if (size($4) > 0) print $1 ": " $4 " could NOT be repaired"
        if ($NF == "offline") print $1 ": offline"
        else if (size($2) < 0.99 * size($5)) print $1 ": stopped after " $2 " of " $5
      }
      END { if (!seen) print "no drive was checked" }')
    [ "$status" -eq 0 ] || problems+="''${problems:+$'\n'}bcachefs scrub exited with $status"
    damaged=$(bcachefs damage ls -R /data 2>&1 | head -n 50) || true
    kernel=$(journalctl -k --since "$since" --no-pager -o cat | grep -iE 'bcachefs.*(error|corrupt|checksum)|i/o error' | head -n 50) || true
    if [ -n "$problems$damaged$kernel" ]; then
      set -- --urgent "scrub found problems"
    else
      set -- "scrub finished, all clean"
    fi
    printf '%s\n\n%s\n\nDamaged files:\n%s\n\nKernel messages:\n%s\n' "''${problems:-No problems.}" "$out" "''${damaged:-none}" "''${kernel:-none}" |
      notify "$@"
  '';
in {
  options.site.data-protection = {
    keep-daily = lib.mkOption { type = lib.types.ints.positive; default = 7; description = "Days whose snapshot is kept"; };
    keep-weekly = lib.mkOption { type = lib.types.ints.positive; default = 4; description = "Weeks after those of which one snapshot is kept"; };
    keep-monthly = lib.mkOption { type = lib.types.ints.positive; default = 1; description = "Months after those of which one snapshot is kept"; };
    keep-minimum = lib.mkOption { type = lib.types.ints.positive; default = 3; description = "Newest snapshots never dropped for space"; };
    min-free-bytes = lib.mkOption {
      type = lib.types.ints.positive;
      default = 3 * 1024 * 1024 * 1024 * 1024;
      description = "Free space below which the oldest snapshot is dropped, one an hour";
    };
    timezone = lib.mkOption { type = lib.types.str; default = "UTC"; example = "Etc/GMT-8"; description = "What the schedules' times are in"; };
    backup = {
      key = lib.mkOption { type = lib.types.nullOr lib.types.str; default = null; description = "Public key of the machine that fetches backups"; };
      from = lib.mkOption { type = lib.types.str; default = "192.168.0.202"; description = "Address it connects from"; };
    };
  };

  config = {
    # Can only read the snapshots, but does so as root to see everyone's files
    users.users.root.openssh.authorizedKeys.keys = lib.optional (cfg.backup.key != null)
      ''restrict,from="${cfg.backup.from}",command="${lib.getExe pkgs.rrsync} -ro ${dir}" ${cfg.backup.key}'';
    systemd.services = lib.mapAttrs (_: service: service // {
      unitConfig.RequiresMountsFor = [ "/data" ];
      serviceConfig = { Type = "oneshot"; Nice = 19; IOSchedulingClass = "idle"; } // service.serviceConfig;
      onFailure = [ "data-protection-failed@%N.service" ];
      environment.TZ = cfg.timezone; # snapshots are named by the local date
    }) {
      data-snapshot = { description = "Snapshot /data and expire old snapshots"; serviceConfig.ExecStart = lib.getExe snapshot; };
      data-snapshot-space = {
        description = "Drop the oldest snapshot of /data when space is low";
        serviceConfig = { ExecStart = lib.getExe space; StateDirectory = "data-snapshot-space"; };
      };
      data-scrub = {
        description = "Check every copy of everything on /data";
        # as nixpkgs' own scrub unit: a running scrub holds up shutdown
        conflicts = [ "shutdown.target" "sleep.target" ];
        before = [ "shutdown.target" "sleep.target" ];
        serviceConfig.ExecStart = lib.getExe scrub;
      };
    } // {
      "data-protection-failed@" = {
        description = "Report that %i failed";
        serviceConfig.Type = "oneshot";
        scriptArgs = "%i";
        script = ''journalctl -u "$1" -n 30 --no-pager -o cat | ${lib.getExe notify} --urgent "$1 failed"'';
      };
    };
    systemd.timers = lib.mapAttrs (_: OnCalendar: {
      wantedBy = [ "timers.target" ];
      timerConfig = { inherit OnCalendar; Persistent = true; };
    }) {
      data-snapshot = "*-*-* 03:30 ${cfg.timezone}";
      data-snapshot-space = "hourly";
      data-scrub = "Sat *-*-1..7 22:00 ${cfg.timezone}";
    };
  };
}
