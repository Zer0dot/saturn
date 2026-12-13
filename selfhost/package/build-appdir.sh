#!/usr/bin/env bash
# Build the self-host release artifacts: an AppDir bundling saturn-selfhost +
# libkrun (BLK=1) + libkrunfw + mkfs.ext4, emitted as an AppImage and a tarball.
#
# Run on (or in a container of) the UBUNTU_BASE from versions.env — building on
# a newer glibc raises the artifact's portability floor. Local use:
# selfhost/package/build-in-docker.sh wraps this in the right container.
#
# Env overrides:
#   OUT_DIR    artifact destination        (default: <repo>/dist)
#   BUILD_DIR  scratch + caches            (default: <repo>/selfhost/package/.build)
#   CARGO_TARGET_DIR  honored if set       (default: <repo>/target)
set -euo pipefail
trap 'echo "ERROR: build-appdir.sh failed at line ${LINENO} (exit $?)" >&2' ERR

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
# shellcheck source=versions.env
source "${SCRIPT_DIR}/versions.env"

OUT_DIR="${OUT_DIR:-${REPO_ROOT}/dist}"
BUILD_DIR="${BUILD_DIR:-${SCRIPT_DIR}/.build}"
PREFIX="${BUILD_DIR}/prefix"
APPDIR="${BUILD_DIR}/Saturn.AppDir"
TARGET_DIR="${CARGO_TARGET_DIR:-${REPO_ROOT}/target}"
mkdir -p "${OUT_DIR}" "${BUILD_DIR}" "${PREFIX}"

echo "→ glibc floor check"
# awk consumes the whole stream — a `| head -1` here SIGPIPEs ldd under pipefail.
host_glibc="$(ldd --version | awk 'NR==1 { print $NF }')"
if [ "$(printf '%s\n2.35\n' "${host_glibc}" | sort -V | tail -1)" != "2.35" ]; then
    echo "WARNING: building against glibc ${host_glibc} > 2.35 — the artifact will not run on ${UBUNTU_BASE}-era distros" >&2
fi

echo "→ libkrunfw ${LIBKRUNFW_VERSION} (prebuilt)"
if ! compgen -G "${PREFIX}/lib*/libkrunfw.so.*" >/dev/null; then
    tgz="${BUILD_DIR}/libkrunfw-${ARCH}.tgz"
    curl -fL --retry 3 --retry-all-errors -o "${tgz}" \
        "https://github.com/libkrun/libkrunfw/releases/download/v${LIBKRUNFW_VERSION}/libkrunfw-${ARCH}.tgz"
    echo "${LIBKRUNFW_SHA256}  ${tgz}" | sha256sum -c -
    tar -xzf "${tgz}" -C "${PREFIX}"
fi

echo "→ libkrun ${LIBKRUN_REF} (source, BLK=1 NET=1)"
stamp="${BUILD_DIR}/libkrun.stamp"
# NET=1 exports krun_add_net_unixstream (the passt device that disables TSI);
# bumping this recipe must invalidate the cache, so key the stamp on the flags too.
libkrun_stamp_key="${LIBKRUN_REF} BLK=1 NET=1"
if [ ! -f "${stamp}" ] || [ "$(cat "${stamp}")" != "${libkrun_stamp_key}" ]; then
    rm -rf "${BUILD_DIR}/libkrun-src"
    git clone --depth 1 --branch "${LIBKRUN_REF}" "${LIBKRUN_REPO}" "${BUILD_DIR}/libkrun-src"
    # libkrun's Makefile expects cargo output at <src>/target — a CARGO_TARGET_DIR
    # from the environment (the wrapper sets one for OUR crate) breaks its cp.
    env -u CARGO_TARGET_DIR make -C "${BUILD_DIR}/libkrun-src" BLK=1 NET=1 PREFIX="${PREFIX}"
    env -u CARGO_TARGET_DIR make -C "${BUILD_DIR}/libkrun-src" install BLK=1 NET=1 PREFIX="${PREFIX}"
    echo "${libkrun_stamp_key}" >"${stamp}"
fi

echo "→ passt ${PASST_VERSION} (source)"
passt_stamp="${BUILD_DIR}/passt.stamp"
passt_bin="${BUILD_DIR}/passt/passt"
# Curl's default retry set excludes transient receive failures.
if [ ! -f "${passt_stamp}" ] || [ "$(cat "${passt_stamp}")" != "${PASST_VERSION}" ]; then
    tgz="${BUILD_DIR}/passt-src.tar.gz"
    curl -fL --retry 3 --retry-all-errors -o "${tgz}" "${PASST_SNAPSHOT_URL}"
    echo "${PASST_SNAPSHOT_SHA256}  ${tgz}" | sha256sum -c -
    rm -rf "${BUILD_DIR}/passt-src" "${BUILD_DIR}/passt"
    mkdir -p "${BUILD_DIR}/passt-src"
    tar -xzf "${tgz}" -C "${BUILD_DIR}/passt-src" --strip-components=1
    # Dynamic build: passt links only glibc (the denylisted family every host
    # ships), so the AppDir needs no extra bundled lib for it — simpler and more
    # portable than a static link that assumes a static libc on the build host.
    env -u CARGO_TARGET_DIR make -C "${BUILD_DIR}/passt-src" passt
    mkdir -p "${BUILD_DIR}/passt"
    cp "${BUILD_DIR}/passt-src/passt" "${passt_bin}"
    echo "${PASST_VERSION}" >"${passt_stamp}"
fi

echo "→ cargo build (--features libkrun)"
mapfile -t pkgconfig_dirs < <(compgen -G "${PREFIX}/lib*/pkgconfig")
pkgconfig_dir="${pkgconfig_dirs[0]}"
libdir="$(dirname "${pkgconfig_dir}")"
export PKG_CONFIG_PATH="${pkgconfig_dir}"
(cd "${REPO_ROOT}" && cargo build --release -p saturn-selfhost --features libkrun)

echo "→ assemble AppDir"
rm -rf "${APPDIR}"
mkdir -p "${APPDIR}/usr/bin" "${APPDIR}/usr/lib" "${APPDIR}/usr/sbin" \
    "${APPDIR}/usr/share/licenses/libkrun" "${APPDIR}/usr/share/licenses/libkrunfw" \
    "${APPDIR}/usr/share/licenses/passt" "${APPDIR}/usr/share/licenses/e2fsprogs"

cp "${TARGET_DIR}/release/saturn-selfhost" "${APPDIR}/usr/bin/saturn-selfhost"
# passt: the binary finds it via APPDIR; its only dep is glibc (bundle-denied).
cp "${passt_bin}" "${APPDIR}/usr/bin/passt"
# Real files copied under the exact names the loader asks for: the binary's
# DT_NEEDED says libkrun.so.1; libkrun dlopens libkrunfw.so.5 by bare soname.
mapfile -t libkrun_so < <(compgen -G "${PREFIX}/lib*/libkrun.so.1")
mapfile -t libkrunfw_so < <(compgen -G "${PREFIX}/lib*/libkrunfw.so.5")
cp -L "${libkrun_so[0]}" "${APPDIR}/usr/lib/libkrun.so.1"
cp -L "${libkrunfw_so[0]}" "${APPDIR}/usr/lib/libkrunfw.so.5"
# mkfs.ext4 formats /data on first boot; e2fsck + resize2fs grow it in place
# for --size. All three resolve via APPDIR/usr/sbin at runtime.
for tool in mkfs.ext4 e2fsck resize2fs; do
    cp -L "$(command -v "${tool}")" "${APPDIR}/usr/sbin/${tool}"
done

echo "→ bundle transitive libraries"
# Everything ldd resolves for our bundled ELFs EXCEPT the glibc family — bundling
# glibc without its matching ld-linux breaks newer hosts. libkrun must resolve
# during discovery, so point ldd's search path at the build prefix.
# Each name is anchored through ".so" — a bare "libc" prefix would also swallow
# libcap-ng and libcom_err, silently dropping them from the bundle.
glibc_denylist='^(libc\.so|libm\.so|libpthread\.so|libdl\.so|librt\.so|libresolv\.so|libgcc_s\.so|ld-linux)'
for elf in "${APPDIR}/usr/bin/saturn-selfhost" "${APPDIR}"/usr/sbin/* "${APPDIR}/usr/lib/libkrun.so.1"; do
    LD_LIBRARY_PATH="${libdir}" ldd "${elf}" | awk '/=> \//{print $3}' | while read -r dep; do
        base="$(basename "${dep}")"
        if [[ "${base}" =~ ${glibc_denylist} ]]; then continue; fi
        [ -e "${APPDIR}/usr/lib/${base}" ] || cp -L "${dep}" "${APPDIR}/usr/lib/${base}"
    done
done

echo "→ patch RUNPATHs"
patchelf --set-rpath '$ORIGIN/../lib' \
    "${APPDIR}/usr/bin/saturn-selfhost" "${APPDIR}/usr/bin/passt" "${APPDIR}"/usr/sbin/*
for lib in "${APPDIR}"/usr/lib/*.so*; do
    patchelf --set-rpath '$ORIGIN' "${lib}"
done

echo "→ licenses + manifest"
# Fetched at the pinned ref, not copied from the clone: on a warm prefix cache
# the libkrun build (and its clone) is skipped entirely.
libkrun_repo_path="${LIBKRUN_REPO#https://github.com/}"
curl -fL --retry 3 --retry-all-errors -o "${APPDIR}/usr/share/licenses/libkrun/LICENSE" \
    "https://raw.githubusercontent.com/${libkrun_repo_path}/${LIBKRUN_REF}/LICENSE"
curl -fL --retry 3 --retry-all-errors -o "${APPDIR}/usr/share/licenses/libkrunfw/LICENSE" \
    "https://raw.githubusercontent.com/libkrun/libkrunfw/v${LIBKRUNFW_VERSION}/LICENSE" ||
    curl -fL --retry 3 --retry-all-errors -o "${APPDIR}/usr/share/licenses/libkrunfw/LICENSE" \
        "https://raw.githubusercontent.com/libkrun/libkrunfw/v${LIBKRUNFW_VERSION}/LICENSE-GPL-2.0-only"
# passt LICENSES from the extracted source tree (present on a cold build; on a
# warm passt cache the tree may be gone, so tolerate absence).
if [ -d "${BUILD_DIR}/passt-src/LICENSES" ]; then
    cp -r "${BUILD_DIR}/passt-src/LICENSES/." "${APPDIR}/usr/share/licenses/passt/"
elif [ -f "${BUILD_DIR}/passt-src/COPYING" ]; then
    cp "${BUILD_DIR}/passt-src/COPYING" "${APPDIR}/usr/share/licenses/passt/COPYING"
fi
cp /usr/share/doc/e2fsprogs/copyright "${APPDIR}/usr/share/licenses/e2fsprogs/copyright"
e2fsprogs_version="$(dpkg-query -W -f='${Version}' e2fsprogs 2>/dev/null || echo unknown)"
cat >"${APPDIR}/usr/share/licenses/MANIFEST.txt" <<EOF
saturn-selfhost bundled components (${ARCH}):
  libkrun    ${LIBKRUN_REF} (built from source, BLK=1 NET=1) — Apache-2.0
  libkrunfw  ${LIBKRUNFW_VERSION} (upstream prebuilt) — GPL-2.0-only, contains the Linux kernel
  passt      ${PASST_VERSION} (built from source) — GPL-2.0-or-later / BSD-3-Clause
  mkfs.ext4 / e2fsck / resize2fs  e2fsprogs ${e2fsprogs_version} (from ${UBUNTU_BASE}) — GPL-2.0
  Linux desktop (WebKitGTK, GTK and dependencies) — see desktop/sources.txt
Complete corresponding source: see the release notes of this version.
EOF

"${SCRIPT_DIR}/linux-desktop.sh" "${APPDIR}"

cp "${SCRIPT_DIR}/AppRun" "${APPDIR}/AppRun" && chmod +x "${APPDIR}/AppRun"
cp "${SCRIPT_DIR}/saturn.desktop" "${APPDIR}/saturn.desktop"
cp "${SCRIPT_DIR}/saturn.svg" "${APPDIR}/saturn.svg"
cp "${SCRIPT_DIR}/saturn.svg" "${APPDIR}/.DirIcon"

echo "→ self-check"
readelf -d "${APPDIR}/usr/bin/saturn-selfhost" | grep -Eq 'R(UN)?PATH.*\$ORIGIN/../lib'
# Every dep of every bundled ELF must resolve INSIDE the AppDir (or be glibc):
# a dep that resolves from the build host's system paths means the bundle is
# incomplete — it happens to work here and breaks on a host without that lib.
for elf in "${APPDIR}/usr/bin/saturn-selfhost" "${APPDIR}/usr/bin/passt" \
    "${APPDIR}"/usr/sbin/* "${APPDIR}"/usr/lib/*.so*; do
    while read -r dep; do
        base="$(basename "${dep}")"
        if [[ "${base}" =~ ${glibc_denylist} ]]; then continue; fi
        if [[ "${dep}" != "${APPDIR}"/* ]]; then
            echo "ERROR: ${elf#"${APPDIR}"/} resolves ${base} outside the bundle (${dep})" >&2
            exit 1
        fi
    done < <(ldd "${elf}" | awk '/=> \//{print $3}')
    if ldd "${elf}" | grep "not found"; then
        echo "ERROR: unresolved libraries in ${elf#"${APPDIR}"/}" >&2
        exit 1
    fi
done
"${APPDIR}/usr/bin/saturn-selfhost" --version
"${APPDIR}/usr/bin/passt" --version >/dev/null

echo "→ appimagetool"
tool="${BUILD_DIR}/appimagetool"
[ -x "${tool}" ] || { curl -fL --retry 3 --retry-all-errors -o "${tool}" "${APPIMAGETOOL_URL}" && chmod +x "${tool}"; }
runtime="${BUILD_DIR}/runtime-${ARCH}"
if [ ! -f "${runtime}" ]; then
    curl -fL --retry 3 --retry-all-errors -o "${runtime}" "${TYPE2_RUNTIME_URL}"
fi
echo "${TYPE2_RUNTIME_SHA256}  ${runtime}" | sha256sum -c -
ARCH="${ARCH}" "${tool}" --appimage-extract-and-run --runtime-file "${runtime}" \
    "${APPDIR}" "${OUT_DIR}/saturn-${ARCH}.AppImage"

echo "→ tarball"
tar -C "${BUILD_DIR}" --transform 's,^Saturn.AppDir,saturn,' \
    -czf "${OUT_DIR}/saturn-${ARCH}.tar.gz" Saturn.AppDir

echo "→ checksums"
(cd "${OUT_DIR}" && sha256sum "saturn-${ARCH}.AppImage" "saturn-${ARCH}.tar.gz" >SHA256SUMS)
echo "✓ artifacts in ${OUT_DIR}"
