#!/bin/sh
# Installs the Linux download on a bare Debian 12 with no FFmpeg, as a user without root, runs its
# programs and removes it. Run inside a container: docker run -v "$PWD:/src" debian:12 this-script
set -eu
[ -e /.dockerenv ] || [ -e /run/.containerenv ] || { echo "only inside a container" >&2; exit 1; }
package=$(ls /src/target/dist/PeetConnect-*-linux-x64.tar.gz)
version=$(basename "$package" -linux-x64.tar.gz | sed 's/^PeetConnect-//')

apt-get -qq update
DEBIAN_FRONTEND=noninteractive apt-get -qq install -y --no-install-recommends \
    libva2 libva-drm2 libdrm2 libpipewire-0.3-0 libwayland-client0 libwayland-egl1 \
    libwayland-cursor0 libegl1 libgles2 libxkbcommon0 libxkbcommon-x11-0 libxcb1 libfontconfig1 \
    libfreetype6 >/dev/null
useradd -m tester
su - tester -c "
    set -eu
    mkdir unpacked && tar -xzf '$package' -C unpacked
    unpacked/*/install.sh
    rm -r unpacked
    for program in peet peet-host peet-viewer peet-tray; do
        test \"\$(~/.local/bin/\$program --version)\" = \"\$program $version\"
    done
    grep -q \"^Exec=\$HOME/.local/opt/peetconnect/app/bin/peet-host\$\" \
        ~/.local/share/applications/peetconnect-host.desktop
    ~/.local/bin/peet update --automatic off
    ~/.local/bin/peet setup --remove
    test ! -e ~/.local/opt/peetconnect
    test -z \"\$(find ~/.local/bin ~/.local/share/applications ! -type d)\"
"
echo "installed, ran and removed $version"
