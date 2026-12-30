{ rustPlatform, pkg-config, sqlite }:

# Written by tecosaur
rustPlatform.buildRustPackage {
  pname = "sendoff";
  version = "0.1.0";
  src = ./sendoff;
  cargoLock.lockFile = ./sendoff/Cargo.lock;
  # nixpkgs has libsqlite3-sys link the packaged library, not its bundled copy
  nativeBuildInputs = [ pkg-config ];
  buildInputs = [ sqlite ];
  meta.mainProgram = "sendoff";
}
