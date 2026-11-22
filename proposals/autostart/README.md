# Autostart overrides

Copy a file from this directory to `~/.config/autostart/` with the same name
as the system entry in `/etc/xdg/autostart/`. A user entry replaces the system
entry for that name, and `Hidden=true` keeps it from being generated.

Then reload the user manager so `systemd-xdg-autostart-generator` drops the
unit:

```sh
systemctl --user daemon-reload
```

The table in `notes/S2.md` explains why each entry is recommended for hiding.
`geoclue-demo-agent` is the judgement call: hiding continues today's "no
location" behaviour for `system=false` clients (Firefox, the location portal);
keeping it grants location without a prompt. Hiding is the privacy default.
Hiding `org.gnome.Evolution-alarm-notify` only matters if Kyle uses an
Evolution Data Server calendar.

Nothing here is applied by S2; Kyle applies it in S5.