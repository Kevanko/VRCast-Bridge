#!/usr/bin/env bash
# Package the prebuilt x86_64 native release as a Debian package and an AppImage.
set -euo pipefail
export LC_ALL=C
umask 022

if [[ $# != 4 ]]; then
    echo "Usage: bash $0 APP_BINARY APPIMAGETOOL APPIMAGE_RUNTIME OUTPUT_DIR" >&2
    exit 2
fi

binary=$(realpath -e -- "$1")
appimagetool=$(realpath -e -- "$2")
runtime=$(realpath -e -- "$3")
repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd -P)
if [[ ! -f $binary || ! -x $binary || ! -f $appimagetool || ! -x $appimagetool || ! -f $runtime ]]; then
    echo 'Expected executable app and appimagetool files and a local AppImage runtime.' >&2
    exit 2
fi

for executable in "$binary" "$runtime"; do
    header=$(readelf -h -- "$executable")
    if [[ $header != *'Advanced Micro Devices X86-64'* ]]; then
        echo "Expected an x86-64 ELF file: $executable" >&2
        exit 2
    fi
done

version=$(awk -F '"' '/^\[package\]$/ { package = 1; next } /^\[/ { package = 0 }
    package && /^version[ \t]*=/ { print $2; exit }' "$repo/rust/Cargo.toml")
if [[ ! $version =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?(\+[0-9A-Za-z.-]+)?$ ]]; then
    echo "Invalid release version: $version" >&2
    exit 2
fi
without_metadata=${version%%+*}
deb_version=${without_metadata/-/\~}${version#"$without_metadata"}

mkdir -p -- "$4"
output=$(cd -- "$4" && pwd -P)
work=$(mktemp -d -- "$output/.vrcast-linux.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
package=vrcast-bridge
appdir="$work/VRCast Bridge.AppDir"
deb="$work/deb"
desktop="usr/share/applications/$package.desktop"
icon="usr/share/icons/hicolor/512x512/apps/$package.png"

install -Dm755 -- "$binary" "$appdir/usr/bin/$package"
install -Dm644 -- "$repo/launcher/assets/vrcast-icon.png" "$appdir/$icon"
install -Dm644 -- "$repo/LICENSE" "$appdir/usr/share/doc/$package/copyright"
mkdir -p -- "$(dirname -- "$appdir/$desktop")"
cat > "$appdir/$desktop" <<'EOF'
[Desktop Entry]
Type=Application
Name=VRCast Bridge
Comment=Stream screen and video playlists to VRChat players
Exec=vrcast-bridge
Icon=vrcast-bridge
Terminal=false
Categories=AudioVideo;Video;
EOF
desktop-file-validate "$appdir/$desktop"

mkdir -p -- "$deb/DEBIAN" "$work/debian"
cp -a -- "$appdir/usr" "$deb/usr"
# Resolve linked libraries and their minimum package versions from the build
# distribution. Build against the oldest distribution that the release targets.
cat > "$work/debian/control" <<'EOF'
Source: vrcast-bridge
Maintainer: Kevanko <124017017+Kevanko@users.noreply.github.com>

Package: vrcast-bridge
Architecture: amd64
Description: VRCast Bridge
EOF
shlibs=$(cd -- "$work" && dpkg-shlibdeps -O -e"$deb/usr/bin/$package")
depends=${shlibs#shlibs:Depends=}
if [[ "$depends" == "$shlibs" || -z $depends ]]; then
    echo 'Cannot determine linked Debian package dependencies.' >&2
    exit 1
fi
# GPUI loads the Vulkan loader at runtime; it need not appear in DT_NEEDED.
if [[ ! $depends =~ (^|,\ )libvulkan1($|[\ ,]) ]]; then
    depends+=', libvulkan1'
fi

# Preserve the installed executable as well as the desktop ID. The 0.62.x
# Debian package registered this exact target with update-alternatives.
legacy_path="/opt/VRCast Bridge/$package"
mkdir -p -- "$deb$(dirname -- "$legacy_path")"
mv -- "$deb/usr/bin/$package" "$deb$legacy_path"
rmdir -- "$deb/usr/bin"
sed -i "s#^Exec=.*#Exec=\"$legacy_path\"#" "$deb/$desktop"
desktop-file-validate "$deb/$desktop"

cat > "$deb/DEBIAN/postinst" <<'EOF'
#!/bin/sh
set -e
case "$1" in
    configure|abort-upgrade|abort-remove|abort-deconfigure)
        update-alternatives --install /usr/bin/vrcast-bridge vrcast-bridge \
            '/opt/VRCast Bridge/vrcast-bridge' 100
        ;;
esac
EOF
cat > "$deb/DEBIAN/prerm" <<'EOF'
#!/bin/sh
set -e
if [ "$1" = remove ]; then
    update-alternatives --remove vrcast-bridge '/opt/VRCast Bridge/vrcast-bridge'
fi
EOF
chmod 755 "$deb/DEBIAN/postinst" "$deb/DEBIAN/prerm"

cat > "$deb/DEBIAN/control" <<EOF
Package: $package
Version: $deb_version
Architecture: amd64
Section: video
Priority: optional
Maintainer: Kevanko <124017017+Kevanko@users.noreply.github.com>
Depends: $depends
Recommends: ffmpeg, pulseaudio-utils, vulkan-icd | mesa-vulkan-drivers
Homepage: https://github.com/Kevanko/VRCast-Bridge
Description: Stream screen and video playlists to VRChat players
 VRCast Bridge native desktop client and streaming engine.
EOF
deb_name="VRCast-Bridge-$version-amd64.deb"
dpkg-deb --root-owner-group -Zxz --build "$deb" "$work/$deb_name"

# Keep the writable profile and downloaded tools in the normal XDG directory.
cat > "$appdir/AppRun" <<'EOF'
#!/bin/sh
exec "$(dirname -- "$0")/usr/bin/vrcast-bridge" "$@"
EOF
chmod 755 "$appdir/AppRun"
ln -s -- "$desktop" "$appdir/$package.desktop"
ln -s -- "$icon" "$appdir/$package.png"
ln -s -- "$icon" "$appdir/.DirIcon"
image_name="VRCast-Bridge-$version-x86_64.AppImage"
ARCH=x86_64 APPIMAGE_EXTRACT_AND_RUN=1 "$appimagetool" --runtime-file "$runtime" "$appdir" "$work/$image_name"

glibc=$(readelf --version-info --wide -- "$binary" |
    sed -nE 's/.*Name: GLIBC_([0-9.]+).*/\1/p' | sort -V | tail -n 1)
printf 'Package dependencies: %s\nHighest referenced glibc version: %s\n' "$depends" "${glibc:-none}"
mv -- "$work/$deb_name" "$work/$image_name" "$output/"
printf '%s\n' "$output/$deb_name" "$output/$image_name"
