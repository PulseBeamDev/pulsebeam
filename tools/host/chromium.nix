{ pkgs ? import <nixpkgs> {} }:
let
  fonts = pkgs.makeFontsConf { fontDirectories = [ pkgs.dejavu_fonts ]; };
in pkgs.writeShellScriptBin "chromium" ''
  # NativeLink workers do not expose the host's Fontconfig configuration.
  export FONTCONFIG_FILE=${fonts}
  exec ${pkgs.chromium}/bin/chromium "$@"
''
