{
  description = "gimbal-session — a small Rust session manager for Mango (NixOS branch)";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.11";
    # The Mango fork. Supplies the default compositor package for the module.
    # Gimbal is the only login; the fallback is the in-session one, which
    # execs this same binary without a separate session entry.
    mango = {
      url = "github:Kcanady21/mango/local/group-drag";
      inputs.nixpkgs.follows = "nixpkgs";
      inputs.scenefx.inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { self, nixpkgs, mango, ... }:
    let
      system = "x86_64-linux";
      pkgs = nixpkgs.legacyPackages.${system};
      mangoPackage = mango.packages.${system}.mango;
    in
    {
      packages.${system} = rec {
        gimbal-session = pkgs.rustPlatform.buildRustPackage {
          pname = "gimbal-session";
          version = "0.1.0";

          src = ./.;
          cargoLock.lockFile = ./Cargo.lock;

          # option_env! in config.rs and compositor/mango.rs bakes two absolute
          # paths into the binary at compile time. $out is the store path, so
          # neither needs a Debian /usr or /etc default.
          preBuild = ''
            export GIMBAL_SESSION_FINALIZE="$out/bin/gimbal-session"
            export GIMBAL_SESSION_SYSTEM_CONFIG="$out/share/gimbal-session/config"
          '';

          postInstall = ''
            mkdir -p "$out/share/systemd/user" "$out/share/wayland-sessions" "$out/share/gimbal-session"
            while IFS= read -r unit; do
              install -Dm0644 "$unit" "$out/share/systemd/user/''${unit#units/}"
            done < <(find units -type f | sort)

            install -Dm0644 data/wayland-sessions/gimbal.desktop \
              "$out/share/wayland-sessions/gimbal.desktop"
            substituteInPlace "$out/share/wayland-sessions/gimbal.desktop" \
              --replace-fail 'Exec=/usr/bin/gimbal-session start' \
              "Exec=$out/bin/gimbal-session start"

            # Inert packaged default: /etc/gimbal-session/config (written by
            # the module) is later in Config::search_paths and wins.
            cat > "$out/share/gimbal-session/config" <<'EOF'
            # NixOS sets compositor.path and fallback.path in
            # /etc/gimbal-session/config. There is no /usr/bin/mango here.
            EOF
          '';

          passthru.providedSessions = [ "gimbal" ];

          meta = {
            description = "Session manager for the Mango compositor";
            license = pkgs.lib.licenses.gpl3Plus;
            mainProgram = "gimbal-session";
            platforms = [ system ];
          };
        };

        default = gimbal-session;
      };

      nixosModules.default = import ./nixos/gimbal-session.nix {
        gimbalSession = self.packages.${system}.gimbal-session;
        inherit mangoPackage;
      };
    };
}
