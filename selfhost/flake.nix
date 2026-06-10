{
  description = "saturn-selfhost microVM toolchain (libkrun >= 1.17.4, pinned)";

  # Pinned for reproducibility. libkrun 1.17.4 / libkrunfw 5.3.0 at this rev are
  # cached. krunvm 0.2.4's upstream package is currently broken: its postInstall
  # copies registries.conf + policy.json from buildah's source, which newer
  # buildah no longer ships, so the build fails. krunvm reads those two files
  # from its own share dir (its postPatch repoints "etc/containers" →
  # "share/krunvm/containers"), so we override postInstall to generate valid
  # ones in place. (libkrun 1.15.x panics on kernel >= 6.18 — don't downgrade.)
  inputs.nixpkgs.url = "github:nixos/nixpkgs/a799d3e3886da994fa307f817a6bc705ae538eeb";

  outputs = { self, nixpkgs }:
    let
      forAllSystems = f:
        nixpkgs.lib.genAttrs [ "x86_64-linux" "aarch64-linux" ]
          (system: f nixpkgs.legacyPackages.${system});
    in {
      devShells = forAllSystems (pkgs:
        let
          krunvm = pkgs.krunvm.overrideAttrs (_: {
            postInstall = ''
              mkdir -p $out/share/krunvm/containers
              printf '%s\n' 'unqualified-search-registries = ["docker.io"]' \
                > $out/share/krunvm/containers/registries.conf
              printf '%s\n' '{"default":[{"type":"insecureAcceptAnything"}]}' \
                > $out/share/krunvm/containers/policy.json
            '';
          });
        in {
          default = pkgs.mkShell {
            packages = [
              krunvm
              pkgs.buildah
              pkgs.skopeo
              pkgs.crun
              pkgs.openssl
              pkgs.iproute2
              pkgs.curl
            ];
          };
        });
    };
}
