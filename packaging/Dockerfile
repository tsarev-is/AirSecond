# The program runs on every distribution whose C library is as new as the one here, or newer. So this one is old
# on purpose, and what has to be recent is built from its source, instead of moving to a newer distribution.
FROM ubuntu:22.04
ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update && apt-get install -y --no-install-recommends \
    bison ca-certificates clang curl file flex g++ gcc libc6-dev libclang-dev ninja-build patchelf pkg-config \
    python3-venv xz-utils libdbus-1-dev libdrm-dev libffi-dev libfontconfig-dev libopenh264-dev libpcre2-dev \
    libva-dev libx264-dev zlib1g-dev \
    && rm -rf /var/lib/apt/lists/* \
    && python3 -m venv /opt/meson && /opt/meson/bin/pip install --no-cache-dir meson==1.9.1 packaging==25.0
ENV PATH=/opt/meson/bin:$PATH
COPY --chmod=755 <<'EOF' /usr/local/bin/from-source
#!/bin/bash
# from-source <address> <SHA-256> <options for Meson>...
set -euo pipefail
mkdir /tmp/build && cd /tmp/build
curl -fsSL --retry 5 -o ../source "$1" && echo "$2  ../source" | sha256sum --check
tar xf ../source --strip-components=1
meson setup build --prefix=/usr --libdir=lib/x86_64-linux-gnu --buildtype=release --wrap-mode=nofallback \
    -Dauto_features=disabled "${@:3}"
ninja -C build install
cd / && rm -rf /tmp/build /tmp/source && ldconfig
EOF
RUN from-source https://download.gnome.org/sources/glib/2.86/glib-2.86.5.tar.xz \
    ce85a947bb8b3c0204dbeff79aec39bcb46371c6fafb64ba5b8726c71e038d5f -Dtests=false -Dintrospection=disabled
# The distribution's VA encoders ignore requests for a key picture.
ARG GST=https://gstreamer.freedesktop.org/src
RUN from-source $GST/gstreamer/gstreamer-1.28.10.tar.xz \
    041320e1889a998af84084546dbc4028d977727c4b9e247e67b6716dc0e597f8 -Dtools=enabled \
    && from-source $GST/gst-plugins-base/gst-plugins-base-1.28.10.tar.xz \
    b8794b37bf24ab961444a32e4584d80718ef46f6172b5894a1cff472703520ab \
    -Dapp=enabled -Dvideoconvertscale=enabled -Dvideotestsrc=enabled \
    && from-source $GST/gst-plugins-good/gst-plugins-good-1.28.10.tar.xz \
    1d5b4eadb355abebc73007431040802697331f50800b301369dcdbe1435ecd80 -Dimagefreeze=enabled \
    && from-source $GST/gst-plugins-bad/gst-plugins-bad-1.28.10.tar.xz \
    d1f977b31a955f2e4056bf76e4140aedb6514dd4ac6cf827677053b6778b37ae \
    -Dva=enabled -Dnvcodec=enabled -Dopenh264=enabled -Dvideoparsers=enabled \
    && from-source $GST/gst-plugins-ugly/gst-plugins-ugly-1.28.10.tar.xz \
    4805392d6f87d745642ffab4ff65cfbb8fb2b99f973400e3ecea4efb3642f3b0 -Dgpl=enabled -Dx264=enabled
# The distribution's PipeWire is too old to get pictures from newer desktops, while a new one also talks to older
# servers.
RUN from-source https://gitlab.freedesktop.org/pipewire/pipewire/-/archive/1.6.12/pipewire-1.6.12.tar.gz \
    73dd5d5c7e67993d33de0930df5189bd5cb8883d8e3c81ab7866b1370f029eb3 \
    -Dsession-managers=[] -Dgstreamer=enabled -Ddbus=enabled -Dspa-plugins=enabled -Dsupport=enabled \
    -Daudioconvert=enabled -Dvideoconvert=enabled
RUN curl -fsSL --retry 5 -o /opt/appimagetool \
    https://github.com/AppImage/appimagetool/releases/download/1.9.1/appimagetool-x86_64.AppImage \
    && curl -fsSL --retry 5 -o /opt/runtime \
    https://github.com/AppImage/type2-runtime/releases/download/20251108/runtime-x86_64 \
    && printf '%s  %s\n' ed4ce84f0d9caff66f50bcca6ff6f35aae54ce8135408b3fa33abfc3cb384eb0 /opt/appimagetool \
    2fca8b443c92510f1483a883f60061ad09b46b978b2631c807cd873a47ec260d /opt/runtime | sha256sum --check \
    && cd /opt && chmod +x appimagetool && ./appimagetool --appimage-extract >/dev/null && rm appimagetool \
    && mv squashfs-root appimagetool && chmod -R a+rX appimagetool runtime
ARG RUST
ENV RUSTUP_HOME=/opt/rust CARGO_HOME=/opt/rust PATH=/opt/rust/bin:$PATH
RUN curl -fsSL --retry 5 https://sh.rustup.rs \
    | sh -s -- -y --profile minimal --no-modify-path --default-toolchain "${RUST:?}" && chmod -R a+rX /opt/rust
