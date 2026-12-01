{
  description = "kiln: self-hosted CI, one fresh rootless KVM VM per GitHub Actions, GitLab or Gitea job";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      forAll =
        f: nixpkgs.lib.genAttrs [ "x86_64-linux" "aarch64-linux" ] (s: f nixpkgs.legacyPackages.${s});
    in
    {
      packages = forAll (pkgs: {
        kiln = pkgs.callPackage ./nix/package.nix { };
        default = self.packages.${pkgs.stdenv.hostPlatform.system}.kiln;
      });

      nixosModules.kiln = import ./nix/module.nix self;
      nixosModules.default = self.nixosModules.kiln;

      # The VM test needs /dev/kvm on the builder.
      checks = forAll (pkgs: {
        package = self.packages.${pkgs.stdenv.hostPlatform.system}.kiln;
        module = pkgs.testers.runNixOSTest (import ./nix/test.nix self);
      });

      formatter = forAll (pkgs: pkgs.nixfmt);
    };
}
