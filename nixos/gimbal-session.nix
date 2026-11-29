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
        Plain Mango's own `mango.desktop` entry is left registered as the
        fallback login.
      '';
    };
  };

  config = lib.mkIf cfg.enable {
    environment.systemPackages = [ cfg.package ];

    # Registers gimbal.desktop (Exec=$out/bin/gimbal-session start) alongside
    # the Mango fork's mango.desktop. `installedSessions` requires
    # passthru.providedSessions to match the .desktop basename.
    services.displayManager.sessionPackages = [ cfg.package ];

    # NixOS has no /usr/bin/mango. Both paths must be absolute store paths;
    # validate_binary_paths() in the binary fails clearly if they are not.
    environment.etc."gimbal-session/config".text = ''
      # Written by the gimbal.session NixOS module.
      compositor.path = ${cfg.compositor}/bin/mango
      fallback.path = ${cfg.compositor}/bin/mango
    '';

    systemd.user.units =
      lib.mapAttrs (_: path: { text = builtins.readFile path; }) units
      // lib.mapAttrs
        (_: path: {
          text = builtins.readFile path;
          overrideStrategy = "asDropin";
        })
        dropIns;

    # oomd (see the N3 report). NixOS enables systemd-oomd but leaves every
    # slice switch off, so oomd monitors nothing. Enabling user slices puts a
    # `kill` drop-in on the user manager's root slice, which is the S2 fix for
    # the shared cgroup path: the system and user managers then report the
    # same mode for /user.slice/user-1000.slice/user@1000.service. Mango keeps
    # ManagedOOMPreference=avoid from compositor/mango.rs, so oomd picks an
    # app scope before the compositor.
    systemd.oomd.enableUserSlices = true;
  };
}
