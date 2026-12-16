{
  description = "PulseBeam native SDK; Bazel owns language tools and application workflows";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.11";

  # 26.11 drops Intel Macs and its libm raises the CLI's Linux glibc floor.
  inputs.deployment.url = "github:NixOS/nixpkgs/nixos-26.05";

  outputs = { nixpkgs, deployment, ... }: {
    packages = nixpkgs.lib.genAttrs [ "x86_64-linux" "aarch64-linux" "x86_64-darwin" "aarch64-darwin" ] (system: {
      default = import ./sdk.nix {
        pkgs = import (if system == "aarch64-darwin" then nixpkgs else deployment) { inherit system; };
      };
    });
  };
}
