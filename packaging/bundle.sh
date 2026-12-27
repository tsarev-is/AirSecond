#!/bin/bash
# Runs in the container: builds the program and packs it with its libraries.
set -euo pipefail
plugins="app coreelements imagefreeze nvcodec openh264 pipewire va videoconvertscale videoparsersbad videotestsrc x264"
# These come from the computer, since they belong together with each other or with a driver there. To carry some of
# them and use the others is what makes programs crash on a newer or older distribution. This applies above all to
# Fontconfig and FreeType, which the window finds its letters with.
system='^(ld-linux-x86-64|lib(c|m|dl|rt|pthread|gcc_s|stdc\+\+|z|dbus-1|drm|fontconfig|freetype|va|va-drm))\.so'
# The C and C++ libraries of Ubuntu 22.04 and Debian 12. A single image for everyone must not need newer ones.
newest="GLIBC_2.35 GLIBCXX_3.4.30 CXXABI_1.3.13"
name=io.github.tsarev_is.AirSecond
app=$CARGO_TARGET_DIR/AppDir
lib=$app/usr/lib
from=/usr/lib/x86_64-linux-gnu

cargo build --release --locked
rm -rf "$app"
install -Dm755 -s "$CARGO_TARGET_DIR/release/airsecond" "$app/usr/bin/airsecond"
for plugin in $plugins; do
    install -Dm644 -t "$lib/gstreamer-1.0" "$from/gstreamer-1.0/libgst$plugin.so"
done
# PipeWire loads these by itself. They have to be of the same version as its library.
for module in adapter client-device client-node metadata protocol-native rt session-manager; do
    install -Dm644 -t "$lib/pipewire-0.3" "$from/pipewire-0.3/libpipewire-module-$module.so"
done
for plugin in audioconvert support videoconvert; do
    install -Dm644 -t "$lib/spa-0.2/$plugin" "$from/spa-0.2/$plugin"/*.so
done
install -Dm644 -t "$app/usr/share/pipewire" /usr/share/pipewire/client.conf

files() { find "$app/usr/bin" "$lib" -type f; }
needed() { files | xargs -n1 objdump -p | awk '$1 == "NEEDED" { print $2 }' | sort -u; }
# Only what these files ask for themselves. What the computer's libraries need is the computer's matter.
while :; do
    missing=$(needed | while read -r library; do
        [[ $library =~ $system || -e $lib/$library ]] || echo "$library"
    done)
    [ -n "$missing" ] || break
    for library in $missing; do install -m644 -t "$lib" "$from/$library"; done
done
# Forced, since other directories in LD_LIBRARY_PATH would come first otherwise.
patchelf --force-rpath --set-rpath '$ORIGIN/../lib' "$app/usr/bin/airsecond"
patchelf --force-rpath --set-rpath '$ORIGIN' "$lib"/*.so*
patchelf --force-rpath --set-rpath '$ORIGIN/..' "$lib"/gstreamer-1.0/*.so "$lib"/pipewire-0.3/*.so
patchelf --force-rpath --set-rpath '$ORIGIN/../..' "$lib"/spa-0.2/*/*.so
strip --strip-unneeded "$lib"/*.so* "$lib"/*/*.so "$lib"/*/*/*.so

for limit in $newest; do
    prefix=${limit%_*}_
    files | while read -r file; do
        worst=$(objdump -T "$file" | grep -oP "\b$prefix\K[0-9.]+" | sort -V | tail -1 || true)
        if [ "$(printf '%s\n' "${limit#"$prefix"}" "$worst" | sort -V | tail -1)" != "${limit#"$prefix"}" ]; then
            echo "$(basename "$file") needs $prefix$worst, which is newer than $limit" >&2
            exit 1
        fi
    done
done
echo "Carries: $(cd "$lib" && echo *.so*)"
echo "Takes from the computer: $(needed | grep -E "$system" | xargs)"

install -Dm644 "ui/icons/app.svg" "$app/usr/share/icons/hicolor/scalable/apps/$name.svg"
install -Dm644 "packaging/$name.desktop" "$app/usr/share/applications/$name.desktop"
install -Dm644 -t "$app/usr/share/doc/airsecond" LICENSE COPYING.GPL README.md
ln -s "usr/share/applications/$name.desktop" "$app/$name.desktop"
ln -s "usr/share/icons/hicolor/scalable/apps/$name.svg" "$app/$name.svg"
ln -s "$name.svg" "$app/.DirIcon"
ln -s usr/bin/airsecond "$app/AppRun"

# Without the version, so that a link to the latest release's file stays the same.
ARCH=x86_64 /opt/appimagetool/AppRun --no-appstream --runtime-file /opt/runtime "$app" /out/AirSecond-x86_64.AppImage
