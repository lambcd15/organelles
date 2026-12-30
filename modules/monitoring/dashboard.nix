{ lib, machines }:

# The page itself: what needs attention and each machine as it is on the first screen, then small
# graphs of how it has been, then folded sections that are only asked for when opened. In the queries, `latest` keeps the last word of a machine that is off.

let
  colours = [ "#338ced" "#e76624" "#00a888" "#d28e05" "#e24d8b" "#0aac23" ];
  good = "#0aac23"; warning = "#fbb315"; critical = "#dc3c3d"; quiet = "#6e6e6e";
  title-of = machine: if machine == "r720" then "Dell R720" else machine;

  # Each reading as last seen, dropping those whose wording has since changed
  latest = by: metric: "(last_over_time(${metric}[60d]) and tlast_over_time(${metric}[60d]) >= on(${by}) group_left() "
    + "(max by (${by}) (tlast_over_time(${metric}[60d])) - 90))";

  datasource = { type = "prometheus"; uid = "readings"; };
  target = refId: expr: { inherit refId expr datasource; };
  instant = refId: expr: target refId expr // { instant = true; range = false; format = "table"; };
  at = x: y: w: h: { gridPos = { inherit x y w h; }; };
  steps = list: { mode = "absolute"; steps = map (s: { color = lib.elemAt s 1; value = lib.elemAt s 0; }) list; };
  plain = steps [ [ null "text" ] ];
  mapping = values: [ { type = "value"; options = lib.mapAttrs (_: v: { text = lib.head v; color = lib.last v; }) values; } ];
  override = name: properties: {
    matcher = { id = "byName"; options = name; };
    properties = lib.mapAttrsToList (id: value: { inherit id value; }) properties;
  };

  # Hard to miss
  flagged = { type = "color-background"; mode = "basic"; };
  named = { mappings = mapping (lib.genAttrs machines (machine: [ (title-of machine) "text" ])); };

  this = lib.head machines;
  # Fans by where they sit, which the fan profile says for those it runs: as it is now, for the past too
  placed = fans: let profile = "last_over_time(machine_fan_profile_percent[1d] @ end())"; in
    ''label_map(${fans} * on(machine, fan) group_left(position) (max by (machine, fan, position) (${profile}) * 0 + 1)
      or label_copy(${fans} unless on(machine, fan) ${profile}, "fan", "position"), "position", "it8613 fan2", "Processor")'';

  graph = { title, targets, unit, description ? "", min ? null, overrides ? [ ] }: {
    type = "timeseries"; inherit title description datasource targets;
    fieldConfig = {
      defaults = {
        inherit unit;
        custom = { lineWidth = 1; fillOpacity = 8; showPoints = "never"; spanNulls = 180000; axisSoftMin = 0; };
      } // lib.optionalAttrs (min != null) { inherit min; };
      inherit overrides;
    };
    options = {
      legend = { displayMode = "list"; placement = "bottom"; calcs = [ ]; };
      tooltip = { mode = "multi"; sort = "desc"; };
    };
  };
  # A line for each machine, always in its own colour
  machine-colours = lib.imap0 (i: machine: override (title-of machine) {
    color = { mode = "fixed"; fixedColor = lib.elemAt colours i; };
  }) machines;
  by-machine = title: unit: expr: args: graph ({
    inherit title unit;
    targets = lib.imap0 (i: machine: target (lib.elemAt lib.upperChars i) (expr ''machine="${machine}"'')
      // { legendFormat = title-of machine; }) machines;
    overrides = machine-colours;
  } // args);
  table = { title, targets, columns, joined ? null, matrix ? null, none, description ? "", overrides ? [ ], sort ? null }: {
    type = "table"; inherit title description datasource targets;
    fieldConfig = { defaults = { noValue = none; custom = { align = "left"; minWidth = 50; }; }; overrides = [ (override "Server" named) ] ++ overrides; };
    options = { showHeader = true; cellHeight = "sm"; } // lib.optionalAttrs (sort != null) { sortBy = [ sort ]; };
    transformations = if matrix != null then [ { id = "groupingToMatrix"; options = matrix; } ] else (if joined != null then [ { id = "joinByField"; options = { byField = joined; mode = "outer"; }; } ]
      else lib.optional (lib.length targets > 1) { id = "merge"; options = { }; }) ++ [
      { id = "filterFieldsByName"; options.include.names = map lib.head columns; }
      { id = "organize"; options = {
        indexByName = lib.listToAttrs (lib.imap0 (i: c: lib.nameValuePair (lib.head c) i) columns);
        renameByName = lib.listToAttrs (map (c: lib.nameValuePair (lib.head c) (lib.last c)) columns);
      }; }
    ];
  };

  problem = what: detail: text: expr:
    ''label_set(label_copy(${expr}, "${what}", "what", "${detail}", "detail"), "problem", "${text}")'';
  problems = [
    (problem "backup" "result" "Last backup failed" "${latest "backup" "backup_last_run_ok"} == 0")
    (problem "backup" "none" "Backup overdue" ''time() > ${latest "backup" ''backup_overdue_at_seconds{counts="always"}''}'')
    (problem "backup" "none" "Backup overdue" ''time() > backup_overdue_at_seconds{counts="while on"}'')
    (problem "backup" "none" "No backup yet" "${latest "backup" "backup_expected"} unless on(backup) ${latest "backup" "backup_last_good_seconds"}")
    (problem "folder" "result" "Folder missing from backup" "${latest "backup" "backup_folder_ok"} == 0")
    (problem "storage" "state" "Storage has a fault" "${latest "machine,storage" "machine_storage_ok"} == 0")
    (problem "drive" "problem" "Drive problem" ''${latest "machine,drive" ''machine_drive_ok{problem!=""}''} >= 0'')
    (problem "storage" "none" "Nearly full" "machine_storage_used_bytes / (machine_storage_used_bytes + machine_storage_free_bytes) > 0.9")
    (problem "part" "none" "Too hot" ''machine_temperature_celsius{part="Processor"} > 85'')
    (problem "drive" "none" "Too hot" "machine_drive_temperature_celsius > 60")
    (problem "machine" "none" "Readings have stopped" "time() - node_textfile_mtime_seconds > 600")
    (problem "machine" "none" "Readings have stopped" ''up{machine="${this}"} == 0'')
    (problem "machine" "state" "Fans aren't following the drives" ''machine_fan_control{state!="Following the drives"}'')
    # silence about backups isn't good news
    ''label_set(absent(last_over_time(backup_expected[60d])), "problem", "No word on backups", "what", "any server")''
  ];
  # Said only when every check above ran and found nothing, so a broken page never says it
  all-clear = ''label_set(absent(${lib.concatMapStringsSep " or " (p: "(${p})") problems}) and on() (count(up) > 0), "problem", "Nothing needs attention")'';

  below = y: map (panel: lib.recursiveUpdate panel { gridPos.y = panel.gridPos.y + y; });

  # A machine at a glance: its figures in a strip, then bars that fill and change colour as it is pressed.
  # What it doesn't report, or can't while off, is left out.
  glance = i: machine: let
    m = ''machine="${machine}"'';
    width = 24 / lib.length machines;
    named-target = n: { name, expr, ... }: (target (lib.elemAt lib.upperChars n) expr) // { instant = true; range = false; legendFormat = name; };
    override-of = { name, unit, decimals ? 0, thresholds ? null, mappings ? null, ... }: override name ({ inherit unit decimals; }
      // lib.optionalAttrs (thresholds != null) { inherit thresholds; } // lib.optionalAttrs (mappings != null) { inherit mappings; });
    strip = [
      { name = "Now"; expr = "up{${m}}"; unit = "none"; mappings = mapping { "1" = [ "On" good ]; "0" = [ "Off" quiet ]; }; }
      { name = "On for"; expr = "time() - node_boot_time_seconds{${m}}"; unit = "s"; }
      { name = if machine == "r720" then "Power" else "Power (CPU)"; expr = "machine_power_watts{${m}}"; unit = "watt"; }
      { name = "Energy today"; expr = "sum(increase(machine_energy_joules_total{${m}}[$__range])) / 3600000"; unit = "suffix: kWh"; decimals = 2; }
    ];
    bar = warn: bad: name: unit: expr: { inherit name unit expr; thresholds = steps [ [ null good ] [ warn warning ] [ bad critical ] ]; };
    bars = [
      (bar 90 97 "CPU" "percent" ''100 * (1 - avg(rate(node_cpu_seconds_total{${m},mode="idle"}[2m]))) and on() up{${m}} == 1'')
      (bar 90 97 "Memory" "percent" "100 * (1 - node_memory_MemAvailable_bytes{${m}} / node_memory_MemTotal_bytes{${m}})")
      (bar 80 90 "Storage" "percent" "max(100 * machine_storage_used_bytes{${m}} / (machine_storage_used_bytes{${m}} + machine_storage_free_bytes{${m}}))")
      (bar 75 85 "CPU heat" "celsius" ''machine_temperature_celsius{${m},part="Processor"}'')
      (bar 50 60 "Drives" "celsius" "max(machine_drive_temperature_celsius{${m}})")
      (bar 45 50 "Exhaust" "celsius" ''machine_temperature_celsius{${m},part="Exhaust air"}'')
    ];
    field-config = shown: {
      defaults = { thresholds = plain; color.mode = "thresholds"; noValue = "–"; };
      overrides = map override-of shown;
    };
    calcs = { calcs = [ "lastNotNull" ]; values = false; fields = ""; };
  in [
    ({
      type = "stat"; title = title-of machine; inherit datasource;
      description = "Energy is for the whole of the Dell, but only spitfire's processor.";
      targets = lib.imap0 named-target strip;
      fieldConfig = field-config strip;
      timeFrom = "now/d"; hideTimeOverride = true;
      options = {
        colorMode = "value"; graphMode = "none"; justifyMode = "center"; textMode = "value_and_name"; wideLayout = false; orientation = "vertical";
        text = { titleSize = 12; valueSize = 16; }; reduceOptions = calcs;
      };
    } // at (i * width) 0 width 3)
    ({
      type = "bargauge"; title = "${title-of machine}: how hard it's working"; inherit datasource;
      description = "Storage is the fullest one, and drives the hottest one. Amber is worth a look; red needs one.";
      targets = lib.imap0 named-target bars;
      fieldConfig = lib.recursiveUpdate (field-config bars) { defaults = { min = 0; max = 100; noValue = "Off"; }; };
      options = {
        orientation = "horizontal"; displayMode = "basic"; valueMode = "text"; namePlacement = "left"; showUnfilled = true; sizing = "auto";
        text.valueSize = 14; reduceOptions = calcs;
      };
    } // at (i * width) 3 width 6)
  ];

  bytes = { unit = "bytes"; decimals = 1; };
  now = below 0 [
    (table {
      title = "Needs attention"; none = "Couldn't check: the readings aren't available";
      targets = lib.imap0 (i: expr: instant (lib.elemAt lib.upperChars i) expr) (problems ++ [ all-clear ]);
      columns = [ [ "problem" "Problem" ] [ "what" "Where" ] [ "detail" "Detail" ] [ "machine" "Seen by" ] ];
      overrides = [ (override "Problem" { "custom.minWidth" = 215; "custom.cellOptions" = flagged; color.mode = "thresholds";
        thresholds = steps [ [ null critical ] ]; mappings = mapping { "Nothing needs attention" = [ "Nothing needs attention" good ]; }; }) ]
        ++ map (name: override name { noValue = " "; }) [ "Where" "Detail" ] ++ [ (override "Seen by" (named // { noValue = " "; })) ];
    } // at 0 0 14 7)
    (table {
      title = "Backups"; none = "–"; joined = "backup";
      description = "Kept while the Dell is off. Its own backups only count as overdue while it is on: until then, they are due.";
      targets = [
        (instant "A" "max by (backup) (${latest "backup" "backup_expected"})")
        (instant "B" "1000 * max by (backup) (${latest "backup" "backup_last_good_seconds"})")
        (instant "C" ("max by (backup) ((${latest "backup" "backup_last_run_ok"} == 0) * 0 + 3 "
          + ''or ((time() > ${latest "backup" ''backup_overdue_at_seconds{counts="always"}''}) * 0 + 2) ''
          + ''or ((time() > backup_overdue_at_seconds{counts="while on"}) * 0 + 2) ''
          + ''or ((time() > ${latest "backup" ''backup_overdue_at_seconds{counts="while on"}''}) * 0 + 4) ''
          + ''or ((${latest "backup" "backup_expected"} unless on(backup) ${latest "backup" "backup_last_good_seconds"}) * 0 + 1) ''
          + "or (${latest "backup" "backup_last_good_seconds"} * 0) or (${latest "backup" "backup_last_run_ok"} * 0))"))
      ];
      columns = [ [ "backup" "Backup of" ] [ "Value #C" "State" ] [ "Value #B" "Last good backup" ] ];
      overrides = [
        (override "State" { mappings = mapping {
          "0" = [ "Good" good ]; "1" = [ "None yet" warning ]; "2" = [ "Overdue" critical ]; "3" = [ "Failed" critical ];
          "4" = [ "Due when it's on" warning ];
        }; "custom.cellOptions" = flagged; })
        (override "Last good backup" { unit = "dateTimeAsLocal"; })
      ];
    } // at 14 0 10 7)
  ] ++ lib.concatLists (lib.imap0 (i: machine: below 7 (glance i machine)) machines);
  graphs = [
    (by-machine "Power" "watt" (m: "machine_power_watts{${m}}") { description = "The whole of the Dell, but only spitfire's processor"; } // at 0 0 6 6)
    (by-machine "Processor in use" "percent" (m: ''100 * (1 - avg(rate(node_cpu_seconds_total{${m},mode="idle"}[$__rate_interval]))) and on() up{${m}} == 1'') { } // at 6 0 6 6)
    (by-machine "Processor temperature" "celsius" (m: ''machine_temperature_celsius{${m},part="Processor"}'') { } // at 12 0 6 6)
    (by-machine "Hottest drive" "celsius" (m: "max(machine_drive_temperature_celsius{${m}})") { } // at 18 0 6 6)
    (graph {
      title = "Fans"; unit = "rotrpm";
      description = "Each of ${this}'s fans, and the average of the others'. Beside the hottest drive, which ${this}'s follow.";
      targets = [ (target "A" (placed ''machine_fan_rpm{machine="${this}"}'') // { legendFormat = "${this}: {{position}}"; }) ]
        ++ lib.imap1 (i: machine: target (lib.elemAt lib.upperChars i) ''avg(machine_fan_rpm{machine="${machine}"})''
          // { legendFormat = title-of machine; }) (lib.tail machines);
      overrides = machine-colours ++ lib.zipListsWith (place: colour: override "${this}: ${place}" { color = { mode = "fixed"; fixedColor = colour; }; })
        [ "Processor" "Drive bays" "Base" ] ([ (lib.head colours) ] ++ lib.drop 2 colours);
    } // at 0 6 6 6)
    (by-machine "Memory in use" "percent" (m: "100 * (1 - node_memory_MemAvailable_bytes{${m}} / node_memory_MemTotal_bytes{${m}})") { } // at 6 6 6 6)
    (by-machine "Network" "Bps" (m: ''sum(rate(node_network_receive_bytes_total{${m},device=~"en.*|eth.*"}[$__rate_interval]) + rate(node_network_transmit_bytes_total{${m},device=~"en.*|eth.*"}[$__rate_interval]))'') { } // at 12 6 6 6)
    (by-machine "Drives, reading and writing" "Bps" (m: ''sum(rate(node_disk_read_bytes_total{${m},device=~"sd.*|nvme.*|vd.*"}[$__rate_interval]) + rate(node_disk_written_bytes_total{${m},device=~"sd.*|nvme.*|vd.*"}[$__rate_interval]))'') { } // at 18 6 6 6)
    ({
      type = "state-timeline"; title = "On and off"; inherit datasource;
      targets = lib.imap0 (i: machine: target (lib.elemAt lib.upperChars i) ''up{machine="${machine}"}'' // { legendFormat = title-of machine; }) machines;
      fieldConfig = { defaults = { mappings = mapping { "1" = [ "On" good ]; "0" = [ "Off" quiet ]; }; color = { mode = "fixed"; fixedColor = quiet; }; custom = { fillOpacity = 80; lineWidth = 0; }; }; overrides = [ ]; };
      options = { showValue = "auto"; mergeValues = true; rowHeight = 0.6; legend = { showLegend = false; displayMode = "hidden"; placement = "bottom"; }; };
    } // at 0 12 24 4)
  ];
  inside = [
    (table {
      title = "Virtual machines and containers"; none = "–"; joined = "guest";
      targets = [
        (instant "A" "max by (guest) (machine_guest_running)")
        (instant "B" "max by (guest) (machine_guest_cpu_percent)")
        (instant "C" "max by (guest) (machine_guest_cores)")
        (instant "D" "max by (guest) (machine_guest_memory_bytes)")
        (instant "E" "max by (guest) (machine_guest_memory_limit_bytes)")
      ];
      columns = [ [ "guest" "Guest" ] [ "Value #A" "State" ] [ "Value #B" "Processor" ] [ "Value #C" "Cores" ] [ "Value #D" "Memory" ] [ "Value #E" "Of" ] ];
      overrides = [
        (override "State" { mappings = mapping { "1" = [ "Running" good ]; "0" = [ "Stopped" quiet ]; }; "custom.cellOptions" = { type = "color-text"; }; })
        (override "Processor" { unit = "percent"; decimals = 0; })
        (override "Memory" bytes) (override "Of" bytes)
      ];
    } // at 0 0 12 7)
    (table {
      title = "Storage"; none = "–";
      targets = [
        (instant "A" "max by (machine, storage) (machine_storage_used_bytes)")
        (instant "B" "max by (machine, storage) (machine_storage_free_bytes)")
        (instant "C" "max by (machine, storage) (machine_storage_ok)")
      ];
      columns = [ [ "machine" "Server" ] [ "storage" "Storage" ] [ "Value #C" "State" ] [ "Value #A" "Used" ] [ "Value #B" "Free" ] ];
      overrides = [
        (override "State" { mappings = mapping { "1" = [ "Healthy" good ]; "0" = [ "Fault" critical ]; }; "custom.cellOptions" = { type = "color-text"; }; })
        (override "Used" bytes) (override "Free" bytes)
      ];
    } // at 12 0 12 7)
    (table {
      title = "Busiest programs"; none = "–"; description = "100% is one processor thread kept busy";
      targets = [ (instant "A" "max by (machine, where, process) (machine_process_cpu_percent)") (instant "B" "max by (machine, where, process) (machine_process_count)") ];
      columns = [ [ "machine" "Server" ] [ "where" "Inside" ] [ "process" "Program" ] [ "Value #A" "Processor" ] [ "Value #B" "Copies" ] ];
      sort = { displayName = "Processor"; desc = true; };
      overrides = [ (override "Processor" { unit = "percent"; decimals = 0; }) ];
    } // at 0 7 12 10)
    (table {
      title = "Addresses"; none = "–";
      targets = [ (instant "A" "machine_address") ];
      columns = [ [ "machine" "Server" ] [ "lan" "Home network" ] [ "tailscale" "Tailscale" ] ];
    } // at 12 7 12 5)
    (table {
      title = "Since it last started"; none = "–"; joined = "machine";
      description = "Energy since the last start, or since measuring began if that was later";
      targets = [
        (instant "A" "max by (machine) (machine_energy_since_start_joules) / 3600000")
        (instant "B" "max by (machine, state) (machine_idle_shutdown)")
      ];
      columns = [ [ "machine" "Server" ] [ "Value #A" "Energy" ] [ "state" "Idle shutdown" ] ];
      overrides = [ (override "Energy" { unit = "suffix: kWh"; decimals = 2; }) ];
    } // at 12 12 12 5)
  ];
  more = [
    (table {
      title = "Fan profile"; none = "–";
      description = "How hard each of ${this}'s fans is asked to run as its hottest drive warms. Set in its configuration.";
      targets = [ (instant "A" "sort_by_label_numeric(max by (celsius, position) (machine_fan_profile_percent), \"celsius\")") ];
      matrix = { columnField = "position"; rowField = "celsius"; valueField = "Value"; };
      columns = [ ];
      overrides = [
        { matcher = { id = "byType"; options = "number"; }; properties = [ { id = "unit"; value = "percent"; } ]; }
        (override "celsius\\position" { displayName = "Hottest drive"; unit = "suffix: °C"; })
      ];
    } // at 0 0 8 7)
    (graph {
      title = "Fan speed asked for"; unit = "percent"; description = "Empty while the firmware has the fans";
      targets = [ (target "A" "machine_fan_target_percent" // { legendFormat = "{{position}}"; }) ];
      overrides = lib.zipListsWith (place: colour: override place { color = { mode = "fixed"; fixedColor = colour; }; })
        [ "Drive bays" "Base" ] (lib.drop 2 colours);
    } // at 8 0 8 7)
    (graph {
      title = "Dell: exhaust and intake air"; unit = "celsius";
      targets = [ (target "A" ''machine_temperature_celsius{part=~".* air"}'' // { legendFormat = "{{part}}"; }) ];
      overrides = lib.zipListsWith (part: colour: override part { color = { mode = "fixed"; fixedColor = colour; }; })
        [ "Exhaust air" "Intake air" ] (lib.drop 2 colours);
    } // at 16 0 8 7)
    (by-machine "Speed of the 18 busiest cores" "hertz" (m: "1000000 * machine_busy_core_mhz{${m}}") { } // at 0 7 8 7)
  ];

  folded = y: title: panels: {
    type = "row"; inherit title; collapsed = true; gridPos = { x = 0; inherit y; w = 24; h = 1; };
    panels = below (y + 1) panels;
  };
  panels = now ++ below 16 graphs ++ [
    (folded 32 "Programs, virtual machines, storage and addresses" inside)
    (folded 33 "Fan profile, air temperatures and core speeds" more)
  ];
in {
  uid = "servers";
  title = "Servers";
  tags = [ ];
  editable = false;
  schemaVersion = 41;
  timezone = "browser";
  time = { from = "now-24h"; to = "now"; };
  refresh = "30s";
  graphTooltip = 1;
  templating.list = [ ];
  annotations.list = [ ];
  panels = lib.imap1 (id: panel: panel // { inherit id; } // lib.optionalAttrs (panel ? panels) {
    panels = lib.imap1 (n: inner: inner // { id = 100 * id + n; }) panel.panels;
  }) panels;
}
