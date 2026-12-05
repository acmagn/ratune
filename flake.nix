{
  description = "A modern highly-customizable Subsonic TUI client built in Rust";

  inputs = {
    nixpkgs.url = "https://channels.nixos.org/nixpkgs-unstable/nixexprs.tar.zst";
  };

  outputs = {
    self,
    nixpkgs,
  }: let
    perSystem = f: builtins.mapAttrs f nixpkgs.legacyPackages;
    inherit (nixpkgs) lib;
  in {
    packages = perSystem (system: pkgs: let
      cargoToml = fromTOML (builtins.readFile ./ratune/Cargo.toml);

      ratune = pkgs.rustPlatform.buildRustPackage {
        pname = "ratune";
        version = cargoToml.package.version;

        src = ./.;

        cargoLock = {
          lockFile = ./Cargo.lock;
        };

        nativeBuildInputs = [pkgs.pkg-config];
        buildInputs = lib.optionals pkgs.stdenv.hostPlatform.isLinux [
          pkgs.alsa-lib
          pkgs.dbus
          pkgs.openssl
        ];

        meta = with lib; {
          description = "A modern highly-customizable Subsonic TUI client built in Rust";
          homepage = "https://github.com/acmagn/ratune";
          license = licenses.mit;
          mainProgram = "ratune";
        };
      };
    in {
      default = self.packages.${system}.ratune;
      ratune = ratune;
    });

    apps = perSystem (system: _: {
      default = {
        type = "app";
        program = "${self.packages.${system}.default}/bin/ratune";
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
      ratune = self.packages.${prev.system}.default;
    };

    homeManagerModules.default = {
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
          default = self.packages.${pkgs.system}.default;
          description = "The ratune package to install.";
        };
      };

      config = lib.mkIf cfg.enable {
        home.packages = [cfg.package];
      };
    };
  };
}
