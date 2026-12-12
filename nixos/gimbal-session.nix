# NixOS module for gimbal-session. Imported by the flake with the package and
# the Mango fork package already applied.
{ gimbalSession, mangoPackage }:
{ config, lib, ... }:
let
  cfg = config.gimbal.session;

  # Full user units shipped in units/. None of these is provided by systemd or
  # another package, so overrideStrategy's default (asDropinIfExists) writes
  # them as complete unit files.
  units = {
    "app-graphical.slice" = ../units/app-graphical.slice;
    "background-graphical.slice" = ../units/background-graphical.slice;
    "session-graphical.slice" = ../units/session-graphical.slice;
    "gimbal-session-pre.target" = ../units/gimbal-session-pre.target;
    "gimbal-session.target" = ../units/gimbal-session.target;
  };

  # Drop-ins. `asDropin` always writes <unit>.d/overrides.conf, so the real
  # xdg-desktop-portal* and session.slice units are extended, never replaced,
  # and a missing ProtonPlus unit leaves a harmless empty drop-in.
  dropIns = {
    "session.slice" = ../units/session.slice.d/50-gimbal-session.conf;
    "xdg-desktop-portal.service" = ../units/xdg-desktop-portal.service.d/50-gimbal-session.conf;
    "xdg-desktop-portal-gtk.service" = ../units/xdg-desktop-portal-gtk.service.d/50-gimbal-session.conf;
    "protonplus.service" = ../units/protonplus.service.d/50-gimbal-session.conf;
  };

  # S2's durable oomd fix (notes/S2.md section 2.4). The user manager's root
  # slice has the same cgroup path as the system's user@.service, so unless
  # BOTH managers report `kill` for it, the user-side `auto` update removes
  # oomd's monitored entry. NixOS's systemd.oomd.enableUserSlices cannot do
  # this: its user unit is named `slice`, which writes slice.d/overrides.conf
  # instead of -.slice.d/. Do it explicitly on both sides.
  oomdSlice = ''
    [Slice]
    ManagedOOMMemoryPressure=kill
    ManagedOOMMemoryPressureLimit=50%
  '';
in
{
  options.gimbal.session = {
    enable = lib.mkEnableOption "the Gimbal session manager";

    package = lib.mkOption {
      type = lib.types.package;
      default = gimbalSession;
      defaultText = "gimbal-session.packages.x86_64-linux.default";
      description = "The gimbal-session package.";
    };

    compositor = lib.mkOption {
      type = lib.types.package;
      default = mangoPackage;
      defaultText = "mango.packages.x86_64-linux.mango";
      description = ''
        Mango package providing bin/mango. Its store path is written to
        /etc/gimbal-session/config as both compositor.path and fallback.path.
        Gimbal is the only login: Gimbal OS sets programs.mango.addLoginEntry
        to false, so no separate `mango.desktop` entry is registered. The
        fallback is the in-session one (design section 7.2): when the managed
        start fails before readiness, `start` execs this same binary directly.
      '';
    };

    compositorPath = lib.mkOption {
      type = lib.types.path;
      default = "${cfg.compositor}/bin/mango";
      defaultText = lib.literalExpression ''"''${config.gimbal.session.compositor}/bin/mango"'';
      example = "/run/wrappers/bin/mango";
      description = ''
        The binary written to compositor.path, the one a normal login starts.
        Defaults to the compositor package's bin/mango. Set it to a
        security.wrappers path to start Mango with extra capabilities.
        fallback.path always stays the plain package binary, so a missing or
        broken wrapper still logs in (R3).
      '';
    };
  };

  config = lib.mkIf cfg.enable {
    environment.systemPackages = [ cfg.package ];

    # Registers gimbal.desktop (Exec=$out/bin/gimbal-session start) as the
    # only session entry — plain Mango's login entry is gone (R5), and the
    # in-session fallback needs no .desktop file. `installedSessions`
    # requires passthru.providedSessions to match the .desktop basename.
    services.displayManager.sessionPackages = [ cfg.package ];

    # NixOS has no /usr/bin/mango. Both paths must be absolute executables;
    # validate_binary_paths() in the binary fails clearly if they are not.
    # compositor.path may be a /run/wrappers path (not in the store); the
    # fallback is always the store binary.
    environment.etc."gimbal-session/config".text = ''
      # Written by the gimbal.session NixOS module.
      compositor.path = ${cfg.compositorPath}
      fallback.path = ${cfg.compositor}/bin/mango
    '';

    # nixpkgs already defines this upstream template (with LOCALE_ARCHIVE),
    # so merge into its serviceConfig rather than replacing its text. The
    # default asDropinIfExists writes user@.service.d/overrides.conf.
    systemd.services."user@".serviceConfig = {
      ManagedOOMMemoryPressure = "kill";
      ManagedOOMMemoryPressureLimit = "50%";
    };

    systemd.user.units =
      lib.mapAttrs (_: path: { text = builtins.readFile path; }) units
      // lib.mapAttrs
        (_: path: {
          text = builtins.readFile path;
          overrideStrategy = "asDropin";
        })
        dropIns
      // {
        "-.slice" = {
          text = oomdSlice;
          overrideStrategy = "asDropin";
        };
      };

    # Mango keeps ManagedOOMPreference=avoid from compositor/mango.rs and sits
    # in session.slice, so oomd prefers an app scope over the compositor. See
    # the N3 report for the full S2 root-slice analysis.
  };
}
