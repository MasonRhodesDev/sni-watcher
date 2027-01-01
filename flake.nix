{
  description = "A standalone StatusNotifierWatcher daemon so the system-tray registry survives bar restarts";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
      cargoToml = builtins.fromTOML (builtins.readFile ./Cargo.toml);
      sni-watcher =
        {
          lib,
          rustPlatform,
          dbus,
        }:
        rustPlatform.buildRustPackage {
          pname = "sni-watcher";
          inherit (cargoToml.package) version;

          src = lib.fileset.toSource {
            root = ./.;
            fileset = lib.fileset.unions [
              ./Cargo.toml
              ./Cargo.lock
              ./src
              ./tests
              ./dist
              ./README.md
              ./LICENSE
            ];
          };

          cargoLock.lockFile = ./Cargo.lock;

          nativeCheckInputs = [ dbus ];

          postInstall = ''
            install -Dm644 dist/sni-watcher.service $out/lib/systemd/user/sni-watcher.service
            install -Dm644 dist/90-sni-watcher.user.preset $out/lib/systemd/user-preset/90-sni-watcher.preset
            install -Dm644 dist/org.kde.StatusNotifierWatcher.service $out/share/dbus-1/services/org.kde.StatusNotifierWatcher.service
            substituteInPlace $out/lib/systemd/user/sni-watcher.service \
              --replace-fail /usr/bin/sni-watcher $out/bin/sni-watcher
            substituteInPlace $out/share/dbus-1/services/org.kde.StatusNotifierWatcher.service \
              --replace-fail /usr/bin/sni-watcher $out/bin/sni-watcher
            install -Dm644 LICENSE $out/share/licenses/sni-watcher/LICENSE
            install -Dm644 README.md $out/share/doc/sni-watcher/README.md
          '';

          meta = {
            inherit (cargoToml.package) description;
            homepage = cargoToml.package.repository;
            license = lib.licenses.mit;
            mainProgram = "sni-watcher";
            platforms = lib.platforms.linux;
          };
        };
    in
    {
      overlays.default = final: _prev: {
        sni-watcher = final.callPackage sni-watcher { };
      };

      packages = forAllSystems (pkgs: {
        sni-watcher = pkgs.callPackage sni-watcher { };
        default = self.packages.${pkgs.stdenv.hostPlatform.system}.sni-watcher;
      });

      checks = forAllSystems (pkgs: {
        sni-watcher = self.packages.${pkgs.stdenv.hostPlatform.system}.sni-watcher;
      });

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          inputsFrom = [ self.packages.${pkgs.stdenv.hostPlatform.system}.sni-watcher ];
          packages = [
            pkgs.cargo-deny
            pkgs.clippy
            pkgs.rustfmt
            pkgs.rust-analyzer
          ];
        };
      });

      formatter = forAllSystems (pkgs: pkgs.nixfmt);
    };
}
