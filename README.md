# AirSecond

Use your smart TV as a wireless second monitor or speaker on Linux. AirSecond is an AirPlay sender for KDE, GNOME and
Sway, up to 4K at 60 fps.

The TV needs AirPlay, which most Samsung, LG, Sony, Hisense, Roku and similar models of recent years have. Nothing has
to be installed on it. So far, AirSecond has only been tried on a Hisense TV: reports about others are welcome.

**[Download the AppImage](https://github.com/tsarev-is/AirSecond/releases/latest/download/AirSecond-x86_64.AppImage)**

![The window of AirSecond](docs/window.png)

It is a real extra screen, not a copy of an existing one: windows can be moved there, and it has its own resolution,
scale and place in the desktop's settings. With a hardware encoder and good Wi-Fi it runs at 3840×2160 and 60 pictures
per second.

## Desktops

| Desktop (Wayland) | Permission | Resolution | Scale and place |
| --- | --- | --- | --- |
| KDE Plasma 6 | asked once | in the settings, or by command | in the settings |
| GNOME | not asked | by command | in the settings |
| Sway | asked by its portal | in Sway, or by command | in Sway |
| Hyprland (untested) | asked by its portal | in Hyprland, or by command | in Hyprland |

Resolution, scale and place are remembered. Other desktops work if their portal offers virtual screens, but then the
place is not remembered.

On Sway and Hyprland the portal asks which screen to share: choose the new `HEADLESS` one. The portal does not tell
which was chosen, so the program refuses to show a screen when another one has the same resolution. A size like
1920x1076 helps then.

## Installing

Download the [AppImage](https://github.com/tsarev-is/AirSecond/releases/latest/download/AirSecond-x86_64.AppImage),
make it executable and start it:

```sh
chmod +x AirSecond-x86_64.AppImage
./AirSecond-x86_64.AppImage
```

It runs on x86-64 distributions from 2022 or later, such as Ubuntu 22.04 and Debian 12 (glibc 2.35), and needs PipeWire
with WirePlumber. It brings its own GStreamer. The first start adds AirSecond to the application menu, so move the file
to its place before.

The AppImage looks for new versions on GitHub once a day and offers them in its window. “Look for new versions” turns
that off. A new version is checked and tried before it replaces the old one. A connection to the TV goes on
meanwhile.

An encoder in the graphics chip (VA-API on Intel and AMD, NVENC on Nvidia) is needed for high resolutions. Processors
manage about 1280×720. `airsecond check` tells what this computer can do. The VA-API encoders of GStreamer 1.24 are not
usable, because they ignore requests for a key picture. The AppImage or a newer GStreamer solves this.

### Building

`packaging/appimage.sh` builds the AppImage, with nothing but Docker.

To build only the program, install Rust, Clang, Fontconfig, PipeWire, GStreamer 1.24 or newer with its “base”, “good”
and “bad” plugins, and the PipeWire plugin for GStreamer.

```sh
# Arch
sudo pacman -S --needed rust clang fontconfig gst-plugins-base gst-plugins-good gst-plugins-bad gst-plugin-va \
    gst-plugin-pipewire
# Fedora
sudo dnf install cargo clang fontconfig-devel pipewire-devel gstreamer1-devel gstreamer1-plugins-base-devel \
    gstreamer1-plugins-good gstreamer1-plugins-bad-free pipewire-gstreamer

cargo install --path .
```

## Using

Start it, choose the TV and enter the code that it shows. After that one button connects and disconnects.

- **Use as a screen** adds the TV as an extra screen. Without it, the TV is only a loudspeaker.
- **Sound** plays on this computer, on the TV, or on both at once. While it goes to the TV, the TV is the computer's
  default output, and the previous one comes back at the end.
- **Picture settings** hold the resolution and an upper limit for the bitrate. Both are fine on automatic.
  On a steady connection, turn on **Low latency** to make the pointer more responsive. This reconnects the TV and
  asks it to show pictures after 60 ms instead of 112 ms. The TV can add its own delay. Turn it off if the picture
  stutters or the sound breaks up.
- **Start at login** connects as soon as the TV is on.

Closing the window leaves the program in the tray. GNOME only has a tray with the AppIndicator extension. Without it,
closing the window ends the program but not the connection, and starting it again shows the window.

When the network fails, windows stay on the screen for 30 seconds while it reconnects. The log is in
`journalctl --user -u airsecond`.

Everything is also there on the command line. With the AppImage, write its file's name instead of `airsecond`:

```sh
airsecond start                # connect in the background, `stop` disconnects
airsecond status
airsecond sound tv             # or computer, or both
airsecond screen off           # sound only
airsecond resolution 1920x1080 # or auto
airsecond bitrate 20           # upper limit in Mbit/s, or auto
airsecond low-latency on       # off restores the usual delay
airsecond autostart on
airsecond update                # install the newest version, `update off` stops looking for it
airsecond list                 # receivers in the network
airsecond pair "Living room"   # change to another one, by name or address
```

## If the picture stutters

- The log says what pictures had to wait for: the network, or the receiver.
- Use the 5 GHz band or a cable for the TV. In a crowded neighbourhood, a channel width of 40 MHz is often steadier than
  80 or 160.
- Lower the resolution or the bitrate. The program lowers the bitrate by itself while the network cannot keep up.

## Limits

- Some receivers only take sound as AAC-ELD, which this program cannot send. The picture works without it.
- Receivers that insist on FairPlay, PTP timing or a password are not supported. This includes Apple TV.
- The picture arrives about 0.1 seconds late, which is fine for windows and video but not for games.
  Sound on the TV comes with it. Without the screen, sound is about 0.8 seconds late. Video players know this and hold
  their picture back, but calls and games do not.

## Licence

LGPL-3.0-or-later, see [LICENSE](LICENSE) and [COPYING.GPL](COPYING.GPL). The window uses [Slint](https://slint.dev)
under the GPL, and the AppImage contains x264, so that built programs are under the GPL-3.0. The AirPlay part follows
[doubletake](https://github.com/omarroth/doubletake), which builds on the research of
[UxPlay](https://github.com/FDH2/UxPlay) and others. AirPlay is a trademark of Apple Inc., which has nothing to do with
this project.
