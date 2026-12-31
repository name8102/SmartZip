{
  description = "SmartZip CLI, desktop application and development environment";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      rust-overlay,
    }:
    let
      linuxSystems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      systems = linuxSystems ++ [
        "aarch64-darwin"
        "x86_64-darwin"
      ];
      forAllSystems = nixpkgs.lib.genAttrs systems;
      projectFor =
        system:
        let
          pkgs = import nixpkgs {
            inherit system;
            # RAR decoding and its assembler carry non-free licenses.
            config.allowUnfreePredicate =
              pkg:
              builtins.elem (nixpkgs.lib.getName pkg) [
                "7zz"
                "uasm"
                "smartzip-sevenzip"
              ];
            overlays = [ rust-overlay.overlays.default ];
          };
          toolchain = (builtins.fromTOML (builtins.readFile ./rust-toolchain.toml)).toolchain;
          rustMinimal = pkgs.rust-bin.stable.${toolchain.channel}.minimal;
          rustToolchain = mkToolchain [ ];
          mkToolchain =
            extra:
            rustMinimal.override {
              extensions =
                toolchain.components
                ++ extra
                ++ [
                  "rust-src"
                  "rust-analyzer"
                ];
            };
          rustPlatform = pkgs.makeRustPlatform {
            cargo = rustMinimal;
            rustc = rustMinimal;
          };
          dependencies = import ./nix/dependencies.nix { inherit pkgs; };
          sevenzip = pkgs.callPackage ./nix/sevenzip.nix { };
          smartzip = pkgs.callPackage ./nix/package.nix { inherit dependencies rustPlatform sevenzip; };
        in
        {
          inherit
            pkgs
            dependencies
            smartzip
            sevenzip
            mkToolchain
            rustToolchain
            ;
        };
    in
    {
      lib.mediaRuntime = pkgs: pkgs.callPackage ./nix/media-runtime.nix { };

      packages = forAllSystems (
        system:
        let
          project = projectFor system;
        in
        {
          sevenzip = project.sevenzip;
        }
        // nixpkgs.lib.optionalAttrs (builtins.elem system linuxSystems) {
          default = project.smartzip;
          smartzip = project.smartzip;
          smartzip-cli = project.smartzip.override { withGui = false; };
        }
      );

      apps = nixpkgs.lib.genAttrs linuxSystems (
        system:
        let
          package = self.packages.${system}.smartzip;
          app = executable: {
            type = "app";
            program = "${package}/bin/${executable}";
            meta.description = "Run ${executable}";
          };
        in
        {
          default = app "smartzip";
          smartzip = app "smartzip";
          smartzip-gui = app "smartzip-gui";
        }
      );

      devShells = forAllSystems (
        system:
        let
          inherit (projectFor system)
            pkgs
            dependencies
            rustToolchain
            mkToolchain
            sevenzip
            ;
          shell =
            compiler:
            pkgs.mkShell {
              nativeBuildInputs = dependencies.nativeBuildInputs;
              buildInputs = dependencies.buildInputs;
              packages = with pkgs; [
                compiler
                just
                python314
                git
                ripgrep
                _7zz-rar
                zip
                unzip
              ];
              SMARTZIP_7Z_LIBRARY = "${sevenzip}/lib/smartzip/${sevenzip.libraryName}";
              shellHook = ''
                export CARGO_TARGET_DIR="''${CARGO_TARGET_DIR:-$PWD/target/nix}"
              ''
              + pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isLinux ''
                # GPUI loads graphics libraries at runtime; GPU drivers belong to the host.
                export LD_LIBRARY_PATH="/run/opengl-driver/lib:${dependencies.libraryPath}"
              '';
            };
        in
        {
          default = shell rustToolchain;
          coverage = shell (mkToolchain [ "llvm-tools-preview" ]);
        }
      );

      checks = nixpkgs.lib.genAttrs linuxSystems (
        system:
        let
          inherit (projectFor system) pkgs smartzip;
        in
        {
          smoke =
            pkgs.runCommand "smartzip-nix-smoke"
              {
                nativeBuildInputs = [
                  smartzip
                  pkgs._7zz-rar
                ];
              }
              ''
                export HOME="$TMPDIR/home"
                export XDG_CONFIG_HOME="$HOME/config"
                export XDG_DATA_HOME="$HOME/data"
                export XDG_CACHE_HOME="$HOME/cache"
                mkdir -p "$HOME" "$TMPDIR/input"
                # 7zz only creates the test fixture; SmartZip uses its native library.
                printf 'SmartZip Nix smoke test\n' > "$TMPDIR/input/payload.txt"
                7zz a "$TMPDIR/archive.zip" "$TMPDIR/input/payload.txt" > /dev/null
                smartzip --version
                smartzip doctor --json > "$TMPDIR/doctor.json"
                smartzip list "$TMPDIR/archive.zip" --json > "$TMPDIR/list.json"
                smartzip test "$TMPDIR/archive.zip" --json > "$TMPDIR/test.json"
                smartzip extract "$TMPDIR/archive.zip" --output "$TMPDIR/output" \
                  --non-interactive --on-conflict rename --suspicious-encoding accept --json \
                  > "$TMPDIR/extract.json"
                cmp "$TMPDIR/input/payload.txt" "$(find "$TMPDIR/output" -name payload.txt -type f)"
                mkdir -p "$out"
                cp "$TMPDIR/"{doctor,list,test,extract}.json "$out/"
              '';
        }
      );

      formatter = forAllSystems (system: nixpkgs.legacyPackages.${system}.nixfmt);
    };
}
