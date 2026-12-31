{
  lib,
  rustPlatform,
  callPackage,
  symlinkJoin,
  dependencies,
  makeBinaryWrapper,
  runCommandLocal,
  makeDesktopItem,
  sevenzip,
  xdg-utils,
  mpv-unwrapped,
  desktop-file-utils,
  withGui ? true,
}:
let
  version = (builtins.fromTOML (builtins.readFile ../crates/smartzip-cli/Cargo.toml)).package.version;
  native = callPackage ./native.nix { inherit rustPlatform dependencies; };
  cli = native {
    inherit version;
    gui = false;
  };
  gui = native {
    inherit version;
    gui = true;
  };
  # Media playback disables scripts and yt-dlp. Only the player executable
  # is needed, not umpv, the libmpv SDK, or the downloader's JS runtime.
  player = runCommandLocal "smartzip-player-${mpv-unwrapped.version}" { } ''
    install -Dm755 ${mpv-unwrapped}/bin/mpv "$out/bin/mpv"
  '';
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
symlinkJoin {
  name = (if withGui then "smartzip" else "smartzip-cli") + "-${version}";
  paths = [ cli ] ++ lib.optional withGui gui;
  passthru.symbols = symlinkJoin {
    name = "smartzip-symbols-${version}";
    paths = [ cli.symbols ] ++ lib.optional withGui gui.symbols;
  };
  nativeBuildInputs = [ makeBinaryWrapper ] ++ lib.optional withGui desktop-file-utils;
  postBuild = ''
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
  ''
  + ''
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
          player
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
