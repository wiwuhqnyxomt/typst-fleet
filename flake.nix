{
  inputs = {
    nixpkgs.url = "https://flakehub.com/f/DeterminateSystems/nixpkgs-weekly/0.1";
    flake-parts.url = "github:hercules-ci/flake-parts";
    fenix = {
      url = "github:nix-community/fenix/monthly";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    inputs@{ flake-parts, ... }:
    flake-parts.lib.mkFlake { inherit inputs; } {
      systems = [
        "aarch64-darwin"
        "x86_64-darwin"
        "x86_64-linux"
        "aarch64-linux"
      ];
      perSystem =
        {
          system,
          ...
        }:
        let
          pkgs = import inputs.nixpkgs {
            inherit system;
            overlays = [ inputs.fenix.overlays.default ];
          };
          # Nightly (fenix `complete` = nightly with every component) — the
          # futex intrinsics (`atomic_wait32`/`atomic_notify32`) and
          # `build-std` are nightly-only, and std must be rebuilt with
          # `+atomics` for shared-memory threads.
          rustNightly = pkgs.fenix.combine [
            (pkgs.fenix.complete.withComponents [
              "cargo"
              "clippy"
              "rust-src"
              "rustc"
              "rustfmt"
            ])
            pkgs.fenix.targets.wasm32-unknown-unknown.latest.rust-std
          ];
        in
        {
          _module.args.pkgs = pkgs;

          devShells.default = pkgs.mkShell {
            packages =
              [
                rustNightly
                pkgs.wasm-bindgen-cli_0_2_121
                pkgs.wasm-tools
                pkgs.nodejs
                pkgs.coreutils
              ]
              ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isDarwin [
                pkgs.apple-sdk
                pkgs.libiconv
              ];
            shellHook = ''
              export WASM_BINDGEN_WASM_SRC_OPTIMIZE=0
            '';
          };
        };
    };
}
