{
  lib,
  rustPlatform,
  dependencies,
  zstd,
}:
{ gui, version }:
let
  root = ../.;
  members = (builtins.fromTOML (builtins.readFile ../Cargo.toml)).workspace.members;
  manifests = [
    ../Cargo.toml
    ../Cargo.lock
  ]
  ++ map (member: root + "/${member}/Cargo.toml") members;
  source =
    paths:
    lib.fileset.toSource {
      inherit root;
      fileset = lib.fileset.unions (manifests ++ paths);
    };
  # CLI and GUI only consume the SDK wire types; supervised SDK clients
  # run in hosts such as NAS. Missing production modules fail at compile time.
  sources =
    lib.fileset.difference (lib.fileset.unions (map (member: root + "/${member}/src") members))
      (
        lib.fileset.unions (
          [
            ../crates/smartzip-sdk/src/client
            ../crates/smartzip-sdk/src/client.rs
            ../crates/smartzip-sdk/src/stream.rs
            ../crates/smartzip-archive/src/process_contract_tests.rs
            ../crates/smartzip-encoding/src/tests.rs
            ../crates/smartzip-scanner/src/scan_tests.rs
          ]
          ++ (
            if gui then
              [
                ../crates/smartzip-cli/src
                ../crates/smartzip-gui/src/runtime/worker_tests.rs
                ../crates/smartzip-archive/src/bin
              ]
            else
              [
                ../crates/smartzip-gui/src
                ../crates/smartzip-files/src
              ]
          )
        )
      );
  pname = if gui then "smartzip-gui-native" else "smartzip-cli-native";
  common = {
    inherit version;
    inherit (dependencies) nativeBuildInputs buildInputs;
    cargoLock.lockFile = ../Cargo.lock;
    cargoBuildFlags =
      if gui then
        [
          "-p"
          "smartzip-gui"
        ]
      else
        [
          "-p"
          "smartzip-cli"
          "-p"
          "smartzip-archive"
        ];
    strictDeps = true;
    doCheck = false;
  };
  # Resolve the real manifests separately: GPUI and the CLI enable different
  # features even on shared dependencies. No local fingerprint may survive a
  # sandbox restore, where source mtimes can precede the placeholder files.
  deps = rustPlatform.buildRustPackage (
    common
    // {
      pname = "${pname}-deps";
      src = source [ ];
      postPatch = ''
        for crate in crates/*; do
          mkdir -p "$crate/src"
          case "$crate" in
            crates/smartzip-cli|crates/smartzip-gui) echo 'fn main() {}' > "$crate/src/main.rs";;
            *) touch "$crate/src/lib.rs";;
          esac
        done
        mkdir -p crates/smartzip-archive/src/bin crates/smartzip-encoding/examples
        for bin in crates/smartzip-archive/src/bin/{worker,smartzip-stream}.rs crates/smartzip-encoding/examples/name_eval.rs; do
          echo 'fn main() {}' > "$bin"
        done
      '';
      dontFixup = true;
      installPhase = ''
        rm -r target/*/release/build/smartzip-*
        mkdir -p "$out"
        tar --sort=name --mtime=@1 --owner=0 --group=0 -cf - target/release/build target/*/release/build | ${lib.getExe zstd} -T4 -1 -o "$out/target.tar.zst"
      '';
    }
  );
in
rustPlatform.buildRustPackage (
  common
  // {
    inherit pname;
    # Linux release links only: RELR replaces one relocation record per
    # relative pointer. Keep Cargo profiles and the dependency layer intact.
    NIX_LDFLAGS = "-z pack-relative-relocs";
    # Keep symbolization possible without shipping Rust's long mangled
    # names in each install. The debug link carries a basename and CRC,
    # never a Nix store reference to the separate output.
    outputs = [
      "out"
      "symbols"
    ];
    postInstall = ''
      mkdir -p "$symbols"
      for bin in "$out/bin/"*; do
        table="$symbols/''${bin##*/}.debug"
        "$OBJCOPY" --only-keep-debug "$bin" "$table"
        "$OBJCOPY" --strip-unneeded --add-gnu-debuglink="$table" "$bin"
      done
    '';
    # std source paths in panic locations can pull a development sysroot into every host.
    disallowedReferences = [
      rustPlatform.rust.rustc
      rustPlatform.rust.cargo
    ];
    src = source (
      [
        sources
        ../crates/smartzip-encoding/model/profile.bin
        ../resources/file-types.json
      ]
      ++ lib.optionals gui [
        ../resources/icons/actions
        ../resources/icons/files
        ../resources/fonts/NotoSansCJKsc-Regular.otf
      ]
    );
    postPatch = ''
      mkdir -p crates/smartzip-encoding/examples
      touch crates/smartzip-encoding/examples/name_eval.rs
    ''
    + lib.optionalString (!gui) ''
      mkdir -p crates/smartzip-files/src
      echo 'compile_error!("smartzip-files is not a CLI dependency");' > crates/smartzip-files/src/lib.rs
    '';
    preBuild = ''
      ${lib.getExe zstd} -dc ${deps}/target.tar.zst | tar -xf -
      # cargoSetupHook gives vendored files new mtimes, invalidating build scripts.
      find "$NIX_BUILD_TOP/$(stripHash "$cargoDeps")" -exec touch -d @1 {} +
    '';
  }
)
