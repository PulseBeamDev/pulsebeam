{ pkgs ? import <nixpkgs> {} }:
let
  # Chromium does not provide its GN Rust host-tool package for Linux ARM64.
  cxxbridge = pkgs.rustPlatform.buildRustPackage rec {
    pname = "cxxbridge-cmd";
    version = "1.0.205";
    src = pkgs.fetchurl {
      name = "${pname}-${version}.tar.gz";
      url = "https://static.crates.io/crates/${pname}/${pname}-${version}.crate";
      sha256 = "54a486ed16a3f2a053fe7f5b98db4c1a59846a23e8cb9e49f9d1bd48830d51a2";
    };
    cargoHash = "sha256-EivjOBEm3C46dv5uxRul6QbHKKfH9zNvlNN+wOIVFRo=";
  };
  inherit (pkgs.stdenv) hostPlatform;
in pkgs.buildEnv {
  name = "pulsebeam-webrtc-host-tools";
  paths = with pkgs; [
    python3 pkg-config perl bash coreutils findutils gawk gnugrep gnused patch
  ] ++ lib.optionals hostPlatform.isLinux [ bubblewrap util-linux glib.dev ]
    ++ lib.optionals (hostPlatform.isLinux && hostPlatform.isAarch64) [ cxxbridge ];
  pathsToLink = [ "/bin" ];
  postBuild = ''
    printf '%s\n' "$out/bin" > "$out/host-bin"
  '';
}
