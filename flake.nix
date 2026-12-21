{
  description = "A keyboard-first terminal database IDE";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs = { self, nixpkgs }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
      ];

      forAllSystems = nixpkgs.lib.genAttrs systems;

      packageFor = system:
        let
          pkgs = import nixpkgs { inherit system; };
          cargoToml = builtins.fromTOML (builtins.readFile ./Cargo.toml);
        in
        pkgs.rustPlatform.buildRustPackage {
          pname = cargoToml.package.name;
          version = cargoToml.package.version;
          src = ./.;

          cargoLock.lockFile = ./Cargo.lock;
          cargoBuildFlags = [ "--bin" "lazydb" ];

          # The repository CI owns the full test matrix and prepares optional
          # database runtimes. Keep the package build independent of those
          # external services while the flake smoke test checks the executable.
          doCheck = false;

          nativeBuildInputs = [ pkgs.pkg-config ];
          buildInputs = [ pkgs.sqlite ];

          meta = {
            description = cargoToml.package.description;
            homepage = cargoToml.package.homepage;
            license = with pkgs.lib.licenses; [ mit asl20 ];
            mainProgram = "lazydb";
            platforms = systems;
          };
        };
    in
    {
      packages = forAllSystems (system:
        let
          lazydb = packageFor system;
        in
        {
          inherit lazydb;
          default = lazydb;
        });

      apps = forAllSystems (system:
        let
          lazydb = self.packages.${system}.lazydb;
          app = {
            type = "app";
            program = "${lazydb}/bin/lazydb";
            meta.description = "Run LazyDB, a keyboard-first terminal database IDE";
          };
        in
        {
          default = app;
        });
    };
}
