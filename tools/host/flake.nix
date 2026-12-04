{
  description = "PulseBeam native SDK; Bazel owns language tools and application workflows";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.05";

  outputs = { nixpkgs, ... }: {
    packages = nixpkgs.lib.genAttrs [ "x86_64-linux" "aarch64-linux" "x86_64-darwin" "aarch64-darwin" ] (system: {
      default = import ./sdk.nix { pkgs = import nixpkgs { inherit system; }; };
    });
  };
}
