{
  description = "ShulkerSync — Universal Minecraft modpack installer and synchronizer";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.05";
  };

  outputs = { self, nixpkgs }:
    let
      supportedSystems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAllSystems = nixpkgs.lib.genAttrs supportedSystems;
    in
    {
      packages = forAllSystems (
        system:
        let
          pkgs = import nixpkgs { inherit system; };
          cargoToml = builtins.fromTOML (builtins.readFile ./Cargo.toml);

          runtimeLibs = with pkgs; [
            dbus.lib
            libGL
            libxkbcommon
            wayland
            libx11
            libxcursor
            libxrandr
            libxi
          ];

          shulkerIconSvg = pkgs.writeText "shulkersync.svg" ''
            <svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64">
              <rect width="64" height="64" rx="14" fill="#111018"/>
              <rect x="10" y="32" width="44" height="22" rx="6" fill="#5B35B5" stroke="#B18CFF" stroke-width="2"/>
              <rect x="10" y="10" width="44" height="22" rx="6" fill="#9B6BFF" stroke="#EDE9F8" stroke-width="2"/>
              <rect x="15" y="14" width="34" height="5" rx="2.5" fill="#EDE9F8" fill-opacity="0.28"/>
              <line x1="11" y1="32" x2="53" y2="32" stroke="#111018" stroke-width="3"/>
              <rect x="26" y="27" width="12" height="10" rx="2.5" fill="#EDE9F8" stroke="#111018" stroke-width="1.5"/>
            </svg>
          '';

          desktopItem = pkgs.makeDesktopItem {
            name = "shulkersync";
            desktopName = "ShulkerSync";
            genericName = "Minecraft Modpack Synchronizer";
            comment = "Instalador y sincronizador universal de mods de Minecraft";
            exec = "shulkersync";
            icon = "shulkersync";
            terminal = false;
            categories = [ "Game" ];
            startupWMClass = "shulkersync";
          };
        in
        {
          shulkersync = pkgs.rustPlatform.buildRustPackage {
            pname = cargoToml.package.name;
            version = cargoToml.package.version;
            src = self;
            cargoLock.lockFile = ./Cargo.lock;

            nativeBuildInputs = with pkgs; [
              cmake
              pkg-config
              makeWrapper
            ];

            buildInputs = runtimeLibs;

            # reqwest 0.13 (rustls-platform-verifier) checks system CA roots during cargo test inside Nix sandbox
            SSL_CERT_FILE = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";

            postInstall = ''
              wrapProgram "$out/bin/shulkersync" \
                --prefix LD_LIBRARY_PATH : "${pkgs.lib.makeLibraryPath runtimeLibs}"

              install -Dm644 "${desktopItem}/share/applications/shulkersync.desktop" \
                "$out/share/applications/shulkersync.desktop"
              install -Dm644 "${shulkerIconSvg}" \
                "$out/share/icons/hicolor/scalable/apps/shulkersync.svg"
            '';

            meta = with pkgs.lib; {
              description = cargoToml.package.description;
              mainProgram = "shulkersync";
              platforms = platforms.linux;
            };
          };

          default = self.packages.${system}.shulkersync;
        }
      );

      devShells = forAllSystems (
        system:
        let
          pkgs = import nixpkgs { inherit system; };
        in
        {
          default = pkgs.mkShell {
            packages = with pkgs; [
              rustc
              cargo
              clippy
              rustfmt
              cmake
              pkg-config
              openjdk21_headless
            ];
            LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath (
              with pkgs;
              [
                dbus.lib
                libGL
                libxkbcommon
                wayland
                libx11
                libxcursor
                libxrandr
                libxi
              ]
            );
          };
        }
      );
    };
}
