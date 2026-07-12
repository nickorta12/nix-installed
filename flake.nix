{
  description = "Query packages in the current NixOS system closure";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { nixpkgs, ... }:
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
          pkgs = nixpkgs.legacyPackages.${system};
        in
        {
          default = pkgs.rustPlatform.buildRustPackage {
            pname = "nix-installed";
            version = "0.1.0";

            src = ./.;
            cargoLock.lockFile = ./Cargo.lock;

            postInstall = ''
              install -Dm644 <($out/bin/nix-installed-completions bash) \
                $out/share/bash-completion/completions/nix-installed
              install -Dm644 <($out/bin/nix-installed-completions zsh) \
                $out/share/zsh/site-functions/_nix-installed
              install -Dm644 <($out/bin/nix-installed-completions fish) \
                $out/share/fish/vendor_completions.d/nix-installed.fish

              rm $out/bin/nix-installed-completions
            '';

            meta = {
              description = "Query packages in the current NixOS system closure";
              mainProgram = "nix-installed";
            };
          };
        }
      );
    };
}
