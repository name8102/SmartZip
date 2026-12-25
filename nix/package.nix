{
  lib,
  rustPlatform,
  dependencies,
  makeWrapper,
  makeDesktopItem,
  sevenzip,
  xdg-utils,
  mpv,
  desktop-file-utils,
  withGui ? true,
}:
let
  root = ../.;
  archiveTypes = builtins.fromJSON (builtins.readFile ../resources/file-types.json);
  desktop = makeDesktopItem {
    name = "org.smartzip.SmartZip";
    desktopName = "SmartZip";
    icon = "org.smartzip.SmartZip";
    comment = "Extract and browse archives";
    exec = "smartzip-gui -- %F";
    terminal = false;
    categories = [
      "Utility"
      "Archiving"
    ];
    mimeTypes = map (format: format.mime) archiveTypes;
    actions.QuickExtract = {
      name = "Quick extract with SmartZip";
      exec = "smartzip-gui --quick-extract -- %F";
    };
  };
in
rustPlatform.buildRustPackage {
  pname = if withGui then "smartzip" else "smartzip-cli";
  version = (builtins.fromTOML (builtins.readFile ../crates/smartzip-cli/Cargo.toml)).package.version;
  src = lib.fileset.toSource {
    inherit root;
    fileset = lib.fileset.unions [
      ../Cargo.toml
      ../Cargo.lock
      ../rust-toolchain.toml
      ../crates
      ../resources
      ../LICENSE
    ];
  };
  cargoLock.lockFile = ../Cargo.lock;
  cargoBuildFlags = [
    "-p"
    "smartzip-cli"
    "-p"
    "smartzip-archive"
  ]
  ++ lib.optionals withGui [
    "-p"
    "smartzip-gui"
  ];
  strictDeps = true;
  nativeBuildInputs =
    dependencies.nativeBuildInputs ++ [ makeWrapper ] ++ lib.optional withGui desktop-file-utils;
  buildInputs = dependencies.buildInputs;
  # The package smoke check exercises the installed wrappers and real backend.
  # Workspace tests remain available through `nix develop -c cargo test --workspace --locked`.
  doCheck = false;
  postInstall = ''
    for program in smartzip smartzip-archive-worker smartzip-stream; do
      test -x "$out/bin/$program"
    done
    mkdir -p "$out/share/licenses" "$out/lib/smartzip"
    install -Dm644 ${../LICENSE} "$out/share/licenses/smartzip/LICENSE"
    ln -s ${sevenzip}/lib/smartzip/7z.so "$out/lib/smartzip/7z.so"
    ln -s ${sevenzip}/share/licenses/7zip "$out/share/licenses/7zip"
    mkdir -p "$out/share/smartzip"
    ln -s ${sevenzip}/share/smartzip/7zip-source.tar.xz "$out/share/smartzip/"
    test -s "$out/lib/smartzip/7z.so"
    cmp ${./sevenzip-source.json} "$out/share/licenses/7zip/source.json"
    test -s "$out/share/smartzip/7zip-source.tar.xz"
  ''
  + lib.optionalString withGui ''
    test -x "$out/bin/smartzip-gui"
    install -Dm644 ${../resources/icons/SmartZip.png} "$out/share/icons/hicolor/512x512/apps/org.smartzip.SmartZip.png"
    install -Dm644 ${../resources/icons/SmartZip.svg} "$out/share/icons/hicolor/scalable/apps/org.smartzip.SmartZip.svg"
    install -Dm644 ${../resources/fonts/OFL.txt} "$out/share/licenses/smartzip/NotoSansCJK-OFL.txt"
    install -Dm644 ${desktop}/share/applications/*.desktop \
      "$out/share/applications/org.smartzip.SmartZip.desktop"
    desktop-file-validate "$out/share/applications/org.smartzip.SmartZip.desktop"
  '';
  postFixup = ''
    wrapProgram "$out/bin/smartzip-stream" --set SMARTZIP_7Z_LIBRARY "${sevenzip}/lib/smartzip/7z.so"
    wrapProgram "$out/bin/smartzip" \
      --set SMARTZIP_7Z_LIBRARY "$out/lib/smartzip/7z.so" \
      --set SMARTZIP_ARCHIVE_WORKER "$out/bin/smartzip-archive-worker"
  ''
  + lib.optionalString withGui ''
    wrapProgram "$out/bin/smartzip-gui" \
      --set SMARTZIP_7Z_LIBRARY "$out/lib/smartzip/7z.so" \
      --set SMARTZIP_ARCHIVE_WORKER "$out/bin/smartzip-archive-worker" \
      --set SMARTZIP_GUI_LAUNCHER "$out/bin/smartzip-gui" \
      --suffix PATH : ${
        lib.makeBinPath [
          xdg-utils
          desktop-file-utils
          mpv
        ]
      } \
      --prefix LD_LIBRARY_PATH : "/run/opengl-driver/lib:${dependencies.libraryPath}"
  '';
  meta = {
    description = "Archive detection, extraction and browsing with CLI and GUI";
    homepage = "https://github.com/name8102/SmartZip";
    license = lib.licenses.mit;
    mainProgram = "smartzip";
    platforms = lib.platforms.linux;
  };
}
