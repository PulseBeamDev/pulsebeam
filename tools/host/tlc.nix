{ pkgs ? import <nixpkgs> {} }:
let
  version = "1.8.0";
  jar = pkgs.fetchurl {
    url = "https://github.com/tlaplus/tlaplus/releases/download/v${version}/tla2tools.jar";
    sha256 = "b6cd3c359d6b9f5ee8af6699fb8e0e87606cbbff644954fbe79fd8f4b68da6f7";
  };
in pkgs.runCommand "tlc-${version}" { nativeBuildInputs = [ pkgs.makeWrapper ]; } ''
  mkdir -p "$out/bin" "$out/share/java"
  cp ${jar} "$out/share/java/tla2tools.jar"
  makeWrapper ${pkgs.jdk25_headless}/bin/java "$out/bin/tlc" \
    --add-flags "-Xmx2g -XX:+UseParallelGC -cp $out/share/java/tla2tools.jar tlc2.TLC"
''
