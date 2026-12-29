#!/usr/bin/env bash
# Build the macOS (Apple Silicon) self-host artifact: a vendored tarball bundling
# saturn-selfhost + libkrun.dylib (NET=1 BLK=1) + libkrunfw.5.dylib + gvproxy +
# mkfs.ext4, ad-hoc codesigned with the hypervisor entitlement.
#
# Runs ONLY on a macOS arm64 host (CI: macos-15) — it links Hypervisor.framework
# dylibs and calls install_name_tool/otool/codesign. On any other platform it
# refuses to build; `--print-plan` still works everywhere as a cheap smoke check.
#
# Env overrides:
#   OUT_DIR    artifact destination        (default: <repo>/dist)
#   BUILD_DIR  scratch + caches            (default: <repo>/selfhost/package/.build-mac)
#   CARGO_TARGET_DIR  honored if set       (default: <repo>/target)
set -euo pipefail
trap 'echo "ERROR: build-macdir.sh failed at line ${LINENO} (exit $?)" >&2' ERR

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
# shellcheck source=versions.env
source "${SCRIPT_DIR}/versions.env"

OUT_DIR="${OUT_DIR:-${REPO_ROOT}/dist}"
BUILD_DIR="${BUILD_DIR:-${SCRIPT_DIR}/.build-mac}"
PREFIX="${BUILD_DIR}/prefix"
DIST="${BUILD_DIR}/saturn"
TARGET_DIR="${CARGO_TARGET_DIR:-${REPO_ROOT}/target}"

# The vendored dylib majors, mirroring each upstream Makefile's Darwin naming:
# libkrun.$(ABI).dylib / libkrunfw.$(ABI).dylib, plus the base symlink upstream
# installs (libkrun.dylib -> …). krun-sys links via pkg-config `-lkrun`, so the
# binary's install-name reference is whatever the built dylib carried (cargo's
# @rpath/libkrun.dylib by default) — keeping BOTH names in lib/ resolves it
# regardless. libkrun dlopens libkrunfw by its soname.
KRUN_DYLIB="libkrun.1.dylib"
KRUN_BASE="libkrun.dylib"
KRUN_RTC_PATCH="${SCRIPT_DIR}/libkrun-pl031-realtime.patch"
KRUN_SRC="${BUILD_DIR}/libkrun-${LIBKRUN_REF}"
# The glibc linked into libkrun's guest init, recorded in the cached prefix.
GLIBC_NOTICE="${PREFIX}/glibc"
KRUNFW_DYLIB="libkrunfw.5.dylib"
KRUNFW_BASE="libkrunfw.dylib"

# Only /usr/lib and /System are allowed as out-of-bundle dylib sources (the macOS
# analog of the Linux glibc denylist): everything else must resolve in-bundle.
SYSTEM_PREFIX_RE='^(/usr/lib/|/System/)'

# --- stages ------------------------------------------------------------------

require_macos_arm64() {
    if [ "$(uname -s)" != "Darwin" ] || [ "$(uname -m)" != "arm64" ]; then
        echo "ERROR: build-macdir.sh builds only on macOS arm64 (got $(uname -s)/$(uname -m))." >&2
        echo "       Use --print-plan to smoke-check the stage list on any host." >&2
        exit 1
    fi
    for tool in clang make curl shasum install_name_tool otool codesign git cargo python3; do
        command -v "${tool}" >/dev/null 2>&1 ||
            { echo "ERROR: required tool '${tool}' not found on PATH" >&2; exit 1; }
    done
    # libkrun cross-compiles a Linux+FreeBSD sysroot with the LLVM linker.
    command -v ld64.lld >/dev/null 2>&1 || command -v lld >/dev/null 2>&1 ||
        { echo "ERROR: lld not found — 'brew install lld' (libkrun cross-link)" >&2; exit 1; }
}

# sha256 check that works with either shasum (macOS) — the Linux script's
# `sha256sum -c` is not present by default on a mac host. A mismatch deletes
# the file, so the next run downloads it again.
verify_sha256() {
    local file="$1" want="$2"
    local got
    got="$(shasum -a 256 "${file}" | awk '{print $1}')"
    if [ "${got}" != "${want}" ]; then
        echo "ERROR: sha256 mismatch for ${file}: got ${got}, want ${want}" >&2
        rm -f "${file}"
        exit 1
    fi
}

# libkrunfw: extract the prebuilt kernel.c tarball and let its shipped Makefile
# run the Darwin clang link (SONAME_Darwin is empty → plain -shared on kernel.c).
# The tarball already carries kernel.c, so `make` never invokes build_on_krunvm.sh.
stage_libkrunfw() {
    echo "→ libkrunfw ${LIBKRUNFW_VERSION} (prebuilt kernel.c → dylib)"
    if compgen -G "${PREFIX}/lib/${KRUNFW_DYLIB}" >/dev/null; then return 0; fi
    local tgz="${BUILD_DIR}/libkrunfw-prebuilt-${MAC_ARCH}.tgz"
    [ -f "${tgz}" ] || curl -fL --retry 3 --retry-all-errors -o "${tgz}" "${LIBKRUNFW_PREBUILT_URL}"
    verify_sha256 "${tgz}" "${LIBKRUNFW_PREBUILT_SHA256}"
    rm -rf "${BUILD_DIR}/libkrunfw-src"
    mkdir -p "${BUILD_DIR}/libkrunfw-src"
    tar -xzf "${tgz}" -C "${BUILD_DIR}/libkrunfw-src" --strip-components=1
    make -C "${BUILD_DIR}/libkrunfw-src"
    make -C "${BUILD_DIR}/libkrunfw-src" PREFIX="${PREFIX}" install
}

# libkrun: build from source with NET=1 BLK=1. Its Makefile cross-compiles a
# Linux sysroot (needs lld) and installs libkrun.<abi>.dylib + symlinks. Key the
# stamp on the flag set so a recipe change invalidates the warm cache.
# bindgen (in libkrun's crates AND our krun-sys dep) dlopens libclang.dylib,
# which isn't on dyld's default search path on macOS; its build scripts load it
# via @rpath at RUN time and DYLD_* env can't reach them (SIP strips it across
# /usr/bin/make). ~/lib is on dyld's built-in fallback path, so a symlink there
# is the reliable delivery. Must run unconditionally: stage_cargo needs it even
# when stage_libkrun is stamp-skipped by a warm cache.
stage_libclang() {
    if [ -z "${LIBCLANG_PATH:-}" ]; then
        local xcp; xcp="$(xcode-select -p)"
        for d in "${xcp}/Toolchains/XcodeDefault.xctoolchain/usr/lib" "${xcp}/usr/lib" \
                 "$(brew --prefix llvm 2>/dev/null)/lib"; do
            if [ -f "${d}/libclang.dylib" ]; then export LIBCLANG_PATH="${d}"; break; fi
        done
        [ -n "${LIBCLANG_PATH:-}" ] || { echo "ERROR: libclang.dylib not found — install Xcode CLT or brew install llvm" >&2; exit 1; }
    fi
    if [ ! -e "${HOME}/lib/libclang.dylib" ]; then
        mkdir -p "${HOME}/lib"
        ln -sf "${LIBCLANG_PATH}/libclang.dylib" "${HOME}/lib/libclang.dylib"
    fi
    echo "→ libclang: ${LIBCLANG_PATH}"
}

libkrun_stamp() {
    local digest
    digest="$(shasum -a 256 "${KRUN_RTC_PATCH}")" || return 1
    printf '%s BLK=1 NET=1 PL031=%s\n' "${LIBKRUN_REF}" "${digest%% *}"
}

clone_libkrun() {
    rm -rf "${KRUN_SRC}"
    git clone --depth 1 --branch "${LIBKRUN_REF}" "${LIBKRUN_REPO}" "${KRUN_SRC}"
    git -C "${KRUN_SRC}" apply "${KRUN_RTC_PATCH}"
}

stage_libkrun() {
    echo "→ libkrun ${LIBKRUN_REF} (source, BLK=1 NET=1)"
    local stamp="${BUILD_DIR}/libkrun.stamp"
    local key
    key="$(libkrun_stamp)"
    if [ -f "${GLIBC_NOTICE}/source.txt" ] && [ -f "${stamp}" ] && [ "$(cat "${stamp}")" = "${key}" ]; then
        # The license notices read the source even when the build is cached.
        [ -d "${KRUN_SRC}" ] || clone_libkrun
        return 0
    fi
    clone_libkrun
    # libkrun's Makefile expects cargo output at <src>/target; an inherited
    # CARGO_TARGET_DIR (the wrapper sets one for OUR crate) breaks its copy.
    env -u CARGO_TARGET_DIR make -C "${KRUN_SRC}" BLK=1 NET=1 PREFIX="${PREFIX}"
    env -u CARGO_TARGET_DIR make -C "${KRUN_SRC}" install BLK=1 NET=1 PREFIX="${PREFIX}"
    # libkrun's Makefile unpacks Debian's libc6 into this sysroot.
    local glibc_doc="${KRUN_SRC}/linux-sysroot/usr/share/doc/libc6"
    mkdir -p "${GLIBC_NOTICE}"
    cp "${glibc_doc}/copyright" "${GLIBC_NOTICE}/copyright"
    gzip -dc "${glibc_doc}/changelog.Debian.gz" |
        awk -F'[()]' 'NR == 1 { print "https://snapshot.debian.org/package/glibc/" $2 "/" }' \
            >"${GLIBC_NOTICE}/source.txt"
    echo "${key}" >"${stamp}"
}

# gvproxy: prebuilt darwin binary, sha-pinned (the asset is named gvproxy-darwin
# for both arches). It is a self-contained Go binary — no dylib deps to bundle.
stage_gvproxy() {
    echo "→ gvproxy ${GVPROXY_VERSION} (prebuilt)"
    local bin="${BUILD_DIR}/gvproxy-${GVPROXY_VERSION}"
    [ -f "${bin}" ] || curl -fL --retry 3 --retry-all-errors -o "${bin}" "${GVPROXY_URL}"
    verify_sha256 "${bin}" "${GVPROXY_SHA256}"
    chmod +x "${bin}"
}

# mkfs.ext4 from e2fsprogs, built from source: Homebrew's binary links
# non-self-contained dylibs, so bundle a from-source build instead. The build
# tree emits misc/mke2fs; mkfs.ext4 is created only by `make install` (a link to
# mke2fs). mke2fs run as argv[0]=mkfs.ext4 auto-selects ext4, so the packaged
# copy is mke2fs itself under that name. Stamp keyed on version so a bump rebuilds.
stage_e2fsprogs() {
    echo "→ e2fsprogs ${E2FSPROGS_VERSION} (source → mke2fs + e2fsck + resize2fs)"
    local stamp="${BUILD_DIR}/e2fsprogs.stamp"
    local built="${BUILD_DIR}/e2fsprogs-build/misc/mke2fs"
    local fsck="${BUILD_DIR}/e2fsprogs-build/e2fsck/e2fsck"
    local resize="${BUILD_DIR}/e2fsprogs-build/resize/resize2fs"
    if [ -f "${stamp}" ] && [ "$(cat "${stamp}")" = "${E2FSPROGS_VERSION}" ] &&
        [ -f "${built}" ] && [ -f "${fsck}" ] && [ -f "${resize}" ]; then return 0; fi
    local tgz="${BUILD_DIR}/e2fsprogs-${E2FSPROGS_VERSION}.tar.gz"
    [ -f "${tgz}" ] || curl -fL --retry 3 --retry-all-errors -o "${tgz}" "${E2FSPROGS_URL}"
    verify_sha256 "${tgz}" "${E2FSPROGS_SHA256}"
    rm -rf "${BUILD_DIR}/e2fsprogs-src" "${BUILD_DIR}/e2fsprogs-build"
    mkdir -p "${BUILD_DIR}/e2fsprogs-src" "${BUILD_DIR}/e2fsprogs-build"
    tar -xzf "${tgz}" -C "${BUILD_DIR}/e2fsprogs-src" --strip-components=1
    ( cd "${BUILD_DIR}/e2fsprogs-build" &&
        "${BUILD_DIR}/e2fsprogs-src/configure" \
            --disable-nls --disable-fuse2fs --disable-testio-debug &&
        make -j"$(sysctl -n hw.ncpu)" )
    [ -f "${built}" ] && [ -f "${fsck}" ] && [ -f "${resize}" ] ||
        { echo "ERROR: e2fsprogs build did not emit mke2fs/e2fsck/resize2fs" >&2; exit 1; }
    echo "${E2FSPROGS_VERSION}" >"${stamp}"
}

stage_cargo() {
    echo "→ cargo build (--features libkrun)"
    local pkgconfig="${PREFIX}/lib/pkgconfig"
    export PKG_CONFIG_PATH="${pkgconfig}"
    # krun-sys links via pkg-config -lkrun; point the linker at the staged libkrun
    # so it resolves at build time. Its recorded install-name is rewritten below.
    export LIBRARY_PATH="${PREFIX}/lib${LIBRARY_PATH:+:${LIBRARY_PATH}}"
    ( cd "${REPO_ROOT}" && cargo build --release -p saturn-selfhost --features libkrun )
}

# Assemble the bundle: AppRun, bin/saturn, lib/*.dylib, libexec/gvproxy,
# sbin/mkfs.ext4. AppRun marks a tree that install.sh and self-update accept.
stage_assemble() {
    echo "→ assemble dist tree"
    rm -rf "${DIST}"
    mkdir -p "${DIST}/bin" "${DIST}/lib" "${DIST}/libexec" "${DIST}/sbin" \
        "${DIST}/share/licenses/libkrun" "${DIST}/share/licenses/libkrunfw" \
        "${DIST}/share/licenses/gvproxy" "${DIST}/share/licenses/e2fsprogs" \
        "${DIST}/share/licenses/glibc"

    bash "${SCRIPT_DIR}/mac-window/build.sh" "${DIST}"
    install -m 755 "${SCRIPT_DIR}/AppRun-macos" "${DIST}/AppRun"
    cp "${TARGET_DIR}/release/saturn-selfhost" "${DIST}/bin/saturn"
    cp "${BUILD_DIR}/gvproxy-${GVPROXY_VERSION}" "${DIST}/libexec/gvproxy"
    # mke2fs invoked as mkfs.ext4 (argv[0]) auto-selects ext4 — copy, not link.
    cp "${BUILD_DIR}/e2fsprogs-build/misc/mke2fs" "${DIST}/sbin/mkfs.ext4"
    # e2fsck + resize2fs grow the /data image in place for --size.
    cp "${BUILD_DIR}/e2fsprogs-build/e2fsck/e2fsck" "${DIST}/sbin/e2fsck"
    cp "${BUILD_DIR}/e2fsprogs-build/resize/resize2fs" "${DIST}/sbin/resize2fs"
    # macOS has no /etc/mke2fs.conf; bundle it so a run can set MKE2FS_CONFIG at it
    # instead of falling back to mke2fs's built-in feature defaults.
    mkdir -p "${DIST}/share"
    cp "${BUILD_DIR}/e2fsprogs-src/misc/mke2fs.conf.in" "${DIST}/share/mke2fs.conf"
    # Copy each real dylib under its soname, then recreate upstream's base symlink
    # so both name variants (soname + base) resolve via @rpath in lib/.
    cp -L "${PREFIX}/lib/${KRUN_DYLIB}" "${DIST}/lib/${KRUN_DYLIB}"
    cp -L "${PREFIX}/lib/${KRUNFW_DYLIB}" "${DIST}/lib/${KRUNFW_DYLIB}"
    chmod u+w "${DIST}/lib/${KRUN_DYLIB}" "${DIST}/lib/${KRUNFW_DYLIB}"
    ln -sf "${KRUN_DYLIB}" "${DIST}/lib/${KRUN_BASE}"
    ln -sf "${KRUNFW_DYLIB}" "${DIST}/lib/${KRUNFW_BASE}"
}

# Bundle the transitive non-system dylibs of every Mach-O, rewriting each load
# reference to @rpath. The macOS analog of the Linux ldd-copy loop, iterated
# until closure since a copied dylib may pull in further deps.
stage_bundle_libs() {
    echo "→ bundle transitive dylibs"
    local changed=1
    while [ "${changed}" = "1" ]; do
        changed=0
        local macho
        for macho in "${DIST}/bin/saturn" "${DIST}/libexec/gvproxy" \
            "${DIST}"/sbin/* "${DIST}"/lib/*.dylib; do
            [ -e "${macho}" ] || continue
            [ -L "${macho}" ] && continue    # base-name symlinks alias real dylibs
            local dep
            while read -r dep; do
                case "${dep}" in
                    @*) continue ;;                       # already @rpath/@loader_path
                    "${macho}") continue ;;               # LC_ID_DYLIB self-name
                esac
                if [[ "${dep}" =~ ${SYSTEM_PREFIX_RE} ]]; then continue; fi
                local base; base="$(basename "${dep}")"
                if [ ! -e "${DIST}/lib/${base}" ]; then
                    cp -L "${dep}" "${DIST}/lib/${base}"
                    chmod u+w "${DIST}/lib/${base}"
                    changed=1
                fi
                install_name_tool -change "${dep}" "@rpath/${base}" "${macho}"
            done < <(otool -L "${macho}" | tail -n +2 | awk '{print $1}')
        done
    done
}

# Fix install names + rpaths so saturn resolves its dylibs via @loader_path/../lib
# and each dylib finds its siblings via @loader_path. Ad-hoc codesign LAST, after
# every install_name_tool edit (any Mach-O edit invalidates a prior signature).
stage_linkage_and_sign() {
    echo "→ install names, rpaths, codesign"
    local lib
    for lib in "${DIST}"/lib/*.dylib; do
        [ -L "${lib}" ] && continue      # skip the base-name alias symlinks
        install_name_tool -id "@rpath/$(basename "${lib}")" "${lib}"
        # A dylib's siblings live next to it; @loader_path is that directory.
        install_name_tool -add_rpath "@loader_path" "${lib}" 2>/dev/null || true
    done
    local macho
    for macho in "${DIST}/bin/saturn" "${DIST}/libexec/gvproxy" "${DIST}"/sbin/*; do
        install_name_tool -add_rpath "@loader_path/../lib" "${macho}" 2>/dev/null || true
    done

    echo "→ self-check (otool)"
    for macho in "${DIST}/bin/saturn" "${DIST}/libexec/gvproxy" \
        "${DIST}"/sbin/* "${DIST}"/lib/*.dylib; do
        [ -L "${macho}" ] && continue
        local dep
        while read -r dep; do
            case "${dep}" in @* | "${macho}") continue ;; esac
            if [[ "${dep}" =~ ${SYSTEM_PREFIX_RE} ]]; then continue; fi
            echo "ERROR: ${macho#"${DIST}"/} loads ${dep} outside the bundle" >&2
            exit 1
        done < <(otool -L "${macho}" | tail -n +2 | awk '{print $1}')
    done

    # Sign every Mach-O ad-hoc; the entitlement rides only the final executable
    # that calls into Hypervisor.framework. Sign dylibs first, the binary LAST.
    for lib in "${DIST}"/lib/*.dylib "${DIST}/libexec/gvproxy" "${DIST}"/sbin/*; do
        [ -L "${lib}" ] && continue      # signing follows the symlink to the real file
        codesign --force --timestamp=none -s - "${lib}"
    done
    codesign --force --timestamp=none \
        --entitlements "${SCRIPT_DIR}/entitlements.plist" -s - "${DIST}/bin/saturn"
    codesign -d --entitlements :- "${DIST}/bin/saturn" 2>&1 |
        grep -q 'com.apple.security.hypervisor' ||
        { echo "ERROR: hypervisor entitlement missing after codesign" >&2; exit 1; }
    "${DIST}/AppRun" --version
    check_gvproxy "${DIST}/libexec/gvproxy"
}

# The signed binary must run, be the pinned version and read the API token.
# An empty config keeps gvproxy off its default host port.
check_gvproxy() {
    local version refusal
    version="$("$1" -version 2>&1)" || true
    refusal="$("$1" -config /dev/null -api-token-file /nonexistent 2>&1)" || true
    if [[ "${version}" != *"${GVPROXY_VERSION}"* || "${refusal}" != *"failed to stat token file"* ]]; then
        printf 'ERROR: unusable gvproxy:\n%s\n%s\n' "${version}" "${refusal}" >&2
        exit 1
    fi
}

# Licenses + MANIFEST, mirroring the Linux bundle: fetched at the pinned ref so a
# warm cache (skipped clone) still produces them.
stage_licenses() {
    echo "→ licenses + manifest"
    local licenses="${DIST}/share/licenses"
    # The guest init embeds the jsmn parser, whose license is in its header file.
    cp "${KRUN_SRC}/LICENSE" "${KRUN_SRC}/src/init_blob/init/jsmn.h" "${licenses}/libkrun/"
    cp "${GLIBC_NOTICE}"/* "${licenses}/glibc/"
    cp "${KRUN_RTC_PATCH}" "${licenses}/libkrun/"
    local license
    for license in LICENSE-GPL-2.0-only LICENSE-LGPL-2.1-only; do
        curl -fL --retry 3 --retry-all-errors -o "${licenses}/libkrunfw/${license}" \
            "https://raw.githubusercontent.com/libkrun/libkrunfw/v${LIBKRUNFW_VERSION}/${license}"
    done
    curl -fL --retry 3 --retry-all-errors -o "${licenses}/gvproxy/LICENSE" \
        "https://raw.githubusercontent.com/containers/gvisor-tap-vsock/${GVPROXY_VERSION}/LICENSE"
    cp "${BUILD_DIR}/e2fsprogs-src/NOTICE" "${licenses}/e2fsprogs/NOTICE"
    cp "${REPO_ROOT}/LICENSE" "${licenses}/saturn-LICENSE"
    "${SCRIPT_DIR}/third-party-notices.sh" bin/saturn \
        "${REPO_ROOT}/crates/saturn-selfhost/Cargo.toml" "${MAC_ARCH}-apple-darwin" \
        --features libkrun >"${licenses}/THIRD-PARTY-NOTICES.txt"
    "${SCRIPT_DIR}/third-party-notices.sh" "lib/${KRUN_DYLIB}" \
        "${KRUN_SRC}/src/libkrun/Cargo.toml" "${MAC_ARCH}-apple-darwin" \
        --features "blk net" >>"${licenses}/THIRD-PARTY-NOTICES.txt"
    cp "$(rustc --print sysroot)/share/doc/rust/COPYRIGHT-library.html" "${licenses}/rust-std-COPYRIGHT.html"
    python3 "${SCRIPT_DIR}/go-notices.py" libexec/gvproxy "${DIST}/libexec/gvproxy" \
        >"${licenses}/gvproxy/THIRD-PARTY-NOTICES.txt"

    cat >"${licenses}/MANIFEST.txt" <<EOF
saturn bundled components (${MAC_ARCH}-apple):
  libkrun    ${LIBKRUN_REF} (built from source, BLK=1 NET=1, PL031 patch) — Apache-2.0
  glibc      linked statically into libkrun's guest init — LGPL-2.1-or-later, $(cat "${GLIBC_NOTICE}/source.txt")
  libkrunfw  ${LIBKRUNFW_VERSION} (upstream prebuilt kernel.c) — LGPL-2.1-only, contains the Linux kernel (GPL-2.0-only)
  gvproxy    ${GVPROXY_VERSION} (upstream prebuilt) — Apache-2.0, Go modules in gvproxy/THIRD-PARTY-NOTICES.txt
  mkfs.ext4 / e2fsck / resize2fs  e2fsprogs ${E2FSPROGS_VERSION} (built from source) — GPL-2.0, libraries LGPL-2.0 / MIT
  Rust crates — see THIRD-PARTY-NOTICES.txt; Rust standard library — see rust-std-COPYRIGHT.html
Complete corresponding source: see the release notes of this version.
EOF

    "${SCRIPT_DIR}/check-licenses.sh" "${licenses}" \
        saturn-LICENSE rust-std-COPYRIGHT.html \
        libkrun/LICENSE libkrun/jsmn.h glibc/copyright "glibc/source.txt:/glibc/2" \
        libkrunfw/LICENSE-GPL-2.0-only libkrunfw/LICENSE-LGPL-2.1-only \
        gvproxy/LICENSE "gvproxy/THIRD-PARTY-NOTICES.txt:Go modules in libexec/gvproxy" \
        e2fsprogs/NOTICE \
        "THIRD-PARTY-NOTICES.txt:Rust crates in bin/saturn" \
        "THIRD-PARTY-NOTICES.txt:Rust crates in lib/${KRUN_DYLIB}"
}

stage_package() {
    echo "→ tarball + checksums"
    mkdir -p "${OUT_DIR}"
    local artifact="saturn-${MAC_ARCH}-apple.tar.gz"
    # Codesigned Mach-O signatures must survive the archive: tar preserves bytes.
    tar -C "${BUILD_DIR}" -czf "${OUT_DIR}/${artifact}" saturn
    ( cd "${OUT_DIR}" && shasum -a 256 "${artifact}" >>SHA256SUMS )
    echo "✓ ${OUT_DIR}/${artifact}"
}

# --- driver ------------------------------------------------------------------

STAGES=(
    require_macos_arm64
    stage_libclang
    stage_libkrunfw
    stage_libkrun
    stage_gvproxy
    stage_e2fsprogs
    stage_cargo
    stage_assemble
    stage_bundle_libs
    stage_linkage_and_sign
    stage_licenses
    stage_package
)

if [ "${1:-}" = "--print-plan" ]; then
    echo "build-macdir.sh plan (${MAC_ARCH}-apple):"
    for stage in "${STAGES[@]}"; do echo "  - ${stage}"; done
    echo "artifact: ${OUT_DIR}/saturn-${MAC_ARCH}-apple.tar.gz"
    exit 0
fi

if [ "${1:-}" = "--libkrun-stamp" ]; then
    libkrun_stamp
    exit 0
fi

mkdir -p "${OUT_DIR}" "${BUILD_DIR}" "${PREFIX}"
for stage in "${STAGES[@]}"; do "${stage}"; done
