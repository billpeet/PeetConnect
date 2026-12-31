PeetConnect for Linux

  ./install.sh             install for yourself, in ~/.local; needs no root
  peet setup --remove      remove it again; settings and pairings stay

It updates itself. `peet update --channel canary` gets you every change as soon as it is
built, `peet update --automatic off` asks before installing.

The viewer runs on Wayland. Sharing this computer needs KDE Plasma 6 on Wayland or Hyprland (0.57
or later), and a graphics card that encodes H.264: NVIDIA with its own driver (530 or later), or
AMD or Intel with a VA-API driver that has the H.264 encoder.

It needs glibc 2.36 or later and libva, PipeWire, Wayland, EGL, xkbcommon, xcb, fontconfig and
freetype, which a desktop has.

lib/ holds FFmpeg (https://ffmpeg.org) under the LGPL 2.1 (lib/COPYING.LGPLv2.1), which you may
replace with a build of your own. Its source is published beside this download, and the script
that built it is packaging/linux/build-ffmpeg.sh in https://github.com/billpeet/PeetConnect.
