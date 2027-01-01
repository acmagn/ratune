{
  description = "A modern highly-customizable Subsonic TUI client built in Rust";

  inputs = {
    nixpkgs.url = "https://channels.nixos.org/nixpkgs-unstable/nixexprs.tar.zst";
  };

  outputs = {
    self,
    nixpkgs,
  }: let
    perSystem = f:
      nixpkgs.lib.genAttrs nixpkgs.lib.systems.flakeExposed (
        system: f system nixpkgs.legacyPackages.${system}
      );
    inherit (nixpkgs) lib;
  in {
    packages = perSystem (system: pkgs: let
      ratune = {
        lib,
        rustPlatform,
        stdenv,
        pkg-config,
        alsa-lib,
        dbus,
        openssl,
      }: let
        cargoToml = lib.importTOML ./ratune/Cargo.toml;
      in
        rustPlatform.buildRustPackage {
          pname = "ratune";
          version = cargoToml.package.version;

          src = lib.cleanSource ./.;

          cargoLock = {
            lockFile = ./Cargo.lock;
          };

          nativeBuildInputs = [pkg-config];
          buildInputs = lib.optionals stdenv.hostPlatform.isLinux [
            alsa-lib
            dbus
            openssl
          ];

          meta = {
            description = "Modern highly-customizable Subsonic TUI client built in Rust";
            homepage = "https://github.com/acmagn/ratune";
            license = lib.licenses.mit;
            mainProgram = "ratune";
          };
        };
    in {
      default = self.packages.${system}.ratune;
      ratune = pkgs.callPackage ratune {};
    });

    apps = perSystem (system: _: {
      default = {
        type = "app";
        program = lib.getExe self.packages.${system}.default;
      };
    });

    devShells = perSystem (system: pkgs: {
      default = pkgs.mkShell {
        inputsFrom = [self.packages.${system}.default];
        nativeBuildInputs = [
          pkgs.rustc
          pkgs.cargo
          pkgs.clippy
          pkgs.rustfmt
        ];
      };
    });

    overlays.default = _: prev: {
      ratune = self.packages.${prev.stdenv.hostPlatform.system}.default;
    };

    homeModules = {
      default = self.homeModules.ratune;
      ratune = {
        config,
        lib,
        pkgs,
        ...
      }: let
        cfg = config.programs.ratune;
      in {
        options.programs.ratune = {
          enable = lib.mkEnableOption "Ratune Subsonic TUI music player";

          package = lib.mkOption {
            type = lib.types.package;
            default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
            description = "The ratune package to install.";
          };
        };

        config = lib.mkIf cfg.enable {
          home.packages = [cfg.package];
        };
      };
    };

    homeManagerModules = let
      deprecateTo = builtins.warn "ratune: `homeManagerModules` is deprecated, please use `homeModules` instead.";
    in {
      default = deprecateTo self.homeModules.ratune;
      ratune = deprecateTo self.homeModules.ratune;
    };
  };
}
