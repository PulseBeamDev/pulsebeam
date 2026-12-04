{ pkgs ? import <nixpkgs> {}, targetSystem ? pkgs.stdenv.hostPlatform.system }:
if pkgs.stdenv.hostPlatform.isDarwin && targetSystem == pkgs.stdenv.hostPlatform.system then
  pkgs.runCommand "pulsebeam-macos-sdk" {} ''
    mkdir -p "$out"
    ln -s ${pkgs.apple-sdk_15.sdkroot}/* "$out/"
  ''
else
let
  # Take target libraries from the pinned binary package set. Assemble the
  # sysroot on the exec host without running target executables.
  target = if targetSystem == pkgs.stdenv.hostPlatform.system then pkgs else
    import pkgs.path { system = targetSystem; };
  # libgcc_s.so's linker script needs the compiler's private static archives too.
  gccRuntime = pkgs.buildEnv {
    name = "pulsebeam-gcc-runtime";
    paths = [ target.stdenv.cc.cc target.stdenv.cc.cc.lib ];
    pathsToLink = [ "/lib" ];
  };
in pkgs.buildEnv {
  name = "pulsebeam-linux-sdk";
  # Select concrete outputs, not glibc meta.outputsToInstall (which omits crt objects).
  paths = map toString [
    target.glibc target.glibc.dev target.linuxHeaders gccRuntime
    target.zlib target.zlib.dev
  ];
  pathsToLink = [ "/include" "/lib" ];
  postBuild = ''
    # Remote inputs dereference symlinks, so linker scripts must resolve inside
    # the staged sysroot rather than relative to their original Nix store paths.
    for name in libc.so libm.so; do
      source=$(readlink -f "$out/lib/$name")
      rm "$out/lib/$name"
      ${pkgs.gnused}/bin/sed -E 's|/nix/store/[^/]+/lib/|=/lib/|g' "$source" > "$out/lib/$name"
    done
    # LLVM's Linux sysroot search follows the conventional usr/include layout.
    mkdir -p "$out/usr" "$out/bin"
    ln -s ../include "$out/usr/include"
    ln -s ../lib "$out/usr/lib"
    ln -s ${pkgs.mold-unwrapped}/bin/mold "$out/bin/mold"
    echo '${pkgs.mold-unwrapped}/bin/mold' > "$out/mold-path"
  '';
}
