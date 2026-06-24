{
  description = "localGrabber - crawl a website into an HTML tree + CSV";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
  };

  outputs = { self, nixpkgs, flake-utils }:
    flake-utils.lib.eachDefaultSystem (system:
      let
        pkgs = import nixpkgs { inherit system; };

        local-grabber = pkgs.rustPlatform.buildRustPackage {
          pname = "local-grabber";
          version = "0.1.0";
          src = ./.;
          cargoLock.lockFile = ./Cargo.lock;
          # rustls-tls => no openssl/pkg-config needed at build time.
        };

        # Recursively convert every saved index.html into index.docx via pandoc,
        # running up to 10 conversions concurrently.
        convert = pkgs.writeShellApplication {
          name = "convert";
          runtimeInputs = [ pkgs.pandoc pkgs.findutils ];
          # $1/$out in the inner `sh -c` are meant for the child shell, not us.
          excludeShellChecks = [ "SC2016" ];
          text = ''
            root="''${1:-output}"
            jobs="''${2:-10}"
            if [ ! -d "$root" ]; then
              echo "error: directory '$root' not found (run the crawler first, or pass a path)" >&2
              exit 1
            fi
            total="$(find "$root" -type f -name index.html | wc -l)"
            echo "Converting $total file(s) with up to $jobs parallel job(s)..."
            find "$root" -type f -name index.html -print0 \
              | xargs -0 -P "$jobs" -I {} sh -c '
                  out="$(dirname "$1")/index.docx"
                  echo "pandoc: $1 -> $out"
                  pandoc "$1" --from html --to docx -o "$out"
                ' _ {}
            echo "Done. Converted $total file(s)."
          '';
        };
      in
      {
        packages.default = local-grabber;
        packages.convert = convert;

        apps.default = {
          type = "app";
          program = "${local-grabber}/bin/local-grabber";
        };

        apps.convert = {
          type = "app";
          program = "${convert}/bin/convert";
        };

        devShells.default = pkgs.mkShell {
          # rustls-tls is used in Cargo.toml, so no openssl/pkg-config needed.
          packages = with pkgs; [
            cargo
            rustc
            rustfmt
            clippy
            rust-analyzer
          ];

          RUST_BACKTRACE = "1";
        };
      });
}
