#!/usr/bin/env bash
# Build a Fedora .rpm from target/release/nova-player.
set -euo pipefail

version="${1:?usage: rpm.sh <version> [output-dir]}"
root="$(cd "$(dirname "$0")/../.." && pwd)"
out="${2:-$root/dist}"
topdir="$(mktemp -d)"
trap 'rm -rf "$topdir"' EXIT

mkdir -p "$topdir"/{BUILD,RPMS,SOURCES,SPECS,SRPMS}
install -m755 "$root/target/release/nova-player" "$topdir/SOURCES/nova-player"
install -m644 "$root/packaging/linux/nova-player.desktop" "$topdir/SOURCES/nova-player.desktop"
install -m644 "$root/packaging/linux/nova-player.png" "$topdir/SOURCES/nova-player.png"
install -m644 "$root/packaging/linux/README-linux.txt" "$topdir/SOURCES/README-linux.txt"
install -m644 "$root/LICENSE" "$topdir/SOURCES/LICENSE"

cat > "$topdir/SPECS/nova-player.spec" <<EOF
Name:           nova-player
Version:        $version
Release:        1%{?dist}
Summary:        Native video player with a Rust engine and GPU front end
License:        MIT
URL:            https://github.com/mheci/nova-player
Source0:        nova-player
Source1:        nova-player.desktop
Source2:        nova-player.png
Source3:        README-linux.txt
Source4:        LICENSE
BuildArch:      x86_64
Requires:       /usr/bin/ffmpeg
Recommends:     xdg-desktop-portal
Recommends:     yt-dlp

%description
Nova Player plays local media with a Rust engine and GPU front end; FFmpeg is
used only for remote URLs and named gaps (speed != 1, audio disabled, or
NOVA_ENGINE=auto). Unsupported local codecs error by default. It supports magnet
links with per-file selection, resume prompts, a queue, subtitles and a
separate picture-in-picture window.

%install
rm -rf %{buildroot}
install -Dm755 %{SOURCE0} %{buildroot}%{_bindir}/nova-player
install -Dm644 %{SOURCE1} %{buildroot}%{_datadir}/applications/nova-player.desktop
install -Dm644 %{SOURCE2} %{buildroot}%{_datadir}/icons/hicolor/256x256/apps/nova-player.png
install -Dm644 %{SOURCE3} %{buildroot}%{_datadir}/doc/nova-player/README-linux.txt
install -Dm644 %{SOURCE4} %{buildroot}%{_datadir}/licenses/nova-player/LICENSE

%files
%{_bindir}/nova-player
%{_datadir}/applications/nova-player.desktop
%{_datadir}/icons/hicolor/256x256/apps/nova-player.png
%{_datadir}/doc/nova-player/README-linux.txt
%license %{_datadir}/licenses/nova-player/LICENSE

%changelog
* Tue Dec 01 2026 Nova Player contributors <noreply@github.com> - $version-1
- Package release $version
EOF

rpmbuild -bb --define "_topdir $topdir" "$topdir/SPECS/nova-player.spec" >/dev/null
mkdir -p "$out"
rpm_file=$(find "$topdir/RPMS" -type f -name 'nova-player-*.rpm' | head -n 1)
cp "$rpm_file" "$out/NovaPlayer-Fedora-${version}-x86_64.rpm"
printf '%s\n' "$out/NovaPlayer-Fedora-${version}-x86_64.rpm"
