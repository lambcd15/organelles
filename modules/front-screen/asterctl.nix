{ lib, rustPlatform, fetchFromGitHub, pkg-config, udev }:

rustPlatform.buildRustPackage {
  pname = "asterctl";
  version = "0.2.0";

  src = fetchFromGitHub {
    owner = "zehnm";
    repo = "aoostar-rs";
    rev = "078dc267d0b7a152feef8fdde304b880f64ee9fb"; # v0.2.0
    hash = "sha256-EyWIUNL7KPvvgXZWRshMzet/pmIw1j/anXdWe9so2bk=";
  };

  cargoHash = "sha256-YgUt2Vy4i/Y6lHAaXHALsZKENsCZxlItPbwRynzPA3M=";
  cargoBuildFlags = [ "-p" "asterctl" "--bin" "asterctl" ];

  nativeBuildInputs = [ pkg-config ];
  buildInputs = [ udev ];

  meta = {
    description = "Control the front screen of the AOOSTAR WTR MAX and GEM12+ PRO";
    homepage = "https://github.com/zehnm/aoostar-rs";
    license = with lib.licenses; [ mit asl20 ];
    mainProgram = "asterctl";
    platforms = lib.platforms.linux;
  };
}
