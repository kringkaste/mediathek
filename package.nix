{
  lib,
  rustPlatform,
  makeWrapper,
  pkg-config,
  ffmpeg,
  sqlite,
}:

let
  cargoToml = lib.importTOML ./Cargo.toml;
in
rustPlatform.buildRustPackage {
  pname = cargoToml.package.name;
  version = cargoToml.package.version;

  # Only what the build needs, so target/ and dist/ never end up in the store.
  src = lib.fileset.toSource {
    root = ./.;
    fileset = lib.fileset.unions [
      ./Cargo.toml
      ./Cargo.lock
      ./build.rs
      ./locales
      ./src
      ./config.example.toml
      ./LICENSE
    ];
  };
  cargoLock.lockFile = ./Cargo.lock;

  nativeBuildInputs = [
    makeWrapper
    pkg-config
  ];
  # nixpkgs links against its own SQLite instead of the bundled one.
  buildInputs = [ sqlite ];
  # The tests download generated videos from a local web server.
  nativeCheckInputs = [ ffmpeg ];

  # Bundle ffmpeg/ffprobe; [tools] in the config can still point elsewhere.
  postInstall = ''
    wrapProgram $out/bin/mediathek --prefix PATH : ${lib.makeBinPath [ ffmpeg ]}
    install -Dm644 config.example.toml -t $out/share/doc/mediathek
    install -Dm644 LICENSE -t $out/share/licenses/mediathek
  '';

  meta = {
    description = "TUI and services for batch-downloading videos from German-language media libraries";
    license = lib.licenses.mit;
    mainProgram = "mediathek";
    platforms = lib.platforms.linux;
  };
}
