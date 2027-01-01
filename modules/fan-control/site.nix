{ lib, ... }:

let
  # Each point is [ °C percent ]
  profile = lib.types.addCheck (lib.types.nonEmptyListOf (lib.types.addCheck (lib.types.listOf lib.types.ints.unsigned) (point: lib.length point == 2 && lib.last point <= 100)))
    (points: let degrees = map lib.head points; speeds = map lib.last points; in
      lib.sort lib.lessThan degrees == degrees && lib.unique degrees == degrees && lib.sort lib.lessThan speeds == speeds);
in {
  options.site.fan-control = {
    fans = lib.mkOption {
      type = lib.types.attrsOf (lib.types.submodule {
        options = {
          channel = lib.mkOption { type = lib.types.ints.between 1 6; description = "Its number on the fan chip"; };
          profile = lib.mkOption {
            type = profile;
            example = [ [ 40 30 ] [ 50 100 ] ];
            description = "Speed in percent by the hottest hard drive's temperature, rising, as [ °C percent ]; straight lines between";
          };
        };
      });
      default = { };
      description = "The fans to turn by the drives; the firmware keeps any other";
    };
    chip = lib.mkOption { type = lib.types.str; default = "it8613"; description = "The fan chip, as its driver names it"; };
    board = lib.mkOption { type = profile; default = [ [ 60 0 ] [ 75 100 ] ]; description = "The least speed by the board's temperature"; };
    processor = lib.mkOption { type = profile; default = [ [ 80 0 ] [ 95 100 ] ]; description = "The least speed by the processor's temperature"; };
  };
}
