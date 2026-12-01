{
  description = "Nova Player - native video player with magnet streaming and picture-in-picture";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" ];
      forAllSystems = f:
        nixpkgs.lib.genAttrs systems
          (system: f (import nixpkgs { inherit system; }));
      version = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).package.version;

      mkNova = pkgs: pkgs.rustPlatform.buildRustPackage {
        pname = "nova-player";
        inherit version;

        src = pkgs.lib.cleanSourceWith {
          src = ./.;
          filter = path: _: let
            base = baseNameOf (toString path);
          in !(builtins.elem base [
            "target"
            "dist"
            "vendor"
            "result"
            ".git"
            ".github"
          ]);
        };

        cargoLock.lockFile = ./Cargo.lock;

        nativeBuildInputs = with pkgs; [
          pkg-config
          cmake
          clang
          rustPlatform.bindgenHook
          makeWrapper
        ];

        buildInputs = with pkgs; [
          alsa-lib
          fontconfig
          freetype
          libxkbcommon
          wayland
          pkgs.xorg.libX11
          pkgs.xorg.libxcb
          openssl
          sqlite
          xz
          zlib
          vulkan-loader
          libGL
          xdg-utils
        ];

        # The unit suite is Windows-path oriented; the Wayland smoke suite runs
        # in GitHub Actions on the native Linux runner.
        doCheck = false;

        postInstall = ''
          install -Dm644 packaging/linux/nova-player.desktop \
            "$out/share/applications/nova-player.desktop"
          install -Dm644 packaging/linux/nova-player.png \
            "$out/share/icons/hicolor/256x256/apps/nova-player.png"
          install -Dm644 packaging/linux/README-linux.txt \
            "$out/share/doc/nova-player/README-linux.txt"
        '';

        postFixup = ''
          wrapProgram "$out/bin/nova-player" \
            --prefix PATH : ${pkgs.lib.makeBinPath [
              pkgs.ffmpeg
              pkgs.mpv
              pkgs.yt-dlp
              pkgs.xdg-utils
            ]} \
            --prefix LD_LIBRARY_PATH : ${pkgs.lib.makeLibraryPath [
              pkgs.vulkan-loader
              pkgs.libGL
            ]}
        '';

        meta = with pkgs.lib; {
          description = "Native video player with magnet streaming and picture-in-picture";
          homepage = "https://github.com/mheci/nova-player";
          license = licenses.mit;
          mainProgram = "nova-player";
          platforms = platforms.linux;
        };
      };
    in {
      packages = forAllSystems (pkgs: rec {
        default = nova-player;
        nova-player = mkNova pkgs;
      });

      apps = forAllSystems (pkgs: {
        default = {
          type = "app";
          program = "${self.packages.${pkgs.stdenv.hostPlatform.system}.default}/bin/nova-player";
        };
      });

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          inputsFrom = [ (mkNova pkgs) ];
          packages = with pkgs; [ cargo rustc rustfmt clippy ];
          shellHook = ''
            echo "Nova Player dev shell: cargo build --locked --release --bin nova-player"
          '';
        };
      });

      nixosModules.default = { config, lib, pkgs, ... }: {
        options.programs.nova-player.enable =
          lib.mkEnableOption "Nova Player";

        config = lib.mkIf config.programs.nova-player.enable {
          environment.systemPackages = [
            self.packages.${pkgs.stdenv.hostPlatform.system}.default
          ];
        };
      };
    };
}
