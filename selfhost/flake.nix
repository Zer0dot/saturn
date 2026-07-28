{
  description = "saturn-selfhost microVM toolchain (libkrun >= 1.17.4, pinned)";

  # Pinned for reproducibility. libkrun 1.18.1 / libkrunfw 5.5.0 at this rev are
  # cached. krunvm 0.2.6's upstream package is currently broken: its postInstall
  # copies registries.conf + policy.json from buildah's source, which newer
  # buildah no longer ships, so the build fails. krunvm reads those two files
  # from its own share dir (its postPatch repoints "etc/containers" →
  # "share/krunvm/containers"), so we override postInstall to generate valid
  # ones in place. (libkrun 1.15.x panics on kernel >= 6.18 — don't downgrade.)
  inputs.nixpkgs.url = "github:nixos/nixpkgs/567a49d1913ce81ac6e9582e3553dd90a955875f";

  outputs = { self, nixpkgs }:
    let
      forAllSystems = f:
        nixpkgs.lib.genAttrs [ "x86_64-linux" "aarch64-linux" ]
          (system: f nixpkgs.legacyPackages.${system});
    in {
      devShells = forAllSystems (pkgs:
        let
          # nixpkgs builds libkrun without virtio-blk or virtio-net, so it lacks
          # krun_add_disk (the /data block device) and krun_add_net_unixstream
          # (the passt net device that disables TSI). Enable both via make flags.
          libkrun = pkgs.libkrun.overrideAttrs (old: {
            makeFlags = (old.makeFlags or [ ]) ++ [ "BLK=1" "NET=1" ];
          });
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
              pkgs.e2fsprogs # mkfs.ext4/e2fsck/resize2fs for the /data block image
              pkgs.passt # userspace net backend (disables TSI, isolates loopback)
            ];

            # Build inputs for `cargo build -p saturn-selfhost --features libkrun`.
            # krun-sys bindgens against libkrun.h (needs libclang) and locates +
            # links libkrun via pkg-config; its setup hook puts libkrun's .pc
            # (from buildInputs) on PKG_CONFIG_PATH.
            nativeBuildInputs = [ pkgs.pkg-config ];
            buildInputs = [ libkrun ];
            LIBCLANG_PATH = "${pkgs.llvmPackages.libclang.lib}/lib";
            # libkrun.h plus the libc headers bindgen's libclang needs (its builtin
            # inttypes.h #include_next's the glibc one, absent without this).
            BINDGEN_EXTRA_CLANG_ARGS =
              "-I${pkgs.lib.getDev libkrun}/include -isystem ${pkgs.glibc.dev}/include";
            # So the built binary finds libkrun.so (which pulls in libkrunfw) at run time.
            LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath [ libkrun ];
          };
        });
    };
}
