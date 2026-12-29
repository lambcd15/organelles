{ lib, ... }:

{
  options.site.drive-health.report-at = lib.mkOption {
    type = lib.types.str;
    default = "Mon 07:00";
    example = "Mon 07:00 Australia/Sydney";
    description = "When the drive report is sent, as systemd's OnCalendar takes it; without a time zone it is UTC";
  };
}
