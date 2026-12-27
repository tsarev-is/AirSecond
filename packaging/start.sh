#!/bin/bash
# Checks that the AppImage works on a distribution. Runs in a container of it, as root:
#   docker run --rm -v "$PWD:/src:ro" ubuntu:22.04 bash /src/packaging/start.sh
set -euo pipefail
. /etc/os-release
case $ID in
debian | ubuntu)
    export DEBIAN_FRONTEND=noninteractive
    apt-get update -qq
    apt-get install -qq --no-install-recommends dbus fonts-dejavu-core libdrm2 libfontconfig1 libstdc++6 libva-drm2 \
        libxcursor1 libxi6 libxkbcommon-x11-0 libxrandr2 x11-utils \
        xauth xvfb >/dev/null
    ;;
fedora)
    dnf install -q -y --setopt=install_weak_deps=False dbus-daemon dejavu-sans-fonts fontconfig libXcursor libXi \
        libXrandr libdrm libstdc++ libva libxkbcommon-x11 xorg-x11-server-Xvfb xwininfo >/dev/null 2>&1
    ;;
arch)
    pacman -Syu --noconfirm --needed --quiet dbus fontconfig libdrm libva libxcursor libxi libxkbcommon-x11 libxrandr \
        ttf-dejavu xorg-server-xvfb xorg-xwininfo >/dev/null 2>&1
    ;;
esac
echo "$PRETTY_NAME, $(ldd --version | head -1)"
export HOME=/tmp/home XDG_RUNTIME_DIR=/tmp/run LC_ALL=C
mkdir -p $HOME /tmp/work && mkdir -m 700 $XDG_RUNTIME_DIR && cd /tmp/work
# Containers have no FUSE.
export APPIMAGE_EXTRACT_AND_RUN=1
image=/tmp/work/AirSecond.AppImage
install -m755 /src/dist/AirSecond-x86_64.AppImage $image
$image --version

# Every symbol of every library has to be there, not only of those that are used at once.
$image --appimage-extract >/dev/null
find squashfs-root/usr -type f \( -name '*.so*' -o -name airsecond \) | while read -r file; do
    if ldd -r "$file" 2>&1 | grep -E "not found|undefined symbol"; then
        echo "$file does not fit this distribution" >&2
        exit 1
    fi
done

# What an installed copy asks of a new version, here with other libraries and plugins in the way.
LD_LIBRARY_PATH=$(dirname "$(ldconfig -p | awk '/libfontconfig.so.1 .*x86-64/ { print $NF; exit }')") \
    GST_PLUGIN_PATH=/usr/lib $image trial

$image check | tee check.log
grep -q "pipewiresrc): present" check.log
grep -Eq "Fastest at 1920.1080: .*[1-9][0-9]* pictures" check.log

cat > window.sh <<'EOF'
"$1" & program=$!
for _ in $(seq 60); do
    sleep 0.5
    if xwininfo -root -tree | grep -q '"AirSecond"'; then
        "$1" trial || exit 1
        # Letters are drawn by now, and it still has to be there.
        sleep 3
        kill -0 $program && xwininfo -root -tree | grep '"AirSecond"' && exit 0
        break
    fi
done
echo "the window did not open or did not stay" >&2
exit 1
EOF
xvfb-run -a -s "-screen 0 1280x1024x24" dbus-run-session -- bash window.sh $image
echo "Works on $PRETTY_NAME."
