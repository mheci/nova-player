Nova Player - Linux (Wayland/X11) build
=======================================

This archive contains:

  nova-player            native GPUI player (Wayland first, X11 fallback), Rust engine + GPU front end
  nova-player.desktop    freedesktop launcher
  nova-player.png        application icon
  README-linux.txt       this file

Requirements
------------
- A Wayland compositor (KDE Plasma, Hyprland, Sway) or an X11 session.
- FFmpeg and ffprobe on PATH for remote URLs and named fallback gaps
  (speed != 1, audio disabled, or NOVA_ENGINE=auto). Local files use the Rust
  engine with the GPU front end by default; unsupported local codecs error by
  default.
- Optional: rqbit for magnet streaming, yt-dlp for URLs. Set NOVA_RQBIT or
  NOVA_YTDLP to explicit paths.
- File and folder pickers use the XDG desktop portal. Install
  xdg-desktop-portal plus the backend for your desktop (for example
  xdg-desktop-portal-kde or xdg-desktop-portal-gtk).

Install
-------
Distribution packages are preferred:

  Ubuntu / Debian:
    sudo apt install ./NovaPlayer-Ubuntu-<version>-amd64.deb
    sudo apt install ./NovaPlayer-Debian-<version>-amd64.deb

  Fedora:
    sudo dnf install ./NovaPlayer-Fedora-<version>-x86_64.rpm

  Arch:
    sudo pacman -U ./NovaPlayer-Arch-<version>-x86_64.pkg.tar.zst

  NixOS:
    nix profile install github:mheci/nova-player
    # or import nixosModules.default and set programs.nova-player.enable = true;

Manual tarball install:

  1. Copy the files somewhere on PATH, for example:

     install -Dm755 nova-player ~/.local/bin/nova-player
     install -Dm644 nova-player.desktop ~/.local/share/applications/nova-player.desktop
     install -Dm644 nova-player.png ~/.local/share/icons/hicolor/256x256/apps/nova-player.png
     update-desktop-database ~/.local/share/applications 2>/dev/null || true

  2. Start the player with a file, URL or magnet:

     nova-player /path/to/video.mkv
     nova-player 'magnet:?xt=urn:btih:...'

Picture-in-picture
------------------
Press Alt+P or use View > Picture in picture. The PiP window is a separate
top-level window with app_id "nova-player-pip" that keeps rendering while the
main window is minimized.

Wayland has no portable "always on top" request for ordinary toplevels. Pin the
PiP window once with your compositor if you want it above everything:

  Hyprland (~/.config/hypr/hyprland.conf):
    windowrulev2 = pin, app_id:^(nova-player-pip)$
    windowrulev2 = float, app_id:^(nova-player-pip)$

  KDE Plasma: right-click the PiP title area > More Actions > Keep Above.
  Sway: for_window [app_id="nova-player-pip"] floating enable, sticky enable

The Windows build sets HWND_TOPMOST automatically.

Magnet file selection
---------------------
After a magnet resolves, the player lists every included file. Space/Enter
toggles a file, Ctrl+Enter starts playback. The first selected file plays and
the remaining selected files are queued; normal transport controls then apply.

Media keys
----------
MPRIS is advertised on the session bus as org.mpris.MediaPlayer2.nova-player.
KDE, GNOME and Hyprland media keys route through it.
