{
  mpv-unwrapped,
  pipewire,
  openal-soft,
  runCommandLocal,
  replaceDirectDependencies,
}:
let
  # Project the consumer's own Linux packages, never mix nixpkgs ABIs.
  # mpv and OpenAL use PipeWire as audio clients. The server owns the
  # devices and the session; mpv renders video itself.
  audio = runCommandLocal pipewire.name { } ''
    mkdir -p "$out"/{lib/{pipewire-0.3,spa-0.2},share/pipewire}
    cd ${pipewire}
    cp -a lib/libpipewire-0.3.so.0* "$out/lib/"
    cp -a lib/spa-0.2/{audioconvert,audiomixer,support} "$out/lib/spa-0.2/"
    cp -a share/locale "$out/share/"
    cp -a share/pipewire/client.conf "$out/share/pipewire/"
    sed -i '/^[[:space:]]*video\.convert\./d' "$out/share/pipewire/client.conf"
    for module in $(grep -oE 'libpipewire-module-[[:alnum:]_-]+' share/pipewire/client.conf); do
      cp "lib/pipewire-0.3/$module.so" "$out/lib/pipewire-0.3/"
    done
    test -s "$out/lib/pipewire-0.3/libpipewire-module-protocol-native.so"
  '';
  # Keep the original library ABI. Relocate its compiled-in client config and
  # plugin paths as well as its consumers' RUNPATHs.
  client = replaceDirectDependencies {
    drv = audio;
    replacements = [
      {
        oldDependency = pipewire;
        newDependency = builtins.placeholder "out";
      }
    ];
  };
  useClient = {
    oldDependency = pipewire;
    newDependency = client;
  };
  openal = replaceDirectDependencies {
    drv = openal-soft;
    replacements = [ useClient ];
  };
  player = replaceDirectDependencies {
    drv = mpv-unwrapped;
    replacements = [
      useClient
      {
        oldDependency = openal-soft;
        newDependency = openal;
      }
    ];
  };
  project =
    name: script:
    runCommandLocal "${name}-${mpv-unwrapped.version}" {
      inherit (mpv-unwrapped) version;
      meta = { inherit (mpv-unwrapped.meta) homepage license; };
      disallowedRequisites = [
        pipewire
        mpv-unwrapped
        openal-soft
      ];
      dontFixup = true;
    } script;
in
{
  libmpv = project "libmpv-runtime" ''
    mkdir -p "$out/lib"
    cp -a ${player}/lib/libmpv.so.2* "$out/lib/"
  '';
  mpv = project "smartzip-player" ''
    install -Dm755 ${player}/bin/mpv "$out/bin/mpv"
  '';
}
