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
    curl -fL --retry 3 -o "${tgz}" \
        "https://github.com/libkrun/libkrunfw/releases/download/v${LIBKRUNFW_VERSION}/libkrunfw-${ARCH}.tgz"
    echo "${LIBKRUNFW_SHA256}  ${tgz}" | sha256sum -c -
    tar -xzf "${tgz}" -C "${PREFIX}"
fi

echo "→ libkrun ${LIBKRUN_REF} (source, BLK=1)"
stamp="${BUILD_DIR}/libkrun.stamp"
if [ ! -f "${stamp}" ] || [ "$(cat "${stamp}")" != "${LIBKRUN_REF}" ]; then
    rm -rf "${BUILD_DIR}/libkrun-src"
    git clone --depth 1 --branch "${LIBKRUN_REF}" "${LIBKRUN_REPO}" "${BUILD_DIR}/libkrun-src"
    # libkrun's Makefile expects cargo output at <src>/target — a CARGO_TARGET_DIR
    # from the environment (the wrapper sets one for OUR crate) breaks its cp.
    env -u CARGO_TARGET_DIR make -C "${BUILD_DIR}/libkrun-src" BLK=1 PREFIX="${PREFIX}"
    env -u CARGO_TARGET_DIR make -C "${BUILD_DIR}/libkrun-src" install BLK=1 PREFIX="${PREFIX}"
    echo "${LIBKRUN_REF}" >"${stamp}"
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
    "${APPDIR}/usr/share/licenses/e2fsprogs"

cp "${TARGET_DIR}/release/saturn-selfhost" "${APPDIR}/usr/bin/saturn-selfhost"
# Real files copied under the exact names the loader asks for: the binary's
# DT_NEEDED says libkrun.so.1; libkrun dlopens libkrunfw.so.5 by bare soname.
mapfile -t libkrun_so < <(compgen -G "${PREFIX}/lib*/libkrun.so.1")
mapfile -t libkrunfw_so < <(compgen -G "${PREFIX}/lib*/libkrunfw.so.5")
cp -L "${libkrun_so[0]}" "${APPDIR}/usr/lib/libkrun.so.1"
cp -L "${libkrunfw_so[0]}" "${APPDIR}/usr/lib/libkrunfw.so.5"
cp -L "$(command -v mkfs.ext4)" "${APPDIR}/usr/sbin/mkfs.ext4"

echo "→ bundle transitive libraries"
# Everything ldd resolves for our three ELFs EXCEPT the glibc family — bundling
# glibc without its matching ld-linux breaks newer hosts. libkrun must resolve
# during discovery, so point ldd's search path at the build prefix.
# Each name is anchored through ".so" — a bare "libc" prefix would also swallow
# libcap-ng and libcom_err, silently dropping them from the bundle.
glibc_denylist='^(libc\.so|libm\.so|libpthread\.so|libdl\.so|librt\.so|libresolv\.so|libgcc_s\.so|ld-linux)'
for elf in "${APPDIR}/usr/bin/saturn-selfhost" "${APPDIR}/usr/sbin/mkfs.ext4" "${APPDIR}/usr/lib/libkrun.so.1"; do
    LD_LIBRARY_PATH="${libdir}" ldd "${elf}" | awk '/=> \//{print $3}' | while read -r dep; do
        base="$(basename "${dep}")"
        if [[ "${base}" =~ ${glibc_denylist} ]]; then continue; fi
        [ -e "${APPDIR}/usr/lib/${base}" ] || cp -L "${dep}" "${APPDIR}/usr/lib/${base}"
    done
done

echo "→ patch RUNPATHs"
patchelf --set-rpath '$ORIGIN/../lib' "${APPDIR}/usr/bin/saturn-selfhost" "${APPDIR}/usr/sbin/mkfs.ext4"
for lib in "${APPDIR}"/usr/lib/*.so*; do
    patchelf --set-rpath '$ORIGIN' "${lib}"
done

echo "→ licenses + manifest"
# Fetched at the pinned ref, not copied from the clone: on a warm prefix cache
# the libkrun build (and its clone) is skipped entirely.
libkrun_repo_path="${LIBKRUN_REPO#https://github.com/}"
curl -fL --retry 3 -o "${APPDIR}/usr/share/licenses/libkrun/LICENSE" \
    "https://raw.githubusercontent.com/${libkrun_repo_path}/${LIBKRUN_REF}/LICENSE"
curl -fL --retry 3 -o "${APPDIR}/usr/share/licenses/libkrunfw/LICENSE" \
    "https://raw.githubusercontent.com/libkrun/libkrunfw/v${LIBKRUNFW_VERSION}/LICENSE" ||
    curl -fL --retry 3 -o "${APPDIR}/usr/share/licenses/libkrunfw/LICENSE" \
        "https://raw.githubusercontent.com/libkrun/libkrunfw/v${LIBKRUNFW_VERSION}/LICENSE-GPL-2.0-only"
cp /usr/share/doc/e2fsprogs/copyright "${APPDIR}/usr/share/licenses/e2fsprogs/copyright"
e2fsprogs_version="$(dpkg-query -W -f='${Version}' e2fsprogs 2>/dev/null || echo unknown)"
cat >"${APPDIR}/usr/share/licenses/MANIFEST.txt" <<EOF
saturn-selfhost bundled components (${ARCH}):
  libkrun    ${LIBKRUN_REF} (built from source, BLK=1) — Apache-2.0
  libkrunfw  ${LIBKRUNFW_VERSION} (upstream prebuilt) — GPL-2.0-only, contains the Linux kernel
  mkfs.ext4  e2fsprogs ${e2fsprogs_version} (from ${UBUNTU_BASE}) — GPL-2.0
Complete corresponding source: see the release notes of this version.
EOF

cp "${SCRIPT_DIR}/AppRun" "${APPDIR}/AppRun" && chmod +x "${APPDIR}/AppRun"
cp "${SCRIPT_DIR}/saturn.desktop" "${APPDIR}/saturn.desktop"
cp "${SCRIPT_DIR}/saturn.svg" "${APPDIR}/saturn.svg"
cp "${SCRIPT_DIR}/saturn.svg" "${APPDIR}/.DirIcon"

echo "→ self-check"
readelf -d "${APPDIR}/usr/bin/saturn-selfhost" | grep -Eq 'R(UN)?PATH.*\$ORIGIN/../lib'
# Every dep of every bundled ELF must resolve INSIDE the AppDir (or be glibc):
# a dep that resolves from the build host's system paths means the bundle is
# incomplete — it happens to work here and breaks on a host without that lib.
for elf in "${APPDIR}/usr/bin/saturn-selfhost" "${APPDIR}/usr/sbin/mkfs.ext4" "${APPDIR}"/usr/lib/*.so*; do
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

echo "→ appimagetool"
tool="${BUILD_DIR}/appimagetool"
[ -x "${tool}" ] || { curl -fL --retry 3 -o "${tool}" "${APPIMAGETOOL_URL}" && chmod +x "${tool}"; }
runtime="${BUILD_DIR}/runtime-${ARCH}"
if [ ! -f "${runtime}" ]; then
    curl -fL --retry 3 -o "${runtime}" "${TYPE2_RUNTIME_URL}"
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
