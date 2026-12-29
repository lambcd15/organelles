{ lib, ... }:

let
  hour = default: description: lib.mkOption {
    type = lib.types.strMatching "([01][0-9]|2[0-3]):[0-5][0-9]";
    inherit default description;
  };
in {
  options.site.front-screen = {
    time-zone = lib.mkOption {
      type = lib.types.str;
      default = "UTC";
      example = "Australia/Sydney";
      description = "Time zone of a server's front screen; the servers themselves keep UTC";
    };
    brightness = lib.mkOption {
      type = lib.types.ints.between 10 100;
      default = 60;
      description = "Percent the pages are darkened to; the panel has no known command for its own brightness";
    };
    lit = {
      from = hour "06:00" "When the front screen comes on each day, in its time zone";
      until = hour "21:00" "When the front screen goes off; the same time as `from` keeps it always on";
    };
  };
}
