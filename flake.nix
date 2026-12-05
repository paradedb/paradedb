{
  description = "pg_search: one Postgres for your application data, full-text search, vector retrieval, and aggregations";

  # Flake inputs
  # To update all inputs: nix flake update
  inputs = {
    nixpkgs.url = "https://flakehub.com/f/NixOS/nixpkgs/0.1"; # Unstable Nixpkgs

    # Fenix: a toolkit for building Rust toolchains for Nix
    fenix = {
      url = "https://flakehub.com/f/nix-community/fenix/0.1";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  # Flake outputs
  # To list which outputs are available: nix flake show
  outputs =
    { self, ... }@inputs:
    let
      inherit (inputs.nixpkgs) lib;

      # The systems supported for this flake's outputs
      supportedSystems = [
        "x86_64-linux" # 64-bit Intel/AMD Linux
        "aarch64-linux" # 64-bit ARM Linux
        "aarch64-darwin" # 64-bit ARM macOS
      ];

      # A helper for providing system-specific attributes
      forEachSupportedSystem =
        f:
        inputs.nixpkgs.lib.genAttrs supportedSystems (
          system:
          f {
            inherit system;
            # Provides a system-specific, configured Nixpkgs
            pkgs = import inputs.nixpkgs {
              inherit system;
              # This "allow broken" setting is necessary because *all* PostgreSQL plugins
              # based on Nixpkgs are technically broken from Nix's standpoint because tests
              # require a running instance of PostgreSQL in the Nix sandbox, which is
              # generally infeasible. But the resulting extensions do work just fine in Postgres.
              config.allowBroken = true;
              overlays = [ self.overlays.default ];
            };
          }
        );
    in
    {
      # Package outputs
      # To build pg_search for the most recent supported version of Postgres:
      # nix build
      # You can also build the extension for specific versions of Postgres. Example:
      # nix build --impure .#pg_search-pg18
      packages = forEachSupportedSystem (
        { pkgs, system }:
        let
          # The PostgreSQL versions supported for pg_search (see ./pg_search/Cargo.toml)
          supportedPgVersions = [
            15
            16
            17
            18
            19
          ];

          # A helper function for building Postgres-version-specific
          # variants of pg_search
          mkForPg =
            version:
            pkgs.callPackage ./nix/pg_search.nix {
              inherit self;
              postgresql = pkgs."postgresql_${toString version}";
            };
        in
        (builtins.listToAttrs (
          map (v: {
            name = "pg_search-pg${toString v}";
            value = mkForPg v;
          }) supportedPgVersions
        ))
        // {
          default = mkForPg 19;
        }
      );

      # Development environments output by this flake
      # To activate the default environment:
      # nix develop
      # Or if you use direnv:
      # direnv allow
      devShells = forEachSupportedSystem (
        { pkgs, system }:
        {
          # Run `nix develop` to activate this environment or `direnv allow` if you have direnv installed
          default = pkgs.mkShellNoCC {
            # The Nix packages provided in the environment
            packages = with pkgs; [
              # Fenix-based Rust toolchain
              rustToolchain

              # Add the official Nix formatter to the environment
              self.formatter.${system}

              # Adds PostgreSQL related tools to the environment (pg_ctl, psql, etc)
              postgresql_19

              # Makefile tools
              postgresql_19.pg_config
              perl
              cargo-pgrx
            ];

            # Environment variables the environment
            env.PGRX_HOME = ".pgrx";

            # Shell logic executed when the environment is activated
            shellHook = "";
          };
        }
      );

      # Nix formatter

      # This applies the formatter that follows RFC 166, which defines a standard format for Nix:
      # https://github.com/NixOS/rfcs/pull/166

      # To format all Nix files:
      # git ls-files -z '*.nix' | xargs -0 -r nix fmt
      # To check formatting:
      # git ls-files -z '*.nix' | xargs -0 -r nix develop --command nixfmt --check
      formatter = forEachSupportedSystem ({ pkgs, ... }: pkgs.nixfmt);

      # Flake checks
      # To run all checks: nix flake check
      checks = forEachSupportedSystem (
        { pkgs, system }:
        {
          # Check the Nix formatting for all Nix files
          nix-fmt = pkgs.runCommand "check-nix-formatting" { } ''
            cd ${self}
            ${lib.getExe pkgs.nixfmt} --check $(find . -name '*.nix')
            touch $out
          '';
        }
      );

      # A Nixpkgs overlay that adds a Fenix-based Rust toolchain
      overlays.default = final: prev: {
        # Locked nixpkgs still uses beta4. Stable metadata comes from:
        # https://github.com/NixOS/nixpkgs/blob/7a917a68acb83d30b262d746eb2b202731135c77/pkgs/servers/sql/postgresql/19.nix
        postgresql_19 = prev.postgresql_19.override {
          version = "19.0";
          rev = "refs/tags/REL_19_0";
          hash = "sha256-nto9w6pCC15nFiVtH7ZeZS00RxNNy85ZzjZVhqgq3Gc=";
        };
        pgrxRustPlatform = final.makeRustPlatform {
          cargo = final.rustToolchain;
          rustc = final.rustToolchain;
        };
        cargo-pgrx = final.callPackage ./nix/cargo-pgrx.nix {
          rustPlatform = final.pgrxRustPlatform;
        };
        buildPgrxExtension = prev.buildPgrxExtension.override {
          rustPlatform = final.pgrxRustPlatform;
        };
        rustToolchain =
          let
            toolchain = (lib.importTOML ./rust-toolchain.toml).toolchain;
            fenix = inputs.fenix.packages.${prev.stdenv.hostPlatform.system};
            rust = fenix.fromToolchainName {
              name = toolchain.channel;
              # Fenix needs the Rust distribution manifest hash for pure evaluation.
              # Update it when the channel in rust-toolchain.toml changes.
              sha256 = "sha256-MFHoWVcPZKjFrLnQnodCXbUsfZcofGfo9tV9fTTvklg=";
            };
          in
          fenix.combine (
            map (component: rust.${component}) (
              [
                "rustc"
                "cargo"
                "rust-src"
              ]
              ++ toolchain.components
            )
          );
      };
    };
}
