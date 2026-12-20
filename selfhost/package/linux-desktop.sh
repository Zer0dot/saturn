#!/usr/bin/env bash
# WebKitGTK expects its subprocesses and sandbox tools at absolute paths.
set -euo pipefail
here=$(dirname "$(realpath "$0")")
appdir=${1:?AppDir required}
root="$appdir/usr/libexec/desktop"
licenses="$appdir/usr/share/licenses/desktop"
lib=/usr/lib/x86_64-linux-gnu
mkdir -p "$root/usr/bin" "$root$lib" "$licenses"
install -m755 "$here/linux-desktop-run" "$appdir/usr/libexec/saturn-window"
# shellcheck disable=SC2046
cc -std=gnu11 -pthread -O2 -Wall "$here/linux-window.c" "$here/health.c" "$here/health_store.c" \
    $(pkg-config --cflags --libs webkit2gtk-4.1) \
    -o "$root/usr/bin/saturn-window"

programs=(/usr/bin/{bwrap,xdg-dbus-proxy} "$lib"/webkit2gtk-4.1/WebKit*Process
    "$lib"/{dri/swrast_dri.so,libEGL_mesa.so.0,libGLX_mesa.so.0,libGLESv2.so.2}
    "$lib"/webkit2gtk-4.1/injected-bundle/*.so "$lib"/gio/modules/libgiognutls.so
    "$lib"/gstreamer1.0/gstreamer-1.0/gst-plugin-scanner "$lib"/gstreamer-1.0/*.so)
cp -L --parents "${programs[@]}" /usr/share/{mime/mime.cache,glib-2.0/schemas/gschemas.compiled} \
    /usr/share/fonts/truetype/dejavu/*.ttf "$root"
# Jammy's Gallium drivers share one binary. Self-update rejects hard links.
dri="$root$lib/dri"
exports=$(nm -D --defined-only "$dri/swrast_dri.so")
for driver in iris i915 crocus radeonsi r600 r300 nouveau virtio_gpu vmwgfx kms_swrast; do
    if ! grep -q " __driDriverGetExtensions_${driver}$" <<<"$exports"; then
        echo "ERROR: bundled Mesa lacks $driver" >&2
        exit 1
    fi
    ln -sf swrast_dri.so "$dri/${driver}_dri.so"
done
cp -RL --parents /usr/share/libdrm/amdgpu.ids /usr/lib/locale/C.utf8 /usr/share/glvnd/egl_vendor.d/50_mesa.json \
    /usr/share/X11/{locale,xkb} /usr/share/icons/Adwaita/{index.theme,16x16/ui} "$root"

# Include glibc with its matching loader only in this private /usr.
libs=$(ldd "$root/usr/bin/saturn-window" "${programs[@]}")
if grep 'not found' <<<"$libs"; then exit 1; fi
awk '/=> \//{print $3}' <<<"$libs" | sort -u | xargs cp -L -t "$root$lib"
cp -L --parents /etc/ssl/certs/ca-certificates.crt "$root"
cp -L --parents /lib64/ld-linux-x86-64.so.2 "$root"
# Reject missing DT_NEEDED edges even when ldd can use the build host.
readelf -d "$root/usr/bin/saturn-window" "${programs[@]/#/$root}" "$root$lib"/*.so* |
    awk -F'[][]' '/NEEDED/{print $2}' | sort -u |
    while read -r dep; do
        if [[ ! -f "$root$lib/$dep" && ! -f "$root/lib64/$dep" ]]; then
            echo "ERROR: missing desktop dependency $dep" >&2
            exit 1
        fi
    done
cat > "$root/usr/share/fonts.conf" <<'XML'
<fontconfig>
  <dir>/usr/share/fonts</dir>
  <cachedir prefix="xdg">fontconfig</cachedir>
</fontconfig>
XML

# dpkg records pre-usrmerge paths. Resolve the shipped files to source versions.
packages=$(dpkg-query -S "${programs[@]}" /usr/share/libdrm/amdgpu.ids /usr/share/X11/{locale,xkb} \
    /usr/share/fonts/truetype/dejavu/*.ttf | cut -d: -f1)
while read -r file; do
    path=$(realpath "$file")
    owner=$(dpkg-query -S "$path" 2>/dev/null || dpkg-query -S "${path#/usr}")
    packages+=$'\n'"${owner%%:*}"
done < <(awk '/=> \//{print $3}' <<<"$libs" | sort -u)
cp -RL /usr/share/common-licenses "$licenses"
printf '%s\n' "$packages" libc-bin ca-certificates shared-mime-info \
    adwaita-icon-theme gsettings-desktop-schemas libgtk-3-common | sort -u |
while read -r pkg; do
    cp -L "/usr/share/doc/$pkg/copyright" "$licenses/$pkg.txt"
    dpkg-query -W -f='${Package} https://launchpad.net/ubuntu/+source/${source:Package}/${source:Version}\n' "$pkg"
done > "$licenses/sources.txt"
