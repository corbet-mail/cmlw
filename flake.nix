{
  description = "cmlw: the mail web family. The Bulwark settings sync (a durable copy of the webmail settings directory in a Kubernetes Secret, deployed through nixmail) and the mail-names Worker.";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      lib = nixpkgs.lib;
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAll = f: lib.genAttrs systems (s: f s nixpkgs.legacyPackages.${s});

      # Only the program sources: docs and CI edits do not rebuild the package.
      src = lib.fileset.toSource {
        root = ./settings-sync;
        fileset = ./settings-sync;
      };

      # stdlib-only Python: the package is the script, with its interpreter in the shebang.
      package =
        pkgs:
        pkgs.runCommand "cmlw"
          {
            nativeBuildInputs = [ pkgs.python3 ];
            meta = {
              description = "Keeps a durable copy of Bulwark settings in a Kubernetes Secret";
              license = lib.licenses.lgpl3Plus;
              mainProgram = "cmlw-settings-sync";
            };
          }
          ''
            install -Dm755 ${src}/sync.py $out/bin/cmlw-settings-sync
            patchShebangs $out/bin
            install -Dm644 ${./COPYING} $out/share/licenses/cmlw/COPYING
            install -Dm644 ${./COPYING.LESSER} $out/share/licenses/cmlw/COPYING.LESSER
          '';
    in
    {
      packages = forAll (
        _: pkgs: {
          default = package pkgs;
          cmlw = package pkgs;
        }
      );

      checks = forAll (
        _: pkgs: {
          settings-sync-tests =
            pkgs.runCommand "cmlw-test-settings-sync" { nativeBuildInputs = [ pkgs.python3 ]; }
              ''
                cp -r ${src}/. ./work
                chmod -R u+w ./work
                cd ./work
                export HOME=$PWD
                set -o pipefail
                python3 -m unittest discover -p 'test_*.py' -v 2>&1 | tee ./log
                echo "--- settings-sync suite passed ---" >> ./log
                cp ./log $out
              '';
        }
      );

      formatter = forAll (_: pkgs: pkgs.nixfmt-rfc-style);
    };
}
