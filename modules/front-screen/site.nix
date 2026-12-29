{ lib, ... }:

{
  options.site.front-screen.time-zone = lib.mkOption {
    type = lib.types.str;
    default = "UTC";
    example = "Australia/Sydney";
    description = "Time zone of the clock on a server's front screen; the servers themselves keep UTC";
  };
}
