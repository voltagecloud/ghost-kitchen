{
  description = "Ghost Kitchen CLI for Linux and NixOS";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    crane.url = "github:ipetkov/crane";
  };

  outputs = { nixpkgs, crane, ... }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      forEachSystem = nixpkgs.lib.genAttrs systems;
      packagesFor = system:
        let
          pkgs = import nixpkgs { inherit system; };
          craneLib = crane.mkLib pkgs;
          src = pkgs.lib.cleanSourceWith {
            src = ./.;
            filter = path: type:
              let
                rel = pkgs.lib.removePrefix (toString ./. + "/") (toString path);
                under = dir: rel == dir || pkgs.lib.hasPrefix (dir + "/") rel;
                above = dir: pkgs.lib.hasPrefix (rel + "/") dir;
                kept = [
                  "Cargo.toml" "Cargo.lock" ".cargo" "crates"
                  "test-fixtures"
                  "scripts/model-capabilities.json" "voltage/remote-agents.md"
                ];
              in
              builtins.any (dir: under dir || above dir) kept
              && !(builtins.elem (baseNameOf path) [ "target" "node_modules" ".hermit" ]);
          };
          args = {
            pname = "ghost-kitchen";
            version = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).workspace.package.version;
            inherit src;
            cargoExtraArgs = "--locked -p buzz-cli";
            # Unit tests run in the native release workflow. This derivation
            # verifies the installed binary and its setup commands below.
            doCheck = false;
            nativeBuildInputs = [ pkgs.pkg-config pkgs.makeWrapper ];
          };
          buzz = craneLib.buildPackage (args // {
            cargoArtifacts = craneLib.buildDepsOnly args;
            postInstall = ''
              # Setup invokes these tools to identify the Git account and
              # create/register the agents' commit-signing key.
              for command in ghost-kitchen buzz; do
                wrapProgram "$out/bin/$command" \
                  --prefix PATH : ${pkgs.lib.makeBinPath [ pkgs.git pkgs.openssh pkgs.gh ]}
              done
            '';
            doInstallCheck = true;
            installCheckPhase = ''
              runHook preInstallCheck
              "$out/bin/ghost-kitchen" --version
              "$out/bin/ghost-kitchen" paseo setup --help >/dev/null
              "$out/bin/buzz" --help >/dev/null
              "$out/bin/buzz" paseo setup --help >/dev/null
              "$out/bin/buzz" paseo pairing --help >/dev/null
              runHook postInstallCheck
            '';
            meta = {
              description = "Agent-first Ghost Kitchen CLI, including Paseo setup and pairing";
              homepage = "https://github.com/voltagecloud/ghost-kitchen";
              license = pkgs.lib.licenses.asl20;
              mainProgram = "ghost-kitchen";
              platforms = systems;
            };
          });
        in
        { inherit buzz; ghost-kitchen = buzz; default = buzz; };
    in
    {
      packages = forEachSystem packagesFor;
      apps = forEachSystem (system:
        let
          app = {
            type = "app";
            program = "${(packagesFor system).ghost-kitchen}/bin/ghost-kitchen";
            meta.description = "Ghost Kitchen command-line client";
          };
        in
        { ghost-kitchen = app; buzz = app; default = app; });
      checks = forEachSystem (system: { buzz = (packagesFor system).buzz; });
    };
}
