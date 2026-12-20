{
  description = "saturn-selfhost desktop and microVM toolchain (libkrun >= 1.17.4, pinned)";

  # Pinned for reproducibility. libkrun 1.18.1 / libkrunfw 5.5.0 at this rev are
  # cached. (libkrun 1.15.x panics on kernel >= 6.18 — don't downgrade.)
  inputs.nixpkgs.url = "github:nixos/nixpkgs/567a49d1913ce81ac6e9582e3553dd90a955875f";
  inputs.desktop.url = "github:nixos/nixpkgs/58ac2f0e900fb9d4929b18f4e4c5864aeabeb978";

  outputs = { self, nixpkgs, desktop }:
    let
      forAllSystems = input: f:
        nixpkgs.lib.genAttrs [ "x86_64-linux" "aarch64-linux" ]
          (system: f input.legacyPackages.${system});
    in {
      packages = forAllSystems desktop (pkgs: {
        saturn-window = pkgs.stdenv.mkDerivation {
          name = "saturn-window";
          src = pkgs.lib.fileset.toSource {
            root = ./package;
            fileset = pkgs.lib.fileset.unions [
              ./package/linux-window.c ./package/health.h ./package/health.c
              ./package/health_store.h ./package/health_store.c
            ];
          };
          nativeBuildInputs = [
            pkgs.pkg-config
            (pkgs.wrapGAppsHook3.override { makeWrapper = pkgs.makeWrapper; })
          ];
          # Host Mesa can require a newer libc, leaving only the discrete GPU.
          preFixup = ''
            gappsWrapperArgs+=(--run '
              if [[ ! -v __EGL_VENDOR_LIBRARY_DIRS && ! -v __EGL_VENDOR_LIBRARY_FILENAMES &&
                    ! -v __NV_PRIME_RENDER_OFFLOAD && ! -v DRI_PRIME ]]; then
                for gpu in /sys/class/drm/renderD*/device; do
                  [[ -r $gpu/boot_vga && $(< "$gpu/boot_vga") = 1 ]] || continue
                  case $(readlink "$gpu/driver") in
                    */i915|*/xe|*/amdgpu|*/radeon|*/nouveau)
                      export __EGL_VENDOR_LIBRARY_DIRS=${pkgs.mesa}/share/glvnd/egl_vendor.d:/run/opengl-driver/share/glvnd/egl_vendor.d ;;
                  esac
                done
              fi
            ')
          '';
          buildInputs = [ pkgs.webkitgtk_4_1 ];
          buildPhase = ''
            $CC -std=gnu11 -pthread -O2 -Wall linux-window.c health.c health_store.c \
              -o saturn-window $(pkg-config --cflags --libs webkit2gtk-4.1)
          '';
          installPhase = ''
            install -Dm755 saturn-window "$out/bin/saturn-window"
          '';
        };
      });
      devShells = forAllSystems nixpkgs (pkgs:
        let
          # nixpkgs builds libkrun without virtio-blk or virtio-net, so it lacks
          # krun_add_disk (the /data block device) and krun_add_net_unixstream
          # (the passt net device that disables TSI). Enable both via make flags.
          libkrun = pkgs.libkrun.overrideAttrs (old: {
            makeFlags = (old.makeFlags or [ ]) ++ [ "BLK=1" "NET=1" ];
          });
        in {
          default = pkgs.mkShell {
            packages = [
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
